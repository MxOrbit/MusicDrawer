mod capture;
mod date;
mod merge;
mod naming;
pub(super) mod order;
mod plan;
mod scheduler;

use std::{collections::BTreeMap, path::Path, time::Duration};

use super::album_planning::{ArchiveSource, FolderPlan, normalized};
use anyhow::{Context, Result, anyhow, ensure};
use order::{AlbumOrder, Cycle, Dependency, Schedule};
use scheduler::ColdLookup;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{Application, Operation, diagnostics::error_message, now_millis, queue, root_key};
use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage, SourceLookup},
        inventory::Publish,
        jobs::{ItemStatus, Job, JobItem, JobStatus},
        media::Media,
    },
    infrastructure::{
        discovery::{ScanPath, ScanRoot},
        filesystem::{
            self, FileIdentity,
            activity::MoveBusy,
            release_archive::{self as fs, Outcome},
        },
        monitor,
    },
};
pub(super) use naming::{MusicNaming, NamingMember};
use plan::{Preparation, skipped};

const ARCHIVE_CONFLICT: &str = "album_archive_conflict";

fn archive_reason(reason: &str) -> &str {
    if reason == fs::CHANGED {
        ARCHIVE_CONFLICT
    } else {
        reason
    }
}

#[derive(Serialize, Deserialize)]
struct SavedAlbum {
    intent: fs::Intent,
    members: Vec<Member>,
    #[serde(default)]
    folder: Option<FolderPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<SourceLookup>,
    #[serde(default)]
    companions: Option<Vec<(String, FileIdentity)>>,
    #[serde(default)]
    replanned: bool,
}

#[derive(Serialize, Deserialize)]
struct ArchiveCheckpoint {
    #[serde(flatten)]
    plan: SavedAlbum,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    original_paths: BTreeMap<String, String>,
}

fn manually_selected(job: &Job) -> bool {
    job.origin.is_none() && job.selection.is_some()
}

#[derive(Clone, Serialize, Deserialize)]
struct Member {
    path: String,
    identity: FileIdentity,
    media: Media,
    #[serde(default)]
    version: Option<MemberVersion>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MemberVersion {
    physical_identity: String,
    version: String,
    changed: (i64, i64),
}

impl Member {
    async fn changed_source(app: &Application, members: &[Self]) -> Result<Option<String>> {
        let proof: Vec<_> = members
            .iter()
            .map(|member| {
                (
                    member.path.clone(),
                    member.identity.clone(),
                    member.version.clone(),
                )
            })
            .collect();
        let root = app.root.clone();
        Ok(spawn_blocking(move || {
            proof.into_iter().find_map(|(path, identity, version)| {
                let current = version.is_some_and(|version| {
                    crate::infrastructure::discovery::observe_file(&root, &path, &identity)
                        .is_ok_and(|seen| {
                            seen.identity == version.physical_identity
                                && seen.version == version.version
                                && seen.changed == version.changed
                        })
                });
                (!current).then_some(path)
            })
        })
        .await?)
    }

    fn result_identity(
        &self,
        root: &Path,
        path: &str,
        allow_changed: bool,
    ) -> Result<FileIdentity> {
        if allow_changed
            && let Some(version) = &self.version
            && !version.physical_identity.ends_with(":-")
        {
            let ScanPath::Audio(stamp) = ScanRoot::open(root)?.exact(path)? else {
                anyhow::bail!("The archived audio is missing or is not a regular file");
            };
            ensure!(
                version.physical_identity == stamp.physical_identity(),
                "A different file is present at the archive destination"
            );
            return Ok(stamp.file_identity().clone());
        }
        Ok(self.identity.clone())
    }

    // Only attach a new path and retarget its aliases when the original audio
    // is still present there. A directory-level result alone cannot prove it.
    fn observe(
        self,
        root: &Path,
        actual_path: String,
        status: ItemStatus,
        reason: Option<&str>,
    ) -> (JobItem, FileIdentity, Option<String>) {
        let moved = actual_path != self.path;
        let verified = self.result_identity(
            root,
            &actual_path,
            moved && reason == Some(ARCHIVE_CONFLICT),
        );
        let mut item = JobItem {
            path: self.path,
            actual_path,
            status,
            reason: reason.map(str::to_owned),
            media: Some(self.media),
            details: None,
            updated_fields: Vec::new(),
            links: Vec::new(),
            missing: Vec::new(),
        };
        let identity = match verified {
            Ok(identity) => identity,
            Err(error) => {
                let error = error.context(format!("Verify album member {:?}", item.actual_path));
                item = item.with_file_error(FileErrorStage::Verify, error_message(&error));
                item.actual_path.clear();
                item.status = ItemStatus::Failed;
                item.reason = Some(ARCHIVE_CONFLICT.into());
                return (item, self.identity, None);
            }
        };
        let fingerprint = moved.then(|| {
            monitor::fingerprint(root, &item.actual_path).and_then(|(version, observed)| {
                ensure!(
                    observed == identity,
                    "Audio identity differs from the archive checkpoint"
                );
                Ok(version)
            })
        });
        let version = match fingerprint {
            Some(Ok(version)) => Some(version),
            fingerprint => {
                // The audio's identity can establish its location even if a companion cannot be read.
                if let Err(error) =
                    filesystem::identity(root, &item.actual_path).and_then(|current| {
                        ensure!(
                            current == identity,
                            "Audio identity differs from the archive checkpoint"
                        );
                        Ok(())
                    })
                {
                    let error =
                        error.context(format!("Verify album member {:?}", item.actual_path));
                    item = item.with_file_error(FileErrorStage::Verify, error_message(&error));
                    if let Some(Err(error)) = fingerprint {
                        let error = error
                            .context(format!("Verify audio and lyrics at {:?}", item.actual_path));
                        let detail = error_message(&error);
                        item = item.with_file_error(FileErrorStage::Verify, detail);
                    }
                    item.actual_path.clear();
                    item.status = ItemStatus::Failed;
                    item.reason = Some(ARCHIVE_CONFLICT.into());
                }
                None
            }
        };
        (item, identity, version)
    }
}

fn failure(stage: FileErrorStage, error: anyhow::Error) -> FileError {
    FileError {
        stage,
        message: error_message(&error),
    }
}

fn log_failure(job: &Job, album: &str, path: Option<&str>, detail: &FileError) {
    tracing::warn!(job=%job.id, %album, ?path, stage=?detail.stage, error=%detail.message, "album archive diagnostic");
}

impl Application {
    pub(super) async fn run_album_archive(&self, job: &Job) -> Result<()> {
        if !self.store.archive_inputs_sealed(&job.id).await?
            && let Err(error) = self.capture_album_inputs(job).await?
        {
            let detail = failure(
                FileErrorStage::Discover,
                error.context(format!(
                    "Enumerate album archive input directory {:?}",
                    job.directory
                )),
            );
            log_failure(job, &job.directory, None, &detail);
            return self
                .store
                .fail_job(&job.id, "directory_unavailable", &detail)
                .await;
        }
        let groups = self.store.archive_schedule(&job.id).await?;
        Box::pin(self.schedule_albums(job, Schedule::new(groups))).await?;
        queue::check_cancelled()?;
        self.retry_album_companions(job).await?;
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn cycle_is_current(&self, job: &Job, order: &AlbumOrder, cycle: &Cycle) -> Result<bool> {
        let options = job
            .archive_albums
            .as_ref()
            .context("missing album archive options")?;
        for (album, edge) in cycle {
            queue::check_cancelled()?;
            if let Err(error) = self.check_commit_grace(job, album, true).await {
                if error.is::<queue::Deferred>() {
                    return Ok(false);
                }
                return Err(error);
            }
            if !edge.current_members(self.root.clone(), album).await? {
                return Ok(false);
            }
            let registration = self
                .store
                .album_by_path(self.inventory_root_key()?, &normalized(album))
                .await?
                .filter(|row| row.directory == *album);
            if registration.as_ref().map(|row| &row.revision) != edge.revision.as_ref() {
                return Ok(false);
            }
            let current = if let Some(release) = &edge.adjusted_release {
                let source = ArchiveSource {
                    path: album,
                    template: &options.directory_template,
                    order,
                    registration,
                    witness: String::new(),
                };
                self.archive_folder(&options.destination, &edge.proposed, release, source)
                    .await
                    .err()
                    .and_then(|error| error.downcast::<Dependency>().ok())
            } else {
                order.dependency(album, &edge.proposed, &edge.target)
            };
            if !current.is_some_and(|now| now.blocker == edge.blocker && now.target == edge.target)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn work_album_cycle(&self, job: &Job, order: &AlbumOrder, cycle: Cycle) -> Result<bool> {
        order.enter_commit().await?;
        let guard = self.mutation.lock().await;
        if !Box::pin(self.cycle_is_current(job, order, &cycle)).await? {
            drop(guard);
            order.leave_commit();
            for (album, _) in cycle {
                self.store
                    .defer_file(&job.id, &album, "waiting_for_task", 100)
                    .await?;
            }
            return Ok(false);
        }
        queue::check_cancelled()?;
        for (album, mut edge) in cycle {
            let paths = self.store.archive_group_paths(&job.id, &album).await?;
            let sources = std::mem::take(&mut edge.sources);
            let plan = edge.cycle_plan(album.clone());
            for path in paths {
                let mut item = skipped(&path, "album_dependency_cycle");
                if manually_selected(job)
                    && let Some(input) = self.store.job_inventory_input(&job.id, &path).await?
                    && let Some(file) = self
                        .store
                        .inventory_file(self.inventory_root_key()?, &input.file.id)
                        .await?
                {
                    item.actual_path = file.path;
                }
                plan::attach_sources(&mut item, &sources);
                item.details.get_or_insert_with(Box::default).album_plan = Some(plan.clone());
                self.store.put_item(&job.id, &item).await?;
                self.telemetry.track(&job.id, &path).finish().await?;
            }
            self.store.finish_archive_group(&job.id, &album).await?;
            self.activity.forget_path(&job.id, &album, true);
        }
        Ok(true)
    }

    async fn work_album_group(&self, job: &Job, album: &str, order: &AlbumOrder) -> Result<bool> {
        queue::check_cancelled()?;
        let paths = self.store.archive_group_paths(&job.id, album).await?;
        for path in &paths {
            let track = self.telemetry.track(&job.id, path);
            track.start().await?;
            track.end_file_wait().await?;
        }
        queue::check_cancelled()?;
        let track = self.telemetry.track(&job.id, album);
        let result = async {
            let mut payload = self.store.archive_group_intent(&job.id, album).await?;
            let replaying = payload.is_some();
            if replaying {
                track.end_file_wait().await?;
                order.enter_commit().await?;
            } else {
                if !album.is_empty()
                    && (manually_selected(job) || Path::new(album).starts_with(&job.directory))
                {
                    let _writer = self.mutation.lock().await;
                    self.check_commit_grace(job, album, true).await?;
                }
                Box::pin(self.plan_album_group(job, album, None, order)).await?;
                payload = self.store.archive_group_intent(&job.id, album).await?;
            }
            if let Some(payload) = payload {
                track
                    .stage(
                        super::telemetry::Stage::Write,
                        Box::pin(self.apply_ordered_album(job, album, &payload, replaying, order)),
                    )
                    .await?;
            }
            anyhow::Ok(())
        }
        .await;
        order.leave_commit();
        if let Err(error) = result {
            if let Some(wait) = error.downcast_ref::<queue::Deferred>() {
                if wait.reason == "file_busy" {
                    self.defer_external(job, album, &error, Some(&paths))
                        .await?;
                    return Ok(!self.store.deferred_file(&job.id, album).await?);
                }
                self.defer_error(job, album, &error).await?;
                return Ok(false);
            }
            if error.is::<Dependency>() {
                self.store.clear_deferred(&job.id, album).await?;
                self.activity.reset_busy(&job.id, album);
            } else if !error.is::<ColdLookup>() && queue::check_cancelled().is_ok() {
                tracing::warn!(job=%job.id, %album, error=%error_message(&error), "album archive interrupted");
            }
            return Err(error);
        }
        for path in &paths {
            self.telemetry.track(&job.id, path).finish().await?;
        }
        self.activity.forget_path(&job.id, album, true);
        self.store.clear_deferred(&job.id, album).await?;
        Ok(true)
    }

    pub(super) async fn skip_busy_album(
        &self,
        job: &Job,
        album: &str,
        paths: &[String],
    ) -> Result<bool> {
        let _writer = self.mutation.lock().await;
        queue::check_cancelled()?;
        let checkpoint = self.store.archive_group_intent(&job.id, album).await?;
        let mut sources = Vec::new();
        if let Some(payload) = checkpoint.as_deref() {
            if let Some(merge) = merge::Checkpoint::decode(payload)? {
                return self.timeout_merge(job, album, &merge).await;
            }
            let saved: SavedAlbum = serde_json::from_str(payload)?;
            ensure!(
                saved.intent.source_path() == album,
                "archive source checkpoint mismatch"
            );
            let root = self.root.clone();
            if !spawn_blocking(move || saved.intent.activity(&root).is_ok()).await? {
                return Ok(false);
            }
            sources = saved.sources;
        }
        let items: Vec<_> = paths
            .iter()
            .map(|path| {
                let mut item = skipped(path, "file_busy_timeout");
                plan::attach_sources(&mut item, &sources);
                item
            })
            .collect();
        if !self
            .store
            .timeout_archive_group(&job.id, album, checkpoint.as_deref(), &items)
            .await?
        {
            return Ok(false);
        }
        for path in paths {
            self.telemetry.track(&job.id, path).finish().await?;
        }
        Ok(true)
    }

    async fn plan_album_group(
        &self,
        job: &Job,
        album: &str,
        previous: Option<SavedAlbum>,
        order: &AlbumOrder,
    ) -> Result<bool> {
        let options = job
            .archive_albums
            .clone()
            .context("missing album archive options")?;
        let paths = self.store.archive_group_paths(&job.id, album).await?;
        let skip =
            |reason: &str| Preparation::Done(paths.iter().map(|p| skipped(p, reason)).collect());
        let mut claims = BTreeMap::new();
        let mut before = BTreeMap::new();
        let key = root_key(&self.root)?;
        let mut changed = BTreeMap::new();
        let mut original_paths = BTreeMap::new();
        let selected = manually_selected(job);
        for original in &paths {
            // Source claims can return an outer Deferred for a hot file. Let
            // the album worker retry the sealed group instead of recording a conflict.
            match self.resolve_job_path(job, original).await? {
                Ok(input)
                    if if selected {
                        crate::domain::organization::album_root_for(&input.path) == album
                    } else {
                        input.path == *original
                    } =>
                {
                    let (version, cached) = self.store.inventory_read(&key, &input.path).await?;
                    if claims.contains_key(&input.path) {
                        changed.insert(original.clone(), failure(FileErrorStage::Verify, anyhow!(
                            "Multiple selected files resolved to the same album member {:?}", input.path
                        )));
                    }
                    if original != &input.path {
                        original_paths.insert(input.path.clone(), original.clone());
                    }
                    claims.insert(input.path.clone(), (input.identity, cached));
                    before.insert(input.path, version);
                }
                Ok(input) => {
                    changed.insert(original.clone(), failure(FileErrorStage::Verify, anyhow!(
                        "Album member {original:?} moved to {:?} after the archive inputs were captured", input.path
                    )));
                }
                Err(detail) => {
                    let error = anyhow!(detail.message)
                        .context(format!("Verify captured album member {original:?}"));
                    changed.insert(original.clone(), failure(detail.stage, error));
                }
            }
        }
        if previous.is_none()
            && job.origin.is_some()
            && job.selection.is_none()
            && !self.store.archive_has_source_claim(&job.id, album).await?
        {
            self.store.finish_archive_group(&job.id, album).await?;
            return Ok(false);
        }
        let mut file_ids = BTreeMap::new();
        let in_scope = !album.is_empty()
            && (selected || Path::new(album).starts_with(&job.directory))
            && self.source_path_owned(job, album).await?;
        let inspect_current = in_scope && changed.is_empty();
        let prepared = if album.is_empty() {
            Preparation::Done(
                paths
                    .iter()
                    .map(|path| {
                        skipped(path, "album_archive_unsafe").with_file_error(
                            FileErrorStage::Discover,
                            error_message(&anyhow!(
                                "Audio {path:?} has no album subdirectory below the music root"
                            )),
                        )
                    })
                    .collect(),
            )
        } else if !in_scope {
            skip("album_partial_selection")
        } else if !changed.is_empty() {
            Preparation::Done(
                paths
                    .iter()
                    .map(|path| {
                        let item = skipped(path, ARCHIVE_CONFLICT);
                        match changed.remove(path) {
                            Some(detail) => item.with_file_error(detail.stage, detail.message),
                            None => item,
                        }
                    })
                    .collect(),
            )
        } else {
            let root = self.root.clone();
            let folder = album.to_owned();
            let selected = claims.keys().cloned().collect::<Vec<_>>();
            let inspection_paths = selected.clone();
            let registration = self
                .store
                .album_by_path(&key, &normalized(album))
                .await?
                .filter(|row| row.directory == album);
            let revision = registration.as_ref().map(|row| row.revision.clone());
            let inspection = spawn_blocking(move || {
                let mut observed = Vec::new();
                let result = plan::inspect(
                    &root,
                    &folder,
                    &selected,
                    &claims,
                    registration,
                    previous.as_ref(),
                    &mut observed,
                );
                (result, observed)
            });
            let (inspected, observed) = self
                .telemetry
                .track(&job.id, album)
                .stage(super::telemetry::Stage::Read, inspection)
                .await?;
            for (path, media, observed) in observed {
                let original = original_paths.get(&path).unwrap_or(&path);
                match self
                    .register_file_read(
                        &job.id,
                        original,
                        &path,
                        before.remove(&path).flatten(),
                        observed,
                        media,
                    )
                    .await?
                {
                    Publish::Applied { file_id, .. } => {
                        file_ids.insert(path, file_id);
                    }
                    Publish::Stale => return Err(queue::Deferred::busy_path(&path)),
                }
            }
            let planned = match inspected {
                Ok(inspection) => {
                    Box::pin(plan::prepare(
                        self, job, inspection, &options, order, &file_ids,
                    ))
                    .await
                }
                Err(error) => Err(error),
            };
            queue::check_cancelled()?;
            match planned {
                Ok(Preparation::Wait(mut dependency)) => {
                    dependency.revision = revision;
                    Preparation::Wait(dependency)
                }
                Ok(plan) => plan,
                Err(error) if error.is::<queue::Deferred>() || error.is::<ColdLookup>() => {
                    return Err(error);
                }
                Err(error) => {
                    let detail = failure(FileErrorStage::Plan, error);
                    Preparation::Done(
                        inspection_paths
                            .iter()
                            .cloned()
                            .map(|p| {
                                JobItem::failed(p, "album_archive_failed")
                                    .with_file_error(detail.stage, detail.message.clone())
                            })
                            .collect(),
                    )
                }
            }
        };
        let items = match prepared {
            Preparation::Done(items) => items,
            Preparation::Merge(plan) => {
                let inspected: Vec<_> = plan.members.iter().map(|m| m.path.clone()).collect();
                match self
                    .prepare_merge(job, *plan, original_paths.clone())
                    .await?
                {
                    Ok(()) => return Ok(true),
                    Err(error) => inspected
                        .into_iter()
                        .map(|path| {
                            JobItem::failed(path, "album_archive_failed")
                                .with_file_error(FileErrorStage::Plan, error_message(&error))
                        })
                        .collect(),
                }
            }
            Preparation::Wait(dependency) => return Err(dependency.into()),
            Preparation::Move(saved) => {
                let checkpoint = ArchiveCheckpoint {
                    plan: *saved,
                    original_paths,
                };
                self.store
                    .save_archive_group_intent(&job.id, album, &serde_json::to_string(&checkpoint)?)
                    .await?;
                return Ok(true);
            }
        };
        for mut item in items {
            let id = file_ids.get(&item.path).and_then(Option::as_deref);
            if inspect_current && let Some(original) = original_paths.get(&item.path) {
                item.path.clone_from(original);
            }
            if let Some(details) = &item.details {
                for detail in &details.file_errors {
                    log_failure(job, album, Some(&item.path), detail);
                }
            }
            self.store.put_file_item(&job.id, id, &item).await?;
        }
        self.store.finish_archive_group(&job.id, album).await?;
        Ok(false)
    }

    pub(super) async fn apply_album_group(
        &self,
        job: &Job,
        album: &str,
        payload: &str,
        replaying: bool,
    ) -> Result<()> {
        let order = Schedule::new(Vec::new()).worker(None);
        self.apply_ordered_album(job, album, payload, replaying, &order)
            .await
    }

    async fn apply_ordered_album(
        &self,
        job: &Job,
        album: &str,
        payload: &str,
        replaying: bool,
        order: &AlbumOrder,
    ) -> Result<()> {
        if let Some(merge) = merge::Checkpoint::decode(payload)? {
            return Box::pin(self.apply_merge(job, album, merge, payload)).await;
        }
        let ArchiveCheckpoint {
            plan: mut saved,
            original_paths,
        } = serde_json::from_str(payload)?;
        ensure!(
            album == saved.intent.source_path(),
            "archive source checkpoint mismatch"
        );
        let _lease = self
            .queue
            .reserve(&job.id, album, &[album, saved.intent.target_path()])?;
        let guard = self.mutation.lock().await;
        if !job.status.is_terminal() {
            queue::check_cancelled()?;
        }
        let key = root_key(&self.root)?;
        ensure!(
            self.store.root_key(&job.id).await?.as_ref() == Some(&key),
            "archive music root changed"
        );
        let root = self.root.clone();
        let activity = self.activity.clone();
        let target = saved.intent.target_path().to_owned();
        let intent = saved.intent;
        let (intent, mut evidence) = spawn_blocking(move || {
            let evidence = intent.activity(&root).ok();
            (intent, evidence)
        })
        .await
        .context("joining album activity observation")?;
        if !job.status.is_terminal()
            && evidence.is_some()
            && let Err(error) = self.check_commit_grace(job, album, true).await
        {
            if error.is::<queue::Deferred>() && !saved.replanned {
                self.store
                    .clear_unpublished_album_intent(&job.id, album, payload)
                    .await?;
            }
            return Err(error);
        }
        let published_only = job.status.is_terminal();
        let confirmed_unpublished = evidence.is_some();
        if confirmed_unpublished && !published_only {
            self.check_pending_retargets(&[album]).await?;
        }
        // A whole-folder rename must not carry off another operation's
        // pending attachments. A published rename still needs its receipt.
        let outcome = if confirmed_unpublished
            && !published_only
            && let Err(error) = self.check_archive_handover(album, &target, None).await
        {
            if !error.is::<super::sidecars::DestinationPending>() {
                return Err(error);
            }
            Ok((
                intent,
                fs::Report {
                    result: Outcome::AtSource(ARCHIVE_CONFLICT),
                    diagnostic: Some((FileErrorStage::Plan, error)),
                },
            ))
        } else {
            self.store
                .mark_archive_inventory_scope(&job.id, album, album, &target)
                .await?;
            let root = self.root.clone();
            spawn_blocking(move || {
                let outcome =
                    fs::apply_observed(&root, &intent, published_only, evidence.as_mut())?;
                if outcome.result == Outcome::Moved
                    && let Some(evidence) = evidence
                {
                    activity.record_own(&root, evidence);
                }
                Ok::<_, anyhow::Error>((intent, outcome))
            })
            .await?
        };
        let archive_failure = |stage, error: anyhow::Error| {
            failure(
                stage,
                error.context(format!("Archive album from {album:?} to {target:?}")),
            )
        };
        let (intent, outcome) = match outcome {
            Ok(result) => result,
            Err(error) if error.is::<filesystem::UnpublishedMove>() => {
                return self
                    .store
                    .clear_archive_inventory_scope(&job.id, album)
                    .await;
            }
            Err(error) if error.is::<MoveBusy>() => {
                if confirmed_unpublished {
                    self.store
                        .clear_archive_inventory_scope(&job.id, album)
                        .await?;
                }
                return Err(queue::Deferred::busy_path(
                    filesystem::activity::busy_path(&error).unwrap_or(album),
                ));
            }
            Err(error) => {
                let detail = archive_failure(fs::apply_error_stage(&error), error);
                log_failure(job, album, None, &detail);
                for member in saved.members {
                    let original = original_paths.get(&member.path).unwrap_or(&member.path);
                    if !self.store.has_final_archive_item(&job.id, original).await? {
                        let mut item = JobItem::failed(original.clone(), "album_archive_pending");
                        item.actual_path.clear();
                        item.media = Some(member.media);
                        let item = item.with_file_error(detail.stage, detail.message.clone());
                        self.store.put_item(&job.id, &item).await?;
                    }
                }
                return Ok(());
            }
        };
        if !published_only && outcome.result == Outcome::AtSource("destination_exists") {
            // AtSource pins the original album, even on replay when a newly
            // occupied target prevents collecting fresh write evidence.
            self.store
                .clear_unpublished_album_intent(&job.id, album, payload)
                .await?;
            return Err(
                queue::Deferred::new("waiting_for_task", Duration::from_millis(100)).into(),
            );
        }
        if !published_only
            && confirmed_unpublished
            && !saved.replanned
            && saved.companions.is_some()
            && outcome.result == Outcome::AtSource(fs::CHANGED)
            && outcome.diagnostic.as_ref().is_some_and(|(_, error)| {
                // An explicit observation of a disappearing entry is a conflict,
                // even if a later inventory can open every path again.
                fs::inventory_rejection(error) != fs::CHANGED
                    && !error.is::<rustix::io::Errno>()
                    && !error.is::<std::io::Error>()
            })
        {
            saved.intent = intent;
            // Keep the durable checkpoint while reading again. An interrupted
            // read can retry it, and the inventory writes need the fence released.
            self.store
                .clear_archive_inventory_scope(&job.id, album)
                .await?;
            drop(guard);
            drop(_lease);
            order.leave_commit();
            return match Box::pin(self.plan_album_group(job, album, Some(saved), order)).await {
                Ok(true) => Err(queue::Deferred::new("file_busy", Duration::from_secs(1)).into()),
                Ok(false) => Ok(()),
                Err(error) if error.is::<Dependency>() => {
                    self.store
                        .clear_unpublished_album_intent(&job.id, album, payload)
                        .await?;
                    Err(error)
                }
                Err(error) => Err(error),
            };
        }
        let (moved, status, reason) = match outcome.result {
            Outcome::Moved => (true, ItemStatus::Updated, None),
            Outcome::AtTarget(_) => (true, ItemStatus::Failed, Some(ARCHIVE_CONFLICT)),
            Outcome::AtSource(reason) => (false, ItemStatus::Skipped, Some(archive_reason(reason))),
            Outcome::Conflict => (false, ItemStatus::Failed, Some(ARCHIVE_CONFLICT)),
        };
        let details: Vec<_> = outcome
            .diagnostic
            .map(|(stage, error)| archive_failure(stage, error))
            .into_iter()
            .collect();
        if outcome.result == Outcome::Moved
            && let Some(plan) = &saved.folder
        {
            self.confirm_folder(plan).await?;
        }
        for detail in &details {
            log_failure(job, album, None, detail);
        }
        let mut companions = Vec::new();
        if moved {
            for (old, identity) in saved.companions.unwrap_or_default() {
                let relative = Path::new(&old).strip_prefix(album)?;
                let new = Path::new(&target)
                    .join(relative)
                    .to_str()
                    .context("invalid companion path")?
                    .to_owned();
                companions.push((old, new, identity));
            }
        }
        for member in saved.members {
            let source_path = member.path.clone();
            let original = original_paths.get(&source_path).unwrap_or(&source_path);
            if self.store.has_final_archive_item(&job.id, original).await? {
                continue;
            }
            if let Some(payload) = self.store.file_intent(&job.id, original).await? {
                // A previous attempt may have published the alias before saving its receipt.
                // Replay the member checkpoint before constructing any new link work.
                let Operation::Links { album_links } = Operation::restore(job.kind, &payload)?
                else {
                    anyhow::bail!("invalid link checkpoint for archived track");
                };
                self.apply_links(job, *album_links).await?;
                continue;
            }
            let root = self.root.clone();
            let relative = Path::new(&member.path).strip_prefix(album)?;
            let actual = if moved {
                Path::new(&target)
                    .join(relative)
                    .to_str()
                    .context("invalid archive member path")?
                    .to_owned()
            } else {
                member.path.clone()
            };
            let (mut item, id, version) =
                spawn_blocking(move || member.observe(&root, actual, status, reason)).await?;
            item.path.clone_from(original);
            plan::attach_sources(&mut item, &saved.sources);
            if let Some(plan) = &saved.folder {
                plan.annotate(&mut item);
            }
            if let Some(details) = &item.details {
                for detail in &details.file_errors {
                    log_failure(job, album, Some(&item.path), detail);
                }
            }
            for detail in &details {
                item = item.with_file_error(detail.stage, detail.message.clone());
            }
            if replaying && item.status == ItemStatus::Updated && item.details.is_none() {
                item.details = Some(Box::default());
            }
            let original = item.path.clone();
            let actual = item.actual_path.clone();
            self.follow_archived_track(
                job,
                item,
                source_path,
                id,
                version,
                std::mem::take(&mut companions),
            )
            .await
            .with_context(|| format!("Acknowledge archive member {original:?} at {actual:?}"))?;
        }
        self.store.finish_archive_group(&job.id, album).await
    }

    pub(super) async fn repair_archived_albums(&self) -> Result<()> {
        let key = root_key(&self.root)?;
        let mut after: Option<(String, String)> = None;
        while let Some((id, album, payload)) = self
            .store
            .next_archive_repair(&key, after.as_ref().map(|(j, p)| (j.as_str(), p.as_str())))
            .await?
        {
            if let Some(job) = self.store.snapshot(&id).await?
                && job.status.is_terminal()
                && let Err(error) = self.apply_album_group(&job, &album, &payload, true).await
            {
                tracing::warn!(job=%id,%album,error=%error_message(&error),"could not repair archived album");
            }
            after = Some((id, album));
        }
        Ok(())
    }
}
