mod scheduler;
mod watch;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};

use super::{Application, queued, root_key};
use crate::{
    domain::{
        jobs::{Job, JobItem, JobKind, JobStatus},
        sources::{JobOrigin, Source, SourceAction, Trigger},
    },
    infrastructure::{discovery, filesystem::FileIdentity, monitor},
};

const PAGE_SIZE: usize = 256;
pub(super) const QUIET_TIME: Duration = Duration::from_secs(2);

fn source_job(source: &Source, trigger: Trigger) -> Result<Job> {
    let kind = match source.config.action {
        SourceAction::ArchiveAlbums { .. } => JobKind::ArchiveAlbums,
        SourceAction::Scan => JobKind::Scan,
        SourceAction::GroupAlbums { .. } => JobKind::GroupAlbums,
        SourceAction::Tag { .. } => JobKind::Tag,
        SourceAction::Rename { .. } => JobKind::Rename,
        SourceAction::ArchiveTracks { .. } => JobKind::ArchiveTracks,
    };
    let mut job = queued(kind, source.config.directory.clone())?;
    match &source.config.action {
        SourceAction::ArchiveAlbums { archive_albums } => {
            job.archive_albums = Some(archive_albums.clone())
        }
        SourceAction::Scan => (),
        SourceAction::GroupAlbums { group_albums } => job.group_albums = Some(group_albums.clone()),
        SourceAction::Tag { tagging } => job.tagging = tagging.clone(),
        SourceAction::Rename { options } => job.options = options.clone(),
        SourceAction::ArchiveTracks { archive } => job.archive = Some(archive.clone()),
    }
    job.origin = Some(JobOrigin {
        source_id: source.id.clone(),
        trigger,
    });
    Ok(job)
}

impl Application {
    pub(crate) async fn sources_changed(&self) {
        let (send, ack) = oneshot::channel();
        if self.reload_sources.send(send).await.is_ok() {
            let _ = ack.await;
        }
    }

    pub(crate) async fn scan_source(&self, source: &Source) -> Result<Job> {
        self.start_source_sweep(source, Trigger::Manual).await
    }

    async fn start_source_sweep(&self, source: &Source, trigger: Trigger) -> Result<Job> {
        ensure!(
            root_key(&self.root)? == source.root_key,
            "music root changed"
        );
        let job = source_job(source, trigger)?;
        if !self.store.start_source_scan(source, &job).await? {
            return Err(super::SourceChanged.into());
        }
        self.wake.notify_one();
        Ok(job)
    }

    pub(super) async fn current_claim(
        &self,
        job: &Job,
        path: &str,
    ) -> Result<Option<FileIdentity>> {
        let Some(expected) = self.store.source_version(&job.id, path).await? else {
            return Ok(None);
        };
        let owned = path.to_owned();
        let root = self.root.clone();
        let observed = spawn_blocking(move || monitor::fingerprint(&root, &owned)).await?;
        let Ok((version, id)) = observed else {
            return Ok(None);
        };
        if version != expected
            || self
                .store
                .is_own_output(&root_key(&self.root)?, path, &version)
                .await?
        {
            return Ok(None);
        }
        Ok(Some(id))
    }

    // Capture bounded pages of versions before running the saved action. The
    // durable claims double as the restart cursor and the second observation
    // happens after a single quiet period for the entire directory.
    pub(super) async fn capture_source_versions(&self, job: &Job) -> Result<Result<()>> {
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("source job missing root")?;
        let root = self.root.clone();
        let directory = job.directory.clone();
        let (tx, mut rx) = mpsc::channel(PAGE_SIZE);
        let walker = spawn_blocking(move || {
            discover_versions(&root, &directory, |entry| tx.blocking_send(entry).is_ok())
        });
        let mut page = Vec::with_capacity(PAGE_SIZE);
        while let Some(entry) = rx.recv().await {
            match entry {
                Ok(file) => page.push(file),
                Err(path) => {
                    if !self.store.has_source_item(&job.id, &path).await? {
                        self.store
                            .put_item(&job.id, &JobItem::failed(path, "discovery_failed"))
                            .await?;
                    }
                }
            }
            if page.len() == PAGE_SIZE {
                self.store.claim_source_page(job, &key, &page).await?;
                page.clear();
            }
        }
        let walked = walker.await.context("joining source discovery")?;
        if !page.is_empty() {
            self.store.claim_source_page(job, &key, &page).await?;
        }
        Ok(walked)
    }

    pub(super) async fn run_source_directory(&self, job: &Job) -> Result<()> {
        let walked = self.capture_source_versions(job).await?;
        let mut after = None;
        loop {
            let paths = self
                .store
                .unprocessed_source_paths(&job.id, after.as_deref(), PAGE_SIZE as u32)
                .await?;
            if paths.is_empty() {
                break;
            }
            if after.is_none() {
                tokio::time::sleep(QUIET_TIME).await;
            }
            after = paths.last().cloned();
            for path in paths {
                self.process_new(job, path).await?;
            }
        }
        if let Err(error) = walked {
            tracing::warn!(job=%job.id, %error, "source folder unavailable");
            self.store
                .set_status(&job.id, JobStatus::Failed, Some("directory_unavailable"))
                .await
        } else {
            self.store
                .set_status(&job.id, JobStatus::Completed, None)
                .await
        }
    }
}

fn discover_versions(
    root: &Path,
    directory: &str,
    mut visit: impl FnMut(Result<(String, String), String>) -> bool,
) -> Result<()> {
    discovery::walk(root, directory, |entry| {
        visit(entry.and_then(|path| match monitor::version(root, &path) {
            Ok(version) => Ok((path, version)),
            Err(_) => Err(path),
        }))
    })
}
