use std::{num::NonZeroUsize, sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use task_engine::{
    Claim, Dependency, Dispatch, Failure, FailureKind, Readiness, Report, Requirement, Status,
    Terminal, Timestamp, Wait, Wake, Work, WorkId, WorkSpec,
};
use uuid::Uuid;

use super::{
    DuplicateReceipt, Pool, Store, enum_value, recovery::start_job_attempt,
    workflows::finish_task_run,
};
use crate::domain::{diagnostics::FileError, diagnostics::FileErrorStage, jobs::JobStatus};

mod operations;

pub(super) fn work_id(run: &str, job: &str) -> WorkId {
    WorkId {
        run: run.into(),
        step: job.into(),
        stage: "run".into(),
        item: job.into(),
    }
}

pub(super) fn new_work(run: &str, job: &str, predecessor: Option<&str>) -> Work {
    Work::new(WorkSpec {
        id: work_id(run, job),
        // The job ID addresses the accepted configuration and its frozen input records.
        input_version: job.into(),
        dependencies: predecessor
            .into_iter()
            .map(|job| Dependency {
                predecessor: work_id(run, job),
                requirement: Requirement::Completion,
            })
            .collect(),
        discovery_deadline: None,
    })
}

macro_rules! insert_work {
    ($conn:expr, $run:expr, $job:expr, $prior:expr) => {{
        let run: &str = $run;
        let job: &str = $job;
        let work = $crate::infrastructure::storage::dispatch::new_work(run, job, $prior);
        sqlx::query(
            "INSERT INTO task_work (step_id, job_id, run_id, queue_id, payload, state)
             VALUES ($1, $1, $2, $2, $3, 'pending')",
        )
        .bind(job)
        .bind(run)
        .bind(serde_json::to_string(&work)?)
        .execute($conn)
        .await?;
    }};
}

macro_rules! read_work {
    ($conn:expr, $job:expr) => {{
        let payload: Option<String> =
            sqlx::query_scalar("SELECT payload FROM task_work WHERE step_id = $1")
                .bind($job)
                .fetch_optional($conn)
                .await?;
        payload
            .map(|payload| serde_json::from_str::<task_engine::Work>(&payload))
            .transpose()?
    }};
}

macro_rules! save_work {
    ($conn:expr, $work:expr, $token:expr) => {{
        let work = $work;
        let (state, wake_at) = $crate::infrastructure::storage::dispatch::projection(work)?;
        let token: Option<&str> = $token;
        sqlx::query(
            "UPDATE task_work SET payload = $2, state = $3, wake_at = $4,
                claim_token = CASE WHEN $3 = 'running' THEN COALESCE($5, claim_token) END
             WHERE step_id = $1 AND run_id = $6",
        )
        .bind(&work.spec().id.step)
        .bind(serde_json::to_string(work)?)
        .bind(state)
        .bind(wake_at)
        .bind(token)
        .bind(&work.spec().id.run)
        .execute($conn)
        .await?;
    }};
}

pub(super) use operations::cleanup_receipt;
use operations::projection_for_operation;
pub(super) use operations::{
    cancel_operation_work, insert_operation_work, new_operation_work, recover_operation_claims,
    settle_duplicate_receipt,
};
pub(super) use {insert_work, read_work, save_work};

pub(super) fn projection(work: &Work) -> Result<(&'static str, Option<Timestamp>)> {
    Ok(match work.status() {
        Status::Pending => ("pending", None),
        Status::Running { .. } => ("running", None),
        Status::Finished(_) => ("finished", None),
        Status::Cancelled => ("cancelled", None),
        Status::Waiting(Wait::Retry { not_before }) => ("waiting", Some(*not_before)),
        Status::Waiting(Wait::Resource(wait)) => {
            let at = match &wait.wake {
                Wake::At(at)
                | Wake::Signal {
                    deadline: Some(at), ..
                } => *at,
                Wake::Signal { deadline: None, .. } => anyhow::bail!("task wait has no wake time"),
            };
            ("waiting", Some(at))
        }
    })
}

macro_rules! pending_task_effects {
    ($conn:expr, $job:expr) => {{
        let pending: bool = sqlx::query_scalar(concat!(
            "SELECT ",
            pending_publication!(),
            " OR ",
            $crate::infrastructure::storage::queue::cleanup_checkpoint_pending!(),
        ))
        .bind($job)
        .fetch_one($conn)
        .await?;
        pending
    }};
}
pub(super) use pending_task_effects;

macro_rules! end_attempt {
    ($conn:expr, $job:expr, $now:expr) => {
        sqlx::query("UPDATE run_attempts SET ended_at = $2 WHERE job_id = $1 AND ended_at IS NULL")
            .bind($job)
            .bind($now)
            .execute($conn)
            .await?;
    };
}
pub(super) use end_attempt;

macro_rules! settle_receipt {
    ($conn:expr, $job:expr, $work:expr, $status:expr) => {{
        let status: $crate::domain::jobs::JobStatus = $status;
        let receipt: Option<String> =
            sqlx::query_scalar("SELECT failure FROM job_failures WHERE job_id = $1")
                .bind($job)
                .fetch_optional($conn)
                .await?;
        let work = $work;
        work.settle($crate::infrastructure::storage::dispatch::receipt_outcome(
            status,
            receipt.as_deref(),
        )?);
    }};
}
pub(super) use settle_receipt;

macro_rules! compact_task_receipts {
    ($conn:expr, $root:expr, $run:expr, $now:expr, $finish_run:expr) => {{
        use $crate::infrastructure::storage::dispatch::{read_work, save_work, settle_receipt};
        let run: Option<&str> = $run;
        let terminal: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT w.job_id, w.run_id, j.status FROM task_work w JOIN jobs j ON j.id = w.job_id
             WHERE j.root_key = $1 AND w.queue_id IS NOT NULL
               AND (CAST($2 AS TEXT) IS NULL OR w.run_id = $2)
               AND w.state IN ('running', 'waiting') AND j.status NOT IN ('queued', 'running')",
        )
        .bind($root)
        .bind(run)
        .fetch_all($conn)
        .await?;
        for (job, run, status) in terminal {
            let status = $crate::infrastructure::storage::enum_value::<
                crate::domain::jobs::JobStatus,
            >(&status)?;
            let mut work =
                read_work!($conn, &job).expect("the queue lock protects the selected work");
            settle_receipt!($conn, &job, &mut work, status);
            save_work!($conn, &work, None);
            $crate::infrastructure::storage::dispatch::end_attempt!($conn, &job, $now);
            if $finish_run && run != job {
                $crate::infrastructure::storage::workflows::finish_task_run!($conn, &run, $now);
            }
        }
    }};
}
pub(super) use compact_task_receipts;

pub(super) fn receipt_outcome(
    status: JobStatus,
    receipt: Option<&str>,
) -> Result<Option<Terminal>> {
    let detail = receipt
        .map(serde_json::from_str::<FileError>)
        .transpose()?
        .map_or_else(
            || format!("The job ended with status {status:?}"),
            |error| error.message,
        );
    Ok(match status {
        JobStatus::Completed | JobStatus::PartiallyCompleted => Some(Terminal::Succeeded),
        JobStatus::Failed | JobStatus::PartiallyFailed => Some(Terminal::Failed(Failure {
            kind: FailureKind::Permanent,
            detail,
        })),
        JobStatus::Interrupted => Some(needs_review(detail)),
        JobStatus::Cancelled => None,
        JobStatus::Queued | JobStatus::Running => anyhow::bail!("job has no terminal receipt"),
    })
}

fn needs_review(detail: String) -> Terminal {
    Terminal::NeedsReview {
        failure: Failure {
            kind: FailureKind::Internal,
            detail,
        },
        reason: "The task has no safe, committed outcome".into(),
    }
}

fn terminal_projection(status: &Status) -> (JobStatus, Option<&'static str>, Option<FileError>) {
    let (status, reason, detail) = match status {
        Status::Cancelled => (JobStatus::Cancelled, None, None),
        Status::Finished(Terminal::Succeeded) => (JobStatus::Completed, None, None),
        Status::Finished(Terminal::Failed(Failure {
            kind: FailureKind::Permanent,
            detail,
        })) => (JobStatus::Failed, Some("task_failed"), Some(detail.clone())),
        Status::Finished(Terminal::RetryExhausted(failure)) => (
            JobStatus::Failed,
            Some("retry_exhausted"),
            Some(failure.detail.clone()),
        ),
        Status::Finished(Terminal::ResourceTimedOut(reason)) => (
            JobStatus::Failed,
            Some("resource_timeout"),
            Some(format!("Resource wait timed out: {reason:?}")),
        ),
        Status::Finished(Terminal::NeedsReview { failure, reason }) => (
            JobStatus::Interrupted,
            Some("task_interrupted"),
            Some(format!("{}: {reason}", failure.detail)),
        ),
        Status::Finished(Terminal::Failed(failure)) => (
            JobStatus::Interrupted,
            Some("task_interrupted"),
            Some(failure.detail.clone()),
        ),
        other => (
            JobStatus::Interrupted,
            Some("task_interrupted"),
            Some(format!("Unexpected work outcome: {other:?}")),
        ),
    };
    let failure = detail.map(|message| FileError {
        stage: FileErrorStage::Verify,
        message,
    });
    (status, reason, failure)
}

macro_rules! finish_task {
    ($conn:expr, $work:expr, $status:expr, $now:expr) => {{
        Box::pin(async {
            let work = $work;
            let id = work.spec().id.clone();
            let status: JobStatus = $status;
            let now: Timestamp = $now;
            if !status.is_terminal() {
                let mut projection = terminal_projection(work.status());
                if projection.0 != JobStatus::Interrupted && pending_task_effects!($conn, &id.step)
                {
                    let failure = match work.status() {
                        Status::Finished(
                            Terminal::RetryExhausted(failure) | Terminal::Failed(failure),
                        ) => failure.clone(),
                        _ => Failure {
                            kind: FailureKind::Internal,
                            detail: "The task ended without confirming its effects".into(),
                        },
                    };
                    work.settle(Some(Terminal::NeedsReview {
                        failure,
                        reason: "The task still has a publication that requires reconciliation"
                            .into(),
                    }));
                    projection = terminal_projection(work.status());
                }
                let (status, reason, failure) = projection;
                // An applied result can survive cancellation of its owning run.
                let confirmed = matches!(work.status(), Status::Finished(Terminal::Succeeded));
                transition_job!(
                    $conn,
                    &id.step,
                    status,
                    reason,
                    failure.as_ref(),
                    now,
                    confirmed
                );
            }
            save_work!($conn, &*work, None);
            end_attempt!($conn, &id.step, now);
            if id.run != id.step {
                finish_task_run!($conn, &id.run, now);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    }};
}

macro_rules! locked_job_status {
    ($conn:expr, $id:expr) => {{
        let status: String = sqlx::query_scalar(
            "UPDATE jobs SET revision = revision WHERE id = $1 RETURNING status",
        )
        .bind($id)
        .fetch_one($conn)
        .await?;
        enum_value::<JobStatus>(&status)?
    }};
}

#[derive(Clone, Copy)]
pub(crate) struct TaskSlots<'a> {
    pub limit: NonZeroUsize,
    pub parked_tokens: &'a str,
}

pub(crate) enum ParkedTask {
    Waiting,
    Acquired { cancelling: bool },
    Cancelled,
    Ended,
}

fn task_slot_count(postgres: bool) -> &'static str {
    macro_rules! count {
        ($parked:literal) => {
            concat!(
                "SELECT COUNT(*) FROM task_work w JOIN jobs j ON j.id = w.job_id
                 WHERE w.state = 'running' AND j.root_key = $1
                   AND COALESCE(w.claim_token, '') NOT IN (",
                $parked,
                ")",
            )
        };
    }
    if postgres {
        count!("SELECT jsonb_array_elements_text(CAST($2 AS jsonb))")
    } else {
        count!("SELECT value FROM json_each($2)")
    }
}

macro_rules! task_slots_full {
    ($conn:expr, $root:expr, $slots:expr, $postgres:expr) => {{
        let occupied: i64 = sqlx::query_scalar(task_slot_count($postgres))
            .bind($root)
            .bind($slots.parked_tokens)
            .fetch_one($conn)
            .await?;
        usize::try_from(occupied)? >= $slots.limit.get()
    }};
}

macro_rules! lock_cleanup_owner {
    ($conn:expr, $id:expr) => {{
        sqlx::query(
            "UPDATE jobs SET revision = revision
             WHERE id = (SELECT job_id FROM cleanup_operations WHERE id = $1)",
        )
        .bind($id)
        .execute($conn)
        .await?;
    }};
}

impl Store {
    pub async fn claim_task(
        &self,
        run: &str,
        position: i64,
        current_root: &str,
        now: Timestamp,
        slots: NonZeroUsize,
    ) -> Result<Dispatch> {
        let token = Uuid::new_v4().to_string();
        self.claim_task_with_slots(
            run,
            position,
            current_root,
            now,
            TaskSlots {
                limit: slots,
                parked_tokens: "[]",
            },
            &token,
        )
        .await
    }

    pub(crate) async fn claim_task_with_slots(
        &self,
        run: &str,
        position: i64,
        current_root: &str,
        now: Timestamp,
        slots: TaskSlots<'_>,
        token: &str,
    ) -> Result<Dispatch> {
        let (dispatch, committed) =
            Box::pin(self.claim_task_transaction(run, position, current_root, now, slots, token))
                .await?;
        self.resolve_claim_commit(dispatch, committed, token).await
    }

    async fn claim_task_transaction(
        &self,
        run: &str,
        position: i64,
        current_root: &str,
        now: Timestamp,
        slots: TaskSlots<'_>,
        token: &str,
    ) -> Result<(Dispatch, sqlx::Result<()>)> {
        let postgres = matches!(&self.pool, Pool::Postgres(_));
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let dispatch = 'candidate: {
                let idle = Dispatch::Idle { next_wake_at: None };
                let refresh = Dispatch::Idle {
                    next_wake_at: Some(now),
                };
                let run_row: Option<(String, bool, bool)> = sqlx::query_as(
                    "SELECT j.root_key, j.kind = 'workflow', j.cancel_requested = 1
                     FROM jobs j JOIN queue_entries q ON q.job_id = j.id
                     WHERE j.id = $1 AND q.position = $2 AND j.status IN ('queued', 'running')
                       AND (j.kind <> 'library_delete' OR EXISTS (
                           SELECT 1 FROM library_delete_confirmations c
                           JOIN cleanup_operations o ON o.id = c.job_id AND o.position IS NULL
                           WHERE c.job_id = j.id
                       ))",
                )
                .bind(run)
                .bind(position)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((root, workflow, run_cancelled)) = run_row else {
                    break 'candidate operations::claim_operation!(
                        &mut *tx,
                        run,
                        position,
                        current_root,
                        now,
                        slots,
                        postgres,
                        token
                    );
                };

                if root != current_root {
                    let status = if workflow {
                        JobStatus::Interrupted
                    } else {
                        JobStatus::Failed
                    };
                    let failure = FileError {
                        stage: if workflow { FileErrorStage::Verify } else { FileErrorStage::Discover },
                        message: "The music root identifies a different directory than when the run was accepted.".into(),
                    };
                    transition_job!(
                        &mut *tx,
                        run,
                        status,
                        Some("music_root_changed"),
                        Some(&failure),
                        now
                    );
                    let job: Option<String> = if workflow {
                        sqlx::query_scalar(
                            "SELECT job_id FROM task_work WHERE run_id = $1 AND state IN ('running', 'waiting')",
                        )
                        .bind(run)
                        .fetch_optional(&mut *tx)
                        .await?
                    } else {
                        Some(run.to_owned())
                    };
                    if let Some(job) = job
                        && let Some(mut work) = read_work!(&mut *tx, &job)
                    {
                        let mut latest = locked_job_status!(&mut *tx, &job);
                        if !latest.is_terminal() {
                            transition_job!(
                                &mut *tx,
                                &job,
                                JobStatus::Interrupted,
                                Some("music_root_changed"),
                                Some(&failure),
                                now
                            );
                            latest = JobStatus::Interrupted;
                        }
                        settle_receipt!(&mut *tx, &job, &mut work, latest);
                        save_work!(&mut *tx, &work, None);
                    }
                    break 'candidate refresh;
                }

                let active: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM task_work WHERE run_id = $1 AND state = 'running')",
                )
                .bind(run)
                .fetch_one(&mut *tx)
                .await?;
                if active {
                    break 'candidate idle;
                }
                let job = if workflow {
                    let head: Option<(String, String, bool)> = sqlx::query_as(
                        "SELECT s.step_id, j.status, s.cancelled_with_run
                         FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                         WHERE s.run_id = $1 AND j.status IN ('queued', 'running', 'interrupted')
                         ORDER BY s.ordinal LIMIT 1",
                    )
                    .bind(run)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some((job, status, needs_reconciliation)) = head else {
                        finish_task_run!(&mut *tx, run, now);
                        break 'candidate refresh;
                    };
                    if status == "interrupted" || (run_cancelled && !needs_reconciliation) {
                        finish_task_run!(&mut *tx, run, now);
                        break 'candidate refresh;
                    }
                    job
                } else {
                    run.to_owned()
                };
                let id = work_id(run, &job);
                let (payload, wake_at): (String, Option<Timestamp>) =
                    sqlx::query_as("SELECT payload, wake_at FROM task_work WHERE step_id = $1")
                        .bind(&job)
                        .fetch_one(&mut *tx)
                        .await?;
                let mut work: Work = serde_json::from_str(&payload)?;
                ensure!(work.spec().id == id, "work identity changed");
                if let Some(wake_at) = wake_at.filter(|at| now < *at) {
                    break 'candidate Dispatch::Idle {
                        next_wake_at: Some(wake_at),
                    };
                }

                let predecessor = if let Some(dependency) = work.spec().dependencies.first() {
                    read_work!(&mut *tx, &dependency.predecessor.step)
                } else {
                    None
                };
                let readiness = work.readiness(
                    now,
                    |id| {
                        predecessor
                            .as_ref()
                            .filter(|prior| &prior.spec().id == id)
                            .map(Work::status)
                    },
                    |_| 0,
                );
                match readiness {
                    Readiness::Pending(next_wake_at) => {
                        break 'candidate Dispatch::Idle { next_wake_at };
                    }
                    Readiness::Finish(_) => {
                        work.apply_readiness(readiness, now);
                        let status = locked_job_status!(&mut *tx, &job);
                        finish_task!(&mut *tx, &mut work, status, now);
                        break 'candidate refresh;
                    }
                    Readiness::Ready { .. } => {}
                }
                if task_slots_full!(&mut *tx, current_root, slots, postgres) {
                    break 'candidate idle;
                }

                let job_state: Option<(String, bool)> = sqlx::query_as(
                    "UPDATE jobs SET revision = revision WHERE id = $1 RETURNING status, cancel_requested = 1",
                )
                .bind(&job)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((status, cancelled)) = job_state else {
                    break 'candidate idle;
                };
                let status: JobStatus = enum_value(&status)?;
                if status.is_terminal() {
                    settle_receipt!(&mut *tx, &job, &mut work, status);
                    finish_task!(&mut *tx, &mut work, status, now);
                    break 'candidate refresh;
                }
                if cancelled && !pending_task_effects!(&mut *tx, &job) {
                    work.request_cancel();
                    finish_task!(&mut *tx, &mut work, status, now);
                    break 'candidate refresh;
                }

                let Some(claim) = work.apply_readiness(readiness, now) else {
                    finish_task!(&mut *tx, &mut work, status, now);
                    break 'candidate refresh;
                };
                if cancelled {
                    work.request_cancel();
                }
                if workflow {
                    transition_job!(&mut *tx, run, JobStatus::Running, None, None, now);
                    start_job_attempt!(&mut *tx, run, now);
                }
                transition_job!(&mut *tx, &job, JobStatus::Running, None, None, now);
                let reason = if claim.is_retry() {
                    "task_retry"
                } else {
                    "task_resumed"
                };
                start_job_attempt!(&mut *tx, &job, now, reason);
                save_work!(&mut *tx, &work, Some(token));
                Dispatch::Claimed(claim)
            };
            Ok::<_, anyhow::Error>((dispatch, tx.commit().await))
        })
    }

    /// Resolve a parked claim under the queue lock. A pass without slots can
    /// settle a confirmed cancellation with no pending effects.
    pub(crate) async fn dispatch_parked_task(
        &self,
        id: &WorkId,
        generation: u64,
        token: &str,
        root: &str,
        slots: Option<TaskSlots<'_>>,
    ) -> Result<ParkedTask> {
        let postgres = matches!(&self.pool, Pool::Postgres(_));
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let row: Option<(String, bool)> = sqlx::query_as(
                "SELECT w.payload, j.cancel_requested = 1
                 FROM task_work w JOIN jobs j ON j.id = w.job_id
                 WHERE w.step_id = $1 AND w.run_id = $2 AND w.claim_token = $3
                   AND w.state = 'running' AND j.root_key = $4",
            )
            .bind(&id.step)
            .bind(&id.run)
            .bind(token)
            .bind(root)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((payload, cancelled)) = row else {
                tx.rollback().await?;
                return Ok(ParkedTask::Ended);
            };
            let mut work: Work = serde_json::from_str(&payload)?;
            if work.spec().id != *id
                || work.generation() != generation
                || !matches!(work.status(), Status::Running { .. })
            {
                tx.rollback().await?;
                return Ok(ParkedTask::Ended);
            }
            let cancelling = id.stage == "run" && cancelled;
            if cancelling {
                let status = locked_job_status!(&mut *tx, &id.step);
                if !pending_task_effects!(&mut *tx, &id.step) {
                    work.settle(None);
                    finish_task!(
                        &mut *tx,
                        &mut work,
                        status,
                        jiff::Timestamp::now().as_millisecond()
                    );
                    tx.commit().await?;
                    return Ok(ParkedTask::Cancelled);
                }
            }
            let ready = if let Some(slots) = slots
                && !task_slots_full!(&mut *tx, root, slots, postgres)
            {
                ParkedTask::Acquired { cancelling }
            } else {
                ParkedTask::Waiting
            };
            tx.rollback().await?;
            Ok(ready)
        })
    }

    async fn resolve_claim_commit(
        &self,
        dispatch: Dispatch,
        committed: sqlx::Result<()>,
        token: &str,
    ) -> Result<Dispatch> {
        match (dispatch, committed) {
            (dispatch, Ok(())) => Ok(dispatch),
            (Dispatch::Claimed(claim), Err(error)) => {
                // The database can commit before the connection acknowledges it.
                // Keep this invocation's claim until the outcome is known.
                loop {
                    match self.claim_committed(&claim, token).await {
                        Ok(true) => return Ok(Dispatch::Claimed(claim)),
                        Ok(false) => return Err(error.into()),
                        Err(error) => {
                            tracing::warn!(%error, "could not verify claim commit");
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    }
                }
            }
            (_, Err(error)) => Err(error.into()),
        }
    }

    async fn claim_committed(&self, claim: &Claim, token: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            // A token identifies one invocation and is written atomically with
            // its claim. The queue lock orders this read after the uncertain COMMIT.
            let committed: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_work WHERE step_id = $1 AND claim_token = $2
                                AND run_id = $3 AND state = 'running')",
            )
            .bind(&claim.id().step)
            .bind(token)
            .bind(&claim.id().run)
            .fetch_one(&mut *tx)
            .await?;
            // The read already resolved ownership. This transaction only took
            // the queue lock and its release cannot change the claim's outcome.
            let _ = tx.rollback().await;
            Ok(committed)
        })
    }

    pub async fn complete_task(
        &self,
        report: &Report,
        now: Timestamp,
        jitter_sample: u64,
    ) -> Result<bool> {
        self.complete_task_with_receipt(report, now, jitter_sample, None)
            .await
    }

    pub(crate) async fn complete_task_with_receipt(
        &self,
        report: &Report,
        now: Timestamp,
        jitter_sample: u64,
        receipt: Option<&Mutex<Option<DuplicateReceipt>>>,
    ) -> Result<bool> {
        let claim = report.claim();
        let id = claim.id();
        Box::pin(async {
            begin_write!(&self.pool, pool, tx, {
                lock_queue!(&mut *tx);
                let Some(mut work) =
                    read_work!(&mut *tx, &id.step).filter(|work| work.owns_claim(claim))
                else {
                    tx.commit().await?;
                    return Ok(false);
                };
                if id.stage != "run" {
                    let committed = id.stage == crate::domain::admission::DUPLICATE_WORK_STAGE
                        && settle_duplicate_receipt!(
                            &mut *tx,
                            &mut work,
                            matches!(&self.pool, Pool::Postgres(_)),
                            receipt
                        );
                    if !committed {
                        ensure!(
                            work.complete(report, now, jitter_sample),
                            "claim ownership changed"
                        );
                    }
                    projection_for_operation!(&mut *tx, &mut work, now);
                    tx.commit().await?;
                    return Ok(true);
                }
                let status = locked_job_status!(&mut *tx, &id.step);
                if status.is_terminal() {
                    // The executor may have committed a business result just before
                    // losing its connection or returning an error.
                    settle_receipt!(&mut *tx, &id.step, &mut work, status);
                } else {
                    ensure!(
                        work.complete(report, now, jitter_sample),
                        "claim ownership changed"
                    );
                }
                match work.status() {
                    Status::Waiting(Wait::Resource(wait))
                        if matches!(wait.wake, Wake::Signal { deadline: None, .. }) =>
                    {
                        work.settle(Some(needs_review(
                            "This resource wait has no time-based wake condition".into(),
                        )));
                        finish_task!(&mut *tx, &mut work, status, now);
                    }
                    Status::Waiting(wait) => {
                        if matches!(wait, Wait::Retry { .. }) {
                            let retry = work
                                .last_retry()
                                .context("retry wait is missing its failure")?;
                            let failure = FileError {
                                stage: FileErrorStage::Verify,
                                message: retry.failure.detail.clone(),
                            };
                            write_job_failure!(&mut *tx, &id.step, &failure);
                            sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                                .bind(&id.step)
                                .execute(&mut *tx)
                                .await?;
                        }
                        end_attempt!(&mut *tx, &id.step, now);
                        super::statistics::pause_job_statistics!(&mut *tx, &id.step, now);
                        save_work!(&mut *tx, &work, None);
                    }
                    _ => finish_task!(&mut *tx, &mut work, status, now),
                }
                tx.commit().await?;
                Ok(true)
            })
        })
        .await
    }

    pub async fn interrupt_task(&self, id: &WorkId, generation: u64, detail: &str) -> Result<bool> {
        self.interrupt_task_with_receipt(id, generation, detail, None)
            .await
    }

    pub(crate) async fn interrupt_task_with_receipt(
        &self,
        id: &WorkId,
        generation: u64,
        detail: &str,
        receipt: Option<&Mutex<Option<DuplicateReceipt>>>,
    ) -> Result<bool> {
        let now = jiff::Timestamp::now().as_millisecond();
        Box::pin(async {
            begin_write!(&self.pool, pool, tx, {
                lock_queue!(&mut *tx);
                let Some(mut work) = read_work!(&mut *tx, &id.step).filter(|work| {
                    &work.spec().id == id
                        && work.generation() == generation
                        && matches!(work.status(), Status::Running { .. })
                }) else {
                    tx.commit().await?;
                    return Ok(false);
                };
                if id.stage != "run" {
                    let committed = id.stage == crate::domain::admission::DUPLICATE_WORK_STAGE
                        && settle_duplicate_receipt!(
                            &mut *tx,
                            &mut work,
                            matches!(&self.pool, Pool::Postgres(_)),
                            receipt
                        );
                    if !committed {
                        work.settle(Some(needs_review(detail.into())));
                    }
                    projection_for_operation!(&mut *tx, &mut work, now);
                    tx.commit().await?;
                    return Ok(true);
                }
                let status = locked_job_status!(&mut *tx, &id.step);
                if status.is_terminal() {
                    settle_receipt!(&mut *tx, &id.step, &mut work, status);
                } else {
                    work.settle(Some(needs_review(detail.into())));
                }
                finish_task!(&mut *tx, &mut work, status, now);
                tx.commit().await?;
                Ok(true)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::queued, domain::jobs::JobKind};

    #[tokio::test]
    async fn a_lost_claim_ack_recovers_only_the_same_invocation() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "lost-claim-ack";
        let job = queued(JobKind::Scan, String::new())?;
        store.create_scoped(&job, root).await?;
        let position = store.admission_queue().await?[0].position;
        let token = "claim-invocation";
        let (dispatch, committed) = store
            .claim_task_transaction(
                &job.id,
                position,
                root,
                20,
                TaskSlots {
                    limit: NonZeroUsize::MIN,
                    parked_tokens: "[]",
                },
                token,
            )
            .await?;
        committed?;

        let lost_ack = sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into());
        let dispatch = store
            .resolve_claim_commit(dispatch, Err(lost_ack), token)
            .await?;
        let Dispatch::Claimed(claim) = dispatch else {
            anyhow::bail!("the committed claim was not recovered");
        };
        assert_eq!(claim.generation(), 1);
        assert!(!store.claim_committed(&claim, "another-invocation").await?);
        assert_eq!(store.job_attempts(&job.id).await?.len(), 1);
        assert!(matches!(
            store
                .claim_task(&job.id, position, root, 21, NonZeroUsize::MIN)
                .await?,
            Dispatch::Idle { next_wake_at: None }
        ));
        Ok(())
    }
}
