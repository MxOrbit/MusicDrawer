use anyhow::{Result, ensure};
use jiff::Timestamp;
use task_engine::Status;
use uuid::Uuid;

use super::{category_bit, targets};
use crate::{
    domain::{
        cleanup::{
            CleanupCategory, CleanupOperation, CleanupOperationPage, CleanupOptions,
            CleanupRequest, CleanupResult,
        },
        jobs::JobStatus,
    },
    infrastructure::storage::{Pool, Store, enum_value, status_name},
};

// Every transition takes the same parent lock as a scan write and a result
// commit. This also serializes cancellation with the first filesystem checkpoint.
macro_rules! lock_parent {
    ($tx:ident, $operation:expr) => {{
        let parent: Option<(String,)> = lock_parent!($tx, $operation, "id");
        parent.map(|(id,)| id)
    }};
    ($tx:ident, $operation:expr, $columns:literal) => {{
        sqlx::query_as(concat!(
            "UPDATE jobs SET revision = revision
             WHERE id = (SELECT job_id FROM cleanup_operations WHERE id = $1)
             RETURNING ",
            $columns,
        ))
        .bind($operation)
        .fetch_optional(&mut *$tx)
        .await?
    }};
}
pub(super) use lock_parent;

macro_rules! operation_columns {
    () => {
        "id, status, cancel_requested, total, processed, cleaned, failed, invalidated, deferred,
         freed_bytes, created_at, finished_at, error"
    };
}

pub(super) type OperationRow = (
    String,
    String,
    bool,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<String>,
);

pub(super) fn decode_operation(row: OperationRow) -> Result<CleanupOperation> {
    let (
        id,
        status,
        cancel_requested,
        total,
        processed,
        cleaned,
        failed,
        invalidated,
        deferred,
        freed_bytes,
        created_at,
        finished_at,
        error,
    ) = row;
    Ok(CleanupOperation {
        id,
        status: enum_value(&status)?,
        cancel_requested,
        total,
        processed,
        cleaned,
        failed,
        invalidated,
        deferred,
        freed_bytes,
        created_at,
        finished_at,
        error,
    })
}

pub(super) const AUTOMATIC_OPERATION: &str = concat!(
    "SELECT ",
    operation_columns!(),
    " FROM cleanup_operations WHERE job_id = $1 AND position IS NULL"
);

macro_rules! automatic_targets {
    ($kind:literal, $findings:literal) => {
        concat!(
            "INSERT INTO cleanup_targets (job_id, operation_id, ordinal, candidate_id, path)
             SELECT job_id, job_id,
                    ROW_NUMBER() OVER (ORDER BY LENGTH(path) - LENGTH(REPLACE(path, '/', '')) DESC, path, id),
                    id, path
             FROM cleanup_candidates
             WHERE job_id = $1 AND execution_status IS NULL AND selectable AND stamp IS NOT NULL
               AND (categories & $2) <> 0
               AND (status = 'pending' OR (status = 'needs_confirmation' AND (categories & $3) <> 0
                     AND ", $kind, " = 'symlink' AND EXISTS (
                        SELECT 1 FROM ", $findings, " WHERE value ->> 'kind' = 'target_parent_missing'
                          AND value ->> 'path' = cleanup_candidates.path)))",
        )
    };
}

impl Store {
    pub(crate) async fn begin_cleanup_automatic(
        &self,
        job_id: &str,
        categories: &[CleanupCategory],
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let options: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL
                   AND status = 'running' AND cancel_requested = 0
                 RETURNING cleanup_scan",
            )
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(options) = options else {
                return Ok(false);
            };
            let options: CleanupOptions = serde_json::from_str(&options)?;
            let mask = categories
                .iter()
                .filter(|category| options.auto_clean.contains(category))
                .fold(0, |mask, category| mask | category_bit(category));
            let force = if options.force_invalid_symlinks {
                mask & category_bit(&CleanupCategory::InvalidSymlink)
            } else {
                0
            };
            let started = sqlx::query(
                "INSERT INTO cleanup_operations (id, job_id, status, created_at)
                 VALUES ($1, $1, 'running', $2) ON CONFLICT (id) DO NOTHING",
            )
            .bind(job_id)
            .bind(Timestamp::now().as_millisecond())
            .execute(&mut *tx)
            .await?;
            if started.rows_affected() != 0 {
                let query = match &self.pool {
                    Pool::Sqlite(_) => {
                        automatic_targets!("payload ->> 'kind'", "json_each(payload, '$.findings')")
                    }
                    Pool::Postgres(_) => automatic_targets!(
                        "CAST(payload AS jsonb) ->> 'kind'",
                        "jsonb_array_elements(CAST(payload AS jsonb) -> 'findings')"
                    ),
                };
                let targets = sqlx::query(query)
                    .bind(job_id)
                    .bind(mask)
                    .bind(force)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE cleanup_operations SET total = $2 WHERE id = $1")
                    .bind(job_id)
                    .bind(i64::try_from(targets.rows_affected())?)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(job_id)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query(
                "DELETE FROM task_file_work WHERE job_id = $1 AND stage = 'cleanup_discovery'",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn cleanup_operation(
        &self,
        job_id: &str,
        operation_id: &str,
    ) -> Result<Option<CleanupOperation>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(concat!(
                "SELECT ",
                operation_columns!(),
                " FROM cleanup_operations WHERE job_id = $1 AND id = $2"
            ))
            .bind(job_id)
            .bind(operation_id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.map(decode_operation).transpose()
        })
    }

    pub(crate) async fn cleanup_operations(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CleanupOperationPage> {
        ensure!(
            offset >= 0 && limit >= 0,
            "invalid cleanup operation pagination"
        );
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let total = sqlx::query_scalar(
                "SELECT COUNT(*) FROM cleanup_operations WHERE job_id = $1 AND position IS NOT NULL",
            )
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
            let rows = sqlx::query_as(concat!(
                "SELECT ",
                operation_columns!(),
                " FROM cleanup_operations WHERE job_id = $1 AND position IS NOT NULL
                 ORDER BY position DESC LIMIT $2 OFFSET $3"
            ))
            .bind(job_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(CleanupOperationPage {
                items: rows
                    .into_iter()
                    .map(decode_operation)
                    .collect::<Result<_>>()?,
                total,
            })
        })
    }

    pub(crate) async fn enqueue_cleanup(
        &self,
        job_id: &str,
        root: &str,
        request: &CleanupRequest,
    ) -> Result<Option<CleanupOperation>> {
        let Ok(uuid) = Uuid::parse_str(&request.request_id) else {
            return Ok(None);
        };
        if uuid.is_nil() {
            return Ok(None);
        }
        let request_id = uuid.hyphenated().to_string();
        let Some((items, hash)) = targets::canonical_request(&request.items) else {
            return Ok(None);
        };
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let directory: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND root_key = $2 AND kind = 'scan' AND cleanup_scan IS NOT NULL
                   AND (status IN ('completed', 'partially_failed', 'cancelled') OR (status = 'failed' AND EXISTS (
                       SELECT 1 FROM cleanup_candidates c WHERE c.job_id = jobs.id)))
                 RETURNING directory",
            )
            .bind(job_id)
            .bind(root)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(directory) = directory else {
                return Ok(None);
            };
            let existing: Option<(String, String)> = sqlx::query_as(
                "SELECT id, request_hash FROM cleanup_operations WHERE job_id = $1 AND request_id = $2",
            )
                .bind(job_id)
                .bind(&request_id)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some((id, existing_hash)) = existing {
                if existing_hash != hash {
                    return Ok(None);
                }
                let row = sqlx::query_as(concat!(
                    "SELECT ",
                    operation_columns!(),
                    " FROM cleanup_operations WHERE id = $1"
                ))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(Some(decode_operation(row)?));
            }
            // Live checkpoints reserve their pending targets. Retained proof
            // blocks new confirmations across the scan.
            let unavailable: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM cleanup_operations WHERE id = $1 AND status = 'running'
                 ) OR EXISTS (
                    SELECT 1 FROM cleanup_targets t JOIN cleanup_operations o ON o.id = t.operation_id
                    WHERE t.job_id = $1 AND t.checkpoint IS NOT NULL
                      AND (t.result IS NOT NULL OR o.status NOT IN ('queued', 'running'))
                 )",
            )
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
            if unavailable {
                return Ok(None);
            }

            let Some(selected) =
                targets::verify_selection!(&mut *tx, &self.pool, job_id, &directory, items)
            else {
                return Ok(None);
            };
            let pending: Vec<String> = sqlx::query_scalar(
                "SELECT t.path FROM cleanup_operations o JOIN cleanup_targets t ON t.operation_id = o.id
                 WHERE o.job_id = $1 AND o.status IN ('queued', 'running') AND t.result IS NULL",
            )
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await?;
            if targets::overlaps_pending_selection(&selected, &pending) {
                return Ok(None);
            }
            let total = i64::try_from(selected.len())?;
            let id = Uuid::new_v4().hyphenated().to_string();
            let now = Timestamp::now().as_millisecond();
            let position = next_queue_position!(&mut *tx);
            sqlx::query(
                "INSERT INTO cleanup_operations (id, job_id, position, request_id, request_hash, status,
                                                 created_at, total)
                 VALUES ($1, $2, $3, $4, $5, 'queued', $6, $7)",
            )
            .bind(&id)
            .bind(job_id)
            .bind(position)
            .bind(request_id)
            .bind(hash)
            .bind(now)
            .bind(total)
            .execute(&mut *tx)
            .await?;
            crate::infrastructure::storage::dispatch::insert_operation_work!(
                &mut *tx, &id, "cleanup"
            );
            let paths: Vec<_> = selected
                .iter()
                .map(|item| (&item.target, item.path.as_str()))
                .collect();
            targets::insert_selection!(&mut *tx, job_id, &id, paths);

            sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(Some(CleanupOperation {
                id,
                status: JobStatus::Queued,
                cancel_requested: false,
                total,
                processed: 0,
                cleaned: 0,
                failed: 0,
                invalidated: 0,
                deferred: 0,
                freed_bytes: 0,
                created_at: now,
                finished_at: None,
                error: None,
            }))
        })
    }

    pub(crate) async fn request_cleanup_cancel(&self, operation_id: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let Some(parent) = lock_parent!(tx, operation_id) else {
                return Ok(false);
            };
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE cleanup_operations SET cancel_requested = TRUE,
                        status = CASE WHEN status = 'queued' THEN 'cancelled' ELSE status END,
                        finished_at = CASE WHEN status = 'queued' THEN $2 ELSE finished_at END
                 WHERE id = $1 AND position IS NOT NULL AND status IN ('queued', 'running')
                   AND NOT cancel_requested RETURNING status",
            )
            .bind(operation_id)
            .bind(Timestamp::now().as_millisecond())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(status) = status {
                crate::infrastructure::storage::dispatch::cancel_operation_work!(
                    &mut *tx,
                    operation_id,
                    status == "cancelled"
                );
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(parent)
                    .execute(&mut *tx)
                    .await?;
            }
            let accepted = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM cleanup_operations WHERE id = $1 AND position IS NOT NULL
                                AND cancel_requested AND status IN ('running', 'cancelled'))",
            )
            .bind(operation_id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(accepted)
        })
    }

    pub(crate) async fn request_cleanup_review(
        &self,
        job_id: &str,
        operation_id: &str,
        root: &str,
    ) -> Result<bool> {
        use crate::infrastructure::storage::dispatch::{read_work, save_work};

        begin_write!(&self.pool, pool, tx, {
            let parent: Option<(String, String)> = lock_parent!(tx, operation_id, "id, root_key");
            if parent
                .as_ref()
                .is_none_or(|(id, key)| id != job_id || key != root)
            {
                return Ok(false);
            }
            let Some(mut work) = read_work!(&mut *tx, operation_id) else {
                return Ok(false);
            };
            if !matches!(work.status(), Status::Finished(_) | Status::Cancelled) {
                return Ok(false);
            }
            let results: Vec<String> = sqlx::query_scalar(
                "SELECT t.result FROM cleanup_targets t JOIN cleanup_operations o ON o.id = t.operation_id
                 WHERE o.id = $1 AND o.position IS NOT NULL AND o.status = 'interrupted'
                   AND t.checkpoint IS NOT NULL AND t.result IS NOT NULL",
            )
            .bind(operation_id)
            .fetch_all(&mut *tx)
            .await?;
            let replaced = results.len() as i64;
            let freed_bytes = results.iter().try_fold(0_i64, |total, result| {
                let result: CleanupResult = serde_json::from_str(result)?;
                Ok::<_, serde_json::Error>(total + result.freed_bytes.unwrap_or_default())
            })?;
            let changed = sqlx::query(
                "UPDATE cleanup_operations SET status = 'queued', cancel_requested = TRUE,
                    finished_at = NULL, error = NULL, processed = processed - $2,
                    failed = failed - $2, freed_bytes = freed_bytes - $3
                 WHERE id = $1 AND position IS NOT NULL AND status = 'interrupted'
                   AND EXISTS (SELECT 1 FROM cleanup_targets WHERE operation_id = $1 AND checkpoint IS NOT NULL)",
            )
            .bind(operation_id)
            .bind(replaced)
            .bind(freed_bytes)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() == 0 {
                return Ok(false);
            }
            // Reconcile only journaled targets. Keep the original position and
            // never turn the abandoned selection back into new deletion work.
            sqlx::query(
                "UPDATE cleanup_targets SET result = NULL
                 WHERE operation_id = $1 AND checkpoint IS NOT NULL AND result IS NOT NULL",
            )
            .bind(operation_id)
            .execute(&mut *tx)
            .await?;
            work.reopen(true);
            save_work!(&mut *tx, &work, None);
            sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn finish_cleanup_operation(
        &self,
        operation_id: &str,
        status: JobStatus,
        error: Option<&str>,
    ) -> Result<()> {
        ensure!(
            status.is_terminal(),
            "cleanup operation requires a terminal outcome"
        );
        begin_write!(&self.pool, pool, tx, {
            let Some(parent) = lock_parent!(tx, operation_id) else {
                return Ok(());
            };
            let updated = sqlx::query(
                "UPDATE cleanup_operations SET status = CASE
                        WHEN $2 <> 'interrupted' AND (cancel_requested OR (position IS NULL AND EXISTS (
                            SELECT 1 FROM jobs j WHERE j.id = job_id AND j.cancel_requested = 1)))
                        THEN 'cancelled' ELSE $2 END,
                    cancel_requested = cancel_requested OR $2 = 'cancelled' OR (position IS NULL AND EXISTS (
                        SELECT 1 FROM jobs j WHERE j.id = job_id AND j.cancel_requested = 1)),
                    finished_at = $3, error = COALESCE(error, $4)
                 WHERE id = $1 AND status = 'running'
                   AND ($2 <> 'completed' OR processed = total OR cancel_requested OR (position IS NULL AND EXISTS (
                       SELECT 1 FROM jobs j WHERE j.id = job_id AND j.cancel_requested = 1)))
                   AND NOT EXISTS (SELECT 1 FROM cleanup_targets t
                       WHERE t.operation_id = $1 AND t.checkpoint IS NOT NULL
                         AND (t.result IS NULL OR $2 <> 'interrupted'))",
            )
            .bind(operation_id)
            .bind(status_name(status))
            .bind(Timestamp::now().as_millisecond())
            .bind(error)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 0 {
                sqlx::query("DELETE FROM task_file_work WHERE job_id = $1 AND stage = $2")
                    .bind(&parent)
                    .bind(Self::cleanup_target_stage(operation_id))
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(parent)
                    .execute(&mut *tx)
                    .await?;
            } else {
                let (unresolved, running): (bool, bool) = sqlx::query_as(
                    "SELECT EXISTS (SELECT 1 FROM cleanup_targets WHERE operation_id = $1 AND checkpoint IS NOT NULL),
                            EXISTS (SELECT 1 FROM cleanup_operations WHERE id = $1 AND status = 'running')",
                )
                .bind(operation_id)
                .fetch_one(&mut *tx)
                .await?;
                if running {
                    ensure!(
                        !unresolved,
                        "cleanup operation {operation_id} has an unresolved filesystem checkpoint"
                    );
                    anyhow::bail!("cleanup operation {operation_id} has pending targets");
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
