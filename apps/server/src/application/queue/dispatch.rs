use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    num::NonZeroUsize,
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use task_engine::{
    Attempt, Claim, Clock, Dispatch, Effects, Engine, Executor, Failure, FailureKind, Report,
    ResourceReason, ResourceWait, RetryClass, Storage, SystemClock, Timestamp, Verification, Wake,
    WorkId,
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep_until},
};

use super::{Application, CANCEL, Deferred, SHUTDOWN, Stopping, TagBusy, check_shutdown};
use crate::{
    application::{
        FileScanError, SourceChanged, diagnostics, duplicates::DuplicateError, root_key,
    },
    domain::{
        admission::{CLEANUP_WORK_STAGE, DUPLICATE_WORK_STAGE},
        duplicates::{DuplicateGroup, DuplicateState},
        jobs::{JobKind, JobRecovery, JobStatus},
    },
    infrastructure::{
        discovery::ReadChanged,
        filesystem::{activity::MoveBusy, lyrics},
        providers::ProviderRequestError,
        storage::DuplicateReceipt,
    },
};

const TASK_SLOTS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
const REPAIR_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(super) struct ClaimRetry {
    position: i64,
    not_before: Timestamp,
    delay: Duration,
}

struct DispatchStore<'a> {
    app: &'a Application,
    admitted: &'a [(&'a str, i64)],
    receipt: Option<&'a Mutex<Option<DuplicateReceipt>>>,
}

impl Storage for DispatchStore<'_> {
    type Error = anyhow::Error;

    async fn claim_next(&self, now: Timestamp, slots: NonZeroUsize) -> Result<Dispatch> {
        {
            let mut retries = self.app.queue.claim_retries.lock().unwrap();
            if !retries.is_empty() {
                let admitted: HashSet<_> = self.admitted.iter().copied().collect();
                retries.retain(|id, retry| admitted.contains(&(id.as_str(), retry.position)));
            }
        }
        if self.admitted.is_empty() {
            return Ok(Dispatch::Idle { next_wake_at: None });
        }
        let root = root_key(&self.app.root)?;
        let mut next_wake_at = None;
        for &(id, position) in self.admitted {
            if self.app.shutdown.requested() {
                break;
            }
            let prior = self
                .app
                .queue
                .claim_retries
                .lock()
                .unwrap()
                .get(id)
                .copied();
            let deadline = if let Some(prior) = prior.filter(|retry| now < retry.not_before) {
                Some(prior.not_before)
            } else {
                let result = self
                    .app
                    .store
                    .claim_task(id, position, &root, now, slots)
                    .await;
                let mut retries = self.app.queue.claim_retries.lock().unwrap();
                match result {
                    Ok(dispatch) => {
                        retries.remove(id);
                        match dispatch {
                            claimed @ Dispatch::Claimed(_) => return Ok(claimed),
                            Dispatch::Idle { next_wake_at } => next_wake_at,
                        }
                    }
                    Err(error) => {
                        // The claim was rolled back. Its reservation still
                        // participates in FIFO, while other admitted runs can start.
                        let delay = prior.map_or(Duration::from_secs(1), |retry| {
                            (retry.delay * 2).min(REPAIR_INTERVAL)
                        });
                        let not_before = SystemClock.now().saturating_add(delay.as_millis() as i64);
                        retries.insert(
                            id.to_owned(),
                            ClaimRetry {
                                position,
                                not_before,
                                delay,
                            },
                        );
                        let detail = diagnostics::error_message(&error);
                        tracing::warn!(run = %id, %detail, "could not claim task");
                        Some(not_before)
                    }
                }
            };
            next_wake_at = next_wake_at.into_iter().chain(deadline).min();
        }
        Ok(Dispatch::Idle { next_wake_at })
    }

    async fn complete(&self, report: &Report, now: Timestamp, jitter: u64) -> Result<bool> {
        self.app
            .store
            .complete_task_with_receipt(report, now, jitter, self.receipt)
            .await
    }
}

struct Worker {
    run: String,
    claim: Option<(WorkId, u64)>,
}

impl Application {
    pub(in crate::application) async fn work(self) {
        SHUTDOWN
            .scope(self.shutdown.subscribe(), self.dispatch())
            .await;
    }

    async fn dispatch(&self) {
        let mut delay = Duration::from_secs(1);
        while !self.shutdown.requested() {
            match self.recover_startup().boxed().await {
                Ok(()) => break,
                Err(error) if error.is::<Stopping>() => return,
                Err(error) => {
                    let detail = diagnostics::error_message(&error);
                    tracing::warn!(%detail, "could not recover task state at startup");
                }
            }
            tokio::select! {
                _ = self.shutdown.wait() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(REPAIR_INTERVAL);
        }
        if self.shutdown.requested() {
            return;
        }
        self.queue.ready.send_replace(true);
        let mut active = HashSet::new();
        let mut tasks = HashMap::<_, Worker>::new();
        let mut workers = JoinSet::new();
        let mut repair_due = Instant::now() + REPAIR_INTERVAL;
        let mut db_due = Instant::now();
        let mut db_delay = Duration::from_secs(1);
        loop {
            if !self.shutdown.requested() && Instant::now() >= repair_due {
                if let Err(error) = self.repair_pending().boxed().await
                    && !error.is::<Stopping>()
                {
                    tracing::warn!(%error, "could not reconcile pending filesystem operations");
                }
                repair_due = Instant::now() + REPAIR_INTERVAL;
            }

            let mut wake_at = repair_due;
            if self.shutdown.requested() {
                if workers.is_empty() {
                    break;
                }
            } else if Instant::now() < db_due {
                wake_at = wake_at.min(db_due);
            } else {
                let dispatch = async {
                    let plan = tokio::select! {
                        biased;
                        _ = self.shutdown.wait() => return Ok(Dispatch::Idle { next_wake_at: None }),
                        plan = self.admission_plan().boxed() => plan?,
                    };
                    let mut admitted = Vec::new();
                    for node in &plan {
                        if active.contains(&node.id)
                            || node.status.is_terminal()
                            || !node.blockers.is_empty()
                        {
                            continue;
                        }
                        admitted.push((node.id.as_str(), node.position));
                    }
                    self.task_engine(&admitted, None).claim_next().await
                }
                .await;
                match dispatch {
                    // A transaction already entering COMMIT may have won the
                    // race with SIGTERM. Leave that claim for the release pass.
                    Ok(Dispatch::Claimed(_)) if self.shutdown.requested() => {}
                    Ok(Dispatch::Claimed(claim)) => {
                        db_delay = Duration::from_secs(1);
                        let worker = Worker {
                            run: claim.id().run.clone(),
                            claim: Some((claim.id().clone(), claim.generation())),
                        };
                        let app = self.clone();
                        let handle = workers.spawn(async move {
                            SHUTDOWN
                                .scope(app.shutdown.subscribe(), app.run_task(claim).boxed())
                                .await
                        });
                        active.insert(worker.run.clone());
                        tasks.insert(handle.id(), worker);
                        self.wake.notify_one();
                    }
                    Ok(Dispatch::Idle { next_wake_at }) => {
                        db_delay = Duration::from_secs(1);
                        if let Some(at) = next_wake_at {
                            let delay = Duration::from_millis(
                                at.saturating_sub(SystemClock.now()).max(0) as u64,
                            );
                            wake_at = wake_at.min(Instant::now() + delay.min(REPAIR_INTERVAL));
                        }
                    }
                    Err(error) => {
                        let detail = diagnostics::error_message(&error);
                        tracing::warn!(%detail, "could not dispatch a task");
                        db_due = Instant::now() + db_delay;
                        db_delay = (db_delay * 2).min(REPAIR_INTERVAL);
                        wake_at = wake_at.min(db_due);
                    }
                }
            }

            let accepting = !self.shutdown.requested();
            if !accepting && workers.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                Some(result) = workers.join_next_with_id(), if !workers.is_empty() => {
                    let (id, error) = match result {
                        Ok((id, ())) => (id, None),
                        Err(error) => (error.id(), Some(error)),
                    };
                    if let Some(worker) = tasks.remove(&id) {
                        active.remove(&worker.run);
                        if worker.claim.is_none() {
                            self.clear_task_runtime(&worker.run);
                        }
                        if let Some(error) = error {
                            let detail = format!("Task worker stopped: {error}");
                            tracing::error!(run = %worker.run, %detail);
                            let app = self.clone();
                            if let Some((claim, generation)) = worker.claim {
                                app.clear_task_runtime(&claim.step);
                                // Keep the run reserved while reporting an abnormal worker exit.
                                let handle = workers.spawn(async move {
                                    let receipt = Mutex::new(None);
                                    app.persist_dispatch(&claim.step, || async {
                                        app.store.interrupt_task_with_receipt(
                                            &claim, generation, &detail, Some(&receipt),
                                        ).await
                                    }).await;
                                    if claim.stage == DUPLICATE_WORK_STAGE {
                                        let outcome = receipt.into_inner().unwrap();
                                        let result = match outcome {
                                            Some(outcome) => Ok(app.persist_dispatch(&claim.step, || {
                                                app.store.render_duplicate_receipt(&outcome)
                                            }).await),
                                            None => Err(anyhow::anyhow!(detail)),
                                        };
                                        app.answer_deletion(&claim.step, result);
                                    }
                                });
                                active.insert(worker.run.clone());
                                tasks.insert(handle.id(), Worker { run: worker.run, claim: None });
                            }
                        }
                    }
                }
                _ = self.shutdown.wait(), if accepting => {}
                _ = self.wake.notified(), if accepting => {}
                _ = sleep_until(wake_at), if accepting => {}
            }
        }
        // No workers can still publish under these claims. Reuse startup's
        // transaction to release them with their journals and budgets intact.
        self.persist_dispatch("shutdown recovery", || async {
            let root = root_key(&self.root)?;
            self.store.recover_queue(&root, SystemClock.now()).await
        })
        .await;
    }

    fn task_engine<'a>(
        &'a self,
        admitted: &'a [(&'a str, i64)],
        receipt: Option<&'a Mutex<Option<DuplicateReceipt>>>,
    ) -> Engine<DispatchStore<'a>, SystemClock> {
        Engine::new(
            DispatchStore {
                app: self,
                admitted,
                receipt,
            },
            SystemClock,
            TASK_SLOTS,
        )
    }

    async fn run_task(&self, claim: Claim) {
        let receipt = Mutex::new(None);
        let engine = self.task_engine(&[], Some(&receipt));
        let executor = JobExecutor {
            app: self,
            duplicate_reply: Mutex::new(None),
        };
        let report = engine.execute(claim, &executor).await;
        let id = report.claim().id();
        if id.stage == "run"
            && let Err(error) = self.save_job_stages(&id.step).await
        {
            tracing::warn!(job = %id.step, %error, "could not save stage progress");
        }
        if report.is_suspended() {
            self.telemetry.flush_usage(&id.step).await;
            self.clear_task_runtime(&id.step);
            return;
        }
        if id.stage == "run" {
            self.clear_task_runtime(&id.step);
        } else {
            self.queue.cancellations.lock().unwrap().remove(&id.step);
        }
        // A failed commit can also be a lost acknowledgement. Retain the
        // report and retry only the transaction, using its original claim.
        self.persist_dispatch(&id.step, || engine.complete(&report))
            .await;
        if id.stage != "run"
            && let Some(failure) = self
                .persist_dispatch(&id.step, || self.store.operation_terminal(&id.step))
                .await
        {
            self.clear_task_runtime(&id.step);
            if id.stage == DUPLICATE_WORK_STAGE {
                let reply = executor.duplicate_reply.into_inner().unwrap();
                let outcome = receipt.into_inner().unwrap();
                let committed = match outcome {
                    Some(outcome) if reply.as_ref().is_none_or(Result::is_err) => Some(
                        self.persist_dispatch(&id.step, || {
                            self.store.render_duplicate_receipt(&outcome)
                        })
                        .await,
                    ),
                    _ => None,
                };
                let retained = if failure.is_some() {
                    self.persist_dispatch(&id.step, || self.store.duplicate_request_group(&id.step))
                        .await
                        .filter(|group| group.state == DuplicateState::Deleting)
                } else {
                    None
                };
                let result = committed.or(retained).map(Ok).or(reply).unwrap_or_else(|| {
                    Err(anyhow::anyhow!(failure.unwrap_or_else(|| {
                        "The duplicate deletion ended without a result".into()
                    })))
                });
                self.answer_deletion(&id.step, result);
            }
        }
    }

    async fn persist_dispatch<T, F: Future<Output = Result<T>>>(
        &self,
        task: &str,
        mut update: impl FnMut() -> F,
    ) -> T {
        let mut delay = Duration::from_secs(1);
        loop {
            match update().await {
                Ok(value) => return value,
                Err(error) => {
                    let detail = diagnostics::error_message(&error);
                    tracing::warn!(%task, %detail, "could not persist task state");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(REPAIR_INTERVAL);
                }
            }
        }
    }

    fn clear_task_runtime(&self, id: &str) {
        self.queue.cancellations.lock().unwrap().remove(id);
        self.activity.forget_job(id);
        self.telemetry.clear_progress(id);
        for lease in self.queue.scopes.lock().unwrap().held.values_mut() {
            lease.other_job_waiters.retain(|(waiter, _)| waiter != id);
        }
    }
}

struct JobExecutor<'a> {
    app: &'a Application,
    duplicate_reply: Mutex<Option<Result<DuplicateGroup>>>,
}

#[derive(Debug)]
struct ReplayUnverified;

impl std::fmt::Display for ReplayUnverified {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("The previous attempt has no checkpoint that permits safe replay")
    }
}

impl std::error::Error for ReplayUnverified {}

impl Executor for JobExecutor<'_> {
    async fn execute(&self, claim: &Claim) -> Attempt {
        let id = claim.id();
        if id.stage == DUPLICATE_WORK_STAGE {
            let result = self.run_duplicate(&id.step).boxed().await;
            let attempt = match &result {
                Ok(_) => Attempt::Succeeded,
                Err(error) => classify(&id.step, error),
            };
            self.duplicate_reply.lock().unwrap().replace(result);
            return attempt;
        }
        match self.run(claim).boxed().await {
            Ok(()) => Attempt::Succeeded,
            Err(error) => classify(&id.step, &error),
        }
    }

    async fn verify(&self, claim: &Claim, _: &Failure) -> Verification {
        match self.readback(claim.id()).await {
            Ok(result) => result,
            Err(error) => Verification::Uncertain(diagnostics::error_message(&error)),
        }
    }
}

impl JobExecutor<'_> {
    async fn checked_operation_parent(&self, operation: &str) -> Result<String> {
        let (parent, root) = self
            .app
            .store
            .operation_owner(operation)
            .await?
            .context("claimed operation is missing")?;
        if root_key(&self.app.root)? != root {
            return Err(ReplayUnverified.into());
        }
        Ok(parent)
    }

    async fn run_duplicate(&self, operation: &str) -> Result<DuplicateGroup> {
        self.checked_operation_parent(operation).await?;
        self.app.run_duplicate_request(operation).await
    }

    async fn run(&self, claim: &Claim) -> Result<()> {
        let app = self.app;
        let id = claim.id();
        if id.stage == CLEANUP_WORK_STAGE {
            let parent = self.checked_operation_parent(&id.step).await?;
            let (stop, signal) = watch::channel(false);
            app.queue
                .cancellations
                .lock()
                .unwrap()
                .insert(id.step.clone(), stop);
            return CANCEL
                .scope(signal, app.run_manual_cleanup(&parent, &id.step).boxed())
                .await;
        }
        let job = app
            .store
            .get(&id.step)
            .await?
            .context("claimed task is missing")?;
        if job.status.is_terminal() {
            return Ok(());
        }
        check_shutdown()?;
        if claim.is_retry()
            && !app.store.cancel_requested(&id.step).await?
            && app.store.recovery_capability(&id.step).await? == JobRecovery::Unavailable
        {
            return Err(ReplayUnverified.into());
        }
        app.execute_step(&job, id.run != id.step).boxed().await
    }

    async fn readback(&self, id: &WorkId) -> Result<Verification> {
        let app = self.app;
        let store = &app.store;
        if id.stage == DUPLICATE_WORK_STAGE {
            let verification = app.verify_duplicate_request(&id.step).await?;
            if verification == Verification::Applied
                && let Some(group) = app.committed_duplicate_request(&id.step).await?
            {
                self.duplicate_reply.lock().unwrap().replace(Ok(group));
            }
            return Ok(verification);
        }
        if id.stage == CLEANUP_WORK_STAGE {
            let Some((parent, _)) = store.operation_owner(&id.step).await? else {
                return Ok(Verification::Uncertain(
                    "The cleanup operation is missing".into(),
                ));
            };
            let operation = store
                .cleanup_operation(&parent, &id.step)
                .await?
                .context("cleanup operation is missing")?;
            return Ok(if operation.status == JobStatus::Interrupted {
                Verification::Uncertain(
                    operation
                        .error
                        .unwrap_or_else(|| "Cleanup needs verification".into()),
                )
            } else if operation.status.is_terminal() {
                Verification::Applied
            } else {
                self.cleanup_replay(&id.step).await?
            });
        }
        let snapshot = store
            .snapshot(&id.step)
            .await?
            .context("task result is missing")?;
        if snapshot.status == JobStatus::Interrupted {
            return Ok(Verification::Uncertain(
                "The operation was interrupted while reconciling its effects".into(),
            ));
        }
        if snapshot.status.is_terminal() {
            return Ok(Verification::Applied);
        }
        if matches!(snapshot.kind, JobKind::CleanupScan | JobKind::LibraryDelete)
            && store.cleanup_operation(&id.step, &id.step).await?.is_some()
            && store.recovery_capability(&id.step).await? != JobRecovery::Unavailable
        {
            return self.cleanup_replay(&id.step).await;
        }
        if store.has_pending_publication(&id.step).await?
            || store.recovery_capability(&id.step).await? == JobRecovery::Unavailable
        {
            return Ok(Verification::Uncertain(
                "The saved operation does not prove that its effects can be replayed safely".into(),
            ));
        }
        Ok(Verification::Unchanged)
    }

    async fn cleanup_replay(&self, operation: &str) -> Result<Verification> {
        // A cleanup journal can replay an authorized publication by checking
        // its saved phase, identity, and inventory receipt before any new IO.
        Ok(self
            .app
            .store
            .cleanup_replay_issue(operation)
            .await?
            .map_or(Verification::Unchanged, Verification::Uncertain))
    }
}

fn classify(id: &str, error: &anyhow::Error) -> Attempt {
    if error.is::<Stopping>() {
        return Attempt::Suspended;
    }
    if matches!(
        error.downcast_ref::<DuplicateError>(),
        Some(DuplicateError::Cancelled)
    ) {
        return Attempt::Cancelled;
    }
    let detail = diagnostics::error_message(error);
    if let Some(wait) = error.downcast_ref::<Deferred>() {
        let pending = resource_wait(ResourceReason::Contention(detail), wait.delay);
        return if wait.diagnostic.is_some() {
            Attempt::Reconcile(pending)
        } else {
            Attempt::Wait(pending)
        };
    }
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == ErrorKind::StorageFull)
            || cause.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOSPC)
    }) {
        return Attempt::Wait(resource_wait(
            ResourceReason::Unavailable(detail),
            REPAIR_INTERVAL,
        ));
    }
    let kind = failure_kind(error);
    tracing::warn!(job = %id, ?kind, %detail, "task attempt failed");
    let effects = match kind {
        // The transaction that saves the decision checks for a committed
        // business result. A new attempt must verify any prior publication.
        FailureKind::Retry(RetryClass::DatabaseConnection | RetryClass::DatabaseDeadlock) => {
            Effects::None
        }
        _ => Effects::Uncertain,
    };
    Attempt::Failed {
        failure: Failure { kind, detail },
        effects,
    }
}

fn resource_wait(reason: ResourceReason, delay: Duration) -> ResourceWait {
    let delay_ms = i64::try_from(delay.as_millis())
        .unwrap_or(i64::MAX)
        .max(100);
    ResourceWait {
        reason,
        wake: Wake::At(SystemClock.now().saturating_add(delay_ms)),
    }
}

pub(in crate::application) fn failure_kind(error: &anyhow::Error) -> FailureKind {
    use FailureKind::{Internal, Permanent, Retry};

    if error.is::<DuplicateError>() {
        return Permanent;
    }

    if let Some(request) = error.downcast_ref::<ProviderRequestError>() {
        return Retry(match request {
            ProviderRequestError::Network => RetryClass::Network,
            ProviderRequestError::Upstream(_) => RetryClass::Upstream,
        });
    }
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<sqlx::Error>() {
            return match error {
                sqlx::Error::Io(_)
                | sqlx::Error::PoolTimedOut
                | sqlx::Error::WorkerCrashed
                | sqlx::Error::BeginFailed => Retry(RetryClass::DatabaseConnection),
                sqlx::Error::Database(database) => match database.code().as_deref() {
                    Some(
                        "40001" | "40P01" | "55P03" | "5" | "6" | "261" | "262" | "517" | "518"
                        | "773",
                    ) => Retry(RetryClass::DatabaseDeadlock),
                    Some(code)
                        if code.starts_with("08")
                            || matches!(code, "57P01" | "57P02" | "57P03" | "53300") =>
                    {
                        Retry(RetryClass::DatabaseConnection)
                    }
                    Some("42501") => Permanent,
                    Some(code) if code.starts_with("42") => Internal,
                    _ if !matches!(database.kind(), sqlx::error::ErrorKind::Other) => Internal,
                    _ => Retry(RetryClass::Unknown),
                },
                _ => Internal,
            };
        }
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            return match error.status() {
                Some(status) if status.is_server_error() => Retry(RetryClass::Upstream),
                Some(status) if status == reqwest::StatusCode::REQUEST_TIMEOUT => {
                    Retry(RetryClass::Network)
                }
                Some(_) => Permanent,
                None if error.is_timeout() || error.is_connect() || error.is_body() => {
                    Retry(RetryClass::Network)
                }
                None if error.is_builder() || error.is_decode() => Permanent,
                None => Retry(RetryClass::Unknown),
            };
        }
        if let Some(error) = cause.downcast_ref::<tokio::task::JoinError>() {
            return if error.is_panic() {
                FailureKind::Panic
            } else {
                Internal
            };
        }
        if cause.is::<ReplayUnverified>() {
            return Internal;
        }
        if cause.is::<ReadChanged>()
            || cause.is::<SourceChanged>()
            || cause.downcast_ref::<TagBusy>() == Some(&TagBusy::Changed)
        {
            return Retry(RetryClass::FileChanged);
        }
        if let Some(error) = cause.downcast_ref::<FileScanError>() {
            return match error {
                FileScanError::Changed => Retry(RetryClass::FileChanged),
                FileScanError::Busy => Retry(RetryClass::FileIo),
                FileScanError::Invalid | FileScanError::Unavailable => Permanent,
            };
        }
        if cause.is::<MoveBusy>() || cause.downcast_ref::<TagBusy>() == Some(&TagBusy::Locked) {
            return Retry(RetryClass::FileIo);
        }
        if cause.is::<lyrics::Conflict>() || cause.is::<lofty::error::LoftyError>() {
            return Permanent;
        }
        if cause.is::<serde_json::Error>() {
            return Internal;
        }
        let io = cause
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
            .or_else(|| {
                cause
                    .downcast_ref::<rustix::io::Errno>()
                    .map(|error| std::io::Error::from(*error).kind())
            });
        if let Some(kind) = io {
            return match kind {
                ErrorKind::Interrupted
                | ErrorKind::WouldBlock
                | ErrorKind::TimedOut
                | ErrorKind::ResourceBusy
                | ErrorKind::StaleNetworkFileHandle => Retry(RetryClass::FileIo),
                ErrorKind::PermissionDenied
                | ErrorKind::InvalidInput
                | ErrorKind::InvalidData
                | ErrorKind::Unsupported
                | ErrorKind::NotFound
                | ErrorKind::NotADirectory
                | ErrorKind::IsADirectory
                | ErrorKind::AlreadyExists
                | ErrorKind::UnexpectedEof
                | ErrorKind::ReadOnlyFilesystem => Permanent,
                _ => Retry(RetryClass::Unknown),
            };
        }
    }
    Retry(RetryClass::Unknown)
}
