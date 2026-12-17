use anyhow::{Result, ensure};
use jiff::Timestamp;
use sqlx::Row;

use super::{
    Pool, Store, decode_job,
    dispatch::{pending_task_effects, read_work, save_work},
    recovery::{job_recovery, requeue_job},
};
use crate::domain::jobs::{
    CancelJob, CancelPreview, CancelScope, JobRecovery, JobStatus, WorkflowStepSummary,
    WorkflowSummary,
};

#[cfg(test)]
use crate::domain::jobs::Job;

// The caller holds the root and queue locks until this transaction commits.
macro_rules! write_workflow {
    ($conn:expr, $pg:expr, $root:expr, $run:expr, $steps:expr) => {{
        use $crate::infrastructure::storage::inventory::{
            resolve_selected_job, save_selected_inputs,
        };
        let run = $run;
        let steps = $steps;
        let multi = run.kind == $crate::domain::jobs::JobKind::Workflow;
        if multi {
            insert_queued_job!($conn, run, $root);
        }
        for (index, step) in steps.iter().enumerate() {
            let (job, ids) = if let Some(ids) = &step.files {
                let (job, ids) = resolve_selected_job!($conn, $pg, $root, &step.job, ids);
                (std::borrow::Cow::Owned(job), Some(ids))
            } else {
                (std::borrow::Cow::Borrowed(&step.job), None)
            };
            if multi {
                insert_job_record!($conn, job.as_ref(), $root);
                sqlx::query(
                    "INSERT INTO workflow_steps (run_id, step_id, ordinal, step_key)
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(&run.id)
                .bind(&job.id)
                .bind(i64::try_from(index)? + 1)
                .bind(&step.key)
                .execute($conn)
                .await?;
                let prior = index
                    .checked_sub(1)
                    .map(|prior| steps[prior].job.id.as_str());
                $crate::infrastructure::storage::dispatch::insert_work!(
                    $conn, &run.id, &job.id, prior
                );
            } else {
                insert_queued_job!($conn, job.as_ref(), $root);
            }
            if let Some(ids) = ids {
                save_selected_inputs!($conn, $pg, $root, job.as_ref(), &ids);
            }
        }
    }};
}
pub(super) use write_workflow;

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
             WHERE root.id = $1 AND root.status IN ('queued', 'running')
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

macro_rules! workflow_result {
    ($conn:expr, $run:expr) => {{
        let (steps, failures, successes, skipped): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT COUNT(*),
                    COUNT(CASE WHEN j.failed > 0 OR j.status IN ('failed', 'partially_failed')
                        THEN 1 END),
                    COUNT(CASE WHEN j.updated + j.unchanged > 0 OR j.status = 'partially_failed'
                        OR EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.id = j.id
                            AND (o.cleaned > 0 OR o.freed_bytes > 0)) THEN 1 END),
                    COUNT(CASE WHEN j.status = 'cancelled' THEN 1 END)
             FROM workflow_steps s JOIN jobs j ON j.id = s.step_id WHERE s.run_id = $1",
        )
        .bind($run)
        .fetch_one($conn)
        .await?;
        anyhow::ensure!(steps > 0, "workflow has no steps");
        match (failures > 0, successes > 0, skipped > 0) {
            (true, true, _) => $crate::domain::jobs::JobStatus::PartiallyFailed,
            (true, false, _) => $crate::domain::jobs::JobStatus::Failed,
            (false, _, true) => $crate::domain::jobs::JobStatus::PartiallyCompleted,
            (false, _, false) => $crate::domain::jobs::JobStatus::Completed,
        }
    }};
}

// Close the run only when its first unfinished step cannot proceed or all steps settled.
macro_rules! finish_task_run {
    ($conn:expr, $run:expr, $now:expr) => {{
        Box::pin(async {
            use $crate::domain::{diagnostics::{FileError, FileErrorStage}, jobs::JobStatus};
            let run: &str = $run;
            let now: i64 = $now;
            let cancelled: Option<bool> = sqlx::query_scalar(
                "SELECT cancel_requested = 1 FROM jobs WHERE id = $1 AND status IN ('queued', 'running')",
            )
            .bind(run)
            .fetch_optional($conn)
            .await?;
            if let Some(cancelled) = cancelled {
                // A step with a committed normal outcome stays completed when the
                // user continues a run whose whole-run cancellation raced with it.
                sqlx::query(
                    "UPDATE workflow_steps SET cancelled_with_run = FALSE WHERE run_id = $1
                       AND cancelled_with_run AND EXISTS (SELECT 1 FROM jobs j WHERE j.id = step_id
                           AND j.status IN ('completed', 'partially_completed', 'partially_failed', 'failed'))",
                )
                .bind(run)
                .execute($conn)
                .await?;
                let active: Option<(String, String, Option<String>)> = sqlx::query_as(
                    "SELECT s.step_key, j.status, f.failure FROM workflow_steps s
                     JOIN jobs j ON j.id = s.step_id LEFT JOIN job_failures f ON f.job_id = j.id
                     WHERE s.run_id = $1 AND j.status IN ('queued', 'running', 'interrupted')
                     ORDER BY s.ordinal LIMIT 1",
                )
                .bind(run)
                .fetch_optional($conn)
                .await?;
                if let Some((step, "interrupted", failure)) = active.as_ref().map(|(step, status, failure)| (step, status.as_str(), failure)) {
                    let failure = failure.as_deref().map(serde_json::from_str::<FileError>).transpose()?
                        .unwrap_or_else(|| FileError {
                            stage: FileErrorStage::Verify,
                            message: format!("Step {step} has no safe, committed result"),
                        });
                    transition_job!($conn, run, JobStatus::Interrupted, Some("workflow_step_interrupted"), Some(&failure), now);
                } else if cancelled {
                    transition_job!($conn, run, JobStatus::Cancelled, None, None, now);
                } else if active.is_none() {
                    let status = $crate::infrastructure::storage::workflows::workflow_result!($conn, run);
                    transition_job!($conn, run, status, None, None, now);
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    }};
}
pub(super) use {finish_task_run, workflow_result};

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

    pub async fn cancel_confirmed(&self, id: &str, request: &CancelJob) -> Result<Option<String>> {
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
            let mut draining = false;
            if matches!(status.as_str(), "queued" | "running") {
                if let Some(mut work) = read_work!(&mut *tx, &step_id) {
                    if matches!(work.status(), task_engine::Status::Running { .. }) {
                        draining = true;
                        work.request_cancel();
                    } else if pending_task_effects!(&mut *tx, &step_id) {
                        draining = true;
                        let cancelling: bool = sqlx::query_scalar(
                            "SELECT cancel_requested = 1 FROM jobs WHERE id = $1",
                        )
                        .bind(&step_id)
                        .fetch_one(&mut *tx)
                        .await?;
                        // Start reconciliation promptly on the first request.
                        // Subsequent requests preserve its committed backoff.
                        if !cancelling {
                            work.reopen(false);
                        }
                    } else {
                        work.request_cancel();
                    }
                    save_work!(&mut *tx, &work, None);
                }
                if draining {
                    sqlx::query("UPDATE jobs SET cancel_requested = 1 WHERE id = $1")
                        .bind(&step_id)
                        .execute(&mut *tx)
                        .await?;
                } else {
                    transition_job!(&mut *tx, &step_id, JobStatus::Cancelled, None, None, now);
                }
            }
            if workflow && step_id != id {
                if request.scope == CancelScope::Run {
                    sqlx::query("UPDATE workflow_steps SET cancelled_with_run = TRUE WHERE run_id = $1 AND step_id = $2")
                        .bind(id)
                        .bind(&step_id)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query(
                        "UPDATE jobs SET cancel_requested = 1,
                            status = CASE WHEN $2 THEN 'running' ELSE status END WHERE id = $1",
                    )
                    .bind(id)
                    .bind(draining)
                    .execute(&mut *tx)
                    .await?;
                }
                if !draining {
                    finish_task_run!(&mut *tx, id, now);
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
            tx.commit().await?;
            Ok(true)
        })
    }

    #[cfg(test)]
    pub(crate) async fn create_workflow(
        &self,
        run: &Job,
        root: &str,
        steps: &[crate::domain::jobs::WorkflowStep],
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            lock_queue!(&mut *tx);
            write_workflow!(&mut *tx, pg, root, run, steps);
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn has_pending_publication(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let pending = pending_task_effects!(&mut *tx, id);
            tx.commit().await?;
            Ok(pending)
        })
    }

    #[cfg(test)]
    pub(crate) async fn claim_workflow_step(&self, run: &str) -> Result<Option<Job>> {
        let Some((position, root)) = self
            .admission_queue()
            .await?
            .into_iter()
            .find(|entry| entry.job.id == run)
            .map(|entry| (entry.position, entry.root_key))
        else {
            return Ok(None);
        };
        let now = Timestamp::now().as_millisecond();
        let active: Option<String> = begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            super::dispatch::compact_task_receipts!(&mut *tx, &root, Some(run), now, true);
            let active = sqlx::query_scalar(
                "SELECT job_id FROM task_work WHERE run_id = $1 AND state = 'running'",
            )
            .bind(run)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok::<_, anyhow::Error>(active)
        })?;
        if let Some(active) = active {
            return self.get(&active).await;
        }
        match self
            .claim_task(run, position, &root, now, std::num::NonZeroUsize::MAX)
            .await?
        {
            task_engine::Dispatch::Claimed(claim) => self.get(&claim.id().step).await,
            task_engine::Dispatch::Idle { .. } => Ok(None),
        }
    }

    pub(crate) async fn workflow_summary(&self, id: &str) -> Result<WorkflowSummary> {
        let (mut steps, involved_files) = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT j.id, j.kind, j.directory, j.archive_music, j.cleanup_scan, j.tagging, j.origin,
                    j.duplicates, CAST(NULL AS TEXT) AS selection, j.selected_count, j.created_at,
                    j.status, j.reason, j.updated, j.unchanged, j.skipped, j.failed, j.missing_tags,
                    j.trigger,
                    j.revision, e.failure,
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
}
