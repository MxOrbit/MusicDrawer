mod activity;
mod albums;
mod archive_albums;
mod duplicates;
pub(crate) use duplicates::DuplicateError;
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
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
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
    wake: Arc<Notify>,
    queue: queue::Queue,
    activity: activity::Activity,
    pub(crate) telemetry: telemetry::Telemetry,
    providers: Arc<Providers>,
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
            root: Arc::new(root),
            telemetry: telemetry::Telemetry::new(store.clone()),
            store,
            activity: activity::Activity::default(),
            queue: queue::Queue::default(),
            wake: Arc::new(Notify::new()),
            providers: Arc::new(providers),
            refinement_reads: Arc::new(Semaphore::new(4)),
            reload_sources,
            mutation: Arc::new(Mutex::new(())),
        };
        tokio::spawn(app.clone().work().boxed());
        tokio::spawn(app.clone().monitor_sources(reload));
        app
    }

    pub(crate) async fn submit(&self, job: Job) -> Result<Job> {
        self.create_job_with_input_bindings(&job, &root_key(&self.root)?)
            .await?;
        self.wake.notify_one();
        Ok(job)
    }

    async fn run(&self, job: &Job) -> Result<()> {
        tracing::info!(job = %job.id, kind = ?job.kind, "processing job");
        if let Some(expected) = self.store.root_key(&job.id).await?
            && root_key(&self.root).ok().as_ref() != Some(&expected)
        {
            return self
                .store
                .set_status(&job.id, JobStatus::Failed, Some("music_root_changed"))
                .await;
        }
        self.store
            .set_status(&job.id, JobStatus::Running, None)
            .await?;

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
        if job.origin.is_some() && job.selection.is_none() {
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
        if job.kind == JobKind::Scan {
            self.finish_scan_discovery(job).boxed().await?;
        }
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn recover_file_intents(&self, job: &Job) -> Result<()> {
        let mut after = None;
        while let Some((path, payload)) = self.store.next_intent(&job.id, after.as_deref()).await? {
            let operation = Operation::restore(job.kind, &payload);
            let operation = match operation {
                Ok(operation) => operation,
                Err(error) => {
                    tracing::error!(job = %job.id, %path, %error, "invalid recorded operation");
                    self.store
                        .set_status(&job.id, JobStatus::Failed, Some("invalid_intent"))
                        .await?;
                    return Ok(());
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
        self.process_paths(job, |paths| async move {
            match selection {
                TagSelection::Paths { paths: selected } => {
                    for path in selected {
                        if paths.send(path.clone()).await.is_err() {
                            break;
                        }
                    }
                }
                TagSelection::MissingTags { job_id } => {
                    // The source job is terminal. Its paged results form a stable
                    // selection even when the browser closes before execution.
                    let mut offset = 0;
                    loop {
                        let page = self
                            .store
                            .items(job_id, offset, 256, Some("missing_tags"))
                            .await?;
                        if page.is_empty() {
                            break;
                        }
                        offset += u32::try_from(page.len())?;
                        for item in page {
                            if paths.send(item.actual_path).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            Ok(())
        })
        .await
    }

    async fn run_directory(&self, job: &Job) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(48);
        let root = self.root.clone();
        let directory = job.directory.clone();
        let walker = spawn_blocking(move || {
            discovery::walk(&root, &directory, |entry| tx.blocking_send(entry).is_ok())
        });
        self.process_paths(job, |paths| async move {
            while let Some(entry) = rx.recv().await {
                queue::check_cancelled()?;
                match entry {
                    Ok(path) => {
                        if paths.send(path).await.is_err() {
                            break;
                        }
                    }
                    Err(path) => {
                        if !self.store.has_item(&job.id, &path).await? {
                            let item = JobItem::failed(path, "discovery_failed");
                            self.store.put_item(&job.id, &item).await?;
                        }
                    }
                }
            }
            Ok(())
        })
        .await?;
        if let Err(error) = walker
            .await
            .context("joining directory walk")
            .and_then(|r| r)
        {
            tracing::warn!(job = %job.id, %error, "directory walk failed");
            return self
                .store
                .set_status(&job.id, JobStatus::Failed, Some("directory_unavailable"))
                .await;
        }
        Ok(())
    }

    async fn process_new(
        &self,
        job: &Job,
        original: String,
        resolved: relocation::ResolvedInput,
    ) -> Result<()> {
        let relocation::ResolvedInput { path, identity } = resolved;
        let processed = if job.origin.is_some() || job.selection.is_some() || original != path {
            self.store.has_source_item(&job.id, &original).await?
        } else {
            self.store.has_item(&job.id, &original).await?
        };
        if processed {
            return Ok(());
        }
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
            JobKind::Scan => Inspect::Scan,
            JobKind::Rename => Inspect::Rename(job.options.clone()),
            JobKind::ArchiveTracks => {
                Inspect::Archive(job.archive.clone().context("archive options missing")?)
            }
        };
        let root = self.root.clone();
        let source = path.clone();
        let track = self.telemetry.track(&job.id, &original);
        let result = track
            .stage(
                telemetry::Stage::Read,
                spawn_blocking(move || inspect(&root, source, task, Some(&identity))),
            )
            .await
            .unwrap_or_else(|error| {
                tracing::error!(job = %job.id, %path, %error, "inspection worker failed");
                filesystem::Decision::Done(JobItem::failed(path.clone(), "read_failed"))
            });
        queue::check_cancelled()?;
        match result {
            filesystem::Decision::Done(mut item) => {
                if job.kind == JobKind::Rename
                    && job.origin.is_some()
                    && item.reason.as_deref() == Some("missing_tags")
                    && self.source_expects_tag(job, &original).await?
                {
                    return Err(queue::Deferred::waiting_for_tags(item.missing).into());
                }
                item.path = original;
                self.store.put_item(&job.id, &item).await
            }
            filesystem::Decision::Move(intent) => {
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
            Operation::Tag(intent) => self.apply_tag(job, path, intent).boxed().await,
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
    Scan,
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
        created_at: now_millis()?,
        status: JobStatus::Queued,
        reason: None,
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
    }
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
    path: String,
    task: Inspect,
    expected: Option<&filesystem::FileIdentity>,
) -> Decision<Operation> {
    let (media, identity) = match audio::read_with_identity(root, &path) {
        Ok(media) => media,
        Err(error) => {
            tracing::warn!(%path, %error, "could not read audio");
            return filesystem::Decision::Done(JobItem::failed(path, "read_failed"));
        }
    };
    if expected.is_some_and(|id| *id != identity) {
        return Decision::Done(changed_input(path));
    }
    let (planned, failure) = match task {
        Inspect::Scan => {
            return Decision::Done(JobItem {
                actual_path: path.clone(),
                path,
                status: ItemStatus::Unchanged,
                reason: None,
                missing: Vec::new(),
                updated_fields: Vec::new(),
                links: Vec::new(),
                media: Some(media),
            });
        }
        Inspect::Rename(options) => (
            filesystem::prepare_checked(root, &path, &media, &options, &identity)
                .map(|plan| plan.map_move(Operation::Rename)),
            "rename_failed",
        ),
        Inspect::Archive(options) => (
            archive::prepare(root, &path, &media, &options, &identity)
                .map(|plan| plan.map_move(Operation::Archive)),
            "archive_failed",
        ),
    };
    planned.unwrap_or_else(|error| {
        tracing::warn!(%path, %failure, %error, "could not prepare file operation");
        Decision::Done(JobItem::failed(path, failure))
    })
}
