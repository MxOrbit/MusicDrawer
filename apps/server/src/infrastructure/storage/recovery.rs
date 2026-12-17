use anyhow::Result;
use jiff::Timestamp;

use super::{
    Pool, Store,
    dispatch::{compact_task_receipts, read_work, save_work, settle_receipt},
    workflows::finish_task_run,
};
use crate::domain::jobs::{JobAttempt, JobRecovery, JobStatus};

// Classify saved state before decoding any open cleanup checkpoints. The
// caller locks the job before classifying it for a write.
pub(super) const RECOVERY_EVIDENCE: &str = "
    SELECT CASE
        WHEN j.reason = 'invalid_intent' THEN 'invalid_intent'
        WHEN j.kind NOT IN ('scan', 'find_duplicates', 'tag', 'archive_music', 'refine', 'library_delete')
            THEN 'unsupported'
        WHEN EXISTS (SELECT 1 FROM duplicate_queue q WHERE q.job_id = j.id)
          OR EXISTS (SELECT 1 FROM duplicate_groups g WHERE g.job_id = j.id AND g.state <> 'open')
            THEN 'duplicate_action'
        WHEN j.kind = 'library_delete' OR (j.kind = 'scan' AND j.cleanup_scan IS NOT NULL) THEN CASE
            WHEN j.kind = 'library_delete' AND (o.id IS NULL OR NOT EXISTS (
                SELECT 1 FROM library_delete_confirmations c WHERE c.job_id = j.id
            )) THEN 'missing_library_delete'
            WHEN o.error IS NOT NULL OR o.status IN ('queued', 'interrupted') OR EXISTS (
                SELECT 1 FROM cleanup_targets t WHERE t.operation_id = j.id
                AND t.checkpoint IS NOT NULL AND t.result IS NOT NULL
            ) THEN 'cleanup_conflict'
            WHEN EXISTS (SELECT 1 FROM cleanup_operations m WHERE m.job_id = j.id AND m.id <> j.id
                         AND (o.id IS NULL OR m.status IN ('queued', 'running')))
              OR EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.job_id = j.id AND t.operation_id <> j.id
                         AND t.checkpoint IS NOT NULL)
                THEN 'cleanup_child'
            WHEN EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id)
                THEN 'unexpected_writes'
            WHEN o.id IS NULL THEN 'restart'
            WHEN o.total <> (SELECT COUNT(*) FROM cleanup_targets t WHERE t.operation_id = j.id)
              OR o.processed <> (SELECT COUNT(*) FROM cleanup_targets t WHERE t.operation_id = j.id
                                 AND t.result IS NOT NULL)
              OR (o.processed <> o.total AND (o.status = 'completed'
                   OR (o.status = 'failed' AND COALESCE(j.reason, '') <> 'retry_exhausted')))
              OR (o.status = 'cancelled' AND j.cancel_requested = 0)
                THEN 'cleanup_conflict'
            ELSE 'resume' END
        WHEN EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.job_id = j.id)
            THEN 'unexpected_writes'
        WHEN j.kind = 'archive_music' AND j.archive_music IS NULL THEN 'missing_archive'
        WHEN j.kind = 'tag' AND j.origin IS NOT NULL AND j.selection IS NULL
          AND NOT EXISTS (SELECT 1 FROM source_runs s WHERE s.job_id = j.id)
            THEN 'missing_source'
        WHEN j.kind IN ('tag', 'archive_music', 'refine') AND j.inputs_sealed THEN 'resume'
        WHEN j.kind = 'tag' AND EXISTS (SELECT 1 FROM source_runs s WHERE s.job_id = j.id AND s.sealed)
            THEN 'resume'
        WHEN j.kind = 'refine' THEN CASE
            WHEN EXISTS (SELECT 1 FROM refinement_inputs r WHERE r.job_id = j.id) THEN 'resume'
            ELSE 'missing_refinement' END
        WHEN EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id)
          OR EXISTS (SELECT 1 FROM own_removals r WHERE r.job_id = j.id)
          OR EXISTS (SELECT 1 FROM job_move_receipts r WHERE r.job_id = j.id)
          OR EXISTS (SELECT 1 FROM job_sidecars s WHERE s.job_id = j.id)
          OR EXISTS (SELECT 1 FROM archive_disposition_work d WHERE d.job_id = j.id)
          OR (j.kind IN ('tag', 'archive_music') AND EXISTS (
                SELECT 1 FROM job_items i WHERE i.job_id = j.id AND i.status = 'updated'
             )) THEN 'unexpected_writes'
        WHEN j.kind IN ('tag', 'archive_music') AND j.selection IS NOT NULL THEN 'unsealed_selection'
        ELSE 'restart' END,
        o.error, o.id IS NOT NULL
    FROM jobs j LEFT JOIN cleanup_operations o ON o.id = j.id AND o.position IS NULL
    WHERE j.id = $1";

pub(super) struct RecoveryDecision {
    pub(super) capability: JobRecovery,
    detail: Option<String>,
    unreadable_checkpoint: bool,
}

impl RecoveryDecision {
    pub(super) fn unreadable_checkpoint(message: String) -> Self {
        Self {
            capability: JobRecovery::Unavailable,
            detail: Some(message),
            unreadable_checkpoint: true,
        }
    }

    pub(super) fn from_evidence(row: Option<(String, Option<String>)>) -> Self {
        let (decision, cleanup_error) = row.unwrap_or_default();
        let (capability, detail) = match decision.as_str() {
            "resume" => (JobRecovery::Resume, None),
            "restart" => (JobRecovery::Restart, None),
            unavailable => {
                let message = match unavailable {
                    "cleanup_conflict" => cleanup_error.as_deref().unwrap_or(
                        "The saved cleanup targets and results do not prove what can be replayed",
                    ),
                    "cleanup_child" => {
                        "An associated cleanup operation has active work or an unresolved receipt"
                    }
                    "duplicate_action" => {
                        "A duplicate group already has a decision or an outstanding action"
                    }
                    "missing_archive" => "The saved archive configuration is missing",
                    "missing_source" => "The saved source run is missing",
                    "missing_refinement" => "The approved refinement inputs are missing",
                    "missing_library_delete" => "The confirmed library deletion plan is missing",
                    "invalid_intent" => "A stored file operation could not be decoded safely",
                    "unexpected_writes" => {
                        "The job has write evidence without a supported frozen input scope"
                    }
                    "unsealed_selection" => {
                        "The selected inputs were not sealed with verified file identities"
                    }
                    _ => "This job kind has no supported recovery adapter",
                };
                (JobRecovery::Unavailable, Some(message.to_owned()))
            }
        };
        Self {
            capability,
            detail,
            unreadable_checkpoint: false,
        }
    }
}

pub(super) const OPEN_CLEANUP_CHECKPOINTS: &str =
    "SELECT path, checkpoint FROM cleanup_targets WHERE operation_id = $1
     AND checkpoint IS NOT NULL AND result IS NULL ORDER BY ordinal";

pub(super) fn validate_cleanup_checkpoints(checkpoints: Vec<(String, String)>) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Progress {
        planned: usize,
        effects: Vec<serde_json::Map<String, serde_json::Value>>,
        applied: usize,
    }

    // The cleanup adapter verifies each path and filesystem identity on replay.
    checkpoints.into_iter().find_map(|(path, checkpoint)| {
        let valid = serde_json::from_str::<Progress>(&checkpoint).is_ok_and(|progress| {
            progress.applied <= progress.effects.len() && progress.effects.len() <= progress.planned
        });
        (!valid).then(|| {
            format!("The cleanup checkpoint for {path:?} has unreadable progress evidence")
        })
    })
}

macro_rules! cleanup_checkpoint_issue {
    ($conn:expr, $id:expr) => {{
        let checkpoints =
            sqlx::query_as($crate::infrastructure::storage::recovery::OPEN_CLEANUP_CHECKPOINTS)
                .bind($id)
                .fetch_all($conn)
                .await?;
        $crate::infrastructure::storage::recovery::validate_cleanup_checkpoints(checkpoints)
    }};
}
pub(super) use cleanup_checkpoint_issue;

macro_rules! classify_recovery {
    ($conn:expr, $id:expr) => {{
        use $crate::infrastructure::storage::recovery::RecoveryDecision;
        let row: Option<(String, Option<String>, bool)> =
            sqlx::query_as($crate::infrastructure::storage::recovery::RECOVERY_EVIDENCE)
                .bind($id)
                .fetch_optional($conn)
                .await?;
        let check_cleanup = row
            .as_ref()
            .is_some_and(|(decision, _, automatic)| *automatic && decision == "resume");
        let issue = if check_cleanup {
            $crate::infrastructure::storage::recovery::cleanup_checkpoint_issue!($conn, $id)
        } else {
            None
        };
        match issue {
            Some(issue) => RecoveryDecision::unreadable_checkpoint(issue),
            None => {
                RecoveryDecision::from_evidence(row.map(|(decision, error, _)| (decision, error)))
            }
        }
    }};
}

macro_rules! job_recovery {
    ($conn:expr, $id:expr) => {
        $crate::infrastructure::storage::recovery::classify_recovery!($conn, $id).capability
    };
}
pub(super) use {classify_recovery, job_recovery};

macro_rules! start_job_attempt {
    ($conn:expr, $id:expr, $now:expr) => {
        $crate::infrastructure::storage::recovery::start_job_attempt!(
            $conn,
            $id,
            $now,
            "task_resumed"
        )
    };
    ($conn:expr, $id:expr, $now:expr, $reason:expr) => {{
        sqlx::query(
            "UPDATE run_attempts SET started_at = $2
             WHERE job_id = $1 AND ended_at IS NULL AND started_at IS NULL
               AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND status = 'running')",
        )
        .bind($id)
        .bind($now)
        .execute($conn)
        .await?;
        sqlx::query(
            "INSERT INTO run_attempts (job_id, number, reason, started_at)
             SELECT j.id, COALESCE(MAX(a.number), 0) + 1,
                    CASE WHEN COUNT(a.number) = 0 THEN 'initial' ELSE $3 END, $2
             FROM jobs j LEFT JOIN run_attempts a ON a.job_id = j.id
             WHERE j.id = $1 AND j.status = 'running'
               AND NOT EXISTS (SELECT 1 FROM run_attempts WHERE job_id = $1 AND ended_at IS NULL)
             GROUP BY j.id",
        )
        .bind($id)
        .bind($now)
        .bind($reason)
        .execute($conn)
        .await?;
    }};
}
pub(super) use start_job_attempt;

macro_rules! reset_job_progress {
    ($conn:expr, $id:expr, $renew_retry_budget:expr) => {{
        // Inventory observations are verified and committed independently of a
        // scan's derived results. A source claim or selected file binding is
        // part of the original scope and survives a new comparison pass.
        if $renew_retry_budget {
            sqlx::query("DELETE FROM task_file_work WHERE job_id = $1")
                .bind($id)
                .execute($conn)
                .await?;
        }
        for statement in [
            "DELETE FROM job_items WHERE job_id = $1",
            "DELETE FROM job_file_statistics WHERE job_id = $1",
            "DELETE FROM job_processed_albums WHERE job_id = $1",
            "DELETE FROM duplicate_groups WHERE job_id = $1 AND state = 'open'",
            "DELETE FROM cleanup_candidates WHERE job_id = $1",
            "DELETE FROM job_music_evidence WHERE job_id = $1",
            "DELETE FROM job_inventory_inputs WHERE job_id = $1 AND EXISTS (
                SELECT 1 FROM jobs WHERE id = $1 AND selection IS NULL AND origin IS NULL
             )",
            "DELETE FROM job_path_identities AS p WHERE job_id = $1 AND EXISTS (
                SELECT 1 FROM jobs WHERE id = $1 AND selection IS NULL AND origin IS NULL
             ) AND NOT EXISTS (
                SELECT 1 FROM task_file_work w
                WHERE w.job_id = p.job_id AND w.stage = 'duplicates_scan' AND w.path = p.path
             )",
            "DELETE FROM inventory_scan_entries WHERE job_id = $1",
            "UPDATE jobs SET updated = 0, unchanged = 0, skipped = 0, failed = 0, missing_tags = 0
             WHERE id = $1",
            "UPDATE job_statistics SET timed_files = 0, file_ms = 0, read_ms = 0,
                file_wait_ms = 0, write_ms = 0 WHERE job_id = $1",
        ] {
            sqlx::query(statement).bind($id).execute($conn).await?;
        }
    }};
}
pub(super) use reset_job_progress;

/// Requeue a locked job using fresh evidence. Queue position belongs to its run.
macro_rules! requeue_job {
    ($conn:expr, $id:expr, $recovery:expr, $reason:expr, $now:expr) => {{
        use $crate::domain::jobs::JobRecovery;
        let recovery = $recovery;
        let now: i64 = $now;
        let changed = recovery != JobRecovery::Unavailable
            && sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL, cancel_requested = 0
                 WHERE id = $1 AND (status IN ('cancelled', 'interrupted')
                                     OR (status = 'failed' AND reason = 'retry_exhausted')
                                     OR (status = 'running' AND cancel_requested = 0))",
            )
            .bind($id)
            .execute($conn)
            .await?
            .rows_affected() == 1;
        if changed {
            use $crate::infrastructure::storage::dispatch::{read_work, save_work};
            if let Some(mut work) = read_work!($conn, $id) {
                work.reopen($reason == "user_continued");
                save_work!($conn, &work, None);
            }
            if recovery == JobRecovery::Restart {
                $crate::infrastructure::storage::recovery::reset_job_progress!(
                    $conn, $id, $reason == "user_continued"
                );
            } else {
                // A resumed primary cleanup uses the same targets and keeps
                // every result certified by its saved evidence.
                sqlx::query(
                    "UPDATE cleanup_operations SET status = 'running', cancel_requested = FALSE, finished_at = NULL
                     WHERE id = $1 AND position IS NULL
                       AND (status = 'cancelled' OR (status = 'failed' AND error IS NULL))",
                )
                .bind($id)
                .execute($conn)
                .await?;
            }
            clear_job_failure!($conn, $id);
            $crate::infrastructure::storage::statistics::pause_job_statistics!($conn, $id, now);
            $crate::infrastructure::storage::statistics::resume_job_statistics!($conn, $id, now);
            sqlx::query("UPDATE run_attempts SET ended_at = $2 WHERE job_id = $1 AND ended_at IS NULL")
                .bind($id)
                .bind(now)
                .execute($conn)
                .await?;
            sqlx::query(
                "INSERT INTO run_attempts (job_id, number, reason)
                 SELECT $1, COALESCE(MAX(number), 0) + 1, $2 FROM run_attempts WHERE job_id = $1",
            )
            .bind($id)
            .bind($reason)
            .execute($conn)
            .await?;
        }
        changed
    }};
}
pub(super) use requeue_job;

macro_rules! workflow_publication_pending {
    () => {
        "(j.kind IN ('tag', 'archive_music', 'refine') AND (
           EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id
                   AND (f.inventory_source IS NOT NULL OR f.inventory_target IS NOT NULL))
           OR EXISTS (SELECT 1 FROM archive_disposition_work d WHERE d.job_id = j.id AND d.recovering)
         ))"
    };
}

macro_rules! stop_job {
    ($conn:expr, $id:expr, $status:literal, $reason:expr, $now:expr) => {{
        sqlx::query(concat!(
            "UPDATE jobs SET status = '",
            $status,
            "', reason = $2, ended_at = COALESCE(ended_at, $3),
             cancel_requested = CASE WHEN '",
            $status,
            "' = 'cancelled' THEN 1 ELSE cancel_requested END
             WHERE id = $1",
        ))
        .bind($id)
        .bind($reason)
        .bind($now)
        .execute($conn)
        .await?;
        super::queue::record_job_end!($conn, $id, $now);
    }};
}

macro_rules! interrupt_job {
    ($conn:expr, $id:expr, $detail:expr, $now:expr) => {{
        let failure = crate::domain::diagnostics::FileError {
            stage: crate::domain::diagnostics::FileErrorStage::Verify,
            message: $detail,
        };
        stop_job!($conn, $id, "interrupted", "recovery_unavailable", $now);
        write_job_failure!($conn, $id, &failure);
    }};
}

macro_rules! interrupt_primary_cleanup {
    ($conn:expr, $id:expr, $detail:expr, $now:expr, $unreadable_checkpoint:expr) => {{
        // Keep the original checkpoint as a fence. A journal that cannot be
        // read has no dispatchable work, even when its result is still open.
        sqlx::query(
            "UPDATE cleanup_operations SET status = 'interrupted', finished_at = $2,
                    error = COALESCE(error, $3)
             WHERE id = $1 AND status = 'running' AND ($4 OR NOT EXISTS (
                 SELECT 1 FROM cleanup_targets t WHERE t.operation_id = $1
                 AND t.checkpoint IS NOT NULL AND t.result IS NULL
             ))",
        )
        .bind($id)
        .bind($now)
        .bind(&$detail)
        .bind($unreadable_checkpoint)
        .execute($conn)
        .await?;
        interrupt_job!($conn, $id, $detail, $now);
    }};
}

macro_rules! settle_recovered_task {
    ($conn:expr, $id:expr, $work:expr, $status:expr) => {
        if let Some(work) = $work {
            settle_receipt!($conn, $id, &mut *work, $status);
            save_work!($conn, &*work, None);
        }
    };
}

impl Store {
    pub async fn recovery_capability(&self, id: &str) -> Result<JobRecovery> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let capability = job_recovery!(&mut *tx, id);
            tx.commit().await?;
            Ok(capability)
        })
    }

    pub async fn job_attempts(&self, id: &str) -> Result<Vec<JobAttempt>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
                "SELECT number, reason, started_at FROM run_attempts WHERE job_id = $1 ORDER BY number",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows
                .into_iter()
                .map(|(number, reason, started_at)| JobAttempt {
                    number,
                    reason,
                    started_at,
                })
                .collect())
        })
    }

    #[cfg(test)]
    pub(crate) async fn start_job_attempt(&self, id: &str) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let active =
                sqlx::query("UPDATE jobs SET status = status WHERE id = $1 AND status = 'running'")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            if active.rows_affected() != 0 {
                self::start_job_attempt!(&mut *tx, id, Timestamp::now().as_millisecond());
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn resume(&self, id: &str, root: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let locked = sqlx::query(
                "UPDATE jobs SET revision = revision WHERE id = $1 AND root_key = $2
                 AND (status IN ('cancelled', 'interrupted') OR (status = 'failed' AND reason = 'retry_exhausted'))
                 AND kind <> 'workflow'
                 AND EXISTS (SELECT 1 FROM queue_entries WHERE job_id = $1)
                 AND NOT EXISTS (SELECT 1 FROM workflow_steps WHERE step_id = $1)",
            )
            .bind(id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            let now = Timestamp::now().as_millisecond();
            let resumed = if locked.rows_affected() == 1 {
                let recovery = job_recovery!(&mut *tx, id);
                requeue_job!(&mut *tx, id, recovery, "user_continued", now)
            } else {
                false
            };
            if resumed {
                let position = next_queue_position!(&mut *tx);
                sqlx::query("UPDATE queue_entries SET position = $2 WHERE job_id = $1")
                    .bind(id)
                    .bind(position)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(resumed)
        })
    }

    /// Classify jobs and their owning workflows together before admitting work.
    pub async fn recover_queue(&self, root: &str, now: i64) -> Result<()> {
        Box::pin(async {
            begin_write!(&self.pool, pool, tx, {
                lock_queue!(&mut *tx);
                super::dispatch::recover_operation_claims!(&mut *tx, root);
                // A shared request can outlive its sender's cancellation or requeue.
                sqlx::query(
                    "UPDATE jobs SET usage_complete = FALSE
                     WHERE root_key = $1 AND usage_complete AND kind IN ('tag', 'archive_music')
                       AND (status = 'running' OR EXISTS (
                           SELECT 1 FROM job_provider_statistics p
                           WHERE p.job_id = jobs.id AND p.requests_started <> p.requests
                       ))",
                )
                .bind(root)
                .execute(&mut *tx)
                .await?;

                let jobs: Vec<(String, bool, bool)> = sqlx::query_as(concat!(
                    "SELECT j.id, COALESCE(p.cancel_requested = 1 OR p.status = 'cancelled', FALSE),
                            s.step_id IS NOT NULL AND ", workflow_publication_pending!(), "
                     FROM jobs j LEFT JOIN workflow_steps s ON s.step_id = j.id
                     LEFT JOIN jobs p ON p.id = s.run_id
                     WHERE j.root_key = $1 AND j.kind <> 'workflow'
                       AND (j.status = 'running'
                         OR (j.status = 'queued' AND (
                              j.cancel_requested = 1 OR ((p.cancel_requested = 1 OR p.status = 'cancelled')
                              AND EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = j.id))))
                         OR (j.kind = 'library_delete' AND j.status = 'queued')
                         OR ((j.kind = 'library_delete' OR (j.kind = 'scan' AND j.cleanup_scan IS NOT NULL))
                             AND j.status IN ('cancelled', 'failed', 'partially_completed', 'partially_failed', 'interrupted')
                             AND (j.reason IS NULL OR j.reason <> 'recovery_unavailable')
                             AND EXISTS (SELECT 1 FROM cleanup_operations o JOIN cleanup_targets t ON t.operation_id = o.id
                                         WHERE o.id = j.id AND o.status = 'running'
                                           AND t.checkpoint IS NOT NULL AND t.result IS NULL))
                         OR (s.cancelled_with_run AND (p.cancel_requested = 1 OR p.status = 'cancelled')
                             AND j.status = 'cancelled' AND ", workflow_publication_pending!(), "))
                     ORDER BY j.id",
                ))
                .bind(root)
                .fetch_all(&mut *tx)
                .await?;
                for (id, parent_cancelled, step_publication_pending) in jobs {
                    let state: Option<(String, bool)> = sqlx::query_as(
                        "UPDATE jobs SET revision = revision WHERE id = $1 RETURNING status, cancel_requested = 1",
                    )
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some((status, cancelled)) = state else {
                        continue;
                    };
                    let mut work = read_work!(&mut *tx, &id);
                    if status == "running"
                        && work.as_ref().is_some_and(|work| {
                            matches!(work.status(), task_engine::Status::Waiting(_))
                        })
                    {
                        // The wait already released its claim at a safe checkpoint,
                        // including a cancelled worker waiting to reconcile a receipt.
                        continue;
                    }
                    if !parent_cancelled && !cancelled && status == "queued" {
                        let decision = classify_recovery!(&mut *tx, &id);
                        if let Some(detail) = decision.detail {
                            interrupt_primary_cleanup!(
                                &mut *tx,
                                &id,
                                detail,
                                now,
                                decision.unreadable_checkpoint
                            );
                            settle_recovered_task!(
                                &mut *tx,
                                &id,
                                work.as_mut(),
                                JobStatus::Interrupted
                            );
                        }
                        continue;
                    }
                    if parent_cancelled && !cancelled && matches!(status.as_str(), "running" | "queued")
                    {
                        sqlx::query(
                            "UPDATE workflow_steps SET cancelled_with_run = TRUE WHERE step_id = $1",
                        )
                        .bind(&id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    if parent_cancelled || cancelled || status != "running" {
                        let primary_cleanup: Option<(bool, Option<String>)> = sqlx::query_as(
                            "SELECT o.status = 'running' AND EXISTS (
                                SELECT 1 FROM cleanup_targets t WHERE t.operation_id = $1
                                AND t.checkpoint IS NOT NULL AND t.result IS NULL
                             ), o.error FROM cleanup_operations o JOIN jobs j ON j.id = o.job_id
                             WHERE o.id = $1 AND o.position IS NULL
                               AND (j.kind = 'library_delete' OR (j.kind = 'scan' AND j.cleanup_scan IS NOT NULL))",
                        )
                        .bind(&id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        let cleanup_pending = matches!(primary_cleanup, Some((true, _)));
                        if cleanup_pending || step_publication_pending {
                            if cleanup_pending
                                && let Some(detail) = cleanup_checkpoint_issue!(&mut *tx, &id)
                            {
                                interrupt_primary_cleanup!(&mut *tx, &id, detail, now, true);
                                settle_recovered_task!(
                                    &mut *tx,
                                    &id,
                                    work.as_mut(),
                                    JobStatus::Interrupted
                                );
                                continue;
                            }
                            // The adapter drains the original checkpoint even if
                            // the process stopped after marking the job terminal.
                            sqlx::query(
                                "UPDATE jobs SET status = 'running', cancel_requested = 1, ended_at = NULL WHERE id = $1",
                            )
                            .bind(&id)
                            .execute(&mut *tx)
                            .await?;
                            if let Some(work) = work.as_mut() {
                                work.reopen(false);
                                save_work!(&mut *tx, &*work, None);
                            }
                            continue;
                        }
                        if !matches!(status.as_str(), "running" | "queued") {
                            continue;
                        }
                        let cleanup_error = if let Some((_, error)) = primary_cleanup {
                            sqlx::query(
                                "UPDATE cleanup_operations SET cancel_requested = TRUE, finished_at = $2,
                                        status = CASE WHEN error IS NULL THEN 'cancelled' ELSE 'interrupted' END
                                 WHERE id = $1 AND status = 'running'",
                            )
                            .bind(&id)
                            .bind(now)
                            .execute(&mut *tx)
                            .await?;
                            error
                        } else {
                            None
                        };
                        if let Some(detail) = cleanup_error {
                            interrupt_job!(&mut *tx, &id, detail, now);
                            settle_recovered_task!(
                                &mut *tx,
                                &id,
                                work.as_mut(),
                                JobStatus::Interrupted
                            );
                        } else {
                            stop_job!(&mut *tx, &id, "cancelled", None::<&str>, now);
                            clear_job_failure!(&mut *tx, &id);
                            settle_recovered_task!(&mut *tx, &id, work.as_mut(), JobStatus::Cancelled);
                        }
                        delete_job_deferrals!(&mut *tx, &id);
                        continue;
                    }
                    let decision = classify_recovery!(&mut *tx, &id);
                    if let Some(detail) = decision.detail {
                        interrupt_primary_cleanup!(
                            &mut *tx,
                            &id,
                            detail,
                            now,
                            decision.unreadable_checkpoint
                        );
                        settle_recovered_task!(&mut *tx, &id, work.as_mut(), JobStatus::Interrupted);
                    } else {
                        requeue_job!(&mut *tx, &id, decision.capability, "service_restarted", now);
                    }
                }

                compact_task_receipts!(&mut *tx, root, None, now);

                let workflows: Vec<(String, bool)> = sqlx::query_as(
                    "SELECT j.id, j.cancel_requested = 1 OR j.status = 'cancelled'
                     FROM jobs j WHERE j.root_key = $1 AND j.kind = 'workflow'
                       AND (j.status = 'running' OR (j.status = 'queued' AND j.cancel_requested = 1)
                         OR (j.status = 'cancelled' AND EXISTS (
                               SELECT 1 FROM workflow_steps s JOIN jobs child ON child.id = s.step_id
                               WHERE s.run_id = j.id AND child.status = 'running' AND child.cancel_requested = 1
                             ))) ORDER BY j.id",
                )
                .bind(root)
                .fetch_all(&mut *tx)
                .await?;
                for (id, cancelled) in workflows {
                    if cancelled {
                        let draining: bool = sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM workflow_steps s JOIN jobs child ON child.id = s.step_id
                             WHERE s.run_id = $1 AND child.status = 'running' AND child.cancel_requested = 1)",
                        )
                        .bind(&id)
                        .fetch_one(&mut *tx)
                        .await?;
                        if draining {
                            sqlx::query(
                                "UPDATE jobs SET status = 'running', cancel_requested = 1, ended_at = NULL WHERE id = $1",
                            )
                            .bind(&id)
                            .execute(&mut *tx)
                            .await?;
                        } else {
                            finish_task_run!(&mut *tx, &id, now);
                        }
                        continue;
                    }
                    finish_task_run!(&mut *tx, &id, now);
                    let requeue: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM workflow_steps s
                            JOIN jobs j ON j.id = s.step_id
                            JOIN jobs parent ON parent.id = s.run_id
                            WHERE s.run_id = $1 AND parent.status = 'running' AND j.status = 'queued')
                         AND NOT EXISTS (SELECT 1 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                            WHERE s.run_id = $1 AND j.status = 'running')",
                    )
                    .bind(&id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if requeue {
                        requeue_job!(&mut *tx, &id, JobRecovery::Resume, "service_restarted", now);
                    }
                }
                tx.commit().await?;
                Ok(())
            })
        })
        .await
    }
}
