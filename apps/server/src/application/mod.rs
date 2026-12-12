mod activity;
mod albums;
mod archive_albums;
pub(crate) mod diagnostics;
mod duplicates;
pub(crate) use duplicates::DuplicateError;
mod library_scan;
pub(crate) use library_scan::FileScanError;
mod refinement;
pub(crate) use refinement::RefinementError;
mod queue;
mod relocation;
mod sources;
mod tagging;
pub mod telemetry;
pub(crate) mod viewer;

use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::{CachedMedia, InventoryObservation, ObservationChange, Publish},
        jobs::{
            ItemStatus, Job, JobItem, JobKind, JobStatus, JobTrigger, PreferenceUpdate,
            RenameOptions, TagSelection,
        },
        media::Media,
        organization::ArchiveOptions,
        tagging::TaggingOptions,
    },
    infrastructure::{audio, discovery, filesystem, monitor, providers::Providers, storage::Store},
};
use anyhow::{Context, Result};
use filesystem::{Decision, archive};
use futures_util::FutureExt;
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc, oneshot},
    task::spawn_blocking,
};
use uuid::Uuid;

#[derive(Debug)]
pub(crate) struct SourceChanged;

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source changed before submission")
    }
}
impl std::error::Error for SourceChanged {}

#[derive(Clone)]
pub struct Application {
    pub(crate) root: Arc<PathBuf>,
    pub(crate) store: Store,
    inventory_root: Option<Arc<str>>,
    wake: Arc<Notify>,
    queue: queue::Queue,
    activity: activity::Activity,
    pub(crate) telemetry: telemetry::Telemetry,
    providers: Arc<Providers>,
    release_dates: Arc<archive_albums::ReleaseDateCache>,
    refinement_reads: Arc<Semaphore>,
    reload_sources: mpsc::Sender<oneshot::Sender<()>>,
    // An event from a move or tag replacement may arrive before the result is
    // committed. Serialize watch submissions with the filesystem+receipt step.
    mutation: Arc<Mutex<()>>,
}

impl Application {
    pub fn start(root: PathBuf, store: Store, mut providers: Providers) -> Self {
        providers.use_cooldown_store(store.clone());
        let (reload_sources, reload) = mpsc::channel(8);
        let app = Self {
            inventory_root: root_key(&root).ok().map(Arc::from),
            root: Arc::new(root),
            telemetry: telemetry::Telemetry::new(store.clone()),
            store,
            activity: activity::Activity::default(),
            queue: queue::Queue::default(),
            wake: Arc::new(Notify::new()),
            providers: Arc::new(providers),
            release_dates: Arc::default(),
            refinement_reads: Arc::new(Semaphore::new(4)),
            reload_sources,
            mutation: Arc::new(Mutex::new(())),
        };
        tokio::spawn(app.clone().work().boxed());
        tokio::spawn(app.clone().monitor_sources(reload));
        app
    }

    pub(crate) fn inventory_root_key(&self) -> Result<&str> {
        self.inventory_root
            .as_deref()
            .context("music root was unavailable at startup")
    }

    pub(crate) async fn submit_manual(
        &self,
        job: Job,
        ids: Option<&[String]>,
        preferences: PreferenceUpdate,
    ) -> Result<Job> {
        let root = self.inventory_root_key()?;
        match ids {
            Some(ids) => {
                self.store
                    .create_inventory_job_with_preferences(&job, root, ids, preferences)
                    .await?
            }
            None => {
                self.store
                    .create_scoped_with_preferences(&job, root, preferences)
                    .await?
            }
        }
        self.wake.notify_one();
        Ok(job)
    }

    async fn run(&self, job: &Job) -> Result<()> {
        tracing::info!(job = %job.id, kind = ?job.kind, "processing job");
        if let Some(expected) = self.store.root_key(&job.id).await? {
            let checked = root_key(&self.root).and_then(|actual| {
                anyhow::ensure!(
                    actual == expected,
                    "The music root points to a different directory than when this job was queued"
                );
                Ok(())
            });
            if let Err(error) = checked {
                return self
                    .fail_job(job, "music_root_changed", FileErrorStage::Discover, &error)
                    .await;
            }
        }
        self.store
            .set_status(&job.id, JobStatus::Running, None)
            .await?;

        if job.kind == JobKind::Scan {
            return self.run_scan(job).boxed().await;
        }
        self.recover_file_intents(job).boxed().await?;
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|row| row.status.is_terminal())
        {
            return Ok(());
        }
        queue::check_cancelled()?;
        if job.kind == JobKind::FindDuplicates {
            return self.find_duplicates(job).boxed().await;
        }
        if job.kind == JobKind::ArchiveAlbums {
            return self.run_album_archive(job).boxed().await;
        }
        if job.kind == JobKind::Refine {
            self.run_refinement(job).boxed().await?;
        } else if job.origin.is_some() && job.selection.is_none() {
            self.run_source_directory(job).boxed().await?;
        } else if let Some(selection) = &job.selection {
            self.run_selection(job, selection).boxed().await?;
        } else {
            self.run_directory(job).boxed().await?;
        }
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|j| j.status.is_terminal())
        {
            return Ok(());
        }
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn run_scan(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        let candidates = self.watch_scan_paths(job).await?;
        self.run_library_scan(job, candidates.as_deref())
            .boxed()
            .await?;
        queue::check_cancelled()?;
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|row| row.status == JobStatus::Running)
        {
            self.finish_scan_discovery(job).boxed().await?;
        }
        Ok(())
    }

    async fn fail_job(
        &self,
        job: &Job,
        reason: &str,
        stage: FileErrorStage,
        error: &anyhow::Error,
    ) -> Result<()> {
        let message = diagnostics::error_message(error);
        tracing::warn!(job=%job.id, kind=?job.kind, path=%job.directory, ?stage, %reason, detail=%message, "job stopped");
        self.store
            .fail_job(&job.id, reason, &FileError { stage, message })
            .await
    }

    async fn recover_file_intents(&self, job: &Job) -> Result<()> {
        let mut after = None;
        while let Some((path, payload)) = self.store.next_intent(&job.id, after.as_deref()).await? {
            let operation = Operation::restore(job.kind, &payload);
            let operation = match operation {
                Ok(operation) => operation,
                Err(error) => {
                    let error = anyhow::Error::from(error)
                        .context(format!("Read saved operation for {path:?}"));
                    return self
                        .fail_job(job, "invalid_intent", FileErrorStage::Verify, &error)
                        .await;
                }
            };
            after = Some(path.clone());
            // A queued tag intent has no published mutation to reconcile. If
            // the user cancelled just before a restart, leave the file alone.
            if matches!(&operation, Operation::Tag(intent) if intent.is_unstarted())
                && self.store.cancel_requested(&job.id).await?
            {
                continue;
            }
            if let Err(error) = self.apply(job, path.clone(), operation).await {
                if error.is::<tagging::TagBusy>() || error.is::<queue::Deferred>() {
                    self.defer_error(job, &path, &error).await?;
                } else {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    async fn run_selection(&self, job: &Job, selection: &TagSelection) -> Result<()> {
        let TagSelection::Paths { paths: selected } = selection;
        self.process_paths(job, |paths| async move {
            for path in selected {
                if paths.send(path.clone()).await.is_err() {
                    break;
                }
            }
            Ok(())
        })
        .await
    }

    async fn run_directory(&self, job: &Job) -> Result<()> {
        if !self.store.job_inputs_sealed(&job.id).await?
            && !self.freeze_directory_inputs(job).boxed().await?
        {
            return Ok(());
        }
        self.process_paths(job, |paths| async move {
            let mut after = None;
            loop {
                queue::check_cancelled()?;
                let page = self
                    .store
                    .unfinished_job_input_paths(&job.id, after.as_deref(), 256)
                    .await?;
                let Some(last) = page.last() else { break };
                after = Some(last.clone());
                for path in page {
                    if paths.send(path).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
        .await
    }

    async fn freeze_directory_inputs(&self, job: &Job) -> Result<bool> {
        let (tx, mut rx) = mpsc::channel(48);
        let key = root_key(&self.root)?;
        let root = self.root.clone();
        let directory = job.directory.clone();
        let walk = spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            discovery::walk(&root, &directory, |entry| {
                let entry = entry.map(|path| {
                    let identity = match scan.exact(&path) {
                        Ok(discovery::ScanPath::Audio(stamp)) => Some(stamp.physical_identity()),
                        _ => None,
                    };
                    (path, identity)
                });
                tx.blocking_send(entry).is_ok()
            })
        });
        let mut page = Vec::with_capacity(128);
        while let Some(entry) = queue::interruptible(rx.recv()).await? {
            match entry {
                Ok(input) => page.push(input),
                Err(error) => self.record_walk_error(job, error).await?,
            }
            if page.len() == page.capacity() {
                self.store.freeze_file_inputs(&job.id, &key, &page).await?;
                page.clear();
            }
        }
        if let Err(error) = walk.await.context("joining directory walk").and_then(|r| r) {
            self.fail_job(
                job,
                "directory_unavailable",
                FileErrorStage::Discover,
                &error,
            )
            .await?;
            return Ok(false);
        }
        if !page.is_empty() {
            self.store.freeze_file_inputs(&job.id, &key, &page).await?;
        }
        queue::check_cancelled()?;
        self.store.seal_job_inputs(&job.id).await?;
        Ok(true)
    }

    async fn process_new(
        &self,
        job: &Job,
        original: String,
        resolved: relocation::ResolvedInput,
    ) -> Result<()> {
        let relocation::ResolvedInput { path, identity } = resolved;
        let task = match job.kind {
            JobKind::Refine => anyhow::bail!("expected refinement executor"),
            JobKind::FindDuplicates => anyhow::bail!("expected duplicate scan executor"),
            JobKind::ArchiveAlbums => anyhow::bail!("album archive requires a folder snapshot"),
            JobKind::Tag => return self.tag(job, original, path, &identity).boxed().await,
            JobKind::GroupAlbums => {
                return self
                    .group_albums(job, original, path, identity)
                    .boxed()
                    .await;
            }
            JobKind::Scan => anyhow::bail!("library scan requires verified directory coverage"),
            JobKind::Rename => Inspect::Rename(job.options.clone()),
            JobKind::ArchiveTracks => {
                Inspect::Archive(job.archive.clone().context("archive options missing")?)
            }
        };
        let root = self.root.clone();
        let source = path.clone();
        let key = root_key(&root)?;
        let (expected, cached) = self.store.inventory_read(&key, &path).await?;
        let track = self.telemetry.track(&job.id, &original);
        let result = track
            .stage(
                telemetry::Stage::Read,
                spawn_blocking(move || inspect(&root, &source, task, &identity, cached.as_ref())),
            )
            .await
            .context("joining file inspection")?;
        queue::check_cancelled()?;
        let (media, observed, result) = match result {
            Ok(result) => result,
            Err(error)
                if error.is::<discovery::ReadChanged>()
                    || error.is::<discovery::ScanReadBusy>() =>
            {
                return Err(
                    queue::Deferred::new("file_busy", std::time::Duration::from_secs(1)).into(),
                );
            }
            Err(error) => {
                let detail = diagnostics::error_message(&error);
                tracing::warn!(job = %job.id, %path, stage = "read", %detail, "could not verify audio tags");
                return self
                    .record_unreadable_input(
                        &job.id,
                        &original,
                        expected,
                        JobItem::failed(path, "read_failed")
                            .with_file_error(FileErrorStage::Read, detail),
                    )
                    .await;
            }
        };
        match result {
            filesystem::Decision::Done(mut item) => {
                if let Some(details) = item.details.as_deref() {
                    for error in &details.file_errors {
                        tracing::warn!(job=%job.id, kind=?job.kind, %path, stage=?error.stage, detail=%error.message, "file operation could not be prepared");
                    }
                }
                if job.kind == JobKind::Rename
                    && job.origin.is_some()
                    && item.reason.as_deref() == Some("missing_tags")
                    && self.source_expects_tag(job, &original).await?
                {
                    defer_stale(
                        self.register_file_read(
                            &job.id, &original, &path, expected, observed, media,
                        )
                        .await?,
                    )?;
                    return Err(queue::Deferred::waiting_for_tags(item.missing).into());
                }
                item.path = original;
                let observation = InventoryObservation {
                    path,
                    expected,
                    change: ObservationChange::Read {
                        identity: observed.identity,
                        version: observed.version,
                        media,
                    },
                };
                defer_stale(
                    self.store
                        .record_observation(&key, &job.id, &observation, &item, false)
                        .await?,
                )
            }
            filesystem::Decision::Move(intent) => {
                defer_stale(
                    self.register_file_read(&job.id, &original, &path, expected, observed, media)
                        .await?,
                )?;
                self.store
                    .save_intent(&job.id, &original, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, original, intent).await
            }
        }
    }

    async fn apply(&self, job: &Job, path: String, operation: Operation) -> Result<()> {
        let paths = match &operation {
            Operation::Rename(intent) => {
                intent.affected_paths(intent.source_path().rsplit_once('/').map_or("", |(p, _)| p))
            }
            Operation::Archive(intent) => intent.affected_paths(),
            Operation::Group(plan) => plan.affected_paths(),
            Operation::Links { album_links } => album_links.affected_paths(),
            Operation::Tag(intent) => vec![intent.source_path().to_owned()],
        };
        let scope: Vec<_> = paths.iter().map(String::as_str).collect();
        let _lease = self.queue.reserve(&job.id, &path, &scope)?;
        let _guard = self.mutation.lock().await;
        if matches!(&operation, Operation::Tag(intent) if intent.is_unstarted()) {
            queue::check_cancelled()?;
        }
        let track = self.telemetry.track(&job.id, &path);
        match operation {
            Operation::Tag(intent) => {
                if job.origin.is_some() && self.store.unbound_imported_claim(&job.id, &path).await?
                {
                    let unresolved = || {
                        changed_input_with(
                            path.clone(),
                            FileError {
                                stage: FileErrorStage::Verify,
                                message: "The saved tag operation has no verified identity for this imported file".into(),
                            },
                        )
                    };
                    if intent.is_unstarted() {
                        return self.store.complete_intent(&job.id, &unresolved()).await;
                    }
                    let mut recovery = job.clone();
                    recovery.status = JobStatus::Interrupted;
                    self.apply_tag(&recovery, path.clone(), intent)
                        .boxed()
                        .await?;
                    if !job.status.is_terminal()
                        && !self.store.has_input_item(&job.id, &path).await?
                    {
                        self.store.put_item(&job.id, &unresolved()).await?;
                    }
                    return Ok(());
                }
                self.apply_tag(job, path, intent).boxed().await
            }
            Operation::Links { album_links } => {
                track
                    .stage(
                        telemetry::Stage::Write,
                        self.apply_links(&job.id, *album_links).boxed(),
                    )
                    .await
            }
            physical => {
                track
                    .stage(
                        telemetry::Stage::Write,
                        self.apply_physical(job, path, physical).boxed(),
                    )
                    .await
            }
        }
    }
}

// Each kind already has its own durable payload format.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Operation {
    Links { album_links: Box<albums::LinkWork> },
    Group(Box<albums::GroupPlan>),
    Rename(filesystem::Intent),
    Tag(audio::tagging::TagIntent),
    Archive(archive::Intent),
}

impl Operation {
    fn restore(kind: JobKind, payload: &str) -> serde_json::Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Stored<T> {
            Links { album_links: Box<albums::LinkWork> },
            Physical(T),
        }
        fn decode<T: serde::de::DeserializeOwned>(
            payload: &str,
            physical: impl FnOnce(T) -> Operation,
        ) -> serde_json::Result<Operation> {
            Ok(match serde_json::from_str(payload)? {
                Stored::Links { album_links } => Operation::Links { album_links },
                Stored::Physical(intent) => physical(intent),
            })
        }
        match kind {
            JobKind::FindDuplicates => Err(serde::de::Error::custom(
                "duplicate scans have no file move intents",
            )),
            JobKind::ArchiveAlbums => {
                #[derive(serde::Deserialize)]
                struct SavedLinks {
                    album_links: Box<albums::LinkWork>,
                }
                let links: SavedLinks = serde_json::from_str(payload)?;
                Ok(Self::Links {
                    album_links: links.album_links,
                })
            }
            JobKind::GroupAlbums => decode(payload, Self::Group),
            JobKind::ArchiveTracks => decode(payload, Self::Archive),
            JobKind::Tag | JobKind::Refine => serde_json::from_str(payload).map(Self::Tag),
            JobKind::Rename | JobKind::Scan => decode(payload, Self::Rename),
        }
    }
}

enum Inspect {
    Rename(RenameOptions),
    Archive(ArchiveOptions),
}

fn now_millis() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

pub(crate) fn queued(kind: JobKind, directory: String) -> Result<Job> {
    Ok(Job {
        id: Uuid::new_v4().to_string(),
        kind,
        directory,
        options: RenameOptions::default(),
        tagging: TaggingOptions::default(),
        archive: None,
        duplicates: None,
        archive_albums: None,
        group_albums: None,
        selection: None,
        origin: None,
        trigger: JobTrigger::Manual,
        watch_batch: None,
        can_resume: false,
        revision: 0,
        created_at: now_millis()?,
        status: JobStatus::Queued,
        reason: None,
        failure: None,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
    })
}

fn output_version(
    root: &Path,
    item: &JobItem,
    expected: &filesystem::FileIdentity,
) -> Option<String> {
    if item.actual_path.is_empty()
        || (item.status != ItemStatus::Updated && item.actual_path == item.path)
    {
        return None;
    }
    monitor::fingerprint(root, &item.actual_path)
        .ok()
        .filter(|(_, actual)| actual == expected)
        .map(|(version, _)| version)
}

fn changed_input(path: String) -> JobItem {
    JobItem {
        path,
        actual_path: String::new(),
        status: ItemStatus::Skipped,
        reason: Some("source_file_changed".into()),
        missing: Vec::new(),
        updated_fields: Vec::new(),
        links: Vec::new(),
        media: None,
        details: None,
    }
}

fn changed_input_with(path: String, error: FileError) -> JobItem {
    changed_input(path).with_file_error(error.stage, error.message)
}

pub(crate) fn root_key(root: &Path) -> Result<String> {
    let metadata = std::fs::symlink_metadata(root)?;
    anyhow::ensure!(metadata.is_dir(), "music root unavailable");
    Ok(format!(
        "{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        root.display()
    ))
}

fn inspect(
    root: &Path,
    path: &str,
    task: Inspect,
    identity: &filesystem::FileIdentity,
    cached: Option<&CachedMedia>,
) -> Result<(Media, discovery::FileObservation, Decision<Operation>)> {
    let (media, observation) = discovery::read_cached(root, path, identity, cached)?;
    let (planned, failure) = match task {
        Inspect::Rename(options) => (
            filesystem::prepare_checked(root, path, &media, &options, identity)
                .map(|plan| plan.map_move(Operation::Rename)),
            "rename_failed",
        ),
        Inspect::Archive(options) => (
            archive::prepare(root, path, &media, &options, identity)
                .map(|plan| plan.map_move(Operation::Archive)),
            "archive_failed",
        ),
    };
    let plan = match planned {
        Ok(plan) => plan,
        Err(error) if error.is::<discovery::ReadChanged>() => return Err(error),
        Err(error) => Decision::Done(
            JobItem::failed(path.to_owned(), failure)
                .with_file_error(FileErrorStage::Plan, diagnostics::error_message(&error)),
        ),
    };
    Ok((media, observation, plan))
}

fn defer_stale(publication: Publish) -> Result<()> {
    if publication == Publish::Stale {
        return Err(queue::Deferred::new("file_busy", std::time::Duration::from_secs(1)).into());
    }
    Ok(())
}
