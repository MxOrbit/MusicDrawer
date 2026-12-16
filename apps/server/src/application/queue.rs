mod admission;
mod timeouts;

use super::albums::music::MusicRun;
use super::{
    Application, Job, JobKind, JobStatus, Operation, now_millis, tagging::TagBusy, telemetry,
};
use crate::{
    domain::admission::normalized_path,
    domain::diagnostics::{FileError, FileErrorStage},
    domain::duplicates::DuplicateGroup,
    domain::stats::{
        JobStatistics, PATH_SAMPLE_LIMIT, WorkWaitReason, WorkWaiting, WorkWaitingPath,
    },
    infrastructure::filesystem::activity::Gate,
};
use anyhow::Result;
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep_until},
};

type DeleteReplies = HashMap<String, oneshot::Sender<Result<DuplicateGroup>>>;

pub(super) const ACTIVE_FILES: usize = 12;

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
    pub(super) active_files: Arc<Semaphore>,
    pub(super) file_busy_timeout: Duration,
    pub(super) delete_replies: Arc<Mutex<DeleteReplies>>,
    ready: Arc<watch::Sender<bool>>,
}

impl Queue {
    pub(super) fn new(file_busy_timeout: Duration) -> Self {
        Self {
            cancellations: Default::default(),
            scopes: Default::default(),
            scope_changed: Default::default(),
            active_files: Arc::new(Semaphore::new(ACTIVE_FILES)),
            file_busy_timeout,
            delete_replies: Default::default(),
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
    /// Single-item executors bypass the streaming dispatcher. They still
    /// share its per-application budget, acquiring before any writer lock.
    pub(super) async fn active_slot(&self) -> Result<OwnedSemaphorePermit> {
        Ok(interruptible(self.active_files.clone().acquire_owned()).await??)
    }

    pub(super) async fn wait_ready(&self) {
        let _ = self.ready.subscribe().wait_for(|ready| *ready).await;
    }

    pub(super) async fn wait_reserve(&self, id: &str, item: &str, paths: &[&str]) -> Result<Lease> {
        loop {
            let notified = self.scope_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.reserve(id, item, paths) {
                Ok(lease) => return Ok(lease),
                Err(error) if error.is::<Deferred>() => interruptible(notified).await?,
                Err(error) => return Err(error),
            }
        }
    }
    // Reserve all operands together. Prefix conflicts cover an album and any
    // of its descendants, including on case-insensitive mounted filesystems.
    pub(super) fn reserve(&self, id: &str, item: &str, paths: &[&str]) -> Result<Lease> {
        let paths: Vec<PathBuf> = paths.iter().map(|p| normalized_path(p)).collect();
        let mut scopes = self.scopes.lock().unwrap();
        let owner = (id.to_owned(), item.to_owned());
        let mut blocked = false;
        for active in scopes.held.values_mut() {
            let overlaps = active.owner != owner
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

tokio::task_local! {
    pub(super) static CANCEL: watch::Receiver<bool>;
    pub(super) static DISPATCH_ABORT: watch::Receiver<bool>;
}

pub(super) fn is_cancellation(error: &anyhow::Error) -> bool {
    error.is::<Cancelled>()
}

pub(crate) fn check_cancelled() -> Result<()> {
    if CANCEL.try_with(|c| *c.borrow()).unwrap_or(false)
        || DISPATCH_ABORT.try_with(|c| *c.borrow()).unwrap_or(false)
    {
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
    tokio::task::spawn_blocking(move || {
        let run = || match abort {
            Some(signal) => DISPATCH_ABORT.sync_scope(signal, operation),
            None => operation(),
        };
        match cancel {
            Some(signal) => CANCEL.sync_scope(signal, run),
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
        tokio::spawn(async move {
            app.queue.wait_ready().await;
            let period = Duration::from_secs(3600);
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let keep = i64::try_from(retention_days.saturating_mul(DAY_MS)).unwrap_or(i64::MAX);
            loop {
                interval.tick().await;
                let cutoff = jiff::Timestamp::now().as_millisecond().saturating_sub(keep);
                loop {
                    match app.prune_history(cutoff, PAGE).await {
                        Ok(true) => tokio::task::yield_now().await,
                        Ok(false) => break,
                        Err(error) => {
                            tracing::warn!(%error, "could not clean up task history");
                            break;
                        }
                    }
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

    pub(super) async fn work(self) {
        // Reconcile previously persisted changes before dispatching newly queued runs.
        // Unavailable files retain their own checkpoint for the normal retry loop.
        loop {
            match self.recover_startup().boxed().await {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%error, "could not read startup recovery queue");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
        self.queue.ready.send_replace(true);
        let mut active = HashSet::new();
        let mut tasks = HashMap::new();
        let mut workers = JoinSet::new();
        let mut repair_due = tokio::time::Instant::now();
        loop {
            if tokio::time::Instant::now() >= repair_due {
                if let Err(err) = self.repair_pending().await {
                    tracing::warn!(%err, "could not reconcile pending filesystem operations");
                }
                repair_due = tokio::time::Instant::now() + Duration::from_secs(30);
            }
            match self.admission_plan().boxed().await {
                Ok(plan) => {
                    for node in plan {
                        let id = node.id;
                        if !node.blockers.is_empty()
                            || node.status == JobStatus::WaitingForWrites
                            || node.status.is_terminal()
                            || active.contains(&id)
                        {
                            continue;
                        }
                        let app = self.clone();
                        if node.deletion {
                            active.insert(id.clone());
                            let operation = id.clone();
                            let handle = workers.spawn(async move {
                                app.run_duplicate_request(&operation).boxed().await;
                            });
                            tasks.insert(handle.id(), id);
                            continue;
                        }
                        if node.cleanup_operation {
                            let parent = match self.store.claim_cleanup_operation(&id).await {
                                Ok(Some(parent)) => parent,
                                Ok(None) => continue,
                                Err(err) => {
                                    tracing::warn!(%id, %err, "could not start cleanup operation");
                                    continue;
                                }
                            };
                            let (stop, signal) = watch::channel(false);
                            self.queue
                                .cancellations
                                .lock()
                                .unwrap()
                                .insert(id.clone(), stop);
                            active.insert(id.clone());
                            let operation = id.clone();
                            let handle = workers.spawn(async move {
                                let result = CANCEL
                                    .scope(signal, app.run_manual_cleanup(&parent, &operation).boxed())
                                    .await;
                                app.activity.forget_job(&operation);
                                if let Err(error) = result {
                                    tracing::warn!(%operation, %error, "cleanup operation will retry");
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                }
                            });
                            tasks.insert(handle.id(), id);
                            continue;
                        }
                        let job = match app.claim_job(&id, node.position).boxed().await {
                            Ok(Some(job)) => job,
                            Ok(None) => continue,
                            Err(err) => {
                                tracing::warn!(%id,%err,"could not start queued job");
                                continue;
                            }
                        };
                        active.insert(id.clone());
                        let job_id = id.clone();
                        let handle = workers.spawn(async move {
                            let result = if job.kind == JobKind::Workflow {
                                app.run_workflow(&job).boxed().await
                            } else {
                                app.execute_step(&job, false).boxed().await
                            };
                            if let Err(err) = result {
                                let diagnostic = FileError {
                                    stage: FileErrorStage::Run,
                                    message: super::diagnostics::error_message(&err),
                                };
                                match app.store.record_job_retry(&id, &diagnostic).await {
                                    Ok(true) => tracing::error!(job=%id, kind=?job.kind, detail=%diagnostic.message, "job will retry"),
                                    Ok(false) => {},
                                    Err(error) => tracing::error!(job=%id, kind=?job.kind, detail=%diagnostic.message, persistence=%super::diagnostics::error_message(&error), "could not record why the job will retry"),
                                }
                                tokio::time::sleep(Duration::from_secs(2)).await;
                            }
                        });
                        tasks.insert(handle.id(), job_id);
                    }
                }
                Err(err) => tracing::error!(%err,"could not poll job queue"),
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                result = workers.join_next_with_id(), if !workers.is_empty() => {
                    if let Some(result) = result {
                        let task_id = match result {
                            Ok((task_id, ())) => task_id,
                            Err(err) => {tracing::error!(%err,"queue worker stopped");err.id()}
                        };
                        if let Some(job_id) = tasks.remove(&task_id) {
                            active.remove(&job_id);
                            self.queue.cancellations.lock().unwrap().remove(&job_id);
                            for lease in self.queue.scopes.lock().unwrap().held.values_mut() {
                                lease.other_job_waiters.retain(|(id, _)| id != &job_id);
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(repair_due) => {}
            }
        }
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
                anyhow::bail!("The cancelled cleanup step is still reconciling a publication");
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
        let invalid_intent = CANCEL.scope(recover, async {
            for path in self.store.marked_inputs(&job.id).await? {
                let Some(payload) = self.store.file_intent(&job.id, &path).await? else { continue; };
                let operation = match Operation::restore(job.kind, &payload) {
                    Ok(operation) => operation,
                    Err(error) if workflow => return Ok(Some(FileError {
                        stage: FileErrorStage::Verify,
                        message: format!("The published operation at {path:?} could not be read: {error}"),
                    })),
                    Err(error) => {
                        tracing::warn!(job=%job.id, %path, %error, "cancelled operation awaits reconciliation");
                        continue;
                    }
                };
                if let Err(error) = self.apply(&repair, path.clone(), operation).boxed().await {
                    tracing::warn!(job=%job.id, %path, %error, "cancelled operation awaits reconciliation");
                }
            }
            self.repair_archive_dispositions(Some(&repair)).boxed().await?;
            anyhow::Ok(None)
        }).await?;
        if let Some(failure) = invalid_intent {
            return self
                .store
                .interrupt_job(&job.id, "invalid_intent", &failure)
                .await;
        }
        if workflow && self.store.has_pending_publication(&job.id).await? {
            anyhow::bail!("The cancelled step is still reconciling an already-started publication");
        }
        self.store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await
    }

    async fn recover_startup(&self) -> Result<()> {
        let root = super::root_key(&self.root)?;
        // Classify cancelled and unsafe-to-resume work before replaying any
        // plans. Their repair pass only reconciles already-started publication.
        self.store.recover_queue(&root, now_millis()?).await?;
        // Live jobs replay saved work only after admission. In particular a
        // resumed job can now be behind a different writer.
        self.repair_pending().await
    }

    async fn repair_pending(&self) -> Result<()> {
        self.repair_terminal_files().await?;
        self.repair_archive_dispositions(None).await?;
        self.repair_album_links().await?;
        self.repair_duplicate_actions().await?;
        Ok(())
    }

    async fn repair_terminal_files(&self) -> Result<()> {
        let root = super::root_key(&self.root)?;
        let mut after = None::<(String, String)>;
        while let Some((id, path, payload)) = self
            .store
            .next_terminal_file_repair(
                &root,
                after
                    .as_ref()
                    .map(|(id, path)| (id.as_str(), path.as_str())),
            )
            .await?
        {
            after = Some((id.clone(), path.clone()));
            let Some(job) = self
                .store
                .snapshot(&id)
                .await?
                .filter(|job| job.status.is_terminal())
            else {
                continue;
            };
            if let Err(error) = self
                .reconcile_terminal_file_intent(&job, path.clone(), &payload)
                .boxed()
                .await
            {
                let detail = super::diagnostics::error_message(&error);
                tracing::warn!(job=%id, %path, %detail, "terminal file operation awaiting reconciliation");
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
            produce,
            DISPATCH_ABORT.scope(
                signal,
                telemetry::INTERVAL_WAITS.scope(
                    waiting,
                    self.finish_files(job, receiver, &abort, pressure, archive),
                )
            )
        );
        produced.and(processed)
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
            .scope(async {
                check_cancelled()?;
                if let Some(run) = archive
                    && run.record_other_copy(self, job, &path).await?
                {
                    return Ok(());
                }
                let _lease = self.queue.reserve(&job.id, &path, &[&path])?;
                // A verified primary can already have a result while some
                // secondary lyric copies still need their saved checkpoint.
                if let Some(payload) = self.store.file_intent(&job.id, &path).await? {
                    let op = Operation::restore(job.kind, &payload)?;
                    if !self.replan_music_input(job, &path, &op).await? {
                        return self.apply(job, path.clone(), op).await;
                    }
                }
                if self.store.has_input_item(&job.id, &path).await? {
                    return Ok(());
                }
                if job.origin.is_some() && !self.source_path_owned(job, &path).await? {
                    let issue = FileError {
                        stage: FileErrorStage::Verify,
                        message: "This file now belongs to another folder automation".into(),
                    };
                    return self.put_rejected_input(job, path.clone(), issue).await;
                }
                if job.kind == JobKind::Refine {
                    return self.refine(job, path.clone()).boxed().await;
                }
                let resolved = match self.resolve_job_path(job, &path).await {
                    Ok(Ok(resolved)) => resolved,
                    Ok(Err(issue)) => {
                        return self.put_rejected_input(job, path.clone(), issue).await;
                    }
                    Err(error) if error.is::<super::sources::AlreadySeen>() => return Ok(()),
                    Err(error) => return Err(error),
                };
                let _resolved_lease = self.queue.reserve(&job.id, &path, &[&resolved.path])?;
                if job.kind == JobKind::ArchiveMusic {
                    let _writer = self.mutation.lock().await;
                    self.check_commit_grace(job, &resolved.path, false).await?;
                }
                self.process_new(job, path.clone(), resolved, archive)
                    .boxed()
                    .await
            })
            .await;
        match result {
            Ok(()) => {
                if let Some(run) = archive {
                    run.finish(&path);
                }
                self.activity.forget_path(&job.id, &path, false);
                track.finish().await?;
                if retry {
                    self.store.clear_deferred(&job.id, &path).await?;
                }
            }
            Err(e) if e.is::<TagBusy>() || e.is::<Deferred>() => {
                self.defer_error(job, &path, &e).await?;
                if let Some(run) = archive
                    && self.store.has_input_item(&job.id, &path).await?
                {
                    run.finish(&path);
                }
            }
            Err(e) => return Err(e),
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
    ) -> Result<()> {
        const RETRY_PAGE: u32 = 128;
        let parallel = matches!(
            job.kind,
            JobKind::Tag | JobKind::Scan | JobKind::ArchiveMusic
        );
        // Artwork and lyrics can be in different stages of enrichment.
        // A sibling still reading the cache has no HTTP admission yet.
        let http_branches = match job.kind {
            JobKind::Tag => {
                use crate::domain::tagging::TagField;
                let fields = &job.tagging.fields;
                let parallel_assets =
                    fields.contains(&TagField::Artwork) && fields.contains(&TagField::Lyrics);
                Some(if parallel_assets { 2 } else { 1 })
            }
            JobKind::ArchiveMusic => Some(1),
            _ => None,
        };
        let lanes = &self.queue.active_files;
        let mut running = FuturesUnordered::new();
        let mut dispatched = HashMap::<_, Arc<telemetry::DispatchSlot>>::new();
        let mut next = None;
        let mut input_open = true;
        let mut retries = VecDeque::new();
        let mut retry_cursor = None;
        let mut retry_poll = Instant::now();
        let mut retry_on_progress = false;
        let mut deferred_wait = false;
        let mut pause = None;
        let mut error = None;

        loop {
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
            let retry_delayed = retry_poll > Instant::now();
            let check_retries = input_drained && !retry_on_progress;
            let report_pause = |pause: &mut Option<_>, workers_pending: bool| {
                let waiting_for_deferred = deferred_wait && retry_poll > Instant::now();
                let paused = input_drained
                    && if dispatched.is_empty() {
                        waiting_for_deferred
                    } else {
                        workers_pending
                            && (retry_on_progress || waiting_for_deferred)
                            && http_branches.is_some_and(|branches| {
                                dispatched.values().all(|slot| slot.http_parked(branches))
                            })
                    };
                if paused {
                    pause.get_or_insert_with(|| self.telemetry.pause_progress(&job.id));
                } else {
                    pause.take();
                }
            };
            report_pause(&mut pause, true);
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
                    running.push(slot.scope(
                        async move {
                            let result = async {
                                check_cancelled()?;
                                if !retry && self.store.deferred_file(&job.id, &path).await? {
                                    return Ok(());
                                }
                                self.work_file(job, path.clone(), retry, archive).await
                            }.await;
                            (path, result)
                        }).boxed());
                }
                Some((path, result)) = std::future::poll_fn(|cx| {
                    let result = running.poll_next_unpin(cx);
                    // A worker can enter or leave a provider wait without
                    // completing its future or changing the interval counter.
                    report_pause(&mut pause, result.is_pending());
                    result
                }), if !running.is_empty() => {
                    dispatched.remove(&path);
                    if let Err(failure) = result {
                        error.get_or_insert(failure);
                        incoming.close();
                        abort.send_replace(true);
                    }
                    if !input_open && (retry_on_progress || running.is_empty()) {
                        retry_poll = Instant::now();
                        retry_on_progress = false;
                        deferred_wait = false;
                    }
                }
                _ = sleep_until(retry_poll), if check_retries && retry_delayed => {
                    deferred_wait = false;
                }
                due = async {
                    let now = now_millis()?;
                    let ready = self.store.next_deferred(
                        &job.id, retry_cursor.as_deref(), now, RETRY_PAGE,
                    ).await?;
                    let earliest = if ready.is_empty() {
                        self.store.earliest_deferred(&job.id).await?
                    } else {
                        None
                    };
                    anyhow::Ok((ready, earliest, now))
                }, if check_retries && !retry_delayed =>
                {
                    match due {
                        Ok((ready, earliest, now)) if ready.is_empty() => {
                            retry_cursor = None;
                            if let Some(at) = earliest {
                                let delay = at.saturating_sub(now).max(1);
                                retry_poll = Instant::now() + Duration::from_millis(delay as u64);
                                deferred_wait = at > now;
                            } else if running.is_empty() {
                                break;
                            } else {
                                // Only a running file can create another retry.
                                retry_on_progress = true;
                            }
                        }
                        Ok((ready, _, _)) => {
                            retry_cursor = ready.last().cloned();
                            retries = ready.into();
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
