use crate::{
    domain::jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions},
    infrastructure::{audio, discovery, filesystem, storage::Store},
};
use anyhow::{Context, Result};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Notify, mpsc},
    task::spawn_blocking,
};
use uuid::Uuid;

#[derive(Clone)]
pub struct Application {
    pub(crate) root: Arc<PathBuf>,
    pub(crate) store: Store,
    wake: Arc<Notify>,
}

impl Application {
    pub fn start(root: PathBuf, store: Store) -> Self {
        let app = Self {
            root: Arc::new(root),
            store,
            wake: Arc::new(Notify::new()),
        };
        tokio::spawn(app.clone().work());
        app
    }

    pub(crate) async fn submit(
        &self,
        kind: JobKind,
        directory: String,
        options: RenameOptions,
    ) -> Result<Job> {
        let job = Job {
            id: Uuid::new_v4().to_string(),
            kind,
            directory,
            options,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?,
            status: JobStatus::Queued,
            reason: None,
            updated: 0,
            unchanged: 0,
            skipped: 0,
            failed: 0,
            missing_tags: 0,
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
        for (path, payload) in self.store.intents(&job.id).await? {
            let intent = match serde_json::from_str(&payload) {
                Ok(intent) => intent,
                Err(error) => {
                    tracing::error!(job = %job.id, %path, %error, "invalid recorded operation");
                    self.store
                        .set_status(&job.id, JobStatus::Failed, Some("invalid_intent"))
                        .await?;
                    return Ok(());
                }
            };
            self.apply(job, path, intent).await?;
        }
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
                    let item = JobItem::failed(path, "discovery_failed");
                    self.store.put_item(&job.id, &item).await?;
                    continue;
                }
            };
            if self.store.has_item(&job.id, &path).await? {
                continue;
            }
            self.process(job, path).await?;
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

    async fn process(&self, job: &Job, path: String) -> Result<()> {
        let root = self.root.clone();
        let kind = job.kind;
        let options = job.options.clone();
        let source = path.clone();
        let result = spawn_blocking(move || inspect(&root, source, kind, &options))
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

    async fn apply(&self, job: &Job, path: String, intent: filesystem::Intent) -> Result<()> {
        let root = self.root.clone();
        let outcome = spawn_blocking(move || filesystem::apply(&root, &intent))
            .await
            .context("joining filesystem operation")
            .and_then(|result| result);
        let item = match outcome {
            Ok(item) => item,
            Err(error) => {
                tracing::warn!(job = %job.id, %path, %error, "could not reconcile rename");
                // Preserve the intent when the filesystem cannot be inspected.
                // After a restart a running job reconciles it before rediscovery.
                let mut item = JobItem::failed(path, "rename_unverified");
                item.actual_path.clear();
                return self.store.put_item(&job.id, &item).await;
            }
        };
        self.store.complete_intent(&job.id, &item).await
    }
}

fn root_key(root: &Path) -> Result<String> {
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
    kind: JobKind,
    options: &RenameOptions,
) -> filesystem::Decision {
    let (media, identity) = match audio::read_with_identity(root, &path) {
        Ok(media) => media,
        Err(error) => {
            tracing::warn!(%path, %error, "could not read audio");
            return filesystem::Decision::Done(JobItem::failed(path, "read_failed"));
        }
    };
    if kind == JobKind::Scan {
        return filesystem::Decision::Done(JobItem {
            actual_path: path.clone(),
            path,
            status: ItemStatus::Unchanged,
            reason: None,
            missing: Vec::new(),
            media: Some(media),
        });
    }
    filesystem::prepare_checked(root, &path, &media, options, &identity).unwrap_or_else(|error| {
        tracing::warn!(%path, %error, "could not prepare rename");
        filesystem::Decision::Done(JobItem::failed(path, "rename_failed"))
    })
}
