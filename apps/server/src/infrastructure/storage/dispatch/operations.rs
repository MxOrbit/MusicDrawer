use anyhow::Result;
use task_engine::{Work, WorkId, WorkSpec};

use super::{Pool, Store, needs_review, receipt_outcome};
use crate::domain::jobs::JobStatus;

pub(in crate::infrastructure::storage) fn cleanup_receipt(
    status: JobStatus,
    error: Option<String>,
) -> Result<Option<task_engine::Terminal>> {
    if status == JobStatus::Interrupted {
        return Ok(Some(needs_review(
            error.unwrap_or_else(|| "Cleanup needs verification".into()),
        )));
    }
    receipt_outcome(status, None)
}

pub(in crate::infrastructure::storage) fn new_operation_work(id: &str, stage: &str) -> Work {
    Work::new(WorkSpec {
        id: WorkId {
            run: id.into(),
            step: id.into(),
            stage: stage.into(),
            item: id.into(),
        },
        input_version: id.into(),
        dependencies: Vec::new(),
        discovery_deadline: None,
    })
}

macro_rules! insert_operation_work {
    ($conn:expr, $id:expr, "cleanup") => {
        $crate::infrastructure::storage::dispatch::insert_operation_work!(
            $conn,
            $id,
            "cleanup_operations",
            "cleanup_id",
            $crate::domain::admission::CLEANUP_WORK_STAGE
        )
    };
    ($conn:expr, $id:expr, "duplicate_delete") => {
        $crate::infrastructure::storage::dispatch::insert_operation_work!(
            $conn,
            $id,
            "duplicate_queue",
            "duplicate_id",
            $crate::domain::admission::DUPLICATE_WORK_STAGE
        )
    };
    ($conn:expr, $id:expr, $table:literal, $owner:literal, $stage:expr) => {{
        let id: &str = $id;
        let work = $crate::infrastructure::storage::dispatch::new_operation_work(id, $stage);
        let result = sqlx::query(concat!(
            "INSERT INTO task_work (step_id, run_id, job_id, payload, state, ",
            $owner,
            ")
             SELECT id, id, job_id, $2, 'pending', id FROM ",
            $table,
            " WHERE id = $1"
        ))
        .bind(id)
        .bind(serde_json::to_string(&work)?)
        .execute($conn)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "confirmed operation has no owner"
        );
    }};
}
pub(in crate::infrastructure::storage) use insert_operation_work;

macro_rules! cancel_operation_work {
    ($conn:expr, $id:expr, $immediate:expr) => {{
        use $crate::infrastructure::storage::dispatch::{read_work, save_work};
        if let Some(mut work) = read_work!($conn, $id) {
            if $immediate {
                anyhow::ensure!(
                    !work.request_cancel(),
                    "queued operation has an active claim"
                );
                save_work!($conn, &work, None);
            } else if matches!(work.status(), task_engine::Status::Waiting(_)) {
                work.reopen(false);
                save_work!($conn, &work, None);
            }
        }
    }};
}
pub(in crate::infrastructure::storage) use cancel_operation_work;

macro_rules! settle_duplicate_receipt {
    ($conn:expr, $work:expr, $postgres:expr, $receipt:expr) => {{
        let work = $work;
        macro_rules! group_query {
                    () => {
                        "SELECT j.root_key, g.completed_operation, g.action IS NULL, g.group_json
                 FROM duplicate_queue q
                 JOIN duplicate_groups g ON g.job_id = q.job_id AND g.group_id = q.group_id
                 JOIN jobs j ON j.id = g.job_id WHERE q.id = $1"
                    };
                }
        // A connection can disappear while its COMMIT is still in flight.
        // Match by operation ID so PostgreSQL locks the group even if its
        // visible version still has a pending action. Check the receipt after
        // the row lock returns. SQLite already has an immediate transaction.
        let select = if $postgres {
            concat!(group_query!(), " FOR UPDATE OF g")
        } else {
            group_query!()
        };
        let id = &work.spec().id.step;
        let outcome: Option<(String, Option<String>, bool, String)> = sqlx::query_as(select)
            .bind(id)
            .fetch_optional($conn)
            .await?;
        if let Some((root, Some(operation), true, payload)) = outcome
            && &operation == id
        {
            if let Some(receipt) = $receipt {
                // This result was committed by the business transaction.
                // Capture it while admission still pins its history.
                receipt.lock().unwrap().replace(
                    $crate::infrastructure::storage::DuplicateReceipt {
                        root,
                        group: serde_json::from_str(&payload)?,
                    },
                );
            }
            work.settle(Some(task_engine::Terminal::Succeeded));
            true
        } else {
            false
        }
    }};
}
pub(in crate::infrastructure::storage) use settle_duplicate_receipt;

// A cleanup operation's business status remains running while it has a
// reservation. Only the durable claim consumes a task slot.
macro_rules! claim_operation {
    ($conn:expr, $id:expr, $position:expr, $root:expr, $now:expr, $slots:expr, $postgres:expr, $token:expr) => {{
        'operation: {
            let id = $id;
            let idle = Dispatch::Idle { next_wake_at: None };
            let candidate: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT w.payload, c.status
                 FROM task_work w
                 LEFT JOIN duplicate_queue d ON d.id = w.duplicate_id
                 LEFT JOIN cleanup_operations c ON c.id = w.cleanup_id
                 WHERE w.step_id = $1 AND w.state IN ('pending', 'waiting')
                   AND (d.position = $2 OR (
                        c.position = $2 AND c.status IN ('queued', 'running') AND NOT EXISTS (
                           SELECT 1 FROM cleanup_operations o
                           WHERE o.job_id = c.job_id AND o.id <> c.id AND o.status = 'running'
                        )
                   ))",
            )
            .bind(id)
            .bind($position)
            .fetch_optional($conn)
            .await?;
            let Some((payload, cleanup)) = candidate else {
                break 'operation idle;
            };
            let mut work: Work = serde_json::from_str(&payload)?;
            let expected = if cleanup.is_some() {
                crate::domain::admission::CLEANUP_WORK_STAGE
            } else {
                crate::domain::admission::DUPLICATE_WORK_STAGE
            };
            ensure!(
                work.spec().id.step == id
                    && work.spec().id.run == id
                    && work.spec().id.stage == expected,
                "operation work identity changed"
            );
            let now = $now;
            let readiness = work.readiness(now, |_| None, |_| 0);
            match readiness {
                Readiness::Pending(next_wake_at) => {
                    break 'operation Dispatch::Idle { next_wake_at };
                }
                Readiness::Finish(_) => {
                    work.apply_readiness(readiness, now);
                    projection_for_operation!($conn, &mut work, now);
                    break 'operation Dispatch::Idle {
                        next_wake_at: Some(now),
                    };
                }
                Readiness::Ready { .. } => {}
            }
            if task_slots_full!($conn, $root, $slots, $postgres) {
                break 'operation idle;
            }
            if let Some(status) = cleanup {
                lock_cleanup_owner!($conn, id);
                let parent: Option<String> = sqlx::query_scalar(
                    "UPDATE cleanup_operations SET status = 'running'
                     WHERE id = $1 AND status IN ('queued', 'running')
                     RETURNING job_id",
                )
                .bind(id)
                .fetch_optional($conn)
                .await?;
                let Some(parent) = parent else {
                    break 'operation Dispatch::Idle {
                        next_wake_at: Some(now),
                    };
                };
                if status == "queued" {
                    sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                        .bind(parent)
                        .execute($conn)
                        .await?;
                }
            }
            let Some(claim) = work.apply_readiness(readiness, now) else {
                projection_for_operation!($conn, &mut work, now);
                break 'operation Dispatch::Idle {
                    next_wake_at: Some(now),
                };
            };
            // Cancellation waits can carry unfinished evidence. The executor
            // may yield again while finishing them without doing new work.
            save_work!($conn, &work, Some($token));
            Dispatch::Claimed(claim)
        }
    }};
}
pub(super) use claim_operation;

macro_rules! projection_for_operation {
    ($conn:expr, $work:expr, $now:expr) => {{
        let work = $work;
        let id = work.spec().id.clone();
        if id.stage == crate::domain::admission::CLEANUP_WORK_STAGE {
            lock_cleanup_owner!($conn, &id.step);
            let row: Option<(String, String, bool, Option<String>)> = sqlx::query_as(
                "SELECT job_id, status, cancel_requested, error FROM cleanup_operations WHERE id = $1",
            )
            .bind(&id.step)
            .fetch_optional($conn)
            .await?;
            if let Some((parent, status, cancelled, error)) = row {
                let status: JobStatus = enum_value(&status)?;
                if status.is_terminal() {
                    work.settle(operations::cleanup_receipt(status, error)?);
                } else if cancelled || matches!(work.status(), Status::Finished(_) | Status::Cancelled) {
                    let pending: bool = sqlx::query_scalar(
                        concat!("SELECT ", crate::infrastructure::storage::queue::cleanup_checkpoint_pending!()),
                    )
                    .bind(&id.step)
                    .fetch_one($conn)
                    .await?;
                    if cancelled && !pending && matches!(work.status(), Status::Waiting(_)) {
                        work.settle(None);
                    }
                    if !matches!(work.status(), Status::Waiting(_)) {
                        let (status, _, failure) = terminal_projection(work.status());
                        if pending || status == JobStatus::Completed {
                            let detail = failure.map_or_else(
                                || "Cleanup ended without a confirmed result".into(),
                                |failure| failure.message,
                            );
                            work.settle(Some(needs_review(detail)));
                        } else if cancelled && status != JobStatus::Interrupted {
                            work.settle(None);
                        }
                        let (status, _, failure) = terminal_projection(work.status());
                        sqlx::query(
                            "UPDATE cleanup_operations SET status = $2, finished_at = $3,
                                error = COALESCE(error, $4) WHERE id = $1",
                        )
                        .bind(&id.step)
                        .bind(serde_json::to_value(status)?.as_str())
                        .bind($now)
                        .bind(failure.as_ref().map(|failure| failure.message.as_str()))
                        .execute($conn)
                        .await?;
                        sqlx::query("DELETE FROM task_file_work WHERE job_id = $1 AND stage = $2")
                            .bind(&parent)
                            .bind(Store::cleanup_target_stage(&id.step))
                            .execute($conn)
                            .await?;
                        sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                            .bind(parent)
                            .execute($conn)
                            .await?;
                    }
                }
            }
        } else if matches!(work.status(), Status::Finished(_) | Status::Cancelled) {
            let (status, _, failure) = terminal_projection(work.status());
            crate::infrastructure::storage::admission_deletions::finish_duplicate_work!(
                $conn, &id.step, status, failure.as_ref().map(|failure| failure.message.as_str())
            );
        }
        save_work!($conn, &*work, None);
    }};
}
pub(in crate::infrastructure::storage) use projection_for_operation;

macro_rules! recover_operation_claims {
    ($conn:expr, $root:expr, $postgres:expr) => {{
        use $crate::infrastructure::storage::dispatch::{
            cleanup_receipt, save_work, settle_duplicate_receipt,
        };
        let payloads: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT w.payload, c.status, c.error FROM task_work w JOIN jobs j ON j.id = w.job_id
             LEFT JOIN cleanup_operations c ON c.id = w.cleanup_id
             WHERE j.root_key = $1 AND w.queue_id IS NULL AND w.state = 'running'",
        )
        .bind($root)
        .fetch_all($conn)
        .await?;
        for (payload, status, error) in payloads {
            let mut work: task_engine::Work = serde_json::from_str(&payload)?;
            let status = status
                .as_deref()
                .map($crate::infrastructure::storage::enum_value::<$crate::domain::jobs::JobStatus>)
                .transpose()?;
            if status.is_none()
                && settle_duplicate_receipt!(
                    $conn,
                    &mut work,
                    $postgres,
                    None::<
                        &std::sync::Mutex<
                            Option<$crate::infrastructure::storage::DuplicateReceipt>,
                        >,
                    >
                )
            {
                // The business commit is authoritative even if the last worker
                // received a connection error before it could report completion.
                $crate::infrastructure::storage::admission_deletions::finish_duplicate_work!(
                    $conn,
                    &work.spec().id.step,
                    $crate::domain::jobs::JobStatus::Completed,
                    None
                );
                continue;
            }
            if let Some(status) = status.filter(|status| status.is_terminal()) {
                work.settle(cleanup_receipt(status, error)?);
            } else {
                // A released wait keeps its deadline. The next claim reopens
                // an abandoned operation's journal and verifies its evidence.
                work.reopen(false);
            }
            save_work!($conn, &work, None);
        }
    }};
}
pub(in crate::infrastructure::storage) use recover_operation_claims;

impl Store {
    pub(crate) async fn operation_owner(
        &self,
        operation: &str,
    ) -> Result<Option<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let owner = sqlx::query_as(
                "SELECT j.id, j.root_key FROM task_work w JOIN jobs j ON j.id = w.job_id
                 WHERE w.step_id = $1 AND w.queue_id IS NULL",
            )
            .bind(operation)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(owner)
        })
    }

    pub(crate) async fn cleanup_replay_issue(&self, operation: &str) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let issue = crate::infrastructure::storage::recovery::cleanup_checkpoint_issue!(
                &mut *tx, operation
            );
            tx.commit().await?;
            Ok(issue)
        })
    }

    pub(crate) async fn operation_terminal(
        &self,
        operation: &str,
    ) -> Result<Option<Option<String>>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload: Option<String> =
                sqlx::query_scalar("SELECT payload FROM task_work WHERE step_id = $1")
                    .bind(operation)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            let Some(payload) = payload else {
                // Successful or unapplied dispositions release their admission
                // row and its work in the same transaction.
                return Ok(Some(None));
            };
            let work: Work = serde_json::from_str(&payload)?;
            Ok(match work.status() {
                task_engine::Status::Finished(_) | task_engine::Status::Cancelled => {
                    let (_, _, failure) = super::terminal_projection(work.status());
                    Some(failure.map(|failure| failure.message))
                }
                _ => None,
            })
        })
    }
}
