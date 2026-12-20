mod copies;
mod links;
pub(super) mod music;
mod outputs;
mod planning;

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    Application, Operation, album_planning::FolderPlan, diagnostics::error_message, output_version,
    queue::Deferred,
};
use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::CachedMedia,
        jobs::{ItemStatus, Job, JobItem, JobKind},
        media::Media,
        organization::ArchiveOutput,
    },
    infrastructure::{
        discovery,
        filesystem::{self, FileIdentity, activity::MoveBusy, archive, links::Target, merge_audio},
    },
};

use links::AlternateLinks;
pub(super) use links::{LinkWork, RetargetState};
pub(super) use music::content::AudioReceipt;
pub(super) use planning::AlbumDestination;
use planning::replan;

#[derive(Serialize, Deserialize)]
pub(super) struct GroupPlan {
    physical: GroupFile,
    identity: FileIdentity,
    source: GroupSource,
    primary: Option<AlbumDestination>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication: Option<PublishedPrimary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assembly: Option<PendingAssembly>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    alternate_links: AlternateLinks,
    checked: bool,
    music: music::Report,
    #[serde(skip)]
    validation: Option<music::Validation>,
    others: Vec<AlbumDestination>,
}

#[derive(Serialize, Deserialize)]
struct PendingAssembly {
    item: JobItem,
    lyric_moves: Vec<(String, String, FileIdentity)>,
    original_targets: BTreeMap<String, Target>,
    work: music::content::Work,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AssemblyReplacement {
    pub(super) original: FileIdentity,
    pub(super) source: GroupSource,
    receipt: music::content::Receipt,
}

impl AssemblyReplacement {
    pub(super) fn audio_at(&self, path: &str) -> Result<&AudioReceipt> {
        self.receipt.audio_at(path)
    }

    pub(super) fn observe(
        &self,
        root: &Path,
        path: &str,
    ) -> Result<(
        filesystem::FileObservation,
        Media,
        discovery::FileObservation,
    )> {
        self.receipt.verify(root)?;
        let identity = filesystem::observe_identity(root, path)?;
        ensure!(
            identity.identity == self.receipt.identity,
            discovery::ReadChanged
        );
        let (media, observed) = discovery::read_cached(root, path, &identity.identity, None)?;
        self.receipt.verify(root)?;
        Ok((identity, media, observed))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct GroupSource {
    pub(super) identity: String,
    pub(super) version: String,
    pub(super) changed: (i64, i64),
}

impl GroupSource {
    pub(super) fn from_observation(observed: &discovery::FileObservation) -> Self {
        Self {
            identity: observed.identity.clone(),
            version: observed.version.clone(),
            changed: observed.changed,
        }
    }

    fn matches(&self, observed: &discovery::FileObservation) -> bool {
        self.identity == observed.identity
            && self.version == observed.version
            && self.changed == observed.changed
    }
}

impl GroupPlan {
    #[cfg(test)]
    pub(super) fn track_checkpoint(
        root: &Path,
        job: &Job,
        path: &str,
        target: &str,
        movement: Option<Box<merge_audio::Intent>>,
    ) -> Result<String> {
        let rule = job.archive_music.as_ref().unwrap().tracks.as_ref().unwrap();
        let identity = filesystem::identity(root, path)?;
        let observed = discovery::observe_file(root, path, &identity)?;
        let mut output = AlbumDestination::plain(
            rule.destination.clone().unwrap_or_default(),
            target.to_owned(),
            rule.primary_output(),
        );
        let (physical, primary, others) = match movement {
            Some(intent) => (GroupFile::Merge(intent), Some(output), vec![]),
            None => {
                output.proposed_output = Some(target.to_owned());
                let item = JobItem {
                    path: path.into(),
                    actual_path: path.into(),
                    status: ItemStatus::Unchanged,
                    media: None,
                    reason: None,
                    missing: vec![],
                    updated_fields: vec![],
                    links: vec![],
                    details: None,
                };
                (GroupFile::InPlace(Box::new(item)), None, vec![output])
            }
        };
        Ok(serde_json::to_string(&Self {
            physical,
            identity,
            source: GroupSource::from_observation(&observed),
            primary,
            publication: None,
            assembly: None,
            alternate_links: BTreeMap::new(),
            checked: true,
            music: music::Report::default(),
            validation: None,
            others,
        })?)
    }

    pub(super) fn source_path(&self) -> &str {
        match &self.physical {
            GroupFile::Merge(intent) => intent.source_path(),
            GroupFile::InPlace(item) => &item.actual_path,
        }
    }

    pub(super) fn retire_unpublished(&self, root: &Path) -> Result<bool> {
        match &self.physical {
            GroupFile::Merge(intent) => intent.retire_unpublished(root),
            GroupFile::InPlace(_) => Ok(false),
        }
    }

    pub(super) fn affected_paths(&self) -> Vec<String> {
        let mut paths = match &self.physical {
            GroupFile::Merge(intent) => intent.affected_paths(),
            GroupFile::InPlace(item) => vec![item.actual_path.clone()],
        };
        paths.extend(self.others.iter().map(|request| request.path.clone()));
        paths
    }

    pub(super) fn recovery_stages(&self) -> Vec<String> {
        match &self.physical {
            GroupFile::Merge(intent) => intent.recovery_stages().collect(),
            GroupFile::InPlace(_) => Vec::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum GroupFile {
    Merge(Box<merge_audio::Intent>),
    InPlace(Box<JobItem>),
}

/// Exact post-publication state, saved in the move intent before acknowledging
/// it in SQL. A retry may verify this observation but cannot refresh it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PublishedPrimary {
    identity: String,
    version: String,
    changed: (i64, i64),
    companions: String,
}

pub(super) fn mapping_error(
    stage: FileErrorStage,
    path: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    if error.is::<filesystem::PublicationUnverified>() {
        return error;
    }
    let detail = error_message(&error.context(format!("Record archive mapping at {path:?}")));
    Deferred::reconciliation(stage, detail).into()
}

#[derive(Debug)]
struct ExcludedArchivePath(String);

impl std::fmt::Display for ExcludedArchivePath {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "Archive path {:?} is excluded from this folder automation",
            self.0
        )
    }
}

impl std::error::Error for ExcludedArchivePath {}

fn excluded_archive_path(path: &str, excluded: &str) -> JobItem {
    protected_archive_target(path, path, excluded_archive_issue(excluded))
}

fn excluded_archive_issue(excluded: &str) -> FileError {
    FileError {
        stage: FileErrorStage::Plan,
        message: ExcludedArchivePath(excluded.to_owned()).to_string(),
    }
}

fn protected_archive_target(path: &str, source: &str, issue: FileError) -> JobItem {
    let mut item = JobItem::failed(path.to_owned(), "automation_ignored")
        .with_file_error(issue.stage, issue.message);
    item.actual_path = source.to_owned();
    item.status = ItemStatus::Skipped;
    item
}

pub(super) fn has_automation_exclusions(job: &Job) -> bool {
    job.origin.as_ref().is_some_and(|origin| {
        origin.file_event.is_some()
            || !origin.ignore.is_empty()
            || !origin.excluded_directories.is_empty()
    })
}

struct Placement {
    primary: AlbumDestination,
    others: Vec<AlbumDestination>,
    music: music::Report,
    validation: Option<music::Validation>,
    disposition: Option<music::disposition::Plan>,
}

struct MovedFile {
    item: JobItem,
    identity: FileIdentity,
    others: Vec<AlbumDestination>,
    link_output: bool,
    source: GroupSource,
    lyric_moves: Vec<(String, String, FileIdentity)>,
    replacement: Option<AssemblyReplacement>,
    replaced_targets: BTreeMap<String, Target>,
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
    async fn place_track(
        &self,
        job: &Job,
        original: String,
        input: super::album_naming::NamingMember,
        destination: Placement,
    ) -> Result<()> {
        if destination.primary.policy.mode != ArchiveOutput::Move {
            return self.place_outputs(job, original, input, destination).await;
        }
        let super::album_naming::NamingMember {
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
            disposition,
        } = destination;
        if job.output_ignored(&primary.path) {
            let item = excluded_archive_path(&path, &primary.path);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }
        if disposition.is_some()
            && let Some(proof) = &validation
            && !proof.current(self, job).await?
        {
            return Err(replan().into());
        }
        if let Some(issue) = music::disposition::before_placement(
            self,
            job,
            &original,
            &path,
            &primary.path,
            disposition,
        )
        .await?
        {
            let item = protected_archive_target(&original, &path, issue);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }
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
                if let Some(excluded) = intent
                    .affected_paths()
                    .iter()
                    .find(|path| job.output_ignored(path))
                {
                    let item = excluded_archive_path(&path, excluded);
                    return self
                        .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                        .await;
                }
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
                music.annotate(&mut item);
                log_physical_details(job, &item, &path, Some(&primary.path));
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            Err(error) if error.is::<MoveBusy>() => return Err(move_busy(&error)),
            Err(error) if error.is::<discovery::ReadChanged>() => {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) if error.is::<filesystem::lyrics::Conflict>() => {
                let mut item = music::failures::Issue::read(&path, error)?.item(path);
                music.annotate(&mut item);
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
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
                        JobItem::failed(path, "archive_failed")
                            .with_file_error(FileErrorStage::Plan, detail),
                    )
                    .await;
            }
        };
        let operation = Operation::Group(Box::new(GroupPlan {
            physical,
            identity,
            source: GroupSource::from_observation(&observed),
            primary: Some(primary),
            publication: None,
            assembly: None,
            alternate_links: BTreeMap::new(),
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
        if matches!(operation, Operation::Group(group) if group.assembly.is_some()) {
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
            _ => anyhow::bail!("unexpected move checkpoint"),
        }
        self.store.clear_intent(&job.id, path).await
    }

    pub(super) fn apply_physical(
        &self,
        job: &Job,
        path: String,
        operation: Operation,
    ) -> impl Future<Output = Result<()>> {
        Box::pin(self.publish_physical(job, path, operation))
    }

    async fn publish_physical(&self, job: &Job, path: String, operation: Operation) -> Result<()> {
        let Operation::Group(group) = operation else {
            anyhow::bail!("expected an archive plan");
        };
        let source_path = group.source_path().to_owned();
        let target_path = match &group.physical {
            GroupFile::Merge(intent) => Some(intent.target_path()),
            GroupFile::InPlace(_) => None,
        };
        let moving = group.primary.is_some();
        let in_place = matches!(group.physical, GroupFile::InPlace(_));
        let in_place_copy = in_place
            && group
                .others
                .iter()
                .any(|d| d.policy.mode == ArchiveOutput::Copy);
        let link_output = !moving
            && group
                .others
                .iter()
                .any(|d| d.policy.mode == ArchiveOutput::Link);
        let in_place_assembly = moving && in_place && group.music.content.is_some();
        let root = self.root.clone();
        let (mut group, mut evidence, confirmed_unpublished) = spawn_blocking(move || {
            let (evidence, unpublished) = match &group.physical {
                GroupFile::Merge(intent) if group.assembly.is_none() => (
                    intent.activity(&root).ok(),
                    intent.unpublished(&root).map_err(|error| {
                        Deferred::reconciliation(FileErrorStage::Verify, error_message(&error))
                    })?,
                ),
                _ => (None, false),
            };
            anyhow::Ok((group, evidence, unpublished))
        })
        .await
        .context("joining move activity observation")??;
        let published_only = job.status.is_terminal();
        if published_only
            && (link_output
                || (in_place_assembly && group.assembly.is_none())
                || confirmed_unpublished)
        {
            return self.store.clear_file_inventory_scope(&job.id, &path).await;
        }
        if !published_only && confirmed_unpublished {
            if let GroupFile::Merge(intent) = &group.physical
                && let Some(excluded) = intent
                    .affected_paths()
                    .iter()
                    .find(|path| job.output_ignored(path))
            {
                self.clear_unpublished_move(job, &path).await?;
                return self
                    .store
                    .put_item(
                        &job.id,
                        &protected_archive_target(
                            &path,
                            &source_path,
                            excluded_archive_issue(excluded),
                        ),
                    )
                    .await;
            }
            if job.kind == JobKind::ArchiveMusic
                && !self.source_path_owned(job, &source_path).await?
            {
                self.clear_unpublished_move(job, &path).await?;
                return self
                    .store
                    .put_item(
                        &job.id,
                        &protected_archive_target(
                            &path,
                            &source_path,
                            excluded_archive_issue(&source_path),
                        ),
                    )
                    .await;
            }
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
            && group.assembly.is_none()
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
            if !moving {
                let original = &group.source;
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
                    if let Err(error) = self
                        .capture_output_sidecars(job, &source_path, &group.identity, destination)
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
            group.checked = true;
            self.store
                .save_intent(&job.id, &path, &serde_json::to_string(&group)?)
                .await?;
        }
        if !published_only
            && group.assembly.is_none()
            && let GroupFile::Merge(intent) = &group.physical
            && let Some(issue) = self
                .protected_move_dependency(
                    job,
                    intent,
                    group
                        .primary
                        .as_ref()
                        .and_then(AlbumDestination::folder_plan)
                        .map(|plan| plan.target.as_str()),
                )
                .await?
        {
            if !confirmed_unpublished {
                return Err(Deferred::reconciliation(issue.stage, issue.message).into());
            }
            self.clear_unpublished_move(job, &path).await?;
            let item = protected_archive_target(&path, &source_path, issue);
            return self.put_observed_item(&job.id, &path, None, item).await;
        }
        if !published_only
            && confirmed_unpublished
            && let Some(target) = &target_path
        {
            let primary = group
                .primary
                .as_ref()
                .context("Missing planned move destination")?;
            ensure!(primary.path == *target, "Archive move destination changed");
            let folder_plan = primary.folder_plan();
            if let Err(error) = self
                .capture_track_sidecars(job, &source_path, &group.identity, primary)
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
        if !published_only
            && confirmed_unpublished
            && let GroupFile::Merge(intent) = &group.physical
        {
            let alternate_links = self.capture_alternate_move_links(job, intent).await?;
            if group.alternate_links != alternate_links {
                group.alternate_links = alternate_links;
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&group)?)
                    .await?;
            }
        }
        if let Some(target) = &target_path {
            self.store
                .mark_file_inventory_scope(&job.id, &path, &source_path, target)
                .await?;
        } else if (in_place_copy || in_place_assembly || link_output) && !published_only {
            self.store
                .mark_file_inventory_scope(&job.id, &path, &source_path, &source_path)
                .await?;
        }
        // The selection checkpoint can predate a lock. Resolve the winner's
        // current locks under the same path leases as move and copy publication.
        if !published_only {
            group.music.respect_locks(self, job, &path).await?;
        }
        let root = self.root.clone();
        let activity = self.activity.clone();
        let store = self.store.clone();
        let job_id = job.id.clone();
        let input = path.clone();
        let record_progress = job.selection.is_none()
            || (moving && music::disposition::awaiting_publication(self, job, &path).await?);
        let relocations = if !published_only
            && moving
            && group.assembly.is_none()
            && group.music.content.is_some()
        {
            music::disposition::content_relocations(self, job, &path).await?
        } else {
            BTreeMap::new()
        };
        let ignored = job.output_ignore();
        let observed = super::queue::spawn_publication(self.activity.recording(move || {
            super::queue::check_shutdown()?;
            let primary = &group.primary;
            let mut moved = if let Some(assembly) = &group.assembly {
                MovedFile {
                    item: assembly.item.clone(),
                    identity: group.identity.clone(),
                    others: group.others.clone(),
                    link_output: false,
                    source: group.source.clone(),
                    lyric_moves: assembly.lyric_moves.clone(),
                    replacement: None,
                    replaced_targets: BTreeMap::new(),
                }
            } else {
                let lyric_moves = match &group.physical {
                    GroupFile::Merge(intent) => intent.lyric_moves(),
                    GroupFile::InPlace(_) => Vec::new(),
                };
                let mut item = match group.physical.clone() {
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
                    GroupFile::Merge(mut intent) => {
                        let evidence = evidence.as_mut().map(|(evidence, _)| evidence);
                        let mut item = if published_only {
                            merge_audio::reconcile(&root, &intent, evidence)?
                        } else {
                            if confirmed_unpublished {
                                let source = &group.source;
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
                                    publication: None,
                                    assembly: None,
                                    alternate_links: group.alternate_links.clone(),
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
                group.music.clone().annotate(&mut item);
                MovedFile {
                    item,
                    identity: group.identity.clone(),
                    others: group.others.clone(),
                    link_output,
                    source: group.source.clone(),
                    lyric_moves,
                    replacement: None,
                    replaced_targets: BTreeMap::new(),
                }
            };
            if moving
                && matches!(
                    moved.item.status,
                    ItemStatus::Updated | ItemStatus::Unchanged
                )
                && let Some(plan) = &group.music.content
            {
                let save = |group: &GroupPlan| -> Result<()> {
                    let payload = serde_json::to_string(group)?;
                    tokio::runtime::Handle::current()
                        .block_on(store.save_intent(&job_id, &input, &payload))
                };
                if group.assembly.is_none() && !published_only {
                    let original_targets =
                        links::capture_assembly_targets(&root, &mut moved, in_place_assembly)?;
                    let work = plan.begin_move(
                        &root,
                        &moved.item.actual_path,
                        &moved.identity,
                        relocations,
                        &ignored,
                    )?;
                    group.assembly = Some(PendingAssembly {
                        item: moved.item.clone(),
                        lyric_moves: moved.lyric_moves.clone(),
                        original_targets,
                        work,
                    });
                    save(&group)?;
                }
                if let Some(mut assembly) = group.assembly.take() {
                    let plan = plan.clone();
                    let receipt = assembly
                        .work
                        .apply(&root, &plan, published_only, &mut |work| {
                            group.assembly = Some(PendingAssembly {
                                item: assembly.item.clone(),
                                lyric_moves: assembly.lyric_moves.clone(),
                                original_targets: assembly.original_targets.clone(),
                                work: work.clone(),
                            });
                            let result = save(&group);
                            group.assembly = None;
                            result
                        })
                        .and_then(|receipt| {
                            receipt.verify(&root)?;
                            Ok(receipt)
                        })
                        .map_err(|error| {
                            if in_place_assembly && !error.is::<MoveBusy>() {
                                mapping_error(
                                    FileErrorStage::Verify,
                                    &moved.item.actual_path,
                                    error,
                                )
                            } else {
                                error
                            }
                        })?;
                    if let Some(report) = moved
                        .item
                        .details
                        .as_mut()
                        .and_then(|details| details.archive_selection.as_mut())
                    {
                        assembly
                            .work
                            .refresh_contributions(&plan, &mut report.contributions);
                        assembly.item.clone_from(&moved.item);
                    }
                    receipt.refresh_lyric_moves(&mut moved.lyric_moves);
                    for ((_, target, before), (_, _, after)) in
                        assembly.lyric_moves.iter().zip(&moved.lyric_moves)
                    {
                        if before != after
                            && let Some(proof) = assembly.original_targets.get(target)
                        {
                            moved.replaced_targets.insert(target.clone(), proof.clone());
                        }
                    }
                    if moved.identity != receipt.identity {
                        let source = group.source.clone();
                        moved.replacement = Some(AssemblyReplacement {
                            original: moved.identity.clone(),
                            source,
                            receipt: receipt.clone(),
                        });
                        if let Some(proof) = assembly.original_targets.get(&moved.item.actual_path)
                        {
                            moved
                                .replaced_targets
                                .insert(moved.item.actual_path.clone(), proof.clone());
                        }
                    }
                    moved.identity = receipt.identity;
                    if receipt.changed {
                        moved.item.status = ItemStatus::Updated;
                        moved
                            .item
                            .details
                            .get_or_insert_with(Box::default)
                            .units_combined = true;
                    }
                    group.assembly = Some(assembly);
                }
            }
            let version = output_version(&root, &moved.item, &moved.identity);
            if moved.item.status == ItemStatus::Updated
                && version.is_some()
                && let Some((evidence, _)) = evidence
            {
                activity.record_own(&root, evidence);
            }
            let mut new_receipt = false;
            if group.publication.is_none()
                && record_progress
                && group.primary.is_some()
                && matches!(
                    moved.item.status,
                    ItemStatus::Updated | ItemStatus::Unchanged
                )
            {
                match PublishedPrimary::observe(&root, &moved.item.actual_path, &moved.identity) {
                    Ok(receipt) => {
                        group.publication = Some(receipt);
                        new_receipt = true;
                    }
                    Err(error) if error.is::<discovery::ReadChanged>() => {}
                    Err(error) => {
                        return Err(mapping_error(
                            FileErrorStage::Verify,
                            &moved.item.actual_path,
                            error,
                        ));
                    }
                }
            }
            anyhow::Ok((moved, version, group, new_receipt))
        }))
        .await
        .context("joining file move")
        .and_then(|r| r);
        if !published_only && observed.is_err() {
            super::queue::check_cancelled()?;
        }
        let (mut moved, version, mut group, new_receipt) = match observed {
            Ok(result) => result,
            Err(error) if error.is::<super::queue::Stopping>() => return Err(error),
            Err(error) if error.is::<filesystem::PublicationUnverified>() => return Err(error),
            Err(error) if error.is::<Deferred>() => return Err(error),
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
                let reason = "archive_unverified";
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
            && group.primary.is_some()
        {
            self.clear_unpublished_move(job, &path).await?;
            return Err(replan().into());
        }
        if new_receipt {
            self.store
                .save_intent(&job.id, &path, &serde_json::to_string(&group)?)
                .await
                .map_err(|error| {
                    mapping_error(FileErrorStage::Verify, &moved.item.actual_path, error)
                })?;
        }
        let primary = group.primary.as_ref();
        let primary_folder = primary.and_then(AlbumDestination::folder_plan);
        let published = moved.item.status == ItemStatus::Updated
            && primary.is_some_and(|primary| moved.item.actual_path == primary.path)
            && version.is_some();
        if published
            && let Some(destination) = primary
            && (primary_folder.is_some() || (target_path.is_some() && moved.replacement.is_some()))
        {
            self.checkpoint_group_output(
                job,
                &source_path,
                destination,
                moved.replacement.as_ref(),
            )
            .await
            .map_err(|error| {
                mapping_error(FileErrorStage::Verify, &moved.item.actual_path, error)
            })?;
        }
        let mut confirmed_folder = None;
        if let Some(folder) = primary_folder {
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
        if let Some(receipt) = &group.publication {
            let frozen = &group.source;
            if let Some(destination) = primary {
                if matches!(
                    moved.item.status,
                    ItemStatus::Updated | ItemStatus::Unchanged
                ) {
                    self.confirm_album_contribution(
                        job,
                        &moved.item.path,
                        &source_path,
                        destination,
                        &moved.identity,
                    )
                    .await?;
                }
                let assembled_identity = group.assembly.as_ref().map(|_| &moved.identity);
                music::disposition::record_winner(
                    self,
                    job,
                    &moved.item,
                    receipt,
                    assembled_identity,
                    group.music.content.as_ref(),
                )
                .await?;
            }
            self.record_music_primary(
                job,
                &moved.item,
                &source_path,
                (&moved.identity, moved.replacement.as_ref()),
                frozen,
                receipt,
            )
            .await
            .map_err(|error| {
                mapping_error(FileErrorStage::Verify, &moved.item.actual_path, error)
            })?;
            if moved.item.actual_path != source_path || group.assembly.is_some() {
                moved.source = GroupSource {
                    identity: receipt.identity.clone(),
                    version: receipt.version.clone(),
                    changed: receipt.changed,
                };
            }
        }
        let copies: Vec<_> = moved
            .others
            .extract_if(.., |d| d.policy.mode == ArchiveOutput::Copy)
            .collect();
        if !copies.is_empty() {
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
                        &moved.source,
                        copies,
                        &folders,
                        if moving {
                            None
                        } else {
                            group.music.content.as_ref()
                        },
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
                            (&moved.identity, moved.replacement.as_ref()),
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
            .follow_move(
                job,
                moved,
                source_path,
                version,
                primary_folder,
                std::mem::take(&mut group.alternate_links),
            )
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
            Err(error) if group.assembly.is_some() => {
                Err(mapping_error(FileErrorStage::Verify, &actual, error))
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
