mod copies;
mod links;
pub(super) mod music;
mod outputs;
mod planning;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    Application, Operation, album_planning::FolderPlan, diagnostics::error_message, output_version,
    queue::Deferred, root_key,
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        inventory::{CachedMedia, Publish},
        jobs::{ItemStatus, Job, JobItem, JobKind},
        media::Media,
        organization::{
            ArchiveOutput, GroupAlbumsTarget, ReleaseMode, group_album_targets, release_identities,
        },
    },
    infrastructure::{
        discovery,
        filesystem::{self, FileIdentity, activity::MoveBusy, archive, merge_audio},
    },
};

pub(super) use links::{LinkWork, RetargetState};
use planning::{AlbumDestination, group_placement_failure, replan};

#[derive(Serialize, Deserialize)]
pub(super) struct GroupPlan {
    physical: GroupFile,
    identity: FileIdentity,
    #[serde(default)]
    source: Option<GroupSource>,
    #[serde(default)]
    primary: Option<AlbumDestination>,
    #[serde(default)]
    checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    music: Option<music::Report>,
    #[serde(skip)]
    validation: Option<music::Validation>,
    #[serde(alias = "links")]
    others: Vec<AlbumDestination>,
}

#[derive(Clone, Serialize, Deserialize)]
struct GroupSource {
    identity: String,
    version: String,
    changed: (i64, i64),
}

impl GroupSource {
    fn matches(&self, observed: &discovery::FileObservation) -> bool {
        self.identity == observed.identity
            && self.version == observed.version
            && self.changed == observed.changed
    }
}

impl GroupPlan {
    pub(super) fn source_path(&self) -> &str {
        match &self.physical {
            GroupFile::Move(intent) => intent.source_path(),
            GroupFile::Merge(intent) => intent.source_path(),
            GroupFile::InPlace(item) => &item.actual_path,
        }
    }

    pub(super) fn retire_unpublished(&self, root: &Path) -> Result<bool> {
        match &self.physical {
            GroupFile::Move(intent) => {
                Ok(intent.activity(root).is_ok() || intent.still_at_source(root)?)
            }
            GroupFile::Merge(intent) => intent.retire_unpublished(root),
            GroupFile::InPlace(_) => Ok(false),
        }
    }

    pub(super) fn affected_paths(&self) -> Vec<String> {
        let mut paths = match &self.physical {
            GroupFile::Move(intent) => intent.affected_paths(),
            GroupFile::Merge(intent) => intent.affected_paths(),
            GroupFile::InPlace(item) => vec![item.actual_path.clone()],
        };
        paths.extend(self.others.iter().map(|request| request.path.clone()));
        paths
    }
}

#[derive(Serialize, Deserialize)]
enum GroupFile {
    Move(Box<archive::Intent>),
    Merge(Box<merge_audio::Intent>),
    InPlace(Box<JobItem>),
}

struct Placement {
    primary: AlbumDestination,
    others: Vec<AlbumDestination>,
    music: Option<music::Report>,
    validation: Option<music::Validation>,
}

struct MovedFile {
    item: JobItem,
    identity: FileIdentity,
    others: Vec<AlbumDestination>,
    link_output: bool,
    lyric_moves: Vec<(String, String, FileIdentity)>,
}

pub(super) fn read_album_media(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    cached: Option<&CachedMedia>,
) -> Result<(Media, discovery::FileObservation)> {
    let (media, observed) = discovery::read_cached(root, path, expected, cached)?;
    ensure!(
        media.cache.is_some(),
        "Album metadata is unavailable for {path:?}"
    );
    Ok((media, observed))
}

impl Application {
    pub(super) async fn group_albums(
        &self,
        job: &Job,
        original: String,
        path: String,
        expected: FileIdentity,
    ) -> Result<()> {
        let options = job
            .group_albums
            .as_ref()
            .context("missing album grouping options")?;
        let root = self.root.clone();
        let source = path.clone();
        let key = root_key(&root)?;
        let (before, cached) = self.store.inventory_read(&key, &path).await?;
        let input = expected.clone();
        let inspected = self
            .telemetry
            .track(&job.id, &original)
            .stage(
                super::telemetry::Stage::Read,
                spawn_blocking(move || read_album_media(&root, &source, &input, cached.as_ref())),
            )
            .await?;
        let (media, observed) = match inspected {
            Ok(snapshot) => snapshot,
            Err(error)
                if error.is::<discovery::ReadChanged>()
                    || error.is::<discovery::ScanReadBusy>() =>
            {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                let error = error.context(format!("Read album tags from {path:?}"));
                let detail = error_message(&error);
                tracing::warn!(job = %job.id, %path, stage = "read", %detail, "could not read album tags");
                return self
                    .record_unreadable_input(
                        &job.id,
                        &original,
                        before,
                        JobItem::failed(path, "read_failed")
                            .with_file_error(FileErrorStage::Read, detail),
                    )
                    .await;
            }
        };
        let identity = expected;
        let file_id = match self
            .register_file_read(
                &job.id,
                &original,
                &path,
                before,
                observed.clone(),
                media.clone(),
            )
            .await?
        {
            Publish::Applied { file_id, .. } => file_id,
            Publish::Stale => return Err(Deferred::new("file_busy", Duration::from_secs(1)).into()),
        };
        let result = |status, reason: Option<&str>, missing| JobItem {
            path: original.clone(),
            actual_path: path.clone(),
            media: Some(media.clone()),
            status,
            reason: reason.map(str::to_owned),
            missing,
            updated_fields: Vec::new(),
            links: Vec::new(),
            details: None,
        };
        let skipped = |reason, missing| result(ItemStatus::Skipped, Some(reason), missing);
        let tags = &media
            .cache
            .as_ref()
            .expect("verified album metadata")
            .albums;
        let releases = release_identities(tags);
        if let Some((primary, alternates)) = releases.split_first()
            && !alternates.is_empty()
        {
            let _guard = self.mutation.lock().await;
            // Identify an existing secondary by the release it belongs to,
            // even when this run groups loose tracks into a different base.
            if let Some(row) = self.registered_group_album(&key, &path).await?
                && !primary.matches_key(&row.release_key)
                && alternates
                    .iter()
                    .any(|release| release.matches_key(&row.release_key))
            {
                super::queue::check_cancelled()?;
                let root = self.root.clone();
                let source = path.clone();
                let input = identity.clone();
                let current =
                    spawn_blocking(move || discovery::observe_file(&root, &source, &input)).await?;
                if current.as_ref().ok() != Some(&observed)
                    || self.store.inventory_path_pending(&key, &path).await?
                {
                    return Err(Deferred::busy_path(&path));
                }
                self.telemetry.grouped_album(&job.id, &row.directory).await;
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        result(ItemStatus::Unchanged, None, vec![]),
                    )
                    .await;
            }
        }
        let (primary, placements) = match group_album_targets(&path, &media, tags, options) {
            GroupAlbumsTarget::Targets { primary, others } => (primary, others),
            GroupAlbumsTarget::Missing(fields) => {
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        skipped("missing_tags", fields),
                    )
                    .await;
            }
            GroupAlbumsTarget::Skipped(reason) => {
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        skipped(reason, vec![]),
                    )
                    .await;
            }
        };
        let primary = match self
            .plan_album_destination(&options.destination, primary, &[])
            .await
        {
            Ok(placement) => placement,
            Err(error) if error.is::<Deferred>() => return Err(error),
            Err(error) => {
                let item = group_placement_failure(
                    job,
                    skipped("directory_unavailable", vec![]),
                    error,
                    None,
                );
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
        };
        let copying = options.release_mode == ReleaseMode::Copy;
        let mut requests: Vec<AlbumDestination> = Vec::new();
        let mut reserved: Vec<FolderPlan> = primary.folder_plan().cloned().into_iter().collect();
        for placement in placements {
            let explicit = placement.release.is_none();
            let anchor = if !explicit {
                &options.destination
            } else {
                options
                    .additional_directory
                    .as_ref()
                    .context("missing additional folder")?
            };
            let mut destination = match self
                .plan_album_destination(anchor, placement, &reserved)
                .await
            {
                Ok(placement) => placement,
                Err(error) if error.is::<Deferred>() => return Err(error),
                Err(error) => {
                    let (reason, stage) = if copying {
                        ("album_copy_conflict", FileErrorStage::Copy)
                    } else {
                        ("album_link_conflict", FileErrorStage::Link)
                    };
                    let item =
                        group_placement_failure(job, skipped(reason, vec![]), error, Some(stage));
                    return self
                        .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                        .await;
                }
            };
            // A whole-library rerun also sees the independent copies. They
            // retain the original tags, including the first release.
            if copying && destination.path == path {
                let _guard = self.mutation.lock().await;
                super::queue::check_cancelled()?;
                if !destination.recheck(self, &mut reserved).await? {
                    return Err(replan().into());
                }
                let mut item = result(ItemStatus::Unchanged, None, vec![]);
                if let Some(folder) = destination.folder_plan() {
                    let root = self.root.clone();
                    let source = path.clone();
                    let expected = identity.clone();
                    if !spawn_blocking(move || {
                        filesystem::identity(&root, &source)
                            .is_ok_and(|current| current == expected)
                    })
                    .await?
                    {
                        return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
                    }
                    self.confirm_folder(folder).await?;
                    self.telemetry.grouped_album(&job.id, &folder.target).await;
                    folder.annotate(&mut item);
                }
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            if options.release_mode == ReleaseMode::Link
                && destination
                    .has_matching_copy(self, &key, &path, &identity)
                    .await?
            {
                continue;
            }
            if explicit
                && self
                    .same_album_folder(&primary.path, &destination.path)
                    .await?
            {
                continue;
            }
            if destination.path != primary.path
                && !requests.iter().any(|r| r.path == destination.path)
            {
                reserved.extend(destination.folder_plan().cloned());
                requests.push(destination);
            }
        }

        self.place_track(
            job,
            original,
            super::archive_albums::NamingMember {
                path,
                identity,
                observed,
                media,
                file_id,
                slot: 0,
            },
            Placement {
                primary,
                others: requests,
                music: None,
                validation: None,
            },
        )
        .await
    }

    async fn place_track(
        &self,
        job: &Job,
        original: String,
        input: super::archive_albums::NamingMember,
        destination: Placement,
    ) -> Result<()> {
        if destination
            .music
            .as_ref()
            .is_some_and(|report| report.output != ArchiveOutput::Move)
        {
            return Box::pin(self.place_outputs(job, original, input, destination)).await;
        }
        let super::archive_albums::NamingMember {
            path,
            identity,
            observed,
            media,
            file_id,
            ..
        } = input;
        let Placement {
            mut primary,
            others,
            music,
            validation,
        } = destination;
        let source = path.clone();
        let root = self.root.clone();
        let anchor = primary.anchor.clone();
        let expected = identity.clone();
        let target = primary.path.clone();
        let decision = spawn_blocking(move || {
            merge_audio::prepare(&root, &source, &media, &anchor, &target, &expected)
        })
        .await?;
        let physical = match decision {
            Ok(merge_audio::Plan::Ready(intent)) => {
                let chosen = intent.target_path();
                if intent.renamed()
                    && let Some(proof) = &validation
                {
                    for candidate in merge_audio::earlier_names(&primary.path, &chosen) {
                        proof.wait_for_file(self, job, &candidate).await?;
                    }
                }
                primary.path = chosen;
                GroupFile::Merge(intent)
            }
            Ok(merge_audio::Plan::Done(item)) if item.status == ItemStatus::Unchanged => {
                primary.path = item.actual_path.clone();
                GroupFile::InPlace(Box::new(item))
            }
            Ok(merge_audio::Plan::Done(mut item)) => {
                if let Some(folder) = primary.folder_plan() {
                    folder.annotate(&mut item);
                }
                if let Some(report) = music {
                    report.annotate(&mut item);
                }
                log_physical_details(job, &item, &path, Some(&primary.path));
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            Err(error) if error.is::<MoveBusy>() => return Err(move_busy(&error)),
            Err(error) if error.is::<discovery::ReadChanged>() => {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                let error = error.context(format!(
                    "Plan primary album move from {path:?} to {:?}",
                    primary.path
                ));
                let detail = error_message(&error);
                tracing::warn!(job=%job.id, source=%path, target=%primary.path, stage="plan", %detail, "could not prepare primary album move");
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        JobItem::failed(path, "group_failed")
                            .with_file_error(FileErrorStage::Plan, detail),
                    )
                    .await;
            }
        };
        let operation = Operation::Group(Box::new(GroupPlan {
            physical,
            identity,
            source: Some(GroupSource {
                identity: observed.identity,
                version: observed.version,
                changed: observed.changed,
            }),
            primary: Some(primary),
            checked: false,
            music,
            validation,
            others,
        }));
        self.store
            .save_intent(&job.id, &original, &serde_json::to_string(&operation)?)
            .await?;
        self.apply(job, original, operation).await
    }

    async fn same_album_folder(&self, primary: &str, alias: &str) -> Result<bool> {
        let parent = |path: &str| Path::new(path).parent().map(Path::to_path_buf);
        let (Some(primary), Some(alias)) = (parent(primary), parent(alias)) else {
            return Ok(false);
        };
        if primary == alias {
            return Ok(true);
        }
        let root = self.root.clone();
        Ok(spawn_blocking(move || {
            let identity = |path: &Path| {
                let path = path.to_str()?;
                match filesystem::open_directory(&root, path) {
                    Ok(mut dir) => dir.ancestors.pop(),
                    Err(error) => {
                        if !filesystem::denied_path(&error) {
                            let detail = error_message(&error.context(format!("Compare album folder identity for {path:?}")));
                            tracing::warn!(%path, stage="plan", %detail, "could not compare album folders");
                        }
                        None
                    }
                }
            };
            identity(&primary).is_some_and(|id| Some(id) == identity(&alias))
        })
        .await?)
    }

    pub(super) async fn follow_archived_track(
        &self,
        job: &Job,
        item: JobItem,
        source_path: String,
        identity: FileIdentity,
        version: Option<String>,
        lyric_moves: Vec<(String, String, FileIdentity)>,
    ) -> Result<()> {
        self.follow_move(
            job,
            MovedFile {
                item,
                identity,
                others: vec![],
                link_output: false,
                lyric_moves,
            },
            source_path,
            version,
            None,
        )
        .await
    }

    /// A live plan contains the group proof used at publication. After a
    /// wait, retire an untouched plan and calculate the new one in the same
    /// attempt. A synthetic queue wait here would reset the external timeout.
    pub(super) async fn replan_music_input(
        &self,
        job: &Job,
        path: &str,
        operation: &Operation,
    ) -> Result<bool> {
        if job.kind != JobKind::ArchiveMusic {
            return Ok(false);
        }
        if self.retire_unstarted_output(job, path, operation).await? {
            return Ok(true);
        }
        let Operation::Group(group) = operation else {
            return Ok(false);
        };
        let GroupFile::Merge(intent) = &group.physical else {
            return Ok(false);
        };
        let root = self.root.clone();
        let _guard = self.mutation.lock().await;
        let intent = intent.clone();
        if !spawn_blocking(move || intent.unpublished(&root))
            .await?
            .map_err(|error| {
                Deferred::reconciliation(FileErrorStage::Verify, error_message(&error))
            })?
        {
            return Ok(false);
        }
        self.clear_unpublished_move(job, path).await?;
        Ok(true)
    }

    async fn clear_unpublished_move(&self, job: &Job, path: &str) -> Result<()> {
        let payload = self
            .store
            .file_intent(&job.id, path)
            .await?
            .context("missing move checkpoint")?;
        match Operation::restore(job.kind, &payload)? {
            Operation::Group(group) => {
                if let GroupFile::Merge(intent) = group.physical {
                    let root = self.root.clone();
                    spawn_blocking(move || {
                        ensure!(
                            intent.unpublished(&root)?,
                            "Cannot confirm an unpublished album move for {:?}",
                            intent.source_path()
                        );
                        intent.retire_stage(&root)
                    })
                    .await?
                    .map_err(|error| {
                        if error.is::<MoveBusy>() {
                            return move_busy(&error);
                        }
                        Deferred::reconciliation(FileErrorStage::Verify, error_message(&error))
                            .into()
                    })?;
                }
            }
            operation => {
                let root = self.root.clone();
                let retired = spawn_blocking(move || match operation {
                    Operation::Rename(intent) => intent.retire_unpublished(&root),
                    Operation::Archive(intent) => intent.retire_unpublished(&root),
                    _ => anyhow::bail!("unexpected move checkpoint"),
                })
                .await?;
                match retired {
                    Ok(true) => (),
                    Ok(false) => return Err(Deferred::busy_path(path)),
                    Err(error) if error.is::<MoveBusy>() => return Err(move_busy(&error)),
                    Err(error) => {
                        return Err(Deferred::reconciliation(
                            FileErrorStage::Verify,
                            error_message(&error),
                        )
                        .into());
                    }
                }
            }
        }
        self.store.clear_intent(&job.id, path).await
    }

    pub(super) async fn apply_physical(
        &self,
        job: &Job,
        path: String,
        operation: Operation,
    ) -> Result<()> {
        let source_path = match &operation {
            Operation::Rename(intent) => intent.source_path(),
            Operation::Archive(intent) => intent.source_path(),
            Operation::Group(group) => group.source_path(),
            _ => anyhow::bail!("expected a file move"),
        }
        .to_owned();
        let target_path = match &operation {
            Operation::Rename(intent) => Some(intent.target_path()),
            Operation::Archive(intent) => Some(intent.target_path()),
            Operation::Group(group) => match &group.physical {
                GroupFile::Move(intent) => Some(intent.target_path()),
                GroupFile::Merge(intent) => Some(intent.target_path()),
                GroupFile::InPlace(_) => None,
            },
            _ => None,
        };
        let output = match &operation {
            Operation::Group(group) => group
                .music
                .as_ref()
                .map(|report| report.output)
                .unwrap_or_default(),
            _ => ArchiveOutput::Move,
        };
        let copy_mode = match output {
            ArchiveOutput::Copy => true,
            ArchiveOutput::Link => false,
            ArchiveOutput::Move => {
                job.group_albums
                    .as_ref()
                    .is_some_and(|options| options.release_mode == ReleaseMode::Copy)
                    || job
                        .archive_music
                        .as_ref()
                        .and_then(|options| options.albums.as_ref())
                        .is_some_and(|rule| rule.release_mode == ReleaseMode::Copy)
            }
        };
        let in_place_copy = copy_mode
            && matches!(&operation, Operation::Group(group)
                if matches!(group.physical, GroupFile::InPlace(_)) && !group.others.is_empty());
        let root = self.root.clone();
        let (mut operation, mut evidence, confirmed_unpublished) = spawn_blocking(move || {
            let (evidence, unpublished) = match &operation {
                Operation::Rename(intent) => {
                    let evidence = intent.activity(&root).ok();
                    let unpublished = evidence.is_some();
                    (evidence, unpublished)
                }
                Operation::Archive(intent) => {
                    let evidence = intent.activity(&root).ok();
                    let unpublished = evidence.is_some();
                    (evidence, unpublished)
                }
                Operation::Group(group) => match &group.physical {
                    GroupFile::Move(intent) => {
                        let evidence = intent.activity(&root).ok();
                        let unpublished = evidence.is_some()
                            || intent
                                .still_at_source(&root)
                                .is_ok_and(|at_source| at_source);
                        (evidence, unpublished)
                    }
                    GroupFile::Merge(intent) => (
                        intent.activity(&root).ok(),
                        intent.unpublished(&root).map_err(|error| {
                            Deferred::reconciliation(FileErrorStage::Verify, error_message(&error))
                        })?,
                    ),
                    GroupFile::InPlace(_) => (None, false),
                },
                _ => (None, false),
            };
            anyhow::Ok((operation, evidence, unpublished))
        })
        .await
        .context("joining move activity observation")??;
        let published_only = job.status.is_terminal();
        if published_only
            && (output == ArchiveOutput::Link
                || (confirmed_unpublished && matches!(operation, Operation::Group(_))))
        {
            return self.store.clear_file_inventory_scope(&job.id, &path).await;
        }
        if !published_only && confirmed_unpublished {
            let ready = match self.check_commit_grace(job, &source_path, false).await {
                Ok(()) if evidence.as_ref().is_some_and(|(_, stale)| *stale) => {
                    Err(Deferred::new("file_busy", Duration::from_secs(1)).into())
                }
                result => result,
            };
            if let Err(error) = ready {
                if error.is::<Deferred>() {
                    self.clear_unpublished_move(job, &path).await?;
                }
                return Err(error);
            }
        }
        if !published_only
            && let Operation::Group(group) = &mut operation
            && (confirmed_unpublished
                || (!group.checked && matches!(group.physical, GroupFile::InPlace(_))))
        {
            if job.kind == JobKind::ArchiveMusic {
                // An unpublished plan from a previous dispatch cannot authorize
                // a move after a peer was edited or the input set changed.
                let valid = match &group.validation {
                    Some(validation) => validation.current(self, job).await?,
                    None => false,
                };
                if !valid {
                    self.clear_unpublished_move(job, &path).await?;
                    return Err(replan().into());
                }
            }
            match group.recheck(self).await {
                Ok(true) => {}
                Err(error) if error.is::<Deferred>() => return Err(error),
                Ok(false) | Err(_) => {
                    self.clear_unpublished_move(job, &path).await?;
                    return Err(replan().into());
                }
            }
            if output != ArchiveOutput::Move {
                let original = group
                    .source
                    .as_ref()
                    .context("Missing original archive input")?;
                let identity = group.identity.clone();
                let source = source_path.clone();
                let root = self.root.clone();
                let current =
                    spawn_blocking(move || discovery::observe_file(&root, &source, &identity))
                        .await?;
                if !current
                    .as_ref()
                    .is_ok_and(|current| original.matches(current))
                {
                    self.clear_unpublished_move(job, &path).await?;
                    return Err(Deferred::busy_path(&source_path));
                }
                for destination in &group.others {
                    if !destination.album_rule
                        && group.music.as_ref().is_some_and(|report| report.album_rule)
                    {
                        continue;
                    }
                    if let Err(error) = self
                        .capture_output_sidecars(
                            job,
                            &source_path,
                            &destination.path,
                            &group.identity,
                            destination.folder_plan(),
                            destination.album_rule,
                        )
                        .await
                    {
                        if error.is::<Deferred>() {
                            return Err(error);
                        }
                        if error.is::<MoveBusy>() {
                            return Err(move_busy(&error));
                        }
                        let reason = if error.is::<super::sidecars::DestinationPending>() {
                            "album_archive_conflict"
                        } else {
                            "archive_failed"
                        };
                        let mut item = JobItem::failed(path.clone(), reason)
                            .with_file_error(FileErrorStage::Plan, error_message(&error));
                        item.actual_path.clone_from(&source_path);
                        return self.store.complete_intent(&job.id, &item).await;
                    }
                }
            }
            if group.primary.is_some() || output != ArchiveOutput::Move {
                group.checked = true;
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&operation)?)
                    .await?;
            }
        }
        if !published_only
            && confirmed_unpublished
            && let Some(target) = &target_path
        {
            let group_identity = match &operation {
                Operation::Group(group) => Some(&group.identity),
                _ => None,
            };
            let folder_plan = match &operation {
                Operation::Group(group) => group
                    .primary
                    .as_ref()
                    .and_then(AlbumDestination::folder_plan),
                _ => None,
            };
            if let Err(error) = self
                .capture_track_sidecars(job, &source_path, target, group_identity, folder_plan)
                .await
            {
                if !error.is::<super::sidecars::DestinationPending>() {
                    return Err(error);
                }
                let detail = error_message(&error);
                let mut item = JobItem::failed(path.clone(), "album_archive_conflict")
                    .with_file_error(FileErrorStage::Plan, detail);
                item.actual_path.clone_from(&source_path);
                if let Some(folder) = folder_plan {
                    folder.annotate(&mut item);
                }
                self.clear_unpublished_move(job, &path).await?;
                return self.store.put_item(&job.id, &item).await;
            }
            super::queue::check_cancelled()?;
        }
        if let Some(target) = &target_path {
            self.store
                .mark_file_inventory_scope(&job.id, &path, &source_path, target)
                .await?;
        } else if (in_place_copy || output == ArchiveOutput::Link) && !published_only {
            self.store
                .mark_file_inventory_scope(&job.id, &path, &source_path, &source_path)
                .await?;
        }
        let root = self.root.clone();
        let activity = self.activity.clone();
        let store = self.store.clone();
        let job_id = job.id.clone();
        let input = path.clone();
        let observed = super::queue::spawn_publication(move || {
            let mut primary = None;
            let moved = match operation {
                Operation::Rename(intent) => MovedFile {
                    link_output: false,
                    lyric_moves: intent.lyric_moves(
                        intent
                            .source_path()
                            .rsplit_once('/')
                            .map_or("", |(dir, _)| dir),
                    ),
                    item: if published_only {
                        filesystem::reconcile(&root, &intent)?
                    } else {
                        filesystem::apply_checkpointed(
                            &root,
                            &intent,
                            evidence.as_mut().map(|(evidence, _)| evidence),
                            &mut |next| {
                                let payload = serde_json::to_string(next)?;
                                tokio::runtime::Handle::current()
                                    .block_on(store.save_intent(&job_id, &input, &payload))
                            },
                        )?
                    },
                    identity: intent.output_identity().clone(),
                    others: vec![],
                },
                Operation::Archive(intent) => MovedFile {
                    link_output: false,
                    lyric_moves: intent.lyric_moves(),
                    item: if published_only {
                        archive::apply_observed(
                            &root,
                            &intent,
                            true,
                            evidence.as_mut().map(|(evidence, _)| evidence),
                        )?
                    } else {
                        archive::apply_checkpointed(
                            &root,
                            &intent,
                            evidence.as_mut().map(|(evidence, _)| evidence),
                            &mut |next| {
                                let payload = serde_json::to_string(next)?;
                                tokio::runtime::Handle::current()
                                    .block_on(store.save_intent(&job_id, &input, &payload))
                            },
                        )?
                    },
                    identity: intent.output_identity().clone(),
                    others: vec![],
                },
                Operation::Group(group) => {
                    primary = group.primary;
                    let lyric_moves = match &group.physical {
                        GroupFile::Move(intent) => intent.lyric_moves(),
                        GroupFile::Merge(intent) => intent.lyric_moves(),
                        GroupFile::InPlace(_) => Vec::new(),
                    };
                    let mut item = match group.physical {
                        GroupFile::InPlace(item) => {
                            anyhow::ensure!(
                                !published_only || in_place_copy,
                                "album track has not been moved"
                            );
                            anyhow::ensure!(
                                (published_only && in_place_copy)
                                    || filesystem::identity(&root, &item.actual_path)?
                                        == group.identity,
                                "album track changed before processing other releases"
                            );
                            *item
                        }
                        GroupFile::Move(intent) => archive::apply_observed(
                            &root,
                            &intent,
                            published_only,
                            evidence.as_mut().map(|(evidence, _)| evidence),
                        )?,
                        GroupFile::Merge(mut intent) => {
                            let evidence = evidence.as_mut().map(|(evidence, _)| evidence);
                            let mut item = if published_only {
                                merge_audio::reconcile(&root, &intent, evidence)?
                            } else {
                                if confirmed_unpublished {
                                    let source =
                                        group.source.as_ref().ok_or(discovery::ReadChanged)?;
                                    let current = discovery::observe_file(
                                        &root,
                                        intent.source_path(),
                                        &group.identity,
                                    )?;
                                    ensure!(source.matches(&current), discovery::ReadChanged);
                                    intent.require_source_stamp(source.changed);
                                }
                                merge_audio::apply(&root, &intent, evidence, &mut |next| {
                                    let saved = GroupPlan {
                                        physical: GroupFile::Merge(Box::new(next.clone())),
                                        identity: group.identity.clone(),
                                        source: group.source.clone(),
                                        primary: primary.clone(),
                                        checked: group.checked,
                                        music: group.music.clone(),
                                        validation: None,
                                        others: group.others.clone(),
                                    };
                                    let payload = serde_json::to_string(&saved)?;
                                    tokio::runtime::Handle::current()
                                        .block_on(store.save_intent(&job_id, &input, &payload))
                                })?
                            };
                            if intent.renamed()
                                && item.status == ItemStatus::Updated
                                && item.actual_path == intent.target_path()
                            {
                                item.details.get_or_insert_with(Box::default).collision_kept = true;
                            }
                            item
                        }
                    };
                    if let Some(report) = group.music {
                        report.annotate(&mut item);
                    }
                    MovedFile {
                        item,
                        identity: group.identity,
                        others: group.others,
                        link_output: output == ArchiveOutput::Link,
                        lyric_moves,
                    }
                }
                _ => anyhow::bail!("expected a file move"),
            };
            let version = output_version(&root, &moved.item, &moved.identity);
            if moved.item.status == ItemStatus::Updated
                && version.is_some()
                && let Some((evidence, _)) = evidence
            {
                activity.record_own(&root, evidence);
            }
            anyhow::Ok((moved, version, primary))
        })
        .await
        .context("joining file move")
        .and_then(|r| r);
        if !published_only && observed.is_err() {
            super::queue::check_cancelled()?;
        }
        let (mut moved, version, primary) = match observed {
            Ok(result) => result,
            Err(error) if error.is::<filesystem::UnpublishedMove>() => {
                return self.store.clear_file_inventory_scope(&job.id, &path).await;
            }
            Err(error)
                if (error.is::<discovery::ReadChanged>()
                    || error.is::<discovery::ScanReadBusy>())
                    && confirmed_unpublished
                    && !published_only =>
            {
                self.clear_unpublished_move(job, &path).await?;
                return Err(Deferred::busy_path(&source_path));
            }
            Err(error) if error.is::<MoveBusy>() => {
                if confirmed_unpublished {
                    self.store
                        .clear_file_inventory_scope(&job.id, &path)
                        .await?;
                }
                return Err(move_busy(&error));
            }
            Err(error) => {
                if let Some(target) = &target_path {
                    let detail = error_message(&error.context(format!(
                        "Reconcile file move from {source_path:?} to {target:?}"
                    )));
                    tracing::debug!(job=%job.id, %path, source=%source_path, %target, stage="move", %detail, "file move awaiting filesystem reconciliation");
                    return Err(Deferred::reconciliation(FileErrorStage::Move, detail).into());
                }
                let reason = match job.kind {
                    JobKind::ArchiveTracks | JobKind::ArchiveMusic => "archive_unverified",
                    JobKind::GroupAlbums => "group_unverified",
                    _ => "rename_unverified",
                };
                let detail = error_message(&error.context(format!(
                    "Verify track {source_path:?} before processing other releases"
                )));
                tracing::warn!(job=%job.id, %path, source=%source_path, stage="verify", %detail, "could not verify primary album track");
                let mut item =
                    JobItem::failed(path, reason).with_file_error(FileErrorStage::Verify, detail);
                item.actual_path.clear();
                return self
                    .store
                    .complete_inventory_item(&job.id, &item, None)
                    .await;
            }
        };
        if !published_only
            && moved.item.status == ItemStatus::Skipped
            && moved.item.reason.as_deref() == Some("destination_exists")
            && moved.item.actual_path == source_path
            && primary.is_some()
        {
            self.clear_unpublished_move(job, &path).await?;
            return Err(replan().into());
        }
        let mut confirmed_folder = None;
        if let Some(primary) = &primary
            && let Some(folder) = primary.folder_plan()
        {
            let published = moved.item.status == ItemStatus::Updated
                && moved.item.actual_path == primary.path
                && version.is_some();
            if published {
                self.pin_group_output(job, &source_path, &primary.path)
                    .await
                    .map_err(|error| {
                        let detail =
                            error_message(&error.context(format!(
                                "Save the group destination for {:?}",
                                primary.path
                            )));
                        Deferred::reconciliation(FileErrorStage::Verify, detail)
                    })?;
            }
            if moved.item.status == ItemStatus::Unchanged || published {
                self.confirm_folder(folder).await.map_err(|error| {
                    let detail = error_message(&error.context(format!(
                        "Confirm album directory for {:?}",
                        moved.item.actual_path
                    )));
                    Deferred::reconciliation(FileErrorStage::Verify, detail)
                })?;
                confirmed_folder = Some(&folder.target);
            }
            folder.annotate(&mut moved.item);
        }
        moved.item.path = path;
        log_physical_details(job, &moved.item, &source_path, target_path.as_deref());
        let primary_folder = primary.as_ref().and_then(AlbumDestination::folder_plan);
        if copy_mode {
            let copies = std::mem::take(&mut moved.others);
            if matches!(
                moved.item.status,
                ItemStatus::Updated | ItemStatus::Unchanged
            ) {
                let folders: Vec<_> = primary_folder
                    .into_iter()
                    .chain(copies.iter().filter_map(AlbumDestination::folder_plan))
                    .cloned()
                    .collect();
                let progress = self
                    .copy_releases(
                        job,
                        &mut moved.item,
                        &moved.identity,
                        &source_path,
                        copies,
                        &folders,
                    )
                    .await?;
                if matches!(progress, copies::CopyProgress::AwaitingResume) {
                    // Publish the verified primary location, retaining the copy
                    // receipt. Only an explicit resume can fill missing lyrics.
                    if in_place_copy
                        && moved
                            .item
                            .details
                            .as_ref()
                            .is_none_or(|d| d.copies.is_empty())
                    {
                        return self
                            .store
                            .clear_file_inventory_scope(&job.id, &moved.item.path)
                            .await;
                    }
                    return self
                        .complete_moved_input(
                            &job.id,
                            &moved.item,
                            &source_path,
                            &moved.identity,
                            version.as_deref(),
                            true,
                        )
                        .await;
                }
            }
            if published_only
                && in_place_copy
                && moved
                    .item
                    .details
                    .as_ref()
                    .is_none_or(|details| details.copies.is_empty())
            {
                // With only an existing primary and no published copy, leave
                // the plan dormant so an explicit resume can still run it.
                return self
                    .store
                    .clear_file_inventory_scope(&job.id, &moved.item.path)
                    .await;
            }
        }
        if let Some(directory) = confirmed_folder {
            self.telemetry.grouped_album(&job.id, directory).await;
        }
        let actual = moved.item.actual_path.clone();
        let status = moved.item.status;
        let source = source_path.clone();
        match self
            .follow_move(job, moved, source_path, version, primary_folder)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if error.is::<Deferred>() => Err(error),
            Err(error) if let Some(target) = target_path => {
                let context = if actual == target && status == ItemStatus::Updated {
                    format!("Record completed physical move from {source:?} to {target:?}")
                } else {
                    format!(
                        "Record observed outcome of physical move from {source:?} to {target:?}"
                    )
                };
                let detail = error_message(&error.context(context));
                tracing::debug!(job=%job.id, %source, %target, actual=%actual, stage="verify", %detail, "file move awaiting inventory reconciliation");
                Err(Deferred::reconciliation(FileErrorStage::Verify, detail).into())
            }
            Err(error) => Err(error),
        }
    }
}

fn move_busy(error: &anyhow::Error) -> anyhow::Error {
    if let Some(path) = filesystem::activity::busy_path(error) {
        return Deferred::busy_path(path);
    }
    Deferred::new("file_busy", Duration::from_secs(1)).into()
}

fn log_physical_details(job: &Job, item: &JobItem, source: &str, target: Option<&str>) {
    if let Some(details) = &item.details {
        for error in &details.file_errors {
            tracing::warn!(job=%job.id, path=%item.path, %source, ?target, actual=%item.actual_path,
                reason=?item.reason, stage=?error.stage, detail=%error.message, "file move outcome");
        }
    }
}
