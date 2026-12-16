use anyhow::Result;
use jiff::Timestamp;

use super::{Pool, Store};
use crate::domain::jobs::{JobAttempt, JobRecovery};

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
              OR (o.status IN ('completed', 'failed') AND o.processed <> o.total)
              OR (o.status = 'cancelled' AND j.cancel_requested = 0)
                THEN 'cleanup_conflict'
            ELSE 'resume' END
        WHEN EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.job_id = j.id)
            THEN 'unexpected_writes'
        WHEN j.kind = 'archive_music' AND j.archive_music IS NULL THEN 'missing_archive'
        WHEN (j.kind IN ('tag', 'find_duplicates') AND j.origin IS NOT NULL AND j.selection IS NULL
              AND NOT EXISTS (SELECT 1 FROM source_runs s WHERE s.job_id = j.id))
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
          OR EXISTS (SELECT 1 FROM job_file_moves m WHERE m.job_id = j.id)
          OR EXISTS (SELECT 1 FROM job_sidecars s WHERE s.job_id = j.id)
          OR EXISTS (SELECT 1 FROM archive_disposition_work d WHERE d.job_id = j.id)
          OR (j.kind IN ('tag', 'archive_music') AND EXISTS (
                SELECT 1 FROM job_items i WHERE i.job_id = j.id AND i.status = 'updated'
             )) THEN 'unexpected_writes'
        WHEN j.kind IN ('tag', 'archive_music') AND j.selection IS NOT NULL THEN 'unsealed_selection'
        WHEN j.kind = 'archive_music' AND EXISTS (
                SELECT 1 FROM job_archive_selection s WHERE s.job_id = j.id
             ) THEN 'unsealed_selection'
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
    ($conn:expr, $id:expr, $now:expr) => {{
        sqlx::query(
            "INSERT INTO run_attempts (job_id, number, reason, started_at)
             SELECT id, 1, 'initial', $2 FROM jobs WHERE id = $1 AND status = 'running'
               AND cancel_requested = 0
             ON CONFLICT (job_id, number) DO NOTHING",
        )
        .bind($id)
        .bind($now)
        .execute($conn)
        .await?;
        sqlx::query(
            "UPDATE run_attempts SET started_at = $2
             WHERE job_id = $1 AND ended_at IS NULL AND started_at IS NULL
               AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND status = 'running' AND cancel_requested = 0)",
        )
        .bind($id)
        .bind($now)
        .execute($conn)
        .await?;
    }};
}
pub(super) use start_job_attempt;

macro_rules! reset_job_progress {
    ($conn:expr, $id:expr) => {{
        // Inventory observations are verified and committed independently of a
        // scan's derived results. A source claim or selected file binding is
        // part of the original scope and survives a new comparison pass.
        for statement in [
            "DELETE FROM job_items WHERE job_id = $1",
            "DELETE FROM job_file_statistics WHERE job_id = $1",
            "DELETE FROM job_processed_albums WHERE job_id = $1",
            "DELETE FROM inventory_scan_entries WHERE job_id = $1",
            "DELETE FROM duplicate_groups WHERE job_id = $1 AND state = 'open'",
            "DELETE FROM cleanup_candidates WHERE job_id = $1",
            "DELETE FROM job_music_evidence WHERE job_id = $1",
            "DELETE FROM job_inventory_inputs WHERE job_id = $1 AND EXISTS (
                SELECT 1 FROM jobs WHERE id = $1 AND selection IS NULL AND origin IS NULL
             )",
            "DELETE FROM job_path_identities WHERE job_id = $1 AND EXISTS (
                SELECT 1 FROM jobs WHERE id = $1 AND selection IS NULL AND origin IS NULL
             )",
            "UPDATE jobs SET updated = 0, unchanged = 0, skipped = 0, failed = 0, missing_tags = 0
             WHERE id = $1",
            "UPDATE job_statistics SET timed_files = 0, file_ms = 0, read_ms = 0,
                file_wait_ms = 0, write_ms = 0 WHERE job_id = $1",
        ] {
            sqlx::query(statement).bind($id).execute($conn).await?;
        }
        delete_job_deferrals!($conn, $id);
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
                                     OR (status = 'running' AND cancel_requested = 0))",
            )
            .bind($id)
            .execute($conn)
            .await?
            .rows_affected() == 1;
        if changed {
            if recovery == JobRecovery::Restart {
                $crate::infrastructure::storage::recovery::reset_job_progress!($conn, $id);
            } else {
                // The explicit continuation of a cancelled primary cleanup
                // uses the same targets, including all previously proven results.
                sqlx::query(
                    "UPDATE cleanup_operations SET status = 'running', cancel_requested = FALSE, finished_at = NULL
                     WHERE id = $1 AND status = 'cancelled'",
                )
                .bind($id)
                .execute($conn)
                .await?;
            }
            clear_job_failure!($conn, $id);
            sqlx::query(
                "UPDATE job_statistics SET running_ms = running_ms + CASE
                    WHEN $2 > running_since THEN $2 - running_since ELSE 0 END,
                    running_since = NULL, paused_at = COALESCE(paused_at, $2)
                 WHERE job_id = $1 AND running_since IS NOT NULL",
            )
            .bind($id)
            .bind(now)
            .execute($conn)
            .await?;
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

    pub async fn start_job_attempt(&self, id: &str) -> Result<()> {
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
                 AND status IN ('cancelled', 'interrupted') AND kind <> 'workflow'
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
                sqlx::query(
                    "UPDATE queue_entries SET position = $2, merge_closed = TRUE WHERE job_id = $1",
                )
                .bind(id)
                .bind(position)
                .execute(&mut *tx)
                .await?;
                super::admission::close_bound_barriers!(&mut *tx, id, root);
            }
            tx.commit().await?;
            Ok(resumed)
        })
    }

    /// Classify jobs and their owning workflows together before admitting work.
    pub(crate) async fn recover_queue(&self, root: &str, now: i64) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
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
                     OR (j.status IN ('queued', 'waiting_for_writes') AND (
                          j.cancel_requested = 1 OR ((p.cancel_requested = 1 OR p.status = 'cancelled')
                          AND EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = j.id))))
                     OR (j.kind = 'library_delete' AND j.status IN ('queued', 'waiting_for_writes'))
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
                if !parent_cancelled
                    && !cancelled
                    && matches!(status.as_str(), "queued" | "waiting_for_writes")
                {
                    let decision = classify_recovery!(&mut *tx, &id);
                    if let Some(detail) = decision.detail {
                        interrupt_primary_cleanup!(
                            &mut *tx,
                            &id,
                            detail,
                            now,
                            decision.unreadable_checkpoint
                        );
                    }
                    continue;
                }
                if parent_cancelled
                    && !cancelled
                    && matches!(status.as_str(), "running" | "queued" | "waiting_for_writes")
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
                        continue;
                    }
                    if !matches!(status.as_str(), "running" | "queued" | "waiting_for_writes") {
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
                    } else {
                        stop_job!(&mut *tx, &id, "cancelled", None::<&str>, now);
                        clear_job_failure!(&mut *tx, &id);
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
                } else {
                    requeue_job!(&mut *tx, &id, decision.capability, "service_restarted", now);
                }
            }

            let workflows: Vec<(String, bool)> = sqlx::query_as(
                "SELECT j.id, j.cancel_requested = 1 OR j.status = 'cancelled'
                 FROM jobs j WHERE j.root_key = $1 AND j.kind = 'workflow'
                   AND (j.status = 'running' OR (j.status IN ('queued', 'waiting_for_writes') AND j.cancel_requested = 1)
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
                        stop_job!(&mut *tx, &id, "cancelled", None::<&str>, now);
                    }
                    continue;
                }
                let blocked: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT s.step_key, f.failure FROM workflow_steps s JOIN jobs child ON child.id = s.step_id
                     LEFT JOIN job_failures f ON f.job_id = child.id
                     WHERE s.run_id = $1 AND child.status = 'interrupted' ORDER BY s.ordinal LIMIT 1",
                )
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((step, failure)) = blocked {
                    let failure = failure
                        .and_then(|failure| {
                            serde_json::from_str::<crate::domain::diagnostics::FileError>(&failure)
                                .ok()
                        })
                        .map(|failure| failure.message)
                        .unwrap_or_else(|| {
                            "the saved state could not be recovered safely".to_owned()
                        });
                    interrupt_job!(&mut *tx, &id, format!("Step {step}: {failure}"), now);
                } else {
                    requeue_job!(&mut *tx, &id, JobRecovery::Resume, "service_restarted", now);
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
