use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::{
        Application,
        diagnostics::error_message,
        library_scan::{ReadWaits, ReadWork, add_lyrics_diagnostics, lyrics_file_errors},
        queue,
        relocation::verified_read,
        root_key,
    },
    domain::{
        diagnostics::{FileError, FileErrorStage},
        duplicates::matching::{self, Candidate},
        inventory::{CachedMedia, InventoryObservation, ObservationChange, Publish},
        jobs::{ItemStatus, Job, JobItem, JobPhase, TagSelection},
        sources::contains_path,
    },
    infrastructure::{
        audio::duplicates as audio,
        discovery,
        filesystem::{
            self, FileIdentity,
            activity::{GuardResult, try_guard},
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
        let guard = match try_guard(root, path, Some(&actual.identity))? {
            GuardResult::Ready(guard) => guard,
            GuardResult::Busy => return Err(discovery::ScanReadBusy.into()),
            GuardResult::Changed => return Err(discovery::ReadChanged.into()),
        };
        let result = verified_read(root, path, &actual.identity, |before| {
            let scanned = inspect(root, path, weak, cached.map(|cached| (before, cached)))?;
            if actual.identity != scanned.identity {
                return Err(discovery::ReadChanged.into());
            }
            Ok(scanned)
        })?;
        anyhow::ensure!(guard.recheck()?, discovery::ReadChanged);
        Ok(Ok(result))
    };
    read().unwrap_or_else(|error| {
        if error.is::<discovery::ReadChanged>() || error.is::<discovery::ScanReadBusy>() {
            let error = error.context(format!("verify duplicate candidate {path:?}"));
            Err((
                "external_busy",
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
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let requested = job.duplicates.as_ref().is_some_and(|o| o.include_weak);
        let unavailable = if requested {
            spawn_blocking(audio::check_weak_availability).await?.err().map(|error| {
                let detail = error_message(&error);
                tracing::warn!(job=%job.id, %detail, "fingerprinting unavailable, comparing exact audio only");
                detail
            })
        } else {
            None
        };
        let weak = requested && unavailable.is_none();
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
        let total = job
            .selection
            .as_ref()
            .filter(|_| job.origin.is_none())
            .map(|TagSelection::Paths { paths }| paths.len() as i64);
        let mut waits = ReadWaits::new(
            self.queue.file_busy_timeout,
            &self.telemetry,
            &job.id,
            total,
        );
        while let Some(work) = waits.next(&mut rx).await? {
            let (original, walk_error, mut since, mut directory_input) = match work {
                ReadWork::New(Ok(path)) => {
                    waits.discovered();
                    (path, None, None, None)
                }
                ReadWork::New(Err(error)) => (error.path, Some(error.detail), None, None),
                ReadWork::Retry(since, (path, identity)) => (path, None, Some(since), identity),
            };
            let _slot = self.queue.active_slot().await?;
            let track = self.telemetry.track(&job.id, &original);
            if !self.source_path_owned(job, &original).await? {
                if since.is_some() {
                    track.finish().await?;
                }
                if walk_error.is_none() {
                    waits.processed();
                }
                continue;
            }
            if since.is_none() {
                track.start().await?;
            }
            let scoped = job.selection.is_some() || job.origin.is_some();
            let mut attempt = 0;
            let (path, before, mut result, mut file_id) = loop {
                attempt += 1;
                queue::check_cancelled()?;
                let (resolved, selection_error) = if scoped && walk_error.is_none() {
                    match self.resolve_job_path(job, &original).await {
                        Ok(Ok(input))
                            if contains_path(&job.directory, &input.path)
                                && self.source_path_owned(job, &input.path).await? =>
                        {
                            (Some(input), None)
                        }
                        Ok(Ok(_)) => (
                            None,
                            Some((
                                FileErrorStage::Verify,
                                "The file moved outside the duplicate scan scope".into(),
                            )),
                        ),
                        Ok(Err(error)) => (None, Some((error.stage, error.message))),
                        Err(error)
                            if error
                                .downcast_ref::<queue::Deferred>()
                                .is_some_and(|deferred| deferred.reason == "file_busy") =>
                        {
                            // Source resolution can see a lock before it has
                            // verified which file the claim still names.
                            let reason =
                                if self.store.inventory_path_pending(&key, &original).await? {
                                    "file_busy"
                                } else {
                                    "external_busy"
                                };
                            break (original.clone(), None, Err((reason, None)), None);
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    (None, None)
                };
                let path = resolved
                    .as_ref()
                    .map_or_else(|| original.clone(), |input| input.path.clone());
                let (before, cached) = self.store.inventory_read(&key, &path).await?;
                let mut result = if self.store.inventory_path_pending(&key, &path).await? {
                    Err(("file_busy", None))
                } else if let Some(detail) = &walk_error {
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
                if let Ok((scanned, observed)) = &mut result {
                    // Keep inventory publication atomic with respect to app writes.
                    // A concurrent read can still win the inventory CAS.
                    let _writer = queue::interruptible(self.mutation.lock()).await?;
                    if self.store.inventory_path_pending(&key, &path).await? {
                        result = Err(("file_busy", None));
                    } else {
                        let root = self.root.clone();
                        let name = path.clone();
                        let identity = scanned.identity.clone();
                        let check = queue::interruptible(spawn_blocking(move || {
                            discovery::observe_file(&root, &name, &identity)
                        }))
                        .await??;
                        match check {
                            Ok(current) if current == *observed => {
                                if scanned.metadata_read {
                                    queue::check_cancelled()?;
                                    let publish = self
                                        .store
                                        .observe_job_file(
                                            &key,
                                            &job.id,
                                            &original,
                                            &InventoryObservation {
                                                path: path.clone(),
                                                expected: before.clone(),
                                                change: ObservationChange::Read {
                                                    identity: observed.identity.clone(),
                                                    version: observed.version.clone(),
                                                    media: scanned.candidate.file.media.clone(),
                                                },
                                            },
                                        )
                                        .await?;
                                    match publish {
                                        Publish::Applied { file_id: id, .. } => {
                                            scanned.candidate.file.file_id = id.clone();
                                            file_id = id;
                                        }
                                        Publish::Stale if attempt < READ_ATTEMPTS => {
                                            if since.take().is_some() {
                                                track.end_file_wait().await?;
                                            }
                                            continue;
                                        }
                                        Publish::Stale => result = Err(("file_busy", None)),
                                    }
                                }
                            }
                            Ok(_) => result = Err(("external_busy", None)),
                            Err(error) if error.is::<discovery::ReadChanged>() => {
                                result = Err(("external_busy", None));
                            }
                            Err(error) => {
                                result = Err((
                                    "read_failed",
                                    Some((FileErrorStage::Verify, error_message(&error))),
                                ));
                            }
                        }
                    }
                }
                break (path, before, result, file_id);
            };
            if let Err(("external_busy", diagnostic)) = &mut result {
                queue::check_cancelled()?;
                if waits
                    .park(&track, since, (original.clone(), directory_input))
                    .await?
                {
                    continue;
                }
                file_id = self.retryable_read_id(&path, before.as_ref()).await?;
                result = Err(("file_busy_timeout", diagnostic.take()));
            }
            let item = match result {
                Ok((scanned, _)) if !inodes.insert(scanned.identity.inode_key()) => {
                    let mut item = JobItem::failed(path, "duplicate_link_skipped");
                    item.status = ItemStatus::Skipped;
                    item.actual_path.clear();
                    item
                }
                Ok((mut scanned, _)) => {
                    let weak_diagnostic = if requested {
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
                    let lyrics_errors = lyrics_file_errors(&path, &media);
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
                    if let Some(detail) = &unavailable {
                        item = item.with_file_error(FileErrorStage::Fingerprint, detail.clone());
                    }
                    for (stage, error) in scanned.diagnostics {
                        let error =
                            error.context(format!("inspect duplicate candidate {:?}", item.path));
                        let detail = error_message(&error);
                        tracing::warn!(job = %job.id, path = %item.path, ?stage, %detail, "duplicate scan evidence unavailable");
                        item = item.with_file_error(stage, detail);
                    }
                    add_lyrics_diagnostics(&mut item, lyrics_errors);
                    item
                }
                Err((reason, detail)) => {
                    if let Some((stage, detail)) = &detail {
                        tracing::warn!(job = %job.id, %path, ?stage, %detail, "could not inspect duplicate candidate");
                    }
                    let mut failed = JobItem::failed(path, reason);
                    if matches!(
                        reason,
                        "duplicate_link_skipped"
                            | "source_file_changed"
                            | "file_busy"
                            | "file_busy_timeout"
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
            if walk_error.is_none() {
                waits.processed();
            }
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
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::ComputingScope, None, None);
        let _slot = self.queue.active_slot().await?;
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
        self.telemetry
            .set_progress(&job.id, JobPhase::Finalizing, None, None);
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
