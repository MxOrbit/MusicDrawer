use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::Application,
    domain::{
        duplicates::matching::{self, Candidate},
        jobs::{ItemStatus, Job, JobItem, JobStatus, TagSelection},
    },
    infrastructure::{
        audio::duplicates as audio,
        discovery,
        filesystem::{
            self, FileIdentity,
            duplicate_delete::{self, Evidence},
        },
    },
};

struct Scanned {
    identity: FileIdentity,
    candidate: Candidate,
    evidence: Evidence,
}

fn inspect(root: &Path, path: &str, weak: bool) -> Result<Scanned> {
    let read = audio::inspect(root, path, weak)?;
    let evidence = duplicate_delete::capture(root, path, &read.identity, &read.bytes)?
        .context("audio changed while collecting deletion evidence")?;
    Ok(Scanned {
        identity: read.identity,
        candidate: Candidate {
            file: read.file,
            bytes: read.bytes,
            pcm: read.pcm,
            fingerprint: read.fingerprint,
            modified_nanos: read.modified_nanos,
        },
        evidence,
    })
}

impl Application {
    pub(in crate::application) async fn find_duplicates(&self, job: &Job) -> Result<()> {
        let weak = job.duplicates.as_ref().is_some_and(|o| o.include_weak);
        if weak && !spawn_blocking(audio::weak_available).await? {
            return self
                .store
                .set_status(&job.id, JobStatus::Failed, Some("fingerprint_unavailable"))
                .await;
        }
        // Scanning is read-only. An interrupted scan restarts from the same
        // selection; its comparison groups become visible together on commit.
        self.store.reset_duplicate_scan(&job.id).await?;
        let (claimed, feed) = if job.origin.is_some() {
            if let Err(error) = self.capture_source_versions(job).await? {
                tracing::warn!(job=%job.id,%error,"duplicate scan scope unavailable");
                return self
                    .store
                    .set_status(&job.id, JobStatus::Failed, Some("directory_unavailable"))
                    .await;
            }
            let (tx, rx) = mpsc::channel(16);
            let store = self.store.clone();
            let id = job.id.clone();
            let feed = tokio::spawn(async move {
                let mut after = None;
                loop {
                    let paths = store
                        .unprocessed_source_paths(&id, after.as_deref(), 256)
                        .await?;
                    if paths.is_empty() {
                        return anyhow::Ok(());
                    }
                    after = paths.last().cloned();
                    for path in paths {
                        if tx.send(path).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            });
            (Some(rx), Some(feed))
        } else {
            (None, None)
        };
        let root = self.root.clone();
        let directory = job.directory.clone();
        let selection = job.selection.clone();
        let (tx, mut rx) = mpsc::channel(16);
        let worker = spawn_blocking(move || -> Result<()> {
            let visit = |entry| tx.blocking_send(entry).is_ok();
            if let Some(mut claimed) = claimed {
                while let Some(path) = claimed.blocking_recv() {
                    if !visit(Ok(path)) {
                        break;
                    }
                }
                return Ok(());
            }
            match selection {
                None => discovery::walk(&root, &directory, visit),
                Some(TagSelection::Paths { paths }) => {
                    for path in paths {
                        if !visit(Ok(path)) {
                            break;
                        }
                    }
                    Ok(())
                }
                Some(TagSelection::MissingTags { .. }) => {
                    anyhow::bail!("invalid duplicate scan selection")
                }
            }
        });
        let mut candidates = Vec::new();
        let mut inodes = HashSet::new();
        let mut evidence = HashMap::new();
        while let Some(entry) = rx.recv().await {
            super::super::queue::check_cancelled()?;
            let (path, discovered) = match entry {
                Ok(path) => (path, true),
                Err(path) => (path, false),
            };
            if !self.source_path_owned(job, &path).await? {
                continue;
            }
            let track = self.telemetry.track(&job.id, &path);
            track.start().await?;
            let _lease = self.queue.wait_reserve(&job.id, &path, &[&path]).await?;
            let mut result = if discovered {
                let root = self.root.clone();
                let name = path.clone();
                track.stage(crate::application::telemetry::Stage::Read,spawn_blocking(move || {
                    inspect(&root,&name,weak).map_err(|error| {
                        tracing::debug!(path=%name,%error,"could not inspect duplicate candidate");
                        if filesystem::is_symlink_entry(&root,&name) { "duplicate_link_skipped" } else { "read_failed" }
                    })
                })).await?
            } else {
                Err("discovery_failed")
            };
            if job.origin.is_some()
                && let Ok(scanned) = &result
                && self.current_claim(job, &path).await?.as_ref() != Some(&scanned.identity)
            {
                result = Err("source_file_changed");
            }
            let item = match result {
                Ok(scanned) if !inodes.insert(scanned.identity.inode_key()) => {
                    let mut item = JobItem::failed(path, "duplicate_link_skipped");
                    item.status = ItemStatus::Skipped;
                    item.actual_path.clear();
                    item
                }
                Ok(scanned) => {
                    let reason = (weak && !scanned.candidate.supports_weak_matching())
                        .then(|| "fingerprint_unavailable_for_file".to_owned());
                    let media = scanned.candidate.file.media.clone();
                    evidence.insert(path.clone(), scanned.evidence);
                    candidates.push(scanned.candidate);
                    JobItem {
                        path: path.clone(),
                        actual_path: path,
                        status: ItemStatus::Unchanged,
                        reason,
                        missing: vec![],
                        updated_fields: Vec::new(),
                        links: vec![],
                        media: Some(media),
                    }
                }
                Err(reason) => {
                    let mut failed = JobItem::failed(path, reason);
                    if reason == "duplicate_link_skipped" {
                        failed.status = ItemStatus::Skipped;
                        failed.actual_path.clear();
                    }
                    failed
                }
            };
            self.store.put_item(&job.id, &item).await?;
            track.finish().await?;
        }
        if let Some(feed) = feed {
            feed.await.context("joining duplicate claims")??;
        }
        if let Err(error) = worker.await.context("joining duplicate scan")? {
            tracing::warn!(job=%job.id,%error,"duplicate scan scope unavailable");
            return self
                .store
                .set_status(&job.id, JobStatus::Failed, Some("directory_unavailable"))
                .await;
        }
        let groups = spawn_blocking(move || -> Result<Vec<_>> {
            matching::groups(&candidates)
                .into_iter()
                .map(|group| {
                    let snapshots = group
                        .files
                        .iter()
                        .map(|f| {
                            evidence
                                .remove(&f.path)
                                .context("missing duplicate scan evidence")
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok((group, serde_json::to_string(&snapshots)?))
                })
                .collect()
        })
        .await??;
        self.store.publish_duplicate_groups(&job.id, &groups).await
    }
}
