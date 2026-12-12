use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::{
        Application, diagnostics::error_message, queue, relocation::verified_read, root_key,
    },
    domain::{
        diagnostics::{FileError, FileErrorStage},
        duplicates::matching::{self, Candidate},
        inventory::{CachedMedia, Publish},
        jobs::{ItemStatus, Job, JobItem, TagSelection},
        sources::contains_path,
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

const READ_ATTEMPTS: usize = 3;

struct Scanned {
    identity: FileIdentity,
    metadata_read: bool,
    candidate: Candidate,
    evidence: Evidence,
    diagnostics: Vec<(FileErrorStage, anyhow::Error)>,
}

fn inspect(
    root: &Path,
    path: &str,
    weak: bool,
    cached: Option<(&discovery::FileObservation, &CachedMedia)>,
) -> Result<Scanned> {
    let read = audio::inspect_cached(root, path, weak, cached)?;
    let evidence = duplicate_delete::capture(root, path, &read.identity, &read.bytes)
        .context("collect duplicate deletion evidence")?
        .ok_or(discovery::ReadChanged)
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
        diagnostics: read.diagnostics,
    })
}

type CandidateRead =
    Result<(Scanned, discovery::FileObservation), (&'static str, Option<(FileErrorStage, String)>)>;

fn read_candidate(
    root: &Path,
    path: &str,
    weak: bool,
    expected: Option<FileIdentity>,
    cached: Option<&CachedMedia>,
    directory_input: &mut Option<filesystem::FileObservation>,
) -> CandidateRead {
    let mut read = || -> Result<CandidateRead> {
        let actual = filesystem::observe_identity(root, path)
            .map_err(|error| {
                if expected.is_some() && filesystem::denied_path(&error) {
                    error.context(discovery::ReadChanged)
                } else {
                    error
                }
            })
            .context("verify candidate identity before duplicate scan")?;
        if let Some(expected) = &expected {
            if *expected != actual.identity {
                return Err(discovery::ReadChanged.into());
            }
        } else if let Some(first) = directory_input {
            if !first.identity.same_file(&actual.identity)
                || first.birth != actual.birth
                || (first.birth.is_none() && first.identity != actual.identity)
            {
                return Ok(Err(("source_file_changed", None)));
            }
        } else {
            *directory_input = Some(actual.clone());
        }
        let result = verified_read(root, path, &actual.identity, |before| {
            let scanned = inspect(root, path, weak, cached.map(|cached| (before, cached)))?;
            if actual.identity != scanned.identity {
                return Err(discovery::ReadChanged.into());
            }
            Ok(scanned)
        })?;
        Ok(Ok(result))
    };
    read().unwrap_or_else(|error| {
        if error.is::<discovery::ReadChanged>() || error.is::<discovery::ScanReadBusy>() {
            let error = error.context(format!("verify duplicate candidate {path:?}"));
            Err((
                "file_busy",
                Some((FileErrorStage::Verify, error_message(&error))),
            ))
        } else if expected.is_none() && filesystem::is_symlink_entry(root, path) {
            Err(("duplicate_link_skipped", None))
        } else {
            let error = error.context(format!("inspect duplicate candidate {path:?}"));
            Err((
                "read_failed",
                Some((FileErrorStage::Read, error_message(&error))),
            ))
        }
    })
}

impl Application {
    pub(in crate::application) async fn find_duplicates(&self, job: &Job) -> Result<()> {
        let weak = job.duplicates.as_ref().is_some_and(|o| o.include_weak);
        if weak && let Err(error) = spawn_blocking(audio::check_weak_availability).await? {
            return self
                .fail_duplicate_scan(
                    job,
                    "fingerprint_unavailable",
                    FileErrorStage::Fingerprint,
                    error,
                )
                .await;
        }
        // Comparison groups become visible together on commit. The queue does
        // not resume an interrupted comparison pass.
        self.store.reset_duplicate_scan(&job.id).await?;
        let key = match root_key(&self.root) {
            Ok(key) => key,
            Err(error) => {
                return self
                    .fail_duplicate_scan(
                        job,
                        "directory_unavailable",
                        FileErrorStage::Discover,
                        error.context("inspect music root"),
                    )
                    .await;
            }
        };
        let (claimed, feed) = if job.origin.is_some() {
            if let Err(error) = self.capture_source_versions(job).await? {
                return self
                    .fail_duplicate_scan(
                        job,
                        "directory_unavailable",
                        FileErrorStage::Discover,
                        error,
                    )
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
        while let Some(entry) = queue::interruptible(rx.recv()).await? {
            let (original, walk_error) = match entry {
                Ok(path) => (path, None),
                Err(error) => (error.path, Some(error.detail)),
            };
            if !self.source_path_owned(job, &original).await? {
                continue;
            }
            let track = self.telemetry.track(&job.id, &original);
            track.start().await?;
            let scoped = job.selection.is_some() || job.origin.is_some();
            let mut attempt = 0;
            let mut directory_input: Option<filesystem::FileObservation> = None;
            let (path, before, result, file_id, _lease) = loop {
                attempt += 1;
                queue::check_cancelled()?;
                let (resolved, selection_error) = if scoped && walk_error.is_none() {
                    match self.resolve_job_path(job, &original).await? {
                        Ok(input)
                            if contains_path(&job.directory, &input.path)
                                && self.source_path_owned(job, &input.path).await? =>
                        {
                            (Some(input), None)
                        }
                        Ok(_) => (
                            None,
                            Some((
                                FileErrorStage::Verify,
                                "The file moved outside the duplicate scan scope".into(),
                            )),
                        ),
                        Err(error) => (None, Some((error.stage, error.message))),
                    }
                } else {
                    (None, None)
                };
                let path = resolved
                    .as_ref()
                    .map_or_else(|| original.clone(), |input| input.path.clone());
                let lease = self
                    .queue
                    .wait_reserve(&job.id, &original, &[&original, &path])
                    .await?;
                let (before, cached) = self.store.inventory_read(&key, &path).await?;
                let mut result = if let Some(detail) = &walk_error {
                    Err((
                        "discovery_failed",
                        Some((FileErrorStage::Discover, detail.clone())),
                    ))
                } else if scoped && resolved.is_none() {
                    Err(("source_file_changed", selection_error))
                } else {
                    let root = self.root.clone();
                    let name = path.clone();
                    let worker = spawn_blocking(move || {
                        let result = read_candidate(
                            &root,
                            &name,
                            weak,
                            resolved.map(|input| input.identity),
                            cached.as_ref(),
                            &mut directory_input,
                        );
                        (result, directory_input)
                    });
                    let (result, input) = queue::interruptible(
                        track.stage(crate::application::telemetry::Stage::Read, worker),
                    )
                    .await??;
                    directory_input = input;
                    result
                };
                queue::check_cancelled()?;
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
                        Publish::Stale => result = Err(("file_busy", None)),
                    }
                }
                if matches!(result, Err(("file_busy", _))) && attempt < READ_ATTEMPTS {
                    drop(lease);
                    queue::interruptible(tokio::time::sleep(Duration::from_millis(25))).await?;
                    continue;
                }
                break (path, before, result, file_id, lease);
            };
            let item = match result {
                Ok((scanned, _)) if !inodes.insert(scanned.identity.inode_key()) => {
                    let mut item = JobItem::failed(path, "duplicate_link_skipped");
                    item.status = ItemStatus::Skipped;
                    item.actual_path.clear();
                    item
                }
                Ok((mut scanned, _)) => {
                    let weak_diagnostic = if weak {
                        scanned.candidate.weak_diagnostic()
                    } else {
                        None
                    };
                    if let Some(detail) = weak_diagnostic
                        && scanned.candidate.fingerprint.is_some()
                    {
                        scanned
                            .diagnostics
                            .push((FileErrorStage::Fingerprint, anyhow::anyhow!(detail)));
                    }
                    let reason =
                        weak_diagnostic.map(|_| "fingerprint_unavailable_for_file".to_owned());
                    let media = scanned.candidate.file.media.clone();
                    evidence.insert(path.clone(), scanned.evidence);
                    candidates.push(scanned.candidate);
                    let mut item = JobItem {
                        path: path.clone(),
                        actual_path: path,
                        status: ItemStatus::Unchanged,
                        reason,
                        missing: vec![],
                        updated_fields: Vec::new(),
                        links: vec![],
                        media: Some(media),
                        details: None,
                    };
                    for (stage, error) in scanned.diagnostics {
                        let error =
                            error.context(format!("inspect duplicate candidate {:?}", item.path));
                        let detail = error_message(&error);
                        tracing::warn!(job = %job.id, path = %item.path, ?stage, %detail, "duplicate scan evidence unavailable");
                        item = item.with_file_error(stage, detail);
                    }
                    item
                }
                Err((reason, detail)) => {
                    if let Some((stage, detail)) = &detail {
                        tracing::warn!(job = %job.id, %path, ?stage, %detail, "could not inspect duplicate candidate");
                    }
                    let mut failed = JobItem::failed(path, reason);
                    if matches!(
                        reason,
                        "duplicate_link_skipped" | "source_file_changed" | "file_busy"
                    ) {
                        failed.status = ItemStatus::Skipped;
                        failed.actual_path.clear();
                    }
                    match detail {
                        Some((stage, detail)) => failed.with_file_error(stage, detail),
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
            return self
                .fail_duplicate_scan(
                    job,
                    "directory_unavailable",
                    FileErrorStage::Discover,
                    error,
                )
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
        queue::check_cancelled()?;
        self.store.publish_duplicate_groups(&job.id, &groups).await
    }

    async fn fail_duplicate_scan(
        &self,
        job: &Job,
        reason: &str,
        stage: FileErrorStage,
        error: anyhow::Error,
    ) -> Result<()> {
        let operation = match stage {
            FileErrorStage::Fingerprint => "check fpcalc for duplicate scan",
            _ => "enumerate duplicate scan scope",
        };
        let scope = if job.directory.is_empty() {
            "."
        } else {
            &job.directory
        };
        let message = error_message(&error.context(format!("{operation} in {scope:?}")));
        tracing::warn!(job=%job.id, directory=%job.directory, ?stage, %message, "duplicate scan failed");
        self.store
            .fail_job(&job.id, reason, &FileError { stage, message })
            .await
    }
}
