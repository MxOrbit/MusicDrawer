use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::{
        Application,
        diagnostics::error_message,
        library_scan::{
            add_lyrics_diagnostics, lyrics_file_errors,
            scheduler::{ReadSchedule, ReadWork},
        },
        queue,
        relocation::verified_read,
        root_key,
        telemetry::{Stage, Track},
    },
    domain::{
        diagnostics::{FileError, FileErrorStage},
        duplicates::matching::{self, Candidate},
        inventory::{CachedMedia, FileVersion, InventoryObservation, ObservationChange, Publish},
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

const READ_STAGE: &str = "duplicates_scan";
const READ_AHEAD: usize = 4;
type Discovery = Result<String, discovery::WalkError>;

struct Scanned {
    identity: FileIdentity,
    metadata_read: bool,
    candidate: Candidate,
    evidence: Evidence,
    diagnostics: Vec<(FileErrorStage, anyhow::Error)>,
    analysis: Option<audio::ComparisonCache>,
}

fn inspect(
    root: &Path,
    path: &str,
    cached: Option<(&discovery::FileObservation, &CachedMedia)>,
    analysis: audio::AnalysisHint<'_>,
) -> Result<Scanned> {
    let read = audio::inspect_with_analysis(
        root,
        path,
        analysis.weak_tool.is_some(),
        cached,
        Some(analysis),
    )?;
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
        analysis: read.cached_analysis,
    })
}

enum CandidateIssue {
    Skipped(&'static str, Option<FileError>),
    Read(FileErrorStage, anyhow::Error),
}

type CandidateRead = Result<(Scanned, discovery::FileObservation), CandidateIssue>;

struct CandidateAttempt {
    path: String,
    before: Option<FileVersion>,
    result: CandidateRead,
}

struct PreparedRead {
    original: String,
    track: Track,
    directory_input: Option<filesystem::FileObservation>,
    attempt: CandidateAttempt,
}

struct DuplicateScan<'a> {
    app: &'a Application,
    job: &'a Job,
    key: &'a str,
    weak_tool: Option<&'a str>,
}

fn read_candidate(
    root: &Path,
    path: &str,
    expected: Option<FileIdentity>,
    cached: Option<&CachedMedia>,
    analysis: audio::AnalysisHint<'_>,
    directory_input: &mut Option<filesystem::FileObservation>,
) -> CandidateRead {
    let read = || -> Result<CandidateRead> {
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
                return Ok(Err(CandidateIssue::Skipped("source_file_changed", None)));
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
            let scanned = inspect(root, path, cached.map(|cached| (before, cached)), analysis)?;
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
            Err(CandidateIssue::Read(
                FileErrorStage::Verify,
                error.context(format!("verify duplicate candidate {path:?}")),
            ))
        } else if expected.is_none() && filesystem::is_symlink_entry(root, path) {
            Err(CandidateIssue::Skipped("duplicate_link_skipped", None))
        } else {
            Err(CandidateIssue::Read(
                FileErrorStage::Read,
                error.context(format!("inspect duplicate candidate {path:?}")),
            ))
        }
    })
}

impl CandidateAttempt {
    fn unresolved(path: &str, issue: CandidateIssue) -> Self {
        Self {
            path: path.to_owned(),
            before: None,
            result: Err(issue),
        }
    }
}

impl DuplicateScan<'_> {
    async fn saved_read_failure(&self, path: &str) -> Result<Option<JobItem>> {
        let failure = self
            .app
            .file_retry_failure(self.job, READ_STAGE, path)
            .await?;
        Ok(failure.map(|failure| {
            let stage = match failure.kind {
                task_engine::FailureKind::Retry(task_engine::RetryClass::FileChanged) => {
                    FileErrorStage::Verify
                }
                _ => FileErrorStage::Read,
            };
            JobItem::failed(path.to_owned(), "read_failed").with_file_error(stage, failure.detail)
        }))
    }

    async fn restore_candidate(
        &self,
        path: &str,
        input: &mut Option<filesystem::FileObservation>,
    ) -> Result<Option<JobItem>> {
        if let Some(item) = self.saved_read_failure(path).await? {
            return Ok(Some(item));
        }
        if self.job.selection.is_none() {
            *input = self
                .app
                .store
                .bound_file_observation(&self.job.id, path)
                .await?
                .flatten();
            if input.is_none() {
                return Ok(Some(
                    JobItem::failed(path.to_owned(), "read_failed").with_file_error(
                        FileErrorStage::Verify,
                        "The original duplicate candidate has no saved file observation".into(),
                    ),
                ));
            }
        }
        Ok(None)
    }

    async fn read(
        &self,
        original: &str,
        directory_input: &mut Option<filesystem::FileObservation>,
        track: &Track,
    ) -> Result<CandidateAttempt> {
        let _slot = self.app.queue.active_slot().await?;
        queue::check_cancelled()?;
        let resolved = if self.job.selection.is_some() {
            let issue = match self.app.resolve_job_path(self.job, original).await {
                Ok(Ok(input)) if contains_path(&self.job.directory, &input.path) => {
                    return self
                        .read_resolved(input.path, Some(input.identity), directory_input, track)
                        .await;
                }
                Ok(Ok(_)) => CandidateIssue::Skipped(
                    "source_file_changed",
                    Some(FileError {
                        stage: FileErrorStage::Verify,
                        message: "The file moved outside the duplicate scan scope".into(),
                    }),
                ),
                Ok(Err(error)) => CandidateIssue::Skipped("source_file_changed", Some(error)),
                Err(error)
                    if queue::is_retryable_file_read(&error)
                        || error.is::<discovery::ScanReadBusy>() =>
                {
                    CandidateIssue::Read(FileErrorStage::Verify, error)
                }
                Err(error)
                    if error
                        .downcast_ref::<queue::Deferred>()
                        .is_some_and(|deferred| deferred.reason == "file_busy") =>
                {
                    if self
                        .app
                        .store
                        .inventory_path_pending(self.key, original)
                        .await?
                    {
                        CandidateIssue::Skipped("file_busy", None)
                    } else {
                        CandidateIssue::Read(FileErrorStage::Verify, discovery::ScanReadBusy.into())
                    }
                }
                Err(error) => return Err(error),
            };
            return Ok(CandidateAttempt::unresolved(original, issue));
        } else {
            original.to_owned()
        };
        self.read_resolved(resolved, None, directory_input, track)
            .await
    }

    async fn read_resolved(
        &self,
        path: String,
        expected: Option<FileIdentity>,
        directory_input: &mut Option<filesystem::FileObservation>,
        track: &Track,
    ) -> Result<CandidateAttempt> {
        let input = self
            .app
            .store
            .inventory_read_for_comparison(self.key, &path)
            .await?;
        let result = if input.pending {
            Err(CandidateIssue::Skipped("file_busy", None))
        } else {
            let root = self.app.root.clone();
            let name = path.clone();
            let weak_tool = self.weak_tool.map(str::to_owned);
            let cached = input.media;
            let analysis = input.analysis;
            let mut pin = directory_input.take();
            let worker = spawn_blocking(move || {
                let read = read_candidate(
                    &root,
                    &name,
                    expected,
                    cached.as_ref(),
                    audio::AnalysisHint {
                        cached: analysis.as_ref(),
                        weak_tool: weak_tool.as_deref(),
                    },
                    &mut pin,
                );
                (read, pin)
            });
            let (read, pin) = queue::interruptible(track.stage(Stage::Read, worker)).await??;
            *directory_input = pin;
            read
        };
        Ok(CandidateAttempt {
            path,
            before: input.file,
            result,
        })
    }

    async fn read_discovered(
        &self,
        first: String,
        incoming: &mut mpsc::Receiver<Discovery>,
        schedule: &mut ReadSchedule<'_, Option<filesystem::FileObservation>>,
    ) -> Result<(VecDeque<PreparedRead>, Option<Discovery>)> {
        let mut paths = Vec::with_capacity(READ_AHEAD);
        paths.push(first);
        let mut following = None;
        while paths.len() < READ_AHEAD {
            match incoming.try_recv() {
                Ok(Ok(path)) => paths.push(path),
                event => {
                    following = event.ok();
                    break;
                }
            }
        }
        let mut readers = Vec::with_capacity(paths.len());
        let discovered: Vec<_> = paths.iter().map(String::as_str).collect();
        self.app
            .store
            .start_file_statistics_batch(
                &self.job.id,
                &discovered,
                crate::application::telemetry::now_ms(),
            )
            .await?;
        for path in paths {
            schedule.discovered();
            let track = self.app.telemetry.track(&self.job.id, &path);
            if let Some(input) = schedule.restore(&path, None) {
                readers.push((path, track, input));
            } else {
                track.begin_file_wait().await?;
            }
        }
        // Drain every reader before publishing. SQLite can have only one
        // connection, and keeper evidence retains the discovery order.
        let reads = stream::iter(readers)
            .map(|(original, track, mut directory_input)| async move {
                let attempt = self.read(&original, &mut directory_input, &track).await?;
                Ok::<_, anyhow::Error>(PreparedRead {
                    original,
                    track,
                    directory_input,
                    attempt,
                })
            })
            .buffered(READ_AHEAD)
            .try_collect()
            .await?;
        Ok((reads, following))
    }

    async fn verify_and_publish(
        &self,
        original: &str,
        path: &str,
        before: Option<FileVersion>,
        mut scanned: Scanned,
        observed: discovery::FileObservation,
    ) -> Result<Result<(Scanned, Option<String>), CandidateIssue>> {
        // Keep inventory publication atomic with respect to app writes.
        // The inventory CAS also detects concurrent read observations.
        let _slot = self.app.queue.active_slot().await?;
        let writer = queue::interruptible(self.app.mutation.lock()).await?;
        if self
            .app
            .store
            .inventory_path_pending(self.key, path)
            .await?
        {
            return Ok(Err(CandidateIssue::Skipped("file_busy", None)));
        }
        let root = self.app.root.clone();
        let name = path.to_owned();
        let identity = scanned.identity.clone();
        let check = queue::interruptible(spawn_blocking(move || {
            discovery::observe_file(&root, &name, &identity)
        }))
        .await??;
        let verification = match check {
            Ok(current) if current == observed => Ok(()),
            Ok(_) => Err(discovery::ReadChanged.into()),
            Err(error) => Err(error),
        };
        if let Err(error) = verification {
            return Ok(Err(CandidateIssue::Read(FileErrorStage::Verify, error)));
        }
        if !scanned.metadata_read {
            return Ok(Ok((scanned, None)));
        }
        queue::check_cancelled()?;
        let publish = self
            .app
            .store
            .observe_job_file(
                self.key,
                &self.job.id,
                original,
                &InventoryObservation {
                    path: path.to_owned(),
                    expected: before,
                    change: ObservationChange::Read {
                        identity: observed.identity.clone(),
                        version: observed.version.clone(),
                        media: scanned.candidate.file.media.clone(),
                    },
                },
            )
            .await?;
        drop(writer);
        match publish {
            Publish::Applied { file_id, .. } => {
                if let Some(id) = &file_id
                    && let Some(analysis) = scanned.analysis.take()
                    && let Err(error) = self
                        .app
                        .store
                        .save_duplicate_audio_analysis(self.key, id, &observed, &analysis)
                        .await
                {
                    tracing::warn!(%error, "could not save duplicate audio analysis");
                }
                scanned.candidate.file.file_id = file_id.clone();
                Ok(Ok((scanned, file_id)))
            }
            Publish::Stale => Ok(Err(CandidateIssue::Read(
                FileErrorStage::Verify,
                anyhow::Error::new(discovery::ReadChanged)
                    .context("inventory changed before duplicate scan publication"),
            ))),
        }
    }
}

fn skipped_candidate(path: String, reason: &str, detail: Option<FileError>) -> JobItem {
    let mut item = JobItem::failed(path, reason);
    item.status = ItemStatus::Skipped;
    item.actual_path.clear();
    if let Some(detail) = detail {
        item = item.with_file_error(detail.stage, detail.message);
    }
    item
}

impl Application {
    pub(in crate::application) async fn find_duplicates(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let requested = job.duplicates.as_ref().is_some_and(|o| o.include_weak);
        let (weak_tool, unavailable) = if requested {
            match spawn_blocking(audio::check_weak_availability).await? {
                Ok(tool) => (Some(tool), None),
                Err(error) => {
                    let detail = error_message(&error);
                    tracing::warn!(job=%job.id, %detail, "fingerprinting unavailable, comparing exact audio only");
                    (None, Some(detail))
                }
            }
        } else {
            (None, None)
        };
        // A restarted comparison rebuilds its groups from fresh reads.
        // The file scheduler separately restores persisted waits.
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
        let root = self.root.clone();
        let directory = job.directory.clone();
        let selection = job.selection.clone();
        let (tx, mut rx) = mpsc::channel(16);
        let worker = spawn_blocking(move || -> Result<()> {
            let visit = |entry| tx.blocking_send(entry).is_ok();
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
            .map(|TagSelection::Paths { paths }| paths.len() as i64);
        let scan = DuplicateScan {
            app: self,
            job,
            key: &key,
            weak_tool: weak_tool.as_deref(),
        };
        let saved = self.file_waits(job, READ_STAGE).await?;
        let mut schedule = ReadSchedule::new(saved, &self.telemetry, &job.id, total);
        let mut prefetched = VecDeque::new();
        let mut following = None;
        loop {
            let (read, deferred) = if let Some(read) = prefetched.pop_front() {
                (read, false)
            } else {
                let work = match following.take() {
                    Some(entry) => ReadWork::Discovered(entry),
                    None => match schedule.next(&mut rx).await? {
                        Some(work) => work,
                        None => break,
                    },
                };
                match work {
                    ReadWork::Discovered(Ok(path)) => {
                        (prefetched, following) =
                            scan.read_discovered(path, &mut rx, &mut schedule).await?;
                        continue;
                    }
                    ReadWork::Discovered(Err(error)) => {
                        let track = self.telemetry.track(&job.id, &error.path);
                        track.start().await?;
                        if schedule.restore(&error.path, None).is_none() {
                            // The original audio already had a scheduled read. Probe it
                            // again when due even if this walk could not open it.
                            schedule.discovered();
                            track.begin_file_wait().await?;
                            continue;
                        }
                        let item = if self.store.inventory_path_pending(&key, &error.path).await? {
                            skipped_candidate(error.path.clone(), "file_busy", None)
                        } else {
                            tracing::warn!(job = %job.id, path = %error.path, detail = %error.detail, "could not discover duplicate candidate");
                            JobItem::failed(error.path.clone(), "discovery_failed")
                                .with_file_error(FileErrorStage::Discover, error.detail)
                        };
                        queue::check_cancelled()?;
                        self.put_observed_item(&job.id, &error.path, None, item)
                            .await?;
                        track.finish().await?;
                        continue;
                    }
                    ReadWork::Ready {
                        path,
                        mut input,
                        restored,
                    } => {
                        let track = self.telemetry.track(&job.id, &path);
                        if restored
                            && let Some(item) = scan.restore_candidate(&path, &mut input).await?
                        {
                            queue::check_cancelled()?;
                            self.put_observed_item(&job.id, &path, None, item).await?;
                            track.finish().await?;
                            schedule.processed();
                            continue;
                        }
                        let attempt = scan.read(&path, &mut input, &track).await?;
                        (
                            PreparedRead {
                                original: path,
                                track,
                                directory_input: input,
                                attempt,
                            },
                            true,
                        )
                    }
                }
            };
            let PreparedRead {
                original,
                track,
                mut directory_input,
                attempt,
            } = read;
            let CandidateAttempt {
                path,
                before,
                result,
            } = attempt;
            let result = match result {
                Ok((scanned, observed)) => {
                    scan.verify_and_publish(&original, &path, before.clone(), scanned, observed)
                        .await?
                }
                Err(issue) => Err(issue),
            };
            let (item, file_id, unreadable) = match result {
                Ok((scanned, file_id)) if !inodes.insert(scanned.identity.inode_key()) => (
                    skipped_candidate(path, "duplicate_link_skipped", None),
                    file_id,
                    false,
                ),
                Ok((mut scanned, file_id)) => {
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
                    (item, file_id, false)
                }
                Err(CandidateIssue::Skipped(reason, diagnostic)) => {
                    if let Some(error) = &diagnostic {
                        tracing::warn!(job = %job.id, %path, stage = ?error.stage, detail = %error.message, "could not inspect duplicate candidate");
                    }
                    (skipped_candidate(path, reason, diagnostic), None, false)
                }
                Err(CandidateIssue::Read(stage, error)) => {
                    let busy = error.is::<discovery::ScanReadBusy>();
                    let retryable = busy || queue::is_retryable_file_read(&error);
                    if retryable
                        && job.selection.is_none()
                        && !deferred
                        && let Some(pin) = &directory_input
                    {
                        // Persist the observed file before the wait becomes recoverable.
                        queue::check_cancelled()?;
                        directory_input = self
                            .store
                            .bind_file_observation(&job.id, &original, pin)
                            .await?;
                    }
                    let due = if retryable && (job.selection.is_some() || directory_input.is_some())
                    {
                        if busy {
                            track.begin_file_wait().await?;
                        }
                        self.file_retry(job, READ_STAGE, &original, &error).await?
                    } else {
                        None
                    };
                    if let Some(due) = due {
                        if !busy {
                            track.begin_file_wait().await?;
                        }
                        schedule.defer(original, due, directory_input);
                        continue;
                    }
                    let detail = error_message(&error);
                    tracing::warn!(job = %job.id, %path, ?stage, %detail, "could not inspect duplicate candidate");
                    if busy {
                        let file_id = self.retryable_read_id(&path, before.as_ref()).await?;
                        let diagnostic = FileError {
                            stage,
                            message: detail,
                        };
                        (
                            skipped_candidate(path, "file_busy_timeout", Some(diagnostic)),
                            file_id,
                            false,
                        )
                    } else {
                        let item =
                            JobItem::failed(path, "read_failed").with_file_error(stage, detail);
                        (item, None, !error.is::<discovery::ReadChanged>())
                    }
                }
            };
            queue::check_cancelled()?;
            if unreadable {
                self.record_unreadable_input(&job.id, &original, before, item)
                    .await?;
            } else {
                self.put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await?;
            }
            track.finish().await?;
            schedule.processed();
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
        for path in schedule.into_undiscovered() {
            queue::check_cancelled()?;
            let item = scan.saved_read_failure(&path).await?.unwrap_or_else(|| {
                skipped_candidate(
                    path.clone(),
                    "source_file_changed",
                    Some(FileError {
                        stage: FileErrorStage::Verify,
                        message:
                            "The resumed scan could not rediscover the saved duplicate candidate"
                                .into(),
                    }),
                )
            });
            queue::check_cancelled()?;
            self.put_observed_item(&job.id, &path, None, item).await?;
        }
        // Keep saved candidates pinned until group publication commits. A
        // restart before that commit reconstructs the comparison results.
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
