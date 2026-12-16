use anyhow::{Result, ensure};
use jiff::Timestamp;
use sqlx::Row;

use super::{
    Pool, Store, decode_job,
    inventory::{resolve_selected_job, save_selected_inputs},
    queue::cleanup_checkpoint_pending,
    recovery::{job_recovery, requeue_job},
};
use crate::domain::jobs::{
    CancelJob, CancelPreview, CancelScope, Job, JobRecovery, JobStatus, WorkflowStep,
    WorkflowStepSummary, WorkflowSummary,
};

macro_rules! cancellation_target {
    ($conn:expr, $id:expr, $scope:expr) => {{
        sqlx::query_as::<_, (String, String, bool)>(
            "SELECT COALESCE(child.id, root.id), COALESCE(child.status, root.status),
                    root.kind = 'workflow'
             FROM jobs root LEFT JOIN workflow_steps s ON s.run_id = root.id AND s.ordinal = (
                 SELECT MIN(candidate.ordinal) FROM workflow_steps candidate
                 JOIN jobs j ON j.id = candidate.step_id WHERE candidate.run_id = root.id
                   AND j.status IN ('queued', 'running', 'interrupted')
             ) LEFT JOIN jobs child ON child.id = s.step_id
             WHERE root.id = $1 AND root.status IN ('waiting_for_writes', 'queued', 'running')
               AND NOT EXISTS (SELECT 1 FROM workflow_steps step WHERE step.step_id = root.id)
               AND (NOT $2 OR child.status = 'running')",
        )
        .bind($id)
        .bind($scope == CancelScope::Step)
        .fetch_optional($conn)
        .await?
    }};
}

macro_rules! cancel_recovery {
    ($conn:expr, $id:expr, $step:expr, $status:expr, $workflow:expr) => {{
        let (attempt, started): (Option<i64>, i64) = sqlx::query_as(
            "SELECT MAX(number), COUNT(started_at) FROM run_attempts WHERE job_id = $1",
        )
        .bind($step)
        .fetch_one($conn)
        .await?;
        let recovery = if $workflow && $step == $id || started == 0 && $status != "interrupted" {
            JobRecovery::Resume
        } else {
            job_recovery!($conn, $step)
        };
        (attempt, recovery)
    }};
}

macro_rules! cancel_record {
    ($conn:expr, $id:expr, $now:expr) => {{
        let status: Option<String> = sqlx::query_scalar(concat!(
            "UPDATE jobs SET cancel_requested = 1, status = CASE
                 WHEN status = 'waiting_for_writes' OR (status = 'queued' AND NOT (",
            pending_publication!(),
            " OR ",
            cleanup_checkpoint_pending!(),
            "))
                 THEN 'cancelled' ELSE status END
             WHERE id = $1 AND status IN ('waiting_for_writes', 'queued', 'running', 'cancelled')
             RETURNING status",
        ))
        .bind($id)
        .fetch_optional($conn)
        .await?;
        if status.as_deref() == Some("cancelled") {
            $crate::infrastructure::storage::cleanup::finish_stopped_library_delete!(
                $conn,
                $id,
                "cancelled",
                $now,
                None::<&str>
            );
            sqlx::query("UPDATE jobs SET ended_at = $2 WHERE id = $1 AND ended_at IS NULL")
                .bind($id)
                .bind($now)
                .execute($conn)
                .await?;
            super::statistics::finalize_job_statistics!($conn, $id, $now);
            clear_job_failure!($conn, $id);
            delete_job_deferrals!($conn, $id);
        }
        status
    }};
}
pub(super) use cancel_record;

fn can_cancel(request: &CancelJob, preview: &CancelPreview) -> bool {
    match request.confirmation.as_ref() {
        Some(confirmed) => confirmed == preview,
        None => preview.scope == CancelScope::Run && preview.recovery == JobRecovery::Resume,
    }
}

impl Store {
    pub(crate) async fn cancel_preview(
        &self,
        id: &str,
        scope: CancelScope,
    ) -> Result<Option<CancelPreview>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let preview = if let Some((step_id, status, workflow)) =
                cancellation_target!(&mut *tx, id, scope)
            {
                let (attempt, recovery) =
                    cancel_recovery!(&mut *tx, id, &step_id, status, workflow);
                Some(CancelPreview {
                    scope,
                    step_id,
                    attempt,
                    recovery,
                })
            } else {
                None
            };
            tx.commit().await?;
            Ok(preview)
        })
    }

    pub(crate) async fn cancel_confirmed(
        &self,
        id: &str,
        request: &CancelJob,
    ) -> Result<Option<String>> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let locked = sqlx::query("UPDATE jobs SET status = status WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            if locked.rows_affected() == 0 {
                tx.commit().await?;
                return Ok(None);
            }
            let Some((step_id, status, workflow)) =
                cancellation_target!(&mut *tx, id, request.scope)
            else {
                tx.commit().await?;
                return Ok(None);
            };
            if step_id != id {
                let child =
                    sqlx::query("UPDATE jobs SET status = status WHERE id = $1 AND status = $2")
                        .bind(&step_id)
                        .bind(&status)
                        .execute(&mut *tx)
                        .await?;
                if child.rows_affected() == 0 {
                    tx.commit().await?;
                    return Ok(None);
                }
            }
            // Starting an attempt can leave the step's status unchanged. Read
            // its evidence only after the same row lock used by attempt setup.
            let (attempt, recovery) = cancel_recovery!(&mut *tx, id, &step_id, status, workflow);
            let preview = CancelPreview {
                scope: request.scope,
                step_id: step_id.clone(),
                attempt,
                recovery,
            };
            if !can_cancel(request, &preview) {
                tx.commit().await?;
                return Ok(None);
            }
            let now = Timestamp::now().as_millisecond();
            let child = cancel_record!(&mut *tx, &step_id, now);
            if workflow && request.scope == CancelScope::Run && step_id != id {
                if child.is_some() {
                    sqlx::query("UPDATE workflow_steps SET cancelled_with_run = TRUE WHERE run_id = $1 AND step_id = $2")
                        .bind(id).bind(&step_id).execute(&mut *tx).await?;
                }
                if matches!(child.as_deref(), Some("queued" | "running")) {
                    // The parent remains dispatchable until the stopped child
                    // has reconciled any completed publications.
                    sqlx::query(
                        "UPDATE jobs SET status = 'running', cancel_requested = 1 WHERE id = $1",
                    )
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                } else {
                    cancel_record!(&mut *tx, id, now);
                }
            }
            tx.commit().await?;
            Ok(Some(step_id))
        })
    }

    pub(crate) async fn workflow_recovery(&self, id: &str) -> Result<JobRecovery> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paused: Option<(String, bool)> = sqlx::query_as(
                "SELECT s.step_id, EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = s.step_id)
                 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                 WHERE s.run_id = $1 AND (s.cancelled_with_run OR j.status = 'interrupted')
                 ORDER BY s.ordinal LIMIT 1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let recovery = match paused {
                Some((step, true)) => job_recovery!(&mut *tx, &step),
                Some((_, false)) => JobRecovery::Resume,
                None => {
                    let queued: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                         WHERE s.run_id = $1 AND j.status = 'queued') AND EXISTS (
                             SELECT 1 FROM jobs WHERE id = $1 AND status = 'cancelled')",
                    ).bind(id).fetch_one(&mut *tx).await?;
                    if queued {
                        JobRecovery::Resume
                    } else {
                        JobRecovery::Unavailable
                    }
                }
            };
            tx.commit().await?;
            Ok(recovery)
        })
    }

    pub(crate) async fn resume_workflow(&self, id: &str, root: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET status = status WHERE id = $1 AND root_key = $2 AND kind = 'workflow'
                 AND status IN ('cancelled', 'interrupted') RETURNING status",
            ).bind(id).bind(root).fetch_optional(&mut *tx).await?;
            let Some(status) = status else {
                tx.commit().await?;
                return Ok(false);
            };
            let paused: Option<(String, bool)> = sqlx::query_as(
                "UPDATE jobs SET status = status WHERE id = (
                   SELECT s.step_id FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                   WHERE s.run_id = $1 AND (s.cancelled_with_run OR j.status = 'interrupted')
                   ORDER BY s.ordinal LIMIT 1
                 ) RETURNING id, EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = jobs.id)",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((step, attempted)) = paused {
                let recovery = if attempted {
                    job_recovery!(&mut *tx, &step)
                } else if status == "cancelled" {
                    JobRecovery::Resume
                } else {
                    job_recovery!(&mut *tx, &step)
                };
                if !requeue_job!(
                    &mut *tx,
                    &step,
                    recovery,
                    "user_continued",
                    Timestamp::now().as_millisecond()
                ) {
                    tx.commit().await?;
                    return Ok(false);
                }
                sqlx::query(
                    "UPDATE workflow_steps SET cancelled_with_run = FALSE WHERE step_id = $1",
                )
                .bind(&step)
                .execute(&mut *tx)
                .await?;
            } else {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                     WHERE s.run_id = $1 AND j.status = 'queued')",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                if status != "cancelled" || !waiting {
                    tx.commit().await?;
                    return Ok(false);
                }
            }
            ensure!(
                requeue_job!(
                    &mut *tx,
                    id,
                    JobRecovery::Resume,
                    "user_continued",
                    Timestamp::now().as_millisecond()
                ),
                "the workflow changed while locked"
            );
            let position = next_queue_position!(&mut *tx);
            sqlx::query("UPDATE queue_entries SET position = $2 WHERE job_id = $1")
                .bind(id)
                .bind(position)
                .execute(&mut *tx)
                .await?;
            let steps = sqlx::query(
                "SELECT j.*, CAST(1 AS BIGINT) AS trigger_count, CAST(NULL AS TEXT) AS failure
                 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                 WHERE s.run_id = $1 AND j.status = 'queued'",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            for row in &steps {
                let step = decode_job(row)?;
                Box::pin(super::admission::close_workflow_step_barriers(
                    &mut *tx, root, &step,
                ))
                .await?;
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn create_workflow(
        &self,
        run: &Job,
        root: &str,
        steps: &[WorkflowStep],
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            lock_queue!(&mut *tx);
            insert_job_unchecked_barrier!(&mut *tx, run, Some(root));
            for (index, step) in steps.iter().enumerate() {
                let ordinal = i64::try_from(index)? + 1;
                let frozen;
                let job = if let Some(ids) = &step.files {
                    let (job, ids) = resolve_selected_job!(&mut *tx, pg, root, &step.job, ids);
                    insert_job_record!(&mut *tx, &job, Some(root));
                    save_selected_inputs!(&mut *tx, pg, root, &job, &ids);
                    frozen = job;
                    &frozen
                } else {
                    insert_job_record!(&mut *tx, &step.job, Some(root));
                    &step.job
                };
                sqlx::query(
                    "INSERT INTO workflow_steps (run_id, step_id, ordinal, step_key)
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(&run.id)
                .bind(&step.job.id)
                .bind(ordinal)
                .bind(&step.key)
                .execute(&mut *tx)
                .await?;
                Box::pin(super::admission::close_workflow_step_barriers(
                    &mut *tx, root, job,
                ))
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn is_workflow_step(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let linked = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM workflow_steps WHERE step_id = $1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(linked)
        })
    }

    pub(crate) async fn has_pending_publication(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let pending = sqlx::query_scalar(concat!(
                "SELECT ",
                pending_publication!(),
                " OR ",
                cleanup_checkpoint_pending!(),
            ))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(pending)
        })
    }

    pub(crate) async fn claim_workflow_step(&self, run: &str) -> Result<Option<Job>> {
        let id: Option<String> = begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            // Synchronize the hand-off with a request to cancel this run.
            let cancelled: Option<i64> = sqlx::query_scalar(
                "UPDATE jobs SET status = status WHERE id = $1 AND kind = 'workflow'
                 AND status = 'running' RETURNING cancel_requested",
            )
            .bind(run)
            .fetch_optional(&mut *tx)
            .await?;
            let id: Option<String> = if let Some(cancelled) = cancelled {
                sqlx::query_scalar(
                    "SELECT j.id FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                     WHERE s.run_id = $1 AND j.status IN ('queued', 'running', 'interrupted')
                        AND ($2 = 0 OR (s.cancelled_with_run AND j.status IN ('queued', 'running')))
                     ORDER BY s.ordinal LIMIT 1",
                )
                .bind(run)
                .bind(cancelled)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            if let Some(id) = &id {
                let started = sqlx::query(
                    "UPDATE jobs SET status = 'running' WHERE id = $1 AND status = 'queued'",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                if started.rows_affected() == 1 {
                    super::statistics::start_job_statistics!(
                        &mut *tx,
                        id,
                        Timestamp::now().as_millisecond()
                    );
                }
            }
            tx.commit().await?;
            Ok::<_, anyhow::Error>(id)
        })?;
        match id {
            Some(id) => self.get(&id).await,
            None => Ok(None),
        }
    }

    pub(crate) async fn workflow_summary(&self, id: &str) -> Result<WorkflowSummary> {
        let (mut steps, involved_files) = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT j.id, j.kind, j.directory, j.archive_music, j.cleanup_scan, j.tagging, j.origin,
                    j.duplicates, CAST(NULL AS TEXT) AS selection, j.selected_count, j.created_at,
                    j.status, j.reason, j.updated, j.unchanged, j.skipped, j.failed, j.missing_tags,
                    j.trigger, j.watch_first_event_at, j.watch_last_event_at, j.watch_file_count,
                    j.revision, j.inputs_sealed, CAST(1 AS BIGINT) AS trigger_count, e.failure,
                    s.ordinal, s.step_key, s.cancelled_with_run
                 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                 LEFT JOIN job_failures e ON e.job_id = j.id WHERE s.run_id = $1 ORDER BY s.ordinal",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            let involved_files: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT i.file_id) FROM workflow_steps s
                 JOIN job_items i ON i.job_id = s.step_id WHERE s.run_id = $1",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            let steps = rows
                .iter()
                .map(|row| {
                    Ok(WorkflowStepSummary {
                        ordinal: row.try_get("ordinal")?,
                        key: row.try_get("step_key")?,
                        cancelled_with_run: row.try_get("cancelled_with_run")?,
                        job: decode_job(row)?,
                        attempts: Vec::new(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>((steps, involved_files))
        })?;
        for step in &mut steps {
            step.attempts = self.job_attempts(&step.job.id).await?;
        }
        Ok(WorkflowSummary {
            steps,
            involved_files,
        })
    }

    pub(crate) async fn workflow_status(&self, id: &str) -> Result<JobStatus> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let (steps, failures, successes, skipped): (i64, i64, i64, i64) = sqlx::query_as(
                "SELECT COUNT(*),
                        COUNT(CASE WHEN j.status IN ('failed', 'partially_failed') THEN 1 END),
                        COUNT(CASE WHEN j.updated + j.unchanged > 0 OR j.status = 'partially_failed'
                            OR EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.id = j.id
                                AND (o.cleaned > 0 OR o.freed_bytes > 0)) THEN 1 END),
                        COUNT(CASE WHEN j.status = 'cancelled' THEN 1 END)
                 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id WHERE s.run_id = $1",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            ensure!(steps > 0, "workflow has no steps");
            Ok(if failures > 0 {
                if successes > 0 {
                    JobStatus::PartiallyFailed
                } else {
                    JobStatus::Failed
                }
            } else if skipped > 0 {
                JobStatus::PartiallyCompleted
            } else {
                JobStatus::Completed
            })
        })
    }

    pub(crate) async fn finish_workflow_scan(&self, job: &Job) -> Result<()> {
        // Scan results already have durable inventory entries and job rows.
        // Only the legacy source dispatch consumes the temporary discovery set.
        self.set_status(&job.id, JobStatus::Completed, None).await?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query("DELETE FROM inventory_scan_entries WHERE job_id = $1")
                .bind(&job.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }
}
