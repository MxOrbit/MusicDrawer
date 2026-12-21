mod admission;
mod dispatch;
mod file_work;
mod slots;
mod timeouts;

pub(super) use admission::RecoveryConflict;

pub(super) use dispatch::failure_kind;
pub(super) use file_work::is_retryable_file_read;
pub(super) use slots::wait_for_task_slot;

use super::albums::music::MusicRun;
use super::{
    Application, Job, JobKind, JobStatus, Operation, now_millis, tagging::TagBusy, telemetry,
};
use crate::{
    domain::admission::normalized_path,
    domain::diagnostics::{FileError, FileErrorStage},
    domain::duplicates::DuplicateGroup,
    domain::jobs::JobItem,
    domain::stats::{
        JobStatistics, PATH_SAMPLE_LIMIT, WorkWaitReason, WorkWaiting, WorkWaitingPath,
    },
    infrastructure::filesystem::{PublicationUnverified, activity::Gate},
};
use anyhow::Result;
use futures_util::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::FuturesUnordered,
    task::{ArcWake, AtomicWaker, waker_ref},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::{Instant, sleep_until},
};

type DeleteReplies = HashMap<String, oneshot::Sender<Result<DuplicateGroup>>>;
type RefinementDirectories = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;

pub(super) const ACTIVE_FILES: usize = 12;

#[derive(Default)]
struct FileWorkerWake {
    parent: AtomicWaker,
    ready: Notify,
}

impl ArcWake for FileWorkerWake {
    fn wake_by_ref(wake: &Arc<Self>) {
        wake.ready.notify_one();
        wake.parent.wake();
    }
}

async fn admit_file(
    lanes: &Arc<Semaphore>,
    interval_waits: &mut watch::Receiver<usize>,
) -> OwnedSemaphorePermit {
    loop {
        interval_waits
            .wait_for(|count| *count < ACTIVE_FILES)
            .await
            .expect("dispatch stays open");
        let permit = lanes
            .clone()
            .acquire_owned()
            .await
            .expect("dispatch lanes stay open");
        if *interval_waits.borrow() < ACTIVE_FILES {
            return permit;
        }
    }
}

#[derive(Clone)]
pub(super) struct Queue {
    pub(super) cancellations: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    scopes: Arc<Mutex<Reservations>>,
    scope_changed: Arc<tokio::sync::Notify>,
    refinement_directories: Arc<Mutex<RefinementDirectories>>,
    pub(super) active_files: Arc<Semaphore>,
    pub(super) file_busy_timeout: Duration,
    pub(super) delete_replies: Arc<Mutex<DeleteReplies>>,
    claim_retries: Arc<Mutex<HashMap<String, dispatch::ClaimRetry>>>,
    ready: Arc<watch::Sender<bool>>,
}

impl Queue {
    pub(super) fn new(file_busy_timeout: Duration) -> Self {
        Self {
            cancellations: Default::default(),
            scopes: Default::default(),
            scope_changed: Default::default(),
            refinement_directories: Default::default(),
            active_files: Arc::new(Semaphore::new(ACTIVE_FILES)),
            file_busy_timeout,
            delete_replies: Default::default(),
            claim_retries: Default::default(),
            ready: Arc::new(watch::Sender::new(false)),
        }
    }
}

#[derive(Default)]
struct Reservations {
    next_id: u64,
    held: BTreeMap<u64, Reservation>,
}

struct Reservation {
    owner: (String, String),
    paths: Vec<PathBuf>,
    tag_lookup: bool,
    // (job, item) pairs blocked by this particular lease.
    other_job_waiters: BTreeSet<(String, String)>,
}

pub(super) struct Lease {
    queue: Queue,
    lease_id: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.queue
            .scopes
            .lock()
            .unwrap()
            .held
            .remove(&self.lease_id);
        self.queue.scope_changed.notify_waiters();
    }
}

impl Queue {
    pub(super) async fn lock_refinement_directory(
        &self,
        path: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let mut parent = normalized_path(path);
        parent.pop();
        let lane = {
            let mut directories = self.refinement_directories.lock().unwrap();
            directories.retain(|_, lane| lane.strong_count() != 0);
            let entry = directories.entry(parent).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lane = Arc::new(tokio::sync::Mutex::new(()));
                *entry = Arc::downgrade(&lane);
                lane
            })
        };
        interruptible(lane.lock_owned()).await
    }

    /// Single-item executors bypass the streaming dispatcher. They still
    /// share its per-application budget, acquiring before any writer lock.
    pub(super) async fn active_slot(&self) -> Result<OwnedSemaphorePermit> {
        Ok(interruptible(self.active_files.clone().acquire_owned()).await??)
    }

    pub(super) fn try_active_slot(&self) -> Result<OwnedSemaphorePermit> {
        match self.active_files.clone().try_acquire_owned() {
            Ok(slot) => Ok(slot),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                Err(Deferred::new("waiting_for_task", Duration::from_millis(250)).into())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn wait_ready(&self) {
        let _ = self.ready.subscribe().wait_for(|ready| *ready).await;
    }

    pub(super) async fn wait_reserve(&self, id: &str, item: &str, paths: &[&str]) -> Result<Lease> {
        self.wait_for_paths(id, item, paths, false).await
    }

    pub(super) async fn wait_library_delete(
        &self,
        id: &str,
        item: &str,
        operands: &[String],
    ) -> Result<Lease> {
        let paths = operands.iter().map(String::as_str).collect::<Vec<_>>();
        self.wait_for_paths(id, item, &paths, true).await
    }

    async fn wait_for_paths(
        &self,
        id: &str,
        item: &str,
        paths: &[&str],
        library_delete: bool,
    ) -> Result<Lease> {
        loop {
            let notified = self.scope_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.reserve_paths(id, item, paths, library_delete) {
                Ok(lease) => return Ok(lease),
                Err(error) if error.is::<Deferred>() => interruptible(notified).await?,
                Err(error) => return Err(error),
            }
        }
    }

    // Keep single edits serialized with provider lookups. Only library
    // deletion may pass these leases until the tagger takes a fresh one.
    pub(super) fn begin_tag_lookup(&self, id: &str, item: &str) {
        for active in self.scopes.lock().unwrap().held.values_mut() {
            if active.owner.0 == id && active.owner.1 == item {
                active.tag_lookup = true;
            }
        }
        self.scope_changed.notify_waiters();
    }

    // Reserve all operands together. Prefix conflicts cover an album and any
    // of its descendants, including on case-insensitive mounted filesystems.
    pub(super) fn reserve(&self, id: &str, item: &str, paths: &[&str]) -> Result<Lease> {
        self.reserve_paths(id, item, paths, false)
    }

    fn reserve_paths(
        &self,
        id: &str,
        item: &str,
        paths: &[&str],
        library_delete: bool,
    ) -> Result<Lease> {
        let paths: Vec<PathBuf> = paths.iter().map(|p| normalized_path(p)).collect();
        let mut scopes = self.scopes.lock().unwrap();
        let owner = (id.to_owned(), item.to_owned());
        let mut blocked = false;
        for active in scopes.held.values_mut() {
            let overlaps = active.owner != owner
                && !(library_delete && active.tag_lookup)
                && active
                    .paths
                    .iter()
                    .any(|a| paths.iter().any(|b| a.starts_with(b) || b.starts_with(a)));
            blocked |= overlaps;
            if overlaps && active.owner.0 != id {
                active.other_job_waiters.insert(owner.clone());
            } else {
                active.other_job_waiters.remove(&owner);
            }
        }
        if blocked {
            return Err(Deferred::new("waiting_for_task", Duration::from_millis(250)).into());
        }
        let lease_id = scopes.next_id;
        scopes.next_id += 1;
        scopes.held.insert(
            lease_id,
            Reservation {
                owner,
                paths,
                tag_lookup: false,
                other_job_waiters: BTreeSet::new(),
            },
        );
        Ok(Lease {
            queue: self.clone(),
            lease_id,
        })
    }

    fn other_job_wait(&self, job: &str) -> Option<WorkWaiting> {
        let scopes = self.scopes.lock().unwrap();
        let paths: BTreeSet<_> = scopes
            .held
            .values()
            .flat_map(|lease| &lease.other_job_waiters)
            .filter(|(id, _)| id == job)
            .map(|(_, path)| path.as_str())
            .collect();
        if paths.is_empty() {
            return None;
        }
        Some(WorkWaiting {
            reason: WorkWaitReason::WaitingForTask,
            count: paths.len() as i64,
            paths: paths
                .into_iter()
                .take(PATH_SAMPLE_LIMIT)
                .map(|path| WorkWaitingPath {
                    path: path.to_owned(),
                    missing_fields: Vec::new(),
                    diagnostic: None,
                })
                .collect(),
        })
    }
}

#[derive(Debug)]
struct Cancelled;
impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("run cancelled")
    }
}
impl std::error::Error for Cancelled {}

#[derive(Debug)]
pub(super) struct Stopping;

impl fmt::Display for Stopping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("service stopping")
    }
}

impl std::error::Error for Stopping {}

tokio::task_local! {
    pub(super) static CANCEL: watch::Receiver<bool>;
    pub(super) static DISPATCH_ABORT: watch::Receiver<bool>;
    pub(super) static SHUTDOWN: watch::Receiver<bool>;
}

pub(super) fn is_cancellation(error: &anyhow::Error) -> bool {
    error.is::<Cancelled>()
}

pub(super) fn check_shutdown() -> Result<()> {
    if SHUTDOWN.try_with(|c| *c.borrow()).unwrap_or(false) {
        return Err(Stopping.into());
    }
    Ok(())
}

pub(crate) fn check_cancelled() -> Result<()> {
    if CANCEL.try_with(|c| *c.borrow()).unwrap_or(false) {
        return Err(Cancelled.into());
    }
    check_shutdown()?;
    if DISPATCH_ABORT.try_with(|c| *c.borrow()).unwrap_or(false) {
        return Err(Cancelled.into());
    }
    Ok(())
}

/// Blocking filesystem workers run outside the async task's local scope. Pass
/// on the live signals so a staged group can stop between public renames.
/// Never drop the worker future while it still holds publication evidence.
pub(super) fn spawn_publication<F, T>(operation: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let cancel = CANCEL.try_with(Clone::clone).ok();
    let abort = DISPATCH_ABORT.try_with(Clone::clone).ok();
    let shutdown = SHUTDOWN.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || {
        let run = || match abort {
            Some(signal) => DISPATCH_ABORT.sync_scope(signal, operation),
            None => operation(),
        };
        let run = || match cancel {
            Some(signal) => CANCEL.sync_scope(signal, run),
            None => run(),
        };
        match shutdown {
            Some(signal) => SHUTDOWN.sync_scope(signal, run),
            None => run(),
        }
    })
}

// Only use with reads, delays or network requests. Already-started mutation
// futures run through their durable checkpoint even when a cancellation arrives.
pub(super) async fn interruptible<T>(future: impl Future<Output = T>) -> Result<T> {
    check_cancelled()?;
    tokio::select! {
        biased;
        _ = stopped(CANCEL.try_with(Clone::clone).ok()) => Err(Cancelled.into()),
        _ = stopped(SHUTDOWN.try_with(Clone::clone).ok()) => Err(Stopping.into()),
        _ = stopped(DISPATCH_ABORT.try_with(Clone::clone).ok()) => Err(Cancelled.into()),
        output = future => Ok(output),
    }
}

async fn stopped(signal: Option<watch::Receiver<bool>>) {
    if let Some(mut signal) = signal
        && signal.wait_for(|stop| *stop).await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

#[derive(Debug)]
pub(super) struct Deferred {
    pub(super) reason: &'static str,
    pub(super) delay: Duration,
    missing_fields: Vec<String>,
    diagnostic: Option<FileError>,
}
impl Deferred {
    pub(super) fn new(reason: &'static str, delay: Duration) -> Self {
        Self {
            reason,
            delay,
            missing_fields: Vec::new(),
            diagnostic: None,
        }
    }

    pub(super) fn reconciliation(stage: FileErrorStage, message: String) -> Self {
        Self {
            diagnostic: Some(FileError { stage, message }),
            ..Self::new("reconciling", Duration::from_secs(1))
        }
    }
}
impl fmt::Display for Deferred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(diagnostic) = &self.diagnostic {
            write!(f, "{}: {}", self.reason, diagnostic.message)
        } else {
            f.write_str(self.reason)
        }
    }
}
impl std::error::Error for Deferred {}

fn file_recovery_issue(path: String, detail: String) -> JobItem {
    let mut item = JobItem::failed(path, "recovery_unavailable")
        .with_file_error(FileErrorStage::Verify, detail);
    item.actual_path.clear();
    item
}

impl Application {
    pub(crate) async fn job_statistics(&self, id: &str) -> Result<Option<JobStatistics>> {
        let Some(mut stats) = self.telemetry.snapshot(id).await? else {
            return Ok(None);
        };
        if stats.finished_at.is_none()
            && let Some(wait) = self.queue.other_job_wait(id)
        {
            stats.work_waiting.push(wait);
        }
        Ok(Some(stats))
    }

    pub(crate) fn signal_cancellation(&self, id: &str) {
        if let Some(stop) = self.queue.cancellations.lock().unwrap().get(id) {
            stop.send_replace(true);
        }
        self.wake.notify_one();
    }

    pub(crate) async fn resume_job(&self, id: &str) -> Result<Option<Job>> {
        let root = super::root_key(&self.root)?;
        let Some(snapshot) = self.store.snapshot(id).await? else {
            return Ok(None);
        };
        let resumed = if snapshot.kind == JobKind::Workflow {
            self.store.resume_workflow(id, &root).await?
        } else {
            self.store.resume(id, &root).await?
        };
        if !resumed {
            return Ok(None);
        }
        let job = self.store.snapshot(id).await?;
        self.wake.notify_one();
        Ok(job)
    }

    pub fn spawn_history_cleanup(&self, retention_days: u64) {
        const DAY_MS: u64 = 86_400_000;
        const PAGE: u32 = 128;
        let app = self.clone();
        self.spawn_background(async move {
            tokio::select! {
                biased;
                _ = app.shutdown.wait() => return,
                _ = app.queue.wait_ready() => {}
            }
            let period = Duration::from_secs(3600);
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let keep = i64::try_from(retention_days.saturating_mul(DAY_MS)).unwrap_or(i64::MAX);
            loop {
                tokio::select! {
                    biased;
                    _ = app.shutdown.wait() => return,
                    _ = interval.tick() => {}
                }
                let cutoff = jiff::Timestamp::now().as_millisecond().saturating_sub(keep);
                loop {
                    if app.shutdown.requested() {
                        return;
                    }
                    match app.prune_history(cutoff, PAGE).await {
                        Ok(true) => tokio::task::yield_now().await,
                        Ok(false) => break,
                        Err(error) => {
                            tracing::warn!(%error, "could not clean up task history");
                            break;
                        }
                    }
                }
                if app.shutdown.requested() {
                    return;
                }
                if let Err(error) = app.prune_archive_outputs(cutoff.div_euclid(1000)).await {
                    tracing::warn!(%error, "could not retire obsolete archive output receipts");
                }
            }
        });
    }

    async fn prune_history(&self, cutoff: i64, limit: u32) -> Result<bool> {
        let jobs = self.store.prune_job_history(cutoff, limit).await?;
        let files = self.store.prune_inventory(limit).await?;
        Ok(jobs == u64::from(limit) || files == u64::from(limit) || jobs > 0)
    }

    pub(super) async fn finish_cancelled(&self, job: &Job, workflow: bool) -> Result<()> {
        if matches!(job.kind, JobKind::CleanupScan | JobKind::LibraryDelete) {
            let library_delete = job.kind == JobKind::LibraryDelete;
            if library_delete {
                self.cancel_library_delete(job).boxed().await?;
            } else {
                self.cancel_automatic_cleanup(job).boxed().await?;
            }
            if (workflow || library_delete)
                && let Some(operation) = self.store.cleanup_operation(&job.id, &job.id).await?
                && operation.status == JobStatus::Interrupted
            {
                return self
                    .store
                    .interrupt_job(
                        &job.id,
                        "recovery_unavailable",
                        &FileError {
                            stage: FileErrorStage::Verify,
                            message: operation.error.unwrap_or_else(|| {
                                "The cleanup publication could not be verified.".into()
                            }),
                        },
                    )
                    .await;
            }
            if (workflow || library_delete) && self.store.has_pending_publication(&job.id).await? {
                return Err(Deferred::reconciliation(
                    FileErrorStage::Verify,
                    "The cancelled cleanup step is still reconciling a publication".into(),
                )
                .into());
            }
            return self
                .store
                .set_status(&job.id, JobStatus::Cancelled, None)
                .await;
        }
        self.telemetry.flush_usage(&job.id).await;
        // Keep the job running (and thus blocking followers) through this
        // final verification. An unresolved receipt remains fenced for repair.
        let mut repair = job.clone();
        repair.status = JobStatus::Cancelled;
        // The workers above have drained. Disposition recovery can now
        // acknowledge completed effects or restore their private staging.
        let (_, recover) = watch::channel(false);
        let review = CANCEL
            .scope(recover, async {
                let mut review = None;
                for path in self.store.marked_inputs(&job.id).await? {
                    check_shutdown()?;
                    if self.store.file_repair_needs_review(&job.id, &path).await? {
                        review.get_or_insert((
                            "recovery_unavailable",
                            format!("The saved publication at {path:?} needs review"),
                        ));
                        continue;
                    }
                    let Some(payload) = self.store.file_intent(&job.id, &path).await? else {
                        continue;
                    };
                    let result = match Operation::restore(job.kind, &payload) {
                        Ok(operation) => self.apply(&repair, path.clone(), operation).boxed().await,
                        Err(error) => Err(anyhow::Error::from(error)),
                    };
                    if let Err(error) = result {
                        if error.is::<Stopping>() {
                            return Err(error);
                        }
                        let detail = super::diagnostics::error_message(&error);
                        let reason = if error.is::<serde_json::Error>() {
                            Some("invalid_intent")
                        } else if error.is::<PublicationUnverified>() {
                            Some("recovery_unavailable")
                        } else {
                            None
                        };
                        if let Some(reason) = reason {
                            let detail = format!("The saved publication at {path:?}: {detail}");
                            let item = file_recovery_issue(path.clone(), detail.clone());
                            self.put_input_item(&job.id, &path, item).await?;
                            review.get_or_insert((reason, detail));
                        }
                        tracing::warn!(job=%job.id, %path, %detail, "could not reconcile cancelled file operation");
                    }
                }
                self.repair_archive_dispositions(Some(&repair)).boxed().await?;
                Ok(review)
            })
            .await?;
        if workflow && let Some((reason, message)) = review {
            return self
                .store
                .interrupt_job(
                    &job.id,
                    reason,
                    &FileError {
                        stage: FileErrorStage::Verify,
                        message,
                    },
                )
                .await;
        }
        if workflow && self.store.has_pending_publication(&job.id).await? {
            return Err(Deferred::reconciliation(
                FileErrorStage::Verify,
                "The cancelled step is still reconciling an already-started publication".into(),
            )
            .into());
        }
        self.store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await
    }

    async fn recover_startup(&self) -> Result<()> {
        check_shutdown()?;
        let root = super::root_key(&self.root)?;
        // Classify cancelled and unsafe-to-resume work before replaying any
        // plans. Their repair pass only reconciles already-started publication.
        self.store.recover_queue(&root, now_millis()?).await?;
        self.retire_restored_automatic_cleanup_checkpoints(&root)
            .await?;
        // Live jobs replay saved work only after admission. In particular a
        // resumed job can now be behind a different writer.
        self.repair_pending().await
    }

    async fn repair_pending(&self) -> Result<()> {
        check_shutdown()?;
        self.repair_terminal_files().await?;
        self.repair_archive_dispositions(None).await?;
        check_shutdown()?;
        let root = super::root_key(&self.root)?;
        for id in self.store.terminal_cleanup_repairs(&root).await? {
            check_shutdown()?;
            let result = async {
                let Some(job) = self
                    .store
                    .snapshot(&id)
                    .await?
                    .filter(|job| job.status.is_terminal())
                else {
                    return Ok(());
                };
                match job.kind {
                    JobKind::LibraryDelete => self.cancel_library_delete(&job).boxed().await,
                    JobKind::CleanupScan => self.cancel_automatic_cleanup(&job).boxed().await,
                    _ => Ok(()),
                }
            }
            .await;
            if let Err(error) = result {
                if error.is::<Stopping>() {
                    return Err(error);
                }
                let detail = super::diagnostics::error_message(&error);
                tracing::warn!(job=%id, %detail, "terminal cleanup awaits reconciliation");
            }
        }
        Ok(())
    }

    async fn repair_terminal_files(&self) -> Result<()> {
        let root = super::root_key(&self.root)?;
        let mut after = None::<(String, String)>;
        loop {
            check_shutdown()?;
            let Some((id, path, payload)) = self
                .store
                .next_terminal_file_repair(
                    &root,
                    after
                        .as_ref()
                        .map(|(id, path)| (id.as_str(), path.as_str())),
                )
                .await?
            else {
                break;
            };
            after = Some((id.clone(), path.clone()));
            if let Err(error) = self
                .reconcile_terminal_file_intent(&id, path.clone(), &payload)
                .boxed()
                .await
            {
                if error.is::<Stopping>() {
                    return Err(error);
                }
                let detail = super::diagnostics::error_message(&error);
                tracing::warn!(job=%id, %path, %detail, "terminal file operation awaiting reconciliation");
                if error.is::<serde_json::Error>() || error.is::<PublicationUnverified>() {
                    let item = file_recovery_issue(path, detail);
                    if let Err(error) = self
                        .store
                        .record_terminal_file_repair_issue(&id, &payload, &item)
                        .await
                    {
                        tracing::warn!(job=%id, %error, "could not save file repair diagnostic");
                    }
                }
            }
        }
        Ok(())
    }

    /// Stream discovery across pages even when already-dispatched work has
    /// suspended in a provider cooldown. Each file keeps its lookup future.
    pub(super) async fn process_paths<F, Feed>(&self, job: &Job, feed: Feed) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send,
        Feed: FnOnce(mpsc::Sender<String>) -> F,
    {
        self.dispatch_paths(job, None, feed).await
    }

    pub(super) async fn dispatch_paths<F, Feed>(
        &self,
        job: &Job,
        archive: Option<&MusicRun>,
        feed: Feed,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send,
        Feed: FnOnce(mpsc::Sender<String>) -> F,
    {
        self.dispatch_path_batch(job, archive, true, feed).await
    }

    pub(super) async fn dispatch_path_batch<F, Feed>(
        &self,
        job: &Job,
        archive: Option<&MusicRun>,
        drain_deferred: bool,
        feed: Feed,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send,
        Feed: FnOnce(mpsc::Sender<String>) -> F,
    {
        let (sender, receiver) = mpsc::channel(64);
        let (abort, signal) = watch::channel(false);
        let (waiting, pressure) = watch::channel(0);
        let produce = async {
            let result = feed(sender).await;
            if result.is_err() {
                abort.send_replace(true);
            }
            result
        };
        let (produced, processed) = tokio::join!(
            DISPATCH_ABORT.scope(signal.clone(), produce),
            DISPATCH_ABORT.scope(
                signal,
                telemetry::INTERVAL_WAITS.scope(
                    waiting,
                    self.finish_files(job, receiver, &abort, pressure, archive, drain_deferred),
                )
            )
        );
        match (produced, processed) {
            (Err(cancelled), Err(error))
                if cancelled.is::<Cancelled>() || cancelled.is::<Stopping>() =>
            {
                Err(error)
            }
            (produced, processed) => produced.and(processed),
        }
    }

    async fn work_file(
        &self,
        job: &Job,
        path: String,
        retry: bool,
        archive: Option<&MusicRun>,
    ) -> Result<()> {
        let track = self.telemetry.track(&job.id, &path);
        track.start().await?;
        let result = track
            .scope(self.process_file(job, &path, retry, archive))
            .await;
        match result {
            Ok(()) => {
                if let Some(run) = archive {
                    Box::pin(self.complete_archive_path(job, run, &path)).await?;
                }
                self.activity.forget_path(&job.id, &path, false);
                track.finish().await?;
                if retry {
                    self.store.clear_deferred(&job.id, &path).await?;
                }
            }
            Err(error) => {
                self.handle_file_error(job, &path, error).await?;
                if let Some(run) = archive
                    && self.store.has_input_item(&job.id, &path).await?
                {
                    Box::pin(self.complete_archive_path(job, run, &path)).await?;
                }
            }
        }
        Ok(())
    }

    fn process_file<'a>(
        &'a self,
        job: &'a Job,
        path: &'a str,
        retry: bool,
        archive: Option<&'a MusicRun>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            check_cancelled()?;
            if let Some(run) = archive
                && run.record_other_copy(self, job, path).await?
            {
                return Ok(());
            }
            let lease = self.queue.reserve(&job.id, path, &[path])?;
            // A verified primary can already have a result while some
            // secondary lyric copies still need their saved checkpoint.
            if let Some(payload) = self.store.file_intent(&job.id, path).await? {
                if self.store.file_repair_needs_review(&job.id, path).await? {
                    return Ok(());
                }
                let op = Operation::restore(job.kind, &payload)?;
                if !self.replan_music_input(job, path, &op).await? {
                    let _directory = match &op {
                        Operation::Tag(intent) if job.kind == JobKind::Refine => Some(
                            self.queue
                                .lock_refinement_directory(intent.source_path())
                                .await?,
                        ),
                        _ => None,
                    };
                    return self.apply(job, path.to_owned(), op).await;
                }
            }
            if self.store.has_input_item(&job.id, path).await? {
                return Ok(());
            }
            if retry && let Some(failure) = self.file_retry_failure(job, "execute", path).await? {
                return self.record_file_failure(job, path, failure).await;
            }
            if job.origin.is_some() && !self.source_path_owned(job, path).await? {
                let issue = FileError {
                    stage: FileErrorStage::Verify,
                    message: "This file now belongs to another folder automation".into(),
                };
                return self.put_rejected_input(job, path.to_owned(), issue).await;
            }
            if job.kind == JobKind::Refine {
                return self.refine(job, path.to_owned(), lease).boxed().await;
            }
            let resolved = match self.resolve_job_path(job, path).await {
                Ok(Ok(resolved)) => resolved,
                Ok(Err(issue)) => {
                    return self.put_rejected_input(job, path.to_owned(), issue).await;
                }
                Err(error) if error.is::<super::sources::AlreadySeen>() => return Ok(()),
                Err(error) => return Err(error),
            };
            let _resolved_lease = self.queue.reserve(&job.id, path, &[&resolved.path])?;
            if job.kind == JobKind::ArchiveMusic {
                let _writer = self.mutation.lock().await;
                self.check_commit_grace(job, &resolved.path, false).await?;
            }
            self.process_new(job, path.to_owned(), resolved, archive)
                .boxed()
                .await
        })
    }

    fn file_worker<'a>(
        &'a self,
        job: &'a Job,
        archive: Option<&'a MusicRun>,
        slot: Arc<telemetry::DispatchSlot>,
        path: String,
        retry: bool,
    ) -> BoxFuture<'a, (String, Result<()>)> {
        slot.scope(async move {
            let result = async {
                check_cancelled()?;
                if !retry && self.store.deferred_file(&job.id, &path).await? {
                    return Ok(());
                }
                self.work_file(job, path.clone(), retry, archive).await
            }
            .await;
            (path, result)
        })
        .boxed()
    }

    async fn complete_archive_path(&self, job: &Job, run: &MusicRun, path: &str) -> Result<()> {
        run.finish(path);
        if run.has_sidecar_dependency(path)
            && self.store.file_intent(&job.id, path).await?.is_none()
            && let Some(paths) = run.confirm_publication_path(path)
        {
            // The attachment operation admits its own file reads.
            telemetry::DispatchSlot::release_current();
            Box::pin(self.finish_ready_archive_sidecars(job, &paths)).await?;
        }
        Ok(())
    }

    async fn put_rejected_input(&self, job: &Job, path: String, issue: FileError) -> Result<()> {
        tracing::warn!(job=%job.id, kind=?job.kind, %path, stage=?issue.stage, detail=%issue.message, "could not verify the originally selected file");
        self.store
            .put_item(&job.id, &super::changed_input_with(path, issue))
            .await
    }

    pub(super) async fn check_grace(&self, job: &Job, path: &str, album: bool) -> Result<()> {
        let (gate, paths, elapsed) = self.grace_status(job, path, album).await?;
        let delay = match gate {
            Gate::Ready => return Ok(()),
            Gate::Busy => Duration::from_secs(1),
            Gate::Grace(remaining) if !paths.is_empty() => remaining.min(Duration::from_secs(1)),
            Gate::Grace(remaining) => {
                return Err(
                    Deferred::new("write_grace", remaining.min(Duration::from_secs(5))).into(),
                );
            }
        };
        Err(anyhow::Error::new(Deferred::new("file_busy", delay))
            .context(timeouts::Blockers { paths, elapsed }))
    }

    pub(super) async fn defer_error(
        &self,
        job: &Job,
        path: &str,
        error: &anyhow::Error,
    ) -> Result<()> {
        if matches!(error.downcast_ref::<TagBusy>(), Some(TagBusy::Changed)) {
            self.store.clear_intent(&job.id, path).await?;
        }
        let Some(wait) = error.downcast_ref::<Deferred>() else {
            return self.defer_external(job, path, error).await;
        };
        if wait.reason == "file_busy" {
            return self.defer_external(job, path, error).await;
        }
        self.activity.reset_busy(&job.id, path);
        self.telemetry.track(&job.id, path).end_file_wait().await?;
        if let Some(diagnostic) = &wait.diagnostic {
            if self
                .store
                .defer_reconciliation(
                    &job.id,
                    path,
                    i64::try_from(wait.delay.as_millis())?,
                    diagnostic,
                )
                .await?
            {
                tracing::warn!(job=%job.id, kind=?job.kind, %path, stage=?diagnostic.stage, detail=%diagnostic.message, "checking a saved file operation again");
            }
            return Ok(());
        }
        self.store
            .defer_file_with_fields(
                &job.id,
                path,
                wait.reason,
                i64::try_from(wait.delay.as_millis())?.max(100),
                &wait.missing_fields,
            )
            .await
    }

    async fn finish_files(
        &self,
        job: &Job,
        mut incoming: mpsc::Receiver<String>,
        abort: &watch::Sender<bool>,
        mut interval_waits: watch::Receiver<usize>,
        archive: Option<&MusicRun>,
        drain_deferred: bool,
    ) -> Result<()> {
        const RETRY_PAGE: u32 = 128;
        let parallel = matches!(
            job.kind,
            JobKind::Tag | JobKind::Scan | JobKind::ArchiveMusic | JobKind::Refine
        );
        let can_wait_for_provider = matches!(job.kind, JobKind::Tag | JobKind::ArchiveMusic);
        let lanes = &self.queue.active_files;
        let mut running = FuturesUnordered::new();
        let worker_wake = Arc::new(FileWorkerWake::default());
        let mut dispatched = HashMap::<_, Arc<telemetry::DispatchSlot>>::new();
        let mut next = None;
        let mut input_open = true;
        let mut retries = VecDeque::new();
        let mut retry_poll = Instant::now();
        let mut retry_on_progress = false;
        let mut deferred_wait = false;
        let mut pause = None;
        let mut error = None;

        loop {
            if error.is_none()
                && let Err(stopped) = check_cancelled()
            {
                error = Some(stopped);
                incoming.close();
                abort.send_replace(true);
            }
            if error.is_some() && running.is_empty() {
                break;
            }
            if !input_open && next.is_none() {
                next = retries.pop_front().map(|path| (path, true));
            }
            if next
                .as_ref()
                .is_some_and(|(path, _)| dispatched.contains_key(path))
            {
                next = None;
                continue;
            }
            let input_drained =
                !input_open && next.is_none() && retries.is_empty() && error.is_none();
            if input_drained && !drain_deferred && running.is_empty() {
                break;
            }
            let retry_delayed = retry_poll > Instant::now();
            let check_retries = drain_deferred && input_drained && !retry_on_progress;
            let waiting_for_deferred = deferred_wait && retry_delayed;
            let can_park_workers = input_drained
                && can_wait_for_provider
                && (retry_on_progress || waiting_for_deferred);
            let report_pause = |pause: &mut Option<_>, workers_pending: bool| {
                let paused = input_drained
                    && if dispatched.is_empty() {
                        waiting_for_deferred
                    } else {
                        workers_pending
                            && can_park_workers
                            && dispatched.values().all(|slot| slot.http_parked())
                    };
                if paused {
                    pause.get_or_insert_with(|| self.telemetry.pause_progress(&job.id));
                } else {
                    pause.take();
                }
                paused
            };
            report_pause(&mut pause, true);
            if input_drained && running.is_empty() && deferred_wait && retry_delayed {
                wait_for_task_slot(sleep_until(retry_poll)).await?;
                deferred_wait = false;
                continue;
            }
            // Drain every initiated syscall and its durable checkpoint even
            // after cancellation or an error. Cooling HTTP futures are
            // interruptible and hold no active-worker permit.
            tokio::select! {
                cancelled = interruptible(std::future::pending::<()>()), if error.is_none() => {
                    error = cancelled.err();
                    incoming.close();
                    abort.send_replace(true);
                }
                path = incoming.recv(), if input_open && next.is_none() && error.is_none() => {
                    input_open = path.is_some();
                    next = path.map(|path| (path, false));
                }
                permit = admit_file(lanes, &mut interval_waits), if next.is_some() && error.is_none() && (parallel || running.is_empty()) => {
                    let (path, retry) = next.take().unwrap();
                    let slot = telemetry::DispatchSlot::new(lanes.clone(), permit);
                    dispatched.insert(path.clone(), slot.clone());
                    running.push(self.file_worker(job, archive, slot, path, retry));
                }
                file = std::future::poll_fn(|cx| {
                    let result = if can_park_workers {
                        worker_wake.parent.register(cx.waker());
                        let _ = worker_wake.ready.notified().now_or_never();
                        let waker = waker_ref(&worker_wake);
                        running.poll_next_unpin(&mut Context::from_waker(&waker))
                    } else {
                        running.poll_next_unpin(cx)
                    };
                    if report_pause(&mut pause, result.is_pending()) && result.is_pending() {
                        Poll::Ready(None)
                    } else {
                        result
                    }
                }), if !running.is_empty() => {
                    let Some((path, result)) = file else {
                        // All workers are parked in the provider layer. Wait for
                        // a signal without polling them, which could start wire
                        // work or publish a result before the task is readmitted.
                        let wait = async {
                            tokio::select! {
                                _ = worker_wake.ready.notified() => {}
                                _ = sleep_until(retry_poll), if waiting_for_deferred => {}
                            }
                        };
                        if let Err(stopped) = wait_for_task_slot(wait).await {
                            if stopped.is::<Stopping>() || stopped.is::<slots::ClaimEnded>()
                                || stopped.is::<slots::ParkedCancelled>()
                            {
                                return Err(stopped);
                            }
                            error = Some(stopped);
                            incoming.close();
                            abort.send_replace(true);
                        }
                        deferred_wait &= retry_poll > Instant::now();
                        continue;
                    };
                    dispatched.remove(&path);
                    if let Err(failure) = result {
                        error.get_or_insert(failure);
                        incoming.close();
                        abort.send_replace(true);
                    }
                    // Any completed worker can have persisted a deadline
                    // earlier than the one we were waiting for.
                    if !input_open {
                        retry_poll = Instant::now();
                        retry_on_progress = false;
                        deferred_wait = false;
                    }
                }
                _ = sleep_until(retry_poll), if check_retries && retry_delayed => {
                    deferred_wait = false;
                }
                due = async {
                    let active: Vec<_> = dispatched.keys().map(String::as_str).collect();
                    let scheduled = self.store.scheduled_file_work(&job.id, &active, RETRY_PAGE).await?;
                    anyhow::Ok((scheduled, now_millis()?))
                }, if check_retries && !retry_delayed =>
                {
                    match due {
                        Ok((scheduled, now)) => {
                            if let Some((_, at)) = scheduled.first().filter(|(_, at)| *at > now) {
                                let delay = at.saturating_sub(now).max(1);
                                retry_poll = Instant::now() + Duration::from_millis(delay as u64);
                                deferred_wait = true;
                            } else if scheduled.is_empty() {
                                if running.is_empty() {
                                    break;
                                }
                                retry_on_progress = true;
                            } else {
                                retries = scheduled.into_iter()
                                    .take_while(|(_, at)| *at <= now)
                                    .map(|(path, _)| path)
                                    .collect();
                            }
                        }
                        Err(failure) => {
                            error = Some(failure);
                            incoming.close();
                            abort.send_replace(true);
                        }
                    }
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_blocking_publisher_sees_cancellation_after_staging() -> Result<()> {
        let (cancel, signal) = watch::channel(false);
        let (staged, ready) = oneshot::channel();
        let (continue_tx, continue_rx) = oneshot::channel();
        let worker = CANCEL.sync_scope(signal, || {
            spawn_publication(move || {
                check_cancelled()?;
                staged.send(()).unwrap();
                continue_rx.blocking_recv()?;
                check_cancelled()
            })
        });
        ready.await?;
        cancel.send_replace(true);
        continue_tx.send(()).unwrap();
        assert!(worker.await?.unwrap_err().is::<Cancelled>());
        assert!(spawn_publication(check_cancelled).await?.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_rate_waits_bound_new_file_work_but_release_every_shared_slot() {
        let lanes = Queue::new(Duration::ZERO).active_files;
        let (waiting, mut pressure) = watch::channel(0);
        let (resume, signal) = watch::channel(false);
        let mut running = FuturesUnordered::new();
        for _ in 0..ACTIVE_FILES {
            let permit = lanes.clone().try_acquire_owned().unwrap();
            let mut signal = signal.clone();
            running.push(telemetry::INTERVAL_WAITS.scope(
                waiting.clone(),
                telemetry::dispatch_slot(lanes.clone(), permit, async move {
                    let mut admission = telemetry::HttpAdmission::start().await;
                    admission.wait_interval(signal.changed()).await.unwrap();
                    admission.wait(std::future::pending::<()>()).await;
                }),
            ));
        }
        assert!(running.next().now_or_never().is_none());
        assert_eq!(*pressure.borrow(), ACTIVE_FILES);
        assert!(admit_file(&lanes, &mut pressure).now_or_never().is_none());
        let other_job = lanes
            .clone()
            .try_acquire_many_owned(ACTIVE_FILES as u32)
            .unwrap();
        resume.send_replace(true);
        assert!(running.next().now_or_never().is_none());
        assert_eq!(*pressure.borrow(), ACTIVE_FILES);
        drop(other_job);
        assert!(running.next().now_or_never().is_none());
        assert_eq!(*pressure.borrow(), 0);
        assert!(admit_file(&lanes, &mut pressure).now_or_never().is_some());
        drop(running);
        assert_eq!(lanes.available_permits(), ACTIVE_FILES);
    }

    #[test]
    fn deletion_and_tag_publication_exclude_each_other_after_lookup() -> Result<()> {
        let queue = Queue::new(Duration::ZERO);
        let path = "Music/Album/Track.flac";
        let _read = queue.reserve("tag", path, &[path])?;
        let delete = || queue.reserve_paths("delete", path, &["music/album"], true);
        assert!(delete().is_err());
        queue.begin_tag_lookup("tag", path);
        let deletion = delete()?;
        assert!(queue.reserve("tag", path, &[path]).is_err());
        drop(deletion);
        let write = queue.reserve("tag", path, &[path])?;
        assert!(delete().is_err());
        let _unrelated = queue.reserve_paths("other", "Other", &["Music/Other"], true)?;
        drop(write);
        let _ready = delete()?;
        Ok(())
    }

    #[test]
    fn only_live_cross_job_conflicts_are_reported() -> Result<()> {
        let queue = Queue::new(Duration::ZERO);
        let folder = queue.reserve("scan", "Music/Album", &["Music/Album"])?;
        let track = queue.reserve("scan", "Music/Album", &["Music/Album/Track.flac"])?;
        let _other_track = queue.reserve("scan", "Music/Other.flac", &["Music/Other.flac"])?;
        let path = "Music/album/track.flac";

        // Separate work items in the same scan may still need to serialize.
        assert!(queue.reserve("scan", path, &[path]).is_err());
        assert!(queue.other_job_wait("scan").is_none());

        assert!(queue.reserve("rename", path, &[path]).is_err());
        let waiting = queue.other_job_wait("rename").unwrap();
        assert_eq!(waiting.count, 1);
        assert_eq!(waiting.paths[0].path, path);
        drop(track);
        assert!(queue.other_job_wait("rename").is_some());

        // The blocking job continues running, but the requested file is free.
        drop(folder);
        assert!(queue.other_job_wait("rename").is_none());
        let _ready = queue.reserve("rename", path, &[path])?;
        Ok(())
    }
}
