use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::{Application, diagnostics::error_message, relocation::verified_read, root_key},
    domain::{
        diagnostics::FileErrorStage,
        duplicates::matching::{self, Candidate},
        inventory::Publish,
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
    metadata_read: bool,
    candidate: Candidate,
    evidence: Evidence,
}

fn inspect(root: &Path, path: &str, weak: bool) -> Result<Scanned> {
    let read = audio::inspect(root, path, weak)?;
    let evidence = duplicate_delete::capture(root, path, &read.identity, &read.bytes)?
        .context("audio changed while collecting deletion evidence")?;
    Ok(Scanned {
        identity: read.identity,
        metadata_read: read.metadata_read,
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
        // Comparison groups become visible together on commit. The queue does
        // not resume an interrupted comparison pass.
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
            }
        });
        let mut candidates = Vec::new();
        let mut inodes = HashSet::new();
        let mut evidence = HashMap::new();
        let key = root_key(&self.root)?;
        while let Some(entry) = rx.recv().await {
            super::super::queue::check_cancelled()?;
            let (original, discovered) = match entry {
                Ok(path) => (path, true),
                Err(path) => (path, false),
            };
            if !self.source_path_owned(job, &original).await? {
                continue;
            }
            let track = self.telemetry.track(&job.id, &original);
            track.start().await?;
            let explicit = job.selection.is_some();
            let resolved = if explicit && discovered {
                self.resolve_job_path(job, &original).await?
            } else {
                None
            };
            let path = resolved
                .as_ref()
                .map_or_else(|| original.clone(), |input| input.path.clone());
            let _lease = self
                .queue
                .wait_reserve(&job.id, &original, &[&original, &path])
                .await?;
            let before = self.store.inventory_path(&key, &path).await?;
            let mut result = if !discovered {
                Err(("discovery_failed", None))
            } else if explicit && resolved.is_none() {
                Err(("source_file_changed", None))
            } else {
                let root = self.root.clone();
                let name = path.clone();
                track
                    .stage(
                        crate::application::telemetry::Stage::Read,
                        spawn_blocking(move || {
                            let read = || -> Result<_> {
                                let actual = filesystem::observe_identity(&root, &name)?;
                                if resolved
                                    .as_ref()
                                    .is_some_and(|input| input.identity != actual.identity)
                                {
                                    return Ok(Err(("source_file_changed", None)));
                                }
                                let (scanned, observed) =
                                    verified_read(&root, &name, &actual.identity, || {
                                        inspect(&root, &name, weak)
                                    })?;
                                if actual.identity != scanned.identity {
                                    return Ok(Err(("source_file_changed", None)));
                                }
                                Ok(Ok((scanned, observed)))
                            };
                            read().unwrap_or_else(|error| {
                                if filesystem::is_symlink_entry(&root, &name) {
                                    Err(("duplicate_link_skipped", None))
                                } else {
                                    Err(("read_failed", Some(error_message(&error))))
                                }
                            })
                        }),
                    )
                    .await?
            };
            if job.origin.is_some()
                && let Ok((scanned, _)) = &result
                && self.current_claim(job, &original).await?.as_ref() != Some(&scanned.identity)
            {
                result = Err(("source_file_changed", None));
            }
            let mut file_id = None;
            if let Ok((scanned, observed)) = &mut result
                && scanned.metadata_read
            {
                match self
                    .register_file_read(
                        &job.id,
                        &original,
                        &path,
                        before.clone(),
                        observed.clone(),
                        scanned.candidate.file.media.clone(),
                    )
                    .await?
                {
                    Publish::Applied { file_id: id, .. } => {
                        scanned.candidate.file.file_id = id.clone();
                        file_id = id;
                    }
                    Publish::Stale => result = Err(("source_file_changed", None)),
                }
            }
            let item = match result {
                Ok((scanned, _)) if !inodes.insert(scanned.identity.inode_key()) => {
                    let mut item = JobItem::failed(path, "duplicate_link_skipped");
                    item.status = ItemStatus::Skipped;
                    item.actual_path.clear();
                    item
                }
                Ok((scanned, _)) => {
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
                        details: None,
                    }
                }
                Err((reason, detail)) => {
                    if let Some(detail) = &detail {
                        tracing::warn!(job = %job.id, %path, %detail, "could not read duplicate candidate");
                    }
                    let mut failed = JobItem::failed(path, reason);
                    if matches!(reason, "duplicate_link_skipped" | "source_file_changed") {
                        failed.status = ItemStatus::Skipped;
                        failed.actual_path.clear();
                    }
                    match detail {
                        Some(detail) => failed.with_file_error(FileErrorStage::Read, detail),
                        None => failed,
                    }
                }
            };
            if item.reason.as_deref() == Some("read_failed") {
                self.record_unreadable_input(&job.id, &original, before, item)
                    .await?;
            } else {
                self.put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await?;
            }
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
