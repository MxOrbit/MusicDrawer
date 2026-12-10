mod albums;
mod archive_albums;
mod duplicates;
pub(crate) use duplicates::DuplicateError;
mod refinement;
pub(crate) use refinement::RefinementError;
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
    providers: Arc<Providers>,
    refinement_reads: Arc<Semaphore>,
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
            refinement_reads: Arc::new(Semaphore::new(4)),
            reload_sources,
            mutation: Arc::new(Mutex::new(())),
        };
        tokio::spawn(app.clone().work());
        tokio::spawn(app.clone().monitor_sources(reload));
        app
    }

    pub(crate) async fn submit(&self, job: Job) -> Result<Job> {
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
            if let Err(error) = self.repair_album_links().await {
                tracing::warn!(%error, "could not load pending album links");
            }
            if let Err(error) = self.repair_archived_albums().await {
                tracing::warn!(%error, "could not reconcile pending album archive");
            }
            let retry_deletions = self
                .repair_duplicate_actions()
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not resume duplicate deletion");
                    true
                });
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
                Ok(_) if retry_deletions => {
                    // A transient filesystem or checkpoint error can clear even
                    // when nobody submits another job.
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), self.wake.notified()).await;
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
        if job.kind == JobKind::FindDuplicates {
            return self.find_duplicates(job).await;
        }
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
            self.apply(job, path, operation).await?;
        }
        if job.kind == JobKind::ArchiveAlbums {
            return self.run_album_archive(job).await;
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
            JobKind::Refine => return self.refine(job, path).await,
            JobKind::FindDuplicates => anyhow::bail!("expected duplicate scan executor"),
            JobKind::ArchiveAlbums => anyhow::bail!("album archive requires a folder snapshot"),
            JobKind::Tag => return self.tag(job, path, expected.as_ref()).await,
            JobKind::GroupAlbums => return self.group_albums(job, path, expected).await,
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

    async fn apply(&self, job: &Job, path: String, operation: Operation) -> Result<()> {
        let _guard = self.mutation.lock().await;
        match operation {
            Operation::Tag(intent) => self.apply_tag(job, path, intent).await,
            Operation::Links { album_links } => self.apply_links(&job.id, *album_links).await,
            physical => self.apply_physical(job, path, physical).await,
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
