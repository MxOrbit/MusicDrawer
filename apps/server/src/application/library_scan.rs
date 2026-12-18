use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result};
use futures_util::{FutureExt, StreamExt, TryStreamExt, stream};
use tokio::{sync::mpsc, task::spawn_blocking};

use super::{
    Application,
    diagnostics::error_message,
    queue::{RecoveryConflict, check_cancelled, interruptible, is_retryable_file_read},
    root_key,
    telemetry::{Stage, Track},
};
use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::{
            CachedMedia, FileScanResult, FileVersion, InventoryInput, InventoryObservation,
            ObservationChange, Publish,
        },
        jobs::{ItemStatus, Job, JobItem, JobPhase},
        media::Media,
        sources::FileScope,
    },
    infrastructure::{
        audio::is_music,
        discovery::{
            Absence, AudioStamp, DirectoryStamp, FileObservation, ReadChanged, ScanEvent, ScanPath,
            ScanReadBusy, ScanRoot, in_scope, valid_segment,
        },
        filesystem::links,
        storage::ManagedLink,
    },
};

pub(super) mod scheduler;

use scheduler::{ReadSchedule, ReadWork};

const PAGE_SIZE: u32 = 128;
const READ_STAGE: &str = "library_scan";
const DIRECT_SCAN_ATTEMPTS: usize = 3;
const READ_AHEAD: usize = 4;

fn stale_managed_link(root: &Path, row: &ManagedLink) -> Result<bool> {
    let Some(receipt) = row.proven_receipt() else {
        return Ok(true);
    };
    Ok(!links::owns_alias(root, &receipt)? || !links::owns_target(root, &receipt)?)
}

pub(super) const LYRICS_UNVERIFIED: &str = "lyrics_unverified";

pub(super) fn lyrics_file_errors(path: &str, media: &Media) -> Vec<FileError> {
    if !media.lyrics_unknown {
        return Vec::new();
    }
    vec![FileError {
        stage: FileErrorStage::Read,
        message: media.sidecar_issue().map_or_else(
            || format!("Could not verify lyrics for {path:?}: malformed or unsupported lyric data"),
            str::to_owned,
        ),
    }]
}

pub(super) fn add_lyrics_diagnostics(item: &mut JobItem, errors: Vec<FileError>) {
    if !errors.is_empty() {
        item.reason.get_or_insert_with(|| LYRICS_UNVERIFIED.into());
        let file_errors = &mut item.details.get_or_insert_with(Box::default).file_errors;
        for error in errors {
            if !file_errors.contains(&error) {
                file_errors.push(error);
            }
        }
    }
}

struct Scan<'a> {
    app: &'a Application,
    job: &'a Job,
    key: &'a str,
    root: Arc<ScanRoot>,
    exclusions: Vec<String>,
    ignores: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    recovery: Arc<Vec<(RecoveryConflict, crate::domain::admission::Scope)>>,
}

#[derive(Default)]
struct Coverage {
    directories: HashMap<String, DirectoryStamp>,
    missing: HashMap<String, Absence>,
    blocked: HashSet<String>,
    observed: HashSet<String>,
}

struct MoveEvidence {
    source: String,
    prior: FileVersion,
    proof: MoveSource,
}

#[derive(PartialEq, Eq)]
enum MoveSource {
    Missing(Absence),
    Reoccupied(AudioStamp),
}

impl MoveSource {
    fn inspect(root: &ScanRoot, path: &str, destination: &AudioStamp) -> Result<Option<Self>> {
        Ok(match root.exact(path)? {
            ScanPath::Missing(proof) => Some(Self::Missing(proof)),
            ScanPath::Audio(current) if current.different_inode(destination) => {
                Some(Self::Reoccupied(current))
            }
            _ => None,
        })
    }
}

enum FileRead {
    Read(AudioStamp, Box<Media>, FileObservation),
    Failed(Option<AudioStamp>, anyhow::Error),
}

enum ProbedRead {
    Read(FileRead),
    Replacement(AudioStamp),
}

struct FileProbe {
    expected: Option<FileVersion>,
    read: Option<ProbedRead>,
}

enum FileProgress {
    Done,
    Busy,
    Held,
    Moved(String),
    Waiting(i64),
    Unverified(anyhow::Error),
}

#[derive(Debug)]
pub(crate) enum FileScanError {
    Invalid,
    Unavailable,
    Busy,
    Changed,
}

impl std::fmt::Display for FileScanError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Invalid => "invalid music file path",
            Self::Unavailable => "music file unavailable",
            Self::Busy => "music file in use",
            Self::Changed => "music file changed during scan",
        })
    }
}

impl std::error::Error for FileScanError {}

enum FileScanRead {
    Audio(AudioStamp, Option<(Box<Media>, FileObservation)>),
    Missing(Absence),
}

impl FileScanRead {
    fn read(root: &ScanRoot, path: &str) -> Result<Self> {
        let found = root.exact(path).map_err(|error| {
            tracing::debug!(?path, stage = "discover", detail = %error_message(&error), "could not inspect file for scan");
            FileScanError::Unavailable
        })?;
        match found {
            // A direct file scan is the user's explicit disk refresh.
            ScanPath::Audio(stamp) => match root.read(path, &stamp) {
                Ok((media, observed)) => Ok(Self::Audio(stamp, Some((Box::new(media), observed)))),
                Err(error) if error.is::<ScanReadBusy>() => Err(FileScanError::Busy.into()),
                Err(error) if error.is::<ReadChanged>() => Err(error),
                Err(error) => {
                    tracing::debug!(?path, stage = "read", detail = %error_message(&error), "could not read audio for scan");
                    Ok(Self::Audio(stamp, None))
                }
            },
            ScanPath::Missing(proof) => Ok(Self::Missing(proof)),
            _ => Err(FileScanError::Unavailable.into()),
        }
    }

    fn verify(
        self,
        root: &ScanRoot,
        path: &str,
        movement: Option<MoveEvidence>,
    ) -> Option<ObservationChange> {
        let current = root.exact(path).map_err(|error| {
            tracing::debug!(?path, stage = "verify", detail = %error_message(&error), "could not verify file scan");
        }).ok()?;
        match (self, current) {
            (Self::Audio(previous, read), ScanPath::Audio(current)) if previous == current => {
                if let Some((media, observed)) = read {
                    let (observed, movement) =
                        verify_audio(root, path, &previous, observed, movement)
                            .map_err(|error| {
                                tracing::debug!(?path, stage = "verify", detail = %error_message(&error), "could not verify audio scan");
                            })
                            .ok()?;
                    Some(audio_change(observed, *media, movement))
                } else {
                    Some(ObservationChange::Unreadable {
                        identity: Some(previous.physical_identity()),
                    })
                }
            }
            (Self::Missing(previous), ScanPath::Missing(current)) if previous == current => {
                Some(ObservationChange::Missing)
            }
            _ => None,
        }
    }
}

impl Application {
    pub(crate) async fn scan_file(&self, path: String) -> Result<FileScanResult> {
        anyhow::ensure!(
            path.split('/').all(valid_segment) && is_music(Path::new(&path)),
            FileScanError::Invalid
        );
        let key = self.inventory_root_key()?;
        anyhow::ensure!(
            !self.store.inventory_path_pending(key, &path).await?
                && !self.store.deletion_in_progress(key, &path).await?,
            FileScanError::Busy
        );
        let music_root = self.root.clone();
        let expected_key = key.to_owned();
        let scanned = path.clone();
        let root = spawn_blocking(move || {
            let unavailable = |error| {
                tracing::debug!(path = ?scanned, stage = "discover", detail = %error_message(&error), "could not open or identify music root for file scan");
                FileScanError::Unavailable
            };
            let root = ScanRoot::open(&music_root).map_err(unavailable)?;
            let current_key = root_key(&music_root).map_err(unavailable)?;
            anyhow::ensure!(current_key == expected_key, FileScanError::Changed);
            Ok::<_, anyhow::Error>(Arc::new(root))
        })
        .await??;

        self.revalidate_managed_links(key, &path, &|_| false, true)
            .await?;
        // The direct refresh runs synchronously outside a queued job.
        for _ in 0..DIRECT_SCAN_ATTEMPTS {
            let expected = self.store.inventory_path(key, &path).await?;
            let reader = root.clone();
            let selected = path.clone();
            let read = match spawn_blocking(move || FileScanRead::read(&reader, &selected)).await? {
                Err(error) if error.is::<ReadChanged>() => continue,
                result => result?,
            };
            // Serialize when the writer is idle. An unrelated writer must
            // not delay a quick scan. The rooted proof and transactional
            // source/target fences still protect publication in that case.
            let _mutation = self.mutation.try_lock().ok();
            anyhow::ensure!(
                !self.store.inventory_path_pending(key, &path).await?
                    && !self.store.deletion_in_progress(key, &path).await?,
                FileScanError::Busy
            );
            let movement = match &read {
                FileScanRead::Audio(stamp, Some(_)) => {
                    self.scan_move_from(key, &root, &path, expected.as_ref(), stamp, &|_| false)
                        .await?
                }
                FileScanRead::Missing(proof) => {
                    let old = expected.as_ref().ok_or(FileScanError::Unavailable)?;
                    anyhow::ensure!(proof.stamp.on_device(&old.identity), FileScanError::Changed);
                    None
                }
                FileScanRead::Audio(_, None) => None,
            };
            if let Some(found) = &movement {
                anyhow::ensure!(
                    !self
                        .store
                        .inventory_path_pending(key, &found.source)
                        .await?
                        && !self.store.deletion_in_progress(key, &found.source).await?,
                    FileScanError::Busy
                );
            }
            let reader = root.clone();
            let selected = path.clone();
            let Some(change) =
                spawn_blocking(move || read.verify(&reader, &selected, movement)).await?
            else {
                continue;
            };
            let observation = InventoryObservation {
                path: path.clone(),
                expected,
                change,
            };
            if let Some(result) = self.store.record_file_scan(key, &observation).await? {
                return Ok(result);
            }
            anyhow::ensure!(
                !self.store.inventory_path_pending(key, &path).await?,
                FileScanError::Busy
            );
        }
        Err(FileScanError::Changed.into())
    }

    async fn revalidate_managed_links(
        &self,
        key: &str,
        scope: &str,
        ignores: &(dyn Fn(&str) -> bool + Sync),
        quick: bool,
    ) -> Result<()> {
        let mut after = String::new();
        loop {
            check_cancelled()?;
            let rows = self
                .store
                .managed_links_in_scope(key, scope, &after, PAGE_SIZE)
                .await?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            after.clone_from(&last.link_path);
            let _guard = if quick {
                let Ok(guard) = self.mutation.try_lock() else {
                    return Ok(());
                };
                guard
            } else {
                interruptible(self.mutation.lock()).await?
            };
            let root = self.root.clone();
            if root_key(&root)? != key {
                return Ok(());
            }
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|row| {
                    let paths = [row.link_path.as_str(), row.target_path.as_str()];
                    paths.iter().any(|path| in_scope(scope, path))
                        && !paths.into_iter().any(ignores)
                })
                .collect();
            let stale = interruptible(spawn_blocking(move || {
                rows.into_iter().filter(|row| match stale_managed_link(&root, row) {
                    Ok(stale) => stale,
                    Err(error) => {
                        tracing::debug!(path=%row.link_path, detail=%error_message(&error), "could not verify managed link during scan");
                        false
                    }
                }).collect::<Vec<_>>()
            })).await??;
            if stale.is_empty() {
                continue;
            }
            let pending = self.pending_retargets(key).await?;
            for row in stale {
                check_cancelled()?;
                if pending
                    .get(&row.link_path)
                    .is_some_and(|(prior, _)| prior == &row)
                {
                    continue;
                }
                if !self
                    .store
                    .inventory_path_pending(key, &row.target_path)
                    .await?
                    && !self
                        .store
                        .deletion_in_progress(key, &row.target_path)
                        .await?
                    && (is_music(Path::new(&row.target_path))
                        || !self
                            .store
                            .companion_link_pending(key, &row.target_path)
                            .await?)
                {
                    self.store.forget_managed_link(key, &row).await?;
                }
            }
        }
    }

    pub(super) async fn run_library_scan(
        &self,
        job: &Job,
        candidates: Option<&[String]>,
    ) -> Result<()> {
        check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("library scan missing music root")?;
        let path = self.root.clone();
        let expected = key.clone();
        let root = interruptible(spawn_blocking(move || {
            let root = ScanRoot::open(&path).context("open music root for library scan")?;
            anyhow::ensure!(
                root_key(&path).context("identify music root for library scan")? == expected,
                "music root changed"
            );
            root.recheck()
                .context("verify music root for library scan")?;
            Ok::<_, anyhow::Error>(Arc::new(root))
        }))
        .await??
        .with_context(|| format!("initialize scan for directory {:?}", job.directory))?;

        let recovery = Arc::new(self.recovery_scopes(&job.id).await?);
        self.report_protected_paths(&job.id, &job.directory, &recovery)
            .await?;
        let protected = recovery.clone();
        let ignores = job.automation_ignore();
        let scan = Scan {
            app: self,
            job,
            key: &key,
            root,
            exclusions: job
                .origin
                .as_ref()
                .map(|origin| origin.excluded_directories.clone())
                .unwrap_or_default(),
            ignores: Arc::new(move |path| {
                ignores(path) || protected.iter().any(|(_, scope)| scope.covers(path))
            }),
            recovery,
        };
        let event = job.event_roots();
        let candidates = candidates.or(match &event {
            // Keep the normal root availability checks for whole-source scans.
            Some((FileScope::Source, roots)) if !roots.is_empty() => None,
            Some((_, roots)) => Some(roots.as_slice()),
            None => None,
        });
        scan.run(candidates).boxed().await
    }

    /// A timed-out read can reference an already known file without
    /// publishing metadata or attaching a replacement to its old ID.
    pub(super) async fn retryable_read_id(
        &self,
        path: &str,
        expected: Option<&FileVersion>,
    ) -> Result<Option<String>> {
        let Some(expected) = expected else {
            return Ok(None);
        };
        let root = self.root.clone();
        let path = path.to_owned();
        let expected = expected.clone();
        interruptible(spawn_blocking(move || {
            let scan = ScanRoot::open(&root).ok()?;
            let ScanPath::Audio(stamp) = scan.exact(&path).ok()? else {
                return None;
            };
            if stamp.physical_identity() != expected.identity
                || (expected.identity.ends_with(":-")
                    && scan.observe(&path, &stamp).ok()?.version != expected.version)
            {
                return None;
            }
            Some(expected.id)
        }))
        .await?
        .context("joining timed-out file identity check")
    }

    async fn scan_move_from(
        &self,
        key: &str,
        root: &Arc<ScanRoot>,
        path: &str,
        expected: Option<&FileVersion>,
        stamp: &AudioStamp,
        ignores: &(dyn Fn(&str) -> bool + Sync),
    ) -> Result<Option<MoveEvidence>> {
        let identity = stamp.physical_identity();
        if expected.is_some_and(|entry| entry.identity == identity) || !stamp.unique_for_move() {
            return Ok(None);
        }
        let mut matches = self.store.inventory_identity(key, &identity).await?;
        if matches.len() != 1 {
            return Ok(None);
        }
        let (source, prior) = matches.pop().expect("one indexed identity");
        if source == path || ignores(&source) {
            return Ok(None);
        }
        let root = root.clone();
        let prior_path = source.clone();
        let destination = stamp.clone();
        let proof = match interruptible(spawn_blocking(move || {
            MoveSource::inspect(&root, &prior_path, &destination)
        }))
        .await??
        {
            Ok(proof) => proof,
            Err(error) => {
                tracing::debug!(?path, ?source, stage = "verify", detail = %error_message(&error), "could not inspect possible move source");
                return Ok(None);
            }
        };
        Ok(proof.map(|proof| MoveEvidence {
            source,
            prior,
            proof,
        }))
    }
}

impl Scan<'_> {
    async fn run(&self, candidates: Option<&[String]>) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(32);
        let directory = self.job.directory.clone();
        let targeted = candidates.is_some();
        let walk_candidates = candidates.map(<[String]>::to_vec);
        let ignores = self.ignores.clone();
        let ignore_directory = self.job.automation_directory_ignore();
        let recovery = self.recovery.clone();
        let root = self.root.clone();
        let walker = spawn_blocking(move || {
            root.walk(
                &directory,
                walk_candidates.as_deref(),
                |path| ignores(path),
                |path| {
                    ignore_directory(path) || recovery.iter().any(|(_, scope)| scope.covers(path))
                },
                |event| tx.blocking_send(event).is_ok(),
                || !tx.is_closed(),
            );
        });

        let mut coverage = Coverage {
            blocked: self.exclusions.iter().cloned().collect(),
            ..Coverage::default()
        };
        let mut held = BTreeMap::new();
        let saved = self.app.file_waits(self.job, READ_STAGE).await?;
        let mut schedule = ReadSchedule::new(saved, &self.app.telemetry, &self.job.id, None);
        let mut next_event = None;
        loop {
            let work = match next_event.take() {
                Some(event) => ReadWork::Discovered(event),
                None => match schedule.next(&mut rx).await? {
                    Some(work) => work,
                    None => break,
                },
            };
            let event = match work {
                ReadWork::Discovered(event) => event,
                ReadWork::Ready { path, restored, .. } => {
                    self.resume_file(path, &mut held, true, &mut schedule, restored)
                        .boxed()
                        .await?;
                    continue;
                }
            };
            match event {
                ScanEvent::Audio(path) => {
                    next_event = self
                        .read_discovered(path, &mut rx, &mut coverage, &mut held, &mut schedule)
                        .await?;
                }
                ScanEvent::Covered(path, stamp) => {
                    coverage.directories.insert(path, stamp);
                }
                ScanEvent::Missing(path, proof) => {
                    coverage.missing.insert(path, proof);
                }
                ScanEvent::Excluded(path) => {
                    coverage.blocked.insert(path);
                }
                ScanEvent::Problem(error) => {
                    if coverage.blocked.insert(error.path.clone())
                        && !coverage.observed.contains(&error.path)
                    {
                        self.put_read_problem(
                            &error.path,
                            "discovery_failed",
                            FileError {
                                stage: FileErrorStage::Discover,
                                message: error.detail,
                            },
                            false,
                        )
                        .boxed()
                        .await?;
                    }
                }
            }
        }
        walker.await.context("joining library directory walk")?;
        // Only replacements were held, so unrelated files could stream. Any
        // remaining paths need a fresh read before the absence sweep.
        while let Some((path, deferred)) = held.pop_first() {
            self.reconcile_file(path, &mut held, false, &mut schedule, deferred, None)
                .boxed()
                .await?;
        }
        while let Some(ReadWork::Ready { path, restored, .. }) = schedule.next(&mut rx).await? {
            self.resume_file(path, &mut held, false, &mut schedule, restored)
                .boxed()
                .await?;
        }
        check_cancelled()?;
        self.app
            .telemetry
            .set_progress(&self.job.id, JobPhase::Finalizing, None, None);
        self.sweep(&coverage, targeted).boxed().await?;
        let scopes = candidates.unwrap_or(std::slice::from_ref(&self.job.directory));
        let ignored_directory = self.job.automation_directory_ignore();
        for scope in scopes {
            if in_scope(&self.job.directory, scope)
                && (!(self.ignores)(scope) || !ignored_directory(scope))
            {
                self.app
                    .revalidate_managed_links(self.key, scope, self.ignores.as_ref(), false)
                    .boxed()
                    .await?;
            }
        }
        Ok(())
    }

    async fn read_discovered(
        &self,
        first: String,
        incoming: &mut mpsc::Receiver<ScanEvent>,
        coverage: &mut Coverage,
        held: &mut BTreeMap<String, bool>,
        schedule: &mut ReadSchedule<'_, ()>,
    ) -> Result<Option<ScanEvent>> {
        let mut paths = Vec::with_capacity(READ_AHEAD);
        paths.push(first);
        let mut following = None;
        while paths.len() < READ_AHEAD {
            match incoming.try_recv() {
                Ok(ScanEvent::Audio(path)) => paths.push(path),
                event => {
                    following = event.ok();
                    break;
                }
            }
        }
        paths.retain(|path| coverage.observed.insert(path.clone()));
        let discovered: Vec<_> = paths.iter().map(String::as_str).collect();
        self.app
            .store
            .start_file_statistics_batch(&self.job.id, &discovered, super::telemetry::now_ms())
            .await?;
        let mut readers = Vec::with_capacity(paths.len());
        for path in paths {
            schedule.discovered();
            let track = self.app.telemetry.track(&self.job.id, &path);
            if schedule.restore(&path, ()).is_none() {
                track.begin_file_wait().await?;
            } else {
                readers.push((path, track));
            }
        }
        // Read independent files in parallel, but keep the discovery order at
        // publication. Move claims and the final absence sweep depend on it.
        let probes: Vec<_> = stream::iter(readers)
            .map(|(path, track)| async move {
                let _slot = self.app.queue.active_slot().await?;
                let probe = self.probe(&path, true, &track).await?;
                Ok::<_, anyhow::Error>((path, probe))
            })
            .buffered(READ_AHEAD)
            .try_collect()
            .await?;
        // Drain the reads first. A suspended reader can hold SQLite's only
        // connection or a worker slot needed by the publisher.
        for (path, probe) in probes {
            self.reconcile_file(path, held, true, schedule, false, Some(probe))
                .boxed()
                .await?;
        }
        Ok(following)
    }

    async fn resume_file(
        &self,
        path: String,
        held: &mut BTreeMap<String, bool>,
        defer_replacement: bool,
        schedule: &mut ReadSchedule<'_, ()>,
        restored: bool,
    ) -> Result<()> {
        let track = self.app.telemetry.track(&self.job.id, &path);
        if self.recovery.iter().any(|(_, scope)| scope.covers(&path)) {
            self.app
                .clear_file_retry(self.job, READ_STAGE, &path)
                .await?;
            track.finish().await?;
            schedule.processed();
            return Ok(());
        }
        if restored
            && let Some(failure) = self
                .app
                .file_retry_failure(self.job, READ_STAGE, &path)
                .await?
        {
            let stage = match failure.kind {
                task_engine::FailureKind::Retry(task_engine::RetryClass::FileChanged) => {
                    FileErrorStage::Verify
                }
                _ => FileErrorStage::Read,
            };
            self.put_read_problem(
                &path,
                "read_failed",
                FileError {
                    stage,
                    message: failure.detail,
                },
                true,
            )
            .boxed()
            .await?;
            track.finish().await?;
            schedule.processed();
            return Ok(());
        }
        self.reconcile_file(path, held, defer_replacement, schedule, true, None)
            .boxed()
            .await
    }

    async fn reconcile_file(
        &self,
        mut path: String,
        held: &mut BTreeMap<String, bool>,
        defer_replacement: bool,
        schedule: &mut ReadSchedule<'_, ()>,
        mut deferred: bool,
        mut probe: Option<FileProbe>,
    ) -> Result<()> {
        loop {
            let track = self.app.telemetry.track(&self.job.id, &path);
            match self
                .file(&path, defer_replacement, &track, probe.take())
                .boxed()
                .await?
            {
                FileProgress::Waiting(at) => {
                    track.begin_file_wait().await?;
                    schedule.defer(path, at, ());
                    return Ok(());
                }
                FileProgress::Unverified(error) => {
                    let busy = error.is::<ScanReadBusy>();
                    let at = if busy {
                        track.begin_file_wait().await?;
                        self.app.file_read_busy(self.job, READ_STAGE, &path).await?
                    } else if is_retryable_file_read(&error) {
                        self.app
                            .file_retry(self.job, READ_STAGE, &path, &error)
                            .await?
                    } else {
                        None
                    };
                    if let Some(at) = at {
                        if !busy {
                            track.begin_file_wait().await?;
                        }
                        schedule.defer(path, at, ());
                        return Ok(());
                    }
                    if busy {
                        let expected = self.app.store.inventory_path(self.key, &path).await?;
                        let file_id = self.app.retryable_read_id(&path, expected.as_ref()).await?;
                        self.put_skipped_read(
                            &path,
                            "file_busy_timeout",
                            file_id.as_deref(),
                            deferred,
                        )
                        .await?;
                    } else {
                        self.put_read_problem(
                            &path,
                            "read_failed",
                            FileError {
                                stage: FileErrorStage::Verify,
                                message: error_message(&error),
                            },
                            deferred,
                        )
                        .boxed()
                        .await?;
                    }
                }
                FileProgress::Held => {
                    if deferred {
                        track.end_file_wait().await?;
                    }
                    held.insert(path, deferred);
                    return Ok(());
                }
                FileProgress::Busy => {
                    self.put_skipped_read(&path, "file_busy", None, deferred)
                        .await?
                }
                FileProgress::Moved(source) => {
                    if let Some(was_deferred) = held.remove(&source) {
                        track.finish().await?;
                        schedule.processed();
                        path = source;
                        deferred = was_deferred;
                        continue;
                    }
                }
                FileProgress::Done => {}
            }
            track.finish().await?;
            schedule.processed();
            return Ok(());
        }
    }

    async fn probe(&self, path: &str, defer_replacement: bool, track: &Track) -> Result<FileProbe> {
        check_cancelled()?;
        let (expected, cached, pending) = self
            .app
            .store
            .inventory_read_with_pending(self.key, path)
            .await?;
        if pending {
            return Ok(FileProbe {
                expected,
                read: None,
            });
        }
        let old_identity = expected
            .as_ref()
            .filter(|old| defer_replacement && !old.identity.ends_with(":-"))
            .map(|old| old.identity.clone());
        let root = self.root.clone();
        let selected = path.to_owned();
        let probed = interruptible(track.stage(
            Stage::Read,
            spawn_blocking(move || {
                probe_read(&root, &selected, old_identity.as_deref(), cached.as_ref())
            }),
        ))
        .await??;
        Ok(FileProbe {
            expected,
            read: Some(probed),
        })
    }

    async fn file(
        &self,
        path: &str,
        defer_replacement: bool,
        track: &Track,
        probe: Option<FileProbe>,
    ) -> Result<FileProgress> {
        let _slot = self.app.queue.active_slot().await?;
        check_cancelled()?;
        let probe = match probe {
            Some(probe) if probe.read.is_some() => probe,
            _ => self.probe(path, defer_replacement, track).await?,
        };
        let FileProbe {
            expected,
            read: Some(probed),
        } = probe
        else {
            return Ok(FileProgress::Busy);
        };
        let read = match probed {
            ProbedRead::Read(read) => read,
            ProbedRead::Replacement(stamp) => {
                // An incoming move can claim an occupied destination.
                // Hold an ordinary replacement so later paths can claim the old identity.
                if self
                    .app
                    .scan_move_from(
                        self.key,
                        &self.root,
                        path,
                        expected.as_ref(),
                        &stamp,
                        self.ignores.as_ref(),
                    )
                    .boxed()
                    .await?
                    .is_none()
                {
                    return Ok(FileProgress::Held);
                }
                let root = self.root.clone();
                let selected = path.to_owned();
                interruptible(track.stage(
                    Stage::Read,
                    spawn_blocking(move || read_audio(&root, &selected, stamp, None)),
                ))
                .await??
            }
        };
        let read = match read {
            FileRead::Failed(_, error)
                if error.is::<ReadChanged>() || error.is::<ScanReadBusy>() =>
            {
                return Ok(FileProgress::Unverified(error));
            }
            read => read,
        };
        if let FileRead::Failed(_, error) = &read
            && is_retryable_file_read(error)
            && let Some(at) = self
                .app
                .file_retry(self.job, READ_STAGE, path, error)
                .await?
        {
            return Ok(FileProgress::Waiting(at));
        }
        self.publish_read(path, expected, read, defer_replacement)
            .boxed()
            .await
    }

    async fn publish_read(
        &self,
        path: &str,
        expected: Option<FileVersion>,
        read: FileRead,
        defer_replacement: bool,
    ) -> Result<FileProgress> {
        // An application move or atomic tag exchange holds this lock until its
        // receipt and inventory update have committed. Compare-and-swap also
        // rules out another observation that committed during our media read.
        let _mutation = interruptible(self.app.mutation.lock()).await?;
        if self
            .app
            .store
            .inventory_path_pending(self.key, path)
            .await?
        {
            return Ok(FileProgress::Busy);
        }
        let root = self.root.clone();
        let selected = path.to_owned();
        let (observation, item, detail) = match read {
            FileRead::Read(stamp, media, observed) => {
                let movement = self
                    .app
                    .scan_move_from(
                        self.key,
                        &self.root,
                        path,
                        expected.as_ref(),
                        &stamp,
                        self.ignores.as_ref(),
                    )
                    .boxed()
                    .await?;
                if let Some(found) = &movement
                    && self
                        .app
                        .store
                        .inventory_path_pending(self.key, &found.source)
                        .await?
                {
                    return Ok(FileProgress::Busy);
                }
                let verified = interruptible(spawn_blocking(move || {
                    verify_audio(&root, &selected, &stamp, observed, movement)
                }))
                .await??;
                let (observed, movement) = match verified {
                    Ok(verified) => verified,
                    Err(error) => return Ok(FileProgress::Unverified(error)),
                };
                let (change, item) = scan_result(path, observed, *media, movement);
                (change, item, None)
            }
            FileRead::Failed(before, error) => {
                let identity = before.as_ref().map(AudioStamp::physical_identity);
                let verified = interruptible(spawn_blocking(move || {
                    match (before, root.probe(&selected)) {
                        (None, Ok(ScanPath::Audio(_))) => Err(ReadChanged.into()),
                        (None, _) => Ok(()),
                        (Some(before), Ok(ScanPath::Audio(current))) if before == current => Ok(()),
                        (Some(_), Err(error)) => {
                            Err(error.context("verify audio after the failed read"))
                        }
                        (Some(_), Ok(_)) => Err(ReadChanged.into()),
                    }
                }))
                .await??;
                if let Err(error) = verified {
                    return Ok(FileProgress::Unverified(error));
                }
                let detail = error_message(&error);
                (
                    ObservationChange::Unreadable { identity },
                    JobItem::failed(path.to_owned(), "read_failed")
                        .with_file_error(FileErrorStage::Read, detail.clone()),
                    Some(detail),
                )
            }
        };
        let replacement = match &observation {
            ObservationChange::Read { identity, .. }
            | ObservationChange::Unreadable {
                identity: Some(identity),
            } => expected
                .as_ref()
                .is_some_and(|old| old.identity != *identity && !old.identity.ends_with(":-")),
            _ => false,
        };
        if defer_replacement && replacement {
            return Ok(FileProgress::Held);
        }
        let observation = InventoryObservation {
            path: path.to_owned(),
            expected,
            change: observation,
        };
        check_cancelled()?;
        let outcome = self
            .app
            .store
            .record_scan_observation(self.key, &self.job.id, &observation, &item)
            .await?;
        if outcome != Publish::Stale
            && let Some(detail) = detail
        {
            tracing::warn!(job = %self.job.id, ?path, stage = "read", %detail, "could not read scan audio");
        }
        Ok(match (outcome, observation.change) {
            (Publish::Stale, _) => FileProgress::Unverified(
                anyhow::Error::new(ReadChanged)
                    .context("inventory changed before scan publication"),
            ),
            (_, ObservationChange::Move { source, .. }) => FileProgress::Moved(source),
            _ => FileProgress::Done,
        })
    }

    async fn put_read_problem(
        &self,
        path: &str,
        reason: &str,
        error: FileError,
        deferred: bool,
    ) -> Result<()> {
        let _mutation = interruptible(self.app.mutation.lock()).await?;
        if self
            .app
            .store
            .inventory_path_pending(self.key, path)
            .await?
        {
            return self
                .put_skipped_read(path, "file_busy", None, deferred)
                .await;
        }
        let item = JobItem::failed(path.to_owned(), reason)
            .with_file_error(error.stage, error.message.clone());
        let expected = self.app.store.inventory_path(self.key, path).await?;
        let observation = InventoryObservation {
            path: path.to_owned(),
            expected,
            change: ObservationChange::Unreadable { identity: None },
        };
        check_cancelled()?;
        let result = self
            .app
            .store
            .record_scan_observation(self.key, &self.job.id, &observation, &item)
            .await?;
        if result == Publish::Stale {
            // The diagnostic needs no claim about the current inventory identity.
            self.app
                .store
                .put_file_item(&self.job.id, None, &item)
                .await?;
            if deferred {
                self.app
                    .clear_file_retry(self.job, READ_STAGE, path)
                    .await?;
            }
        }
        tracing::warn!(job = %self.job.id, ?path, stage = ?error.stage, detail = %error.message, "could not scan library path");
        Ok(())
    }

    /// A skipped read leaves identity and first-scan eligibility intact.
    async fn put_skipped_read(
        &self,
        path: &str,
        reason: &str,
        file_id: Option<&str>,
        deferred: bool,
    ) -> Result<()> {
        check_cancelled()?;
        let mut item = base_item(path, "", ItemStatus::Skipped);
        item.reason = Some(reason.into());
        self.app
            .store
            .put_file_item(&self.job.id, file_id, &item)
            .await?;
        if deferred {
            self.app
                .clear_file_retry(self.job, READ_STAGE, path)
                .await?;
        }
        Ok(())
    }

    async fn sweep(&self, coverage: &Coverage, targeted: bool) -> Result<()> {
        if !targeted {
            return self
                .sweep_folder(&self.job.directory, coverage)
                .boxed()
                .await;
        }
        let roots = coverage.sweep_roots();
        for path in roots {
            check_cancelled()?;
            if coverage.missing.contains_key(path)
                && let Some(file) = self.app.store.inventory_path(self.key, path).await?
            {
                self.sweep_file(
                    InventoryInput {
                        path: path.to_owned(),
                        file,
                    },
                    coverage,
                )
                .boxed()
                .await?;
            }
            self.sweep_folder(path, coverage).boxed().await?;
        }
        Ok(())
    }

    async fn sweep_folder(&self, path: &str, coverage: &Coverage) -> Result<()> {
        let mut after = None;
        loop {
            check_cancelled()?;
            let page = self
                .app
                .store
                .inventory_descendants(self.key, path, true, after.as_deref(), PAGE_SIZE)
                .await?;
            if page.is_empty() {
                return Ok(());
            }
            after = page.last().map(|row| row.path.clone());
            for row in page {
                self.sweep_file(row, coverage).boxed().await?;
            }
        }
    }

    async fn sweep_file(&self, row: InventoryInput, coverage: &Coverage) -> Result<()> {
        check_cancelled()?;
        if (self.ignores)(&row.path)
            || coverage.observed.contains(&row.path)
            || parents(&row.path).any(|p| coverage.blocked.contains(p))
        {
            return Ok(());
        }
        let path = row.path;
        let root = self.root.clone();
        let selected = path.clone();
        let _slot = self.app.queue.active_slot().await?;
        let _mutation = interruptible(self.app.mutation.lock()).await?;
        if self
            .app
            .store
            .inventory_path_pending(self.key, &path)
            .await?
        {
            return self.put_skipped_read(&path, "file_busy", None, false).await;
        }
        let checked = interruptible(spawn_blocking(move || root.exact(&selected))).await??;
        let proof = match checked {
            Ok(ScanPath::Missing(proof)) => proof,
            Err(error) => {
                // An unscanned or inaccessible sibling may not have produced
                // an audio event. Keep its old inventory row either way.
                tracing::debug!(job = %self.job.id, ?path, stage = "verify", detail = %error_message(&error), "could not confirm absence");
                return Ok(());
            }
            _ => return Ok(()),
        };
        if !coverage.covers_absence(&path, &proof) || !proof.stamp.on_device(&row.file.identity) {
            return Ok(());
        }
        let observation = InventoryObservation {
            path: path.clone(),
            expected: Some(row.file),
            change: ObservationChange::Missing,
        };
        let mut item = base_item(&path, "", ItemStatus::Updated);
        item.reason = Some("file_removed".into());
        check_cancelled()?;
        self.app
            .store
            .record_scan_observation(self.key, &self.job.id, &observation, &item)
            .await?;
        Ok(())
    }
}

impl Coverage {
    fn sweep_roots(&self) -> Vec<&str> {
        let mut roots = self
            .directories
            .keys()
            .chain(self.missing.keys())
            .map(String::as_str)
            .filter(|path| {
                !parents(path)
                    .skip(1)
                    .any(|p| self.directories.contains_key(p) || self.missing.contains_key(p))
            })
            .collect::<Vec<_>>();
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    fn covers_absence(&self, path: &str, proof: &Absence) -> bool {
        self.directories.get(&proof.directory) == Some(&proof.stamp)
            || parents(path).any(|p| self.missing.get(p) == Some(proof))
    }
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |path| {
        path.rsplit_once('/')
            .map(|(parent, _)| parent)
            .or_else(|| (!path.is_empty()).then_some(""))
    })
}

fn probe_read(
    root: &ScanRoot,
    path: &str,
    old_identity: Option<&str>,
    cached: Option<&CachedMedia>,
) -> ProbedRead {
    let read = match root.probe(path) {
        Ok(ScanPath::Audio(stamp)) => {
            if old_identity.is_some_and(|old| old != stamp.physical_identity()) {
                return ProbedRead::Replacement(stamp);
            }
            read_audio(root, path, stamp, cached)
        }
        Ok(ScanPath::Missing(_)) => FileRead::Failed(
            None,
            anyhow::Error::new(ReadChanged).context("audio disappeared after discovery"),
        ),
        Ok(_) => FileRead::Failed(None, anyhow::anyhow!("expected a regular audio file")),
        Err(error) => FileRead::Failed(None, error),
    };
    ProbedRead::Read(read)
}

fn read_audio(
    root: &ScanRoot,
    path: &str,
    stamp: AudioStamp,
    cached: Option<&CachedMedia>,
) -> FileRead {
    match root.read_cached(path, &stamp, cached) {
        Ok((media, observed)) => FileRead::Read(stamp, Box::new(media), observed),
        Err(error) => FileRead::Failed(Some(stamp), error),
    }
}

fn scan_result(
    path: &str,
    observed: FileObservation,
    media: Media,
    movement: Option<MoveEvidence>,
) -> (ObservationChange, JobItem) {
    let mut item = match &movement {
        Some(found) => base_item(&found.source, path, ItemStatus::Updated),
        None => base_item(path, path, ItemStatus::Unchanged),
    };
    add_lyrics_diagnostics(&mut item, lyrics_file_errors(path, &media));
    (audio_change(observed, media, movement), item)
}

fn verify_audio(
    root: &ScanRoot,
    path: &str,
    stamp: &AudioStamp,
    observed: FileObservation,
    movement: Option<MoveEvidence>,
) -> Result<(FileObservation, Option<MoveEvidence>)> {
    if let Some(found) = &movement {
        let proof = MoveSource::inspect(root, &found.source, stamp)
            .with_context(|| format!("verify possible move source {:?}", found.source))?;
        anyhow::ensure!(proof.as_ref() == Some(&found.proof), ReadChanged);
    }
    let current = root.observe(path, stamp).context("verify scanned audio")?;
    anyhow::ensure!(current == observed, ReadChanged);
    Ok((observed, movement))
}

fn audio_change(
    observed: FileObservation,
    media: Media,
    movement: Option<MoveEvidence>,
) -> ObservationChange {
    let FileObservation {
        identity, version, ..
    } = observed;
    match movement {
        Some(found) => ObservationChange::Move {
            source: found.source,
            prior: found.prior,
            identity,
            version,
            media,
        },
        None => ObservationChange::Read {
            identity,
            version,
            media,
        },
    }
}

fn base_item(path: &str, actual_path: &str, status: ItemStatus) -> JobItem {
    JobItem {
        path: path.to_owned(),
        actual_path: actual_path.to_owned(),
        status,
        reason: None,
        missing: Vec::new(),
        updated_fields: Vec::new(),
        links: Vec::new(),
        media: None,
        details: None,
    }
}
