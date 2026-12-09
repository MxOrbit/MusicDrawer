mod sources;
mod tagging;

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
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot},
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
    providers: Arc<Providers>,
    reload_sources: mpsc::Sender<oneshot::Sender<()>>,
    // An event from a move or tag replacement may arrive before the result is
    // committed. Serialize watch submissions with the filesystem+receipt step.
    mutation: Arc<Mutex<()>>,
}

impl Application {
    pub fn start(root: PathBuf, store: Store, providers: Providers) -> Self {
        let (reload_sources, reload) = mpsc::channel(8);
        let app = Self {
            root: Arc::new(root),
            store,
            wake: Arc::new(Notify::new()),
            providers: Arc::new(providers),
            reload_sources,
            mutation: Arc::new(Mutex::new(())),
        };
        tokio::spawn(app.clone().work());
        tokio::spawn(app.clone().monitor_sources(reload));
        app
    }

    pub(crate) async fn submit(
        &self,
        kind: JobKind,
        directory: String,
        options: RenameOptions,
        tagging: TaggingOptions,
        archive: Option<ArchiveOptions>,
        selection: Option<TagSelection>,
    ) -> Result<Job> {
        let job = Job {
            options,
            tagging,
            archive,
            selection,
            ..queued(kind, directory)?
        };
        self.store
            .create_scoped(&job, &root_key(&self.root)?)
            .await?;
        self.wake.notify_one();
        Ok(job)
    }

    // A single executor per self-hosted instance orders file mutations across jobs.
    // The durable queue is authoritative; a notification only cuts idle latency.
    async fn work(self) {
        loop {
            match self.store.pending().await {
                Ok(jobs) if !jobs.is_empty() => {
                    for job in jobs {
                        let id = &job.id;
                        if let Err(error) = self.run(&job).await {
                            tracing::error!(job = id, %error, "job execution interrupted");
                            // A failed storage write may leave an outstanding intent. Recover
                            // against the filesystem on the next pass through the durable queue.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            break;
                        }
                    }
                }
                Ok(_) => self.wake.notified().await,
                Err(error) => {
                    tracing::error!(%error, "could not load queue");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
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
        let mut after = None;
        while let Some((path, payload)) = self.store.next_intent(&job.id, after.as_deref()).await? {
            // The job kind also identifies intents saved before tagging was introduced.
            let operation = match job.kind {
                JobKind::Tag => serde_json::from_str(&payload).map(Operation::Tag),
                JobKind::ArchiveTracks => serde_json::from_str(&payload).map(Operation::Archive),
                _ => serde_json::from_str(&payload).map(Operation::Rename),
            };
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
            self.apply(job, path, operation).await?;
        }
        if job.origin.is_some() && job.selection.is_none() {
            return self.run_source_directory(job).await;
        } else if let Some(selection) = &job.selection {
            self.run_selection(job, selection).await?;
        } else {
            return self.run_directory(job).await;
        }
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn run_selection(&self, job: &Job, selection: &TagSelection) -> Result<()> {
        match selection {
            TagSelection::Paths { paths } => {
                for path in paths {
                    self.process_new(job, path.clone()).await?;
                }
            }
            TagSelection::MissingTags { job_id } => {
                // The source job is terminal. Its paged results form a stable selection
                // even when the browser closes before this job gets to the queue head.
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
                        self.process_new(job, item.actual_path).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn run_directory(&self, job: &Job) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(48);
        let root = self.root.clone();
        let directory = job.directory.clone();
        let walker = spawn_blocking(move || {
            discovery::walk(&root, &directory, |entry| tx.blocking_send(entry).is_ok())
        });
        while let Some(entry) = rx.recv().await {
            let path = match entry {
                Ok(path) => path,
                Err(path) => {
                    if !self.store.has_item(&job.id, &path).await? {
                        let item = JobItem::failed(path, "discovery_failed");
                        self.store.put_item(&job.id, &item).await?;
                    }
                    continue;
                }
            };
            self.process_new(job, path).await?;
        }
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
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn process_new(&self, job: &Job, path: String) -> Result<()> {
        let processed = if job.origin.is_some() {
            self.store.has_source_item(&job.id, &path).await?
        } else {
            self.store.has_item(&job.id, &path).await?
        };
        if processed {
            return Ok(());
        }
        let expected = if job.origin.is_some() {
            let Some(id) = self.current_claim(job, &path).await? else {
                return self.store.put_item(&job.id, &changed_input(path)).await;
            };
            Some(id)
        } else {
            None
        };
        let task = match job.kind {
            JobKind::Tag => return self.tag(job, path, expected.as_ref()).await,
            JobKind::Scan => Inspect::Scan,
            JobKind::Rename => Inspect::Rename(job.options.clone()),
            JobKind::ArchiveTracks => {
                Inspect::Archive(job.archive.clone().context("archive options missing")?)
            }
        };
        let root = self.root.clone();
        let source = path.clone();
        let result = spawn_blocking(move || inspect(&root, source, task, expected.as_ref()))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(job = %job.id, %path, %error, "inspection worker failed");
                filesystem::Decision::Done(JobItem::failed(path.clone(), "read_failed"))
            });
        match result {
            filesystem::Decision::Done(item) => self.store.put_item(&job.id, &item).await,
            filesystem::Decision::Move(intent) => {
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, path, intent).await
            }
        }
    }

    async fn apply(&self, job: &Job, path: String, mut operation: Operation) -> Result<()> {
        use audio::tagging::Step;
        loop {
            let root = self.root.clone();
            let _guard = self.mutation.lock().await;
            let outcome = spawn_blocking(move || {
                let (step, output) = match &operation {
                    Operation::Rename(intent) => (
                        Step::Done(filesystem::apply(&root, intent)?),
                        Some(intent.output_identity()),
                    ),
                    Operation::Archive(intent) => (
                        Step::Done(archive::apply(&root, intent)?),
                        Some(intent.output_identity()),
                    ),
                    Operation::Tag(intent) => (
                        audio::tagging::advance(&root, intent)?,
                        intent.output_identity(),
                    ),
                };
                let version = match (&step, output) {
                    (Step::Done(item), Some(id))
                        if !item.actual_path.is_empty()
                            && (item.status == ItemStatus::Updated
                                || item.actual_path != item.path) =>
                    {
                        monitor::fingerprint(&root, &item.actual_path)
                            .ok()
                            .filter(|(_, current)| current == id)
                            .map(|(version, _)| version)
                    }
                    _ => None,
                };
                anyhow::Ok((step, version))
            })
            .await
            .context("joining filesystem operation")
            .and_then(|result| result);

            match outcome {
                Ok((Step::Done(item), version)) => {
                    return self
                        .store
                        .complete_intent_observed(&job.id, &item, version.as_deref())
                        .await;
                }
                Ok((Step::Checkpoint(intent), _)) => {
                    // The next mutation is safe to start once the observed staging
                    // inode and phase are committed in the same job's intent.
                    self.store
                        .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                        .await?;
                    operation = Operation::Tag(intent);
                }
                Err(error) => {
                    tracing::warn!(job = %job.id, %path, %error, "could not reconcile file operation");
                    let reason = match job.kind {
                        JobKind::Tag => "tag_unverified",
                        JobKind::ArchiveTracks => "archive_unverified",
                        _ => "rename_unverified",
                    };
                    let mut item = JobItem::failed(path, reason);
                    item.actual_path.clear();
                    return self.store.put_item(&job.id, &item).await;
                }
            }
        }
    }
}

// Each kind already has its own durable payload format.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Operation {
    Rename(filesystem::Intent),
    Tag(audio::tagging::TagIntent),
    Archive(archive::Intent),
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

fn queued(kind: JobKind, directory: String) -> Result<Job> {
    Ok(Job {
        id: Uuid::new_v4().to_string(),
        kind,
        directory,
        options: RenameOptions::default(),
        tagging: TaggingOptions::default(),
        archive: None,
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

fn changed_input(path: String) -> JobItem {
    JobItem {
        path,
        actual_path: String::new(),
        status: ItemStatus::Skipped,
        reason: Some("source_file_changed".into()),
        missing: Vec::new(),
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
