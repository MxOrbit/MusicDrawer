use anyhow::Result;
use jiff::Timestamp;

use super::{Pool, Store};
use crate::domain::diagnostics::FileError;
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

const MAX_FILE_BUSY_DELAY_MS: i64 = 60_000;

struct Retry {
    delay_ms: i64,
    deadline: Option<i64>,
}

pub(super) use super::statistics::finalize_job_statistics as record_job_end;

macro_rules! cleanup_checkpoint_pending {
    () => {
        "EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.operation_id = $1
                 AND t.checkpoint IS NOT NULL AND t.result IS NULL)"
    };
}
pub(super) use cleanup_checkpoint_pending;

impl Store {
    pub(crate) async fn archive_selections(&self, job: &str) -> Result<Vec<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let entries = sqlx::query_as(
                "SELECT path, payload FROM job_archive_selection WHERE job_id = $1 ORDER BY path",
            )
            .bind(job)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(entries)
        })
    }

    pub(crate) async fn save_archive_selections(
        &self,
        job: &str,
        rows: &[(String, String)],
    ) -> Result<()> {
        let insert = match &self.pool {
            Pool::Sqlite(_) => {
                "INSERT INTO job_archive_selection (job_id, path, payload)
                 SELECT $1, value ->> 0, value ->> 1 FROM json_each($2) WHERE TRUE
                 ON CONFLICT (job_id, path) DO NOTHING"
            }
            Pool::Postgres(_) => {
                "INSERT INTO job_archive_selection (job_id, path, payload)
                 SELECT $1, value ->> 0, value ->> 1 FROM jsonb_array_elements(CAST($2 AS jsonb))
                 ON CONFLICT (job_id, path) DO NOTHING"
            }
        };
        begin_write!(&self.pool, pool, tx, {
            let changed = sqlx::query(
                "INSERT INTO job_archive_selection (job_id, path, payload) VALUES ($1, '', '')
                 ON CONFLICT (job_id, path) DO NOTHING",
            )
            .bind(job)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() != 0 {
                for page in rows.chunks(256) {
                    sqlx::query(insert)
                        .bind(job)
                        .bind(serde_json::to_string(page)?)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn save_music_evidence(&self, job_id: &str, rows: &[(String, String)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let insert = match &self.pool {
            Pool::Sqlite(_) => {
                "INSERT INTO job_music_evidence (job_id, path, payload)
                 SELECT $1, value ->> 0, value ->> 1 FROM json_each($2) WHERE TRUE
                 ON CONFLICT (job_id, path) DO NOTHING"
            }
            Pool::Postgres(_) => {
                "INSERT INTO job_music_evidence (job_id, path, payload)
                 SELECT $1, value ->> 0, value ->> 1 FROM jsonb_array_elements(CAST($2 AS jsonb))
                 ON CONFLICT (job_id, path) DO NOTHING"
            }
        };
        begin_write!(&self.pool, pool, tx, {
            for page in rows.chunks(256) {
                sqlx::query(insert)
                    .bind(job_id)
                    .bind(serde_json::to_string(page)?)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn music_evidence(&self, job_id: &str) -> Result<Vec<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT path, payload FROM job_music_evidence WHERE job_id = $1 ORDER BY path",
            )
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    /// Save the chosen paths and verified inventory IDs before processing begins.
    #[cfg(test)]
    pub(crate) async fn freeze_file_inputs(
        &self,
        id: &str,
        root: &str,
        inputs: &[(String, Option<String>)],
    ) -> Result<()> {
        let page = inputs
            .iter()
            .map(|(path, identity)| (path.as_str(), identity.as_deref(), None))
            .collect::<Vec<_>>();
        self.freeze_inputs(id, root, &page).await
    }

    pub(crate) async fn freeze_manual_inputs(
        &self,
        id: &str,
        root: &str,
        inputs: &[(String, String, Option<String>)],
    ) -> Result<()> {
        let page = inputs
            .iter()
            .map(|(path, identity, version)| {
                (path.as_str(), Some(identity.as_str()), version.as_deref())
            })
            .collect::<Vec<_>>();
        self.freeze_inputs(id, root, &page).await
    }

    async fn freeze_inputs(
        &self,
        id: &str,
        root: &str,
        inputs: &[(&str, Option<&str>, Option<&str>)],
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            let capturing = sqlx::query(
                "UPDATE jobs SET inputs_sealed = inputs_sealed WHERE id = $1 AND root_key = $2
                 AND NOT inputs_sealed
                 AND status IN ('queued', 'running') AND cancel_requested = 0",
            )
            .bind(id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if capturing.rows_affected() == 1 {
                for &(path, identity, version) in inputs {
                    let inserted = sqlx::query(
                        "INSERT INTO job_path_identities (job_id, path) VALUES ($1, $2)
                         ON CONFLICT (job_id, path) DO NOTHING",
                    )
                    .bind(id)
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
                    if inserted.rows_affected() == 1
                        && let Some(identity) = identity
                    {
                        sqlx::query(
                            "INSERT INTO job_frozen_files (job_id, path, physical_id, version)
                             VALUES ($1, $2, $3, $4)",
                        )
                        .bind(id)
                        .bind(path)
                        .bind(identity)
                        .bind(version)
                        .execute(&mut *tx)
                        .await?;
                        if identity.ends_with(":-") {
                            continue;
                        }
                        sqlx::query(
                            "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                             SELECT $1, f.id, $3, 0, '', '' FROM inventory_files f
                             WHERE f.root_key = $2 AND f.path = $3 AND f.identity = $4
                               AND f.availability IN ('available', 'unreadable')
                             ON CONFLICT (job_id, path) DO NOTHING",
                        )
                        .bind(id)
                        .bind(root)
                        .bind(path)
                        .bind(identity)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn frozen_file(
        &self,
        job: &str,
        path: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let input = sqlx::query_as(
                "SELECT physical_id, version FROM job_frozen_files WHERE job_id = $1 AND path = $2",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(input)
        })
    }

    pub(crate) async fn seal_job_inputs(&self, id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "UPDATE jobs SET inputs_sealed = TRUE WHERE id = $1 AND NOT inputs_sealed
                 AND status IN ('queued', 'running') AND cancel_requested = 0",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn job_inputs_sealed(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let sealed: Option<bool> =
                sqlx::query_scalar("SELECT inputs_sealed FROM jobs WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(sealed.unwrap_or(false))
        })
    }

    pub(crate) async fn unfinished_job_input_paths(
        &self,
        id: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths = sqlx::query_scalar(
                "SELECT p.path FROM job_path_identities p JOIN jobs j ON j.id = p.job_id
                 WHERE p.job_id = $1 AND j.inputs_sealed AND (CAST($2 AS TEXT) IS NULL OR p.path > $2)
                 AND NOT EXISTS (SELECT 1 FROM job_items i WHERE i.job_id = $1 AND i.path = p.path)
                 ORDER BY p.path LIMIT $3",
            )
            .bind(id)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    /// Pin the file when a source input starts processing.
    pub async fn bind_file_observation(
        &self,
        job: &str,
        path: &str,
        observed: &FileObservation,
    ) -> Result<Option<FileObservation>> {
        let identity = serde_json::to_string(observed)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_path_identities (job_id, path, identity) VALUES ($1, $2, $3)
                 ON CONFLICT (job_id, path) DO UPDATE SET identity = excluded.identity
                 WHERE job_path_identities.identity IS NULL",
            )
            .bind(job)
            .bind(path)
            .bind(&identity)
            .execute(&mut *tx)
            .await?;
            let saved: Option<String> = sqlx::query_scalar(
                "SELECT identity FROM job_path_identities WHERE job_id = $1 AND path = $2",
            )
            .bind(job)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(saved.as_deref().map(serde_json::from_str).transpose()?)
        })
    }

    pub async fn bound_file_identity(&self, job: &str, path: &str) -> Result<Option<FileIdentity>> {
        Ok(self
            .bound_file_observation(job, path)
            .await?
            .flatten()
            .map(|saved| saved.identity))
    }

    pub(crate) async fn bound_file_observation(
        &self,
        job: &str,
        path: &str,
    ) -> Result<Option<Option<FileObservation>>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let saved: Option<Option<String>> = sqlx::query_scalar(
                "SELECT identity FROM job_path_identities WHERE job_id = $1 AND path = $2",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(saved
                .map(|value| value.as_deref().map(serde_json::from_str).transpose())
                .transpose()?)
        })
    }

    /// Look up a verified transition. The caller still checks the destination on disk.
    pub async fn file_transition(
        &self,
        root_key: &str,
        old_path: &str,
        expected: &FileIdentity,
    ) -> Result<Option<(String, Option<FileObservation>)>> {
        let identity = serde_json::to_string(expected)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT actual_path, output_observation FROM job_move_receipts
                 WHERE root_key = $1 AND old_path = $2 AND identity = $3",
            )
            .bind(root_key)
            .bind(old_path)
            .bind(&identity)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.map(|(path, output)| {
                Ok((
                    path,
                    output.as_deref().map(serde_json::from_str).transpose()?,
                ))
            })
            .transpose()
        })
    }

    /// Return IDs in dispatch order without reading the persisted job inputs.
    pub async fn pending_ids(&self) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let ids = sqlx::query_scalar(
                "SELECT j.id FROM jobs j JOIN queue_entries q ON q.job_id = j.id
                 WHERE j.status IN ('queued', 'running') ORDER BY q.position",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ids)
        })
    }

    /// Cancel idle plans immediately. Preserve the runner for marked publications.
    pub async fn request_cancel(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let now = Timestamp::now().as_millisecond();
            let status: Option<String> = sqlx::query_scalar(concat!(
                "UPDATE jobs SET cancel_requested = 1, status = CASE
                     WHEN status = 'waiting_for_writes' OR (status = 'queued' AND NOT (",
                pending_publication!(),
                " OR ", cleanup_checkpoint_pending!(), "))
                     THEN 'cancelled' ELSE status END
                 WHERE id = $1 AND status IN ('waiting_for_writes', 'queued', 'running', 'cancelled')
                 RETURNING status",
            ))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if status.as_deref() == Some("cancelled") {
                sqlx::query("UPDATE jobs SET ended_at = $2 WHERE id = $1 AND ended_at IS NULL")
                    .bind(id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                super::statistics::finalize_job_statistics!(&mut *tx, id, now);
                clear_job_failure!(&mut *tx, id);
                delete_job_deferrals!(&mut *tx, id);
            }
            tx.commit().await?;
            Ok(status.is_some())
        })
    }

    pub(crate) async fn resume(&self, id: &str, root: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let updated = sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL, cancel_requested = 0
                 WHERE id = $1 AND root_key = $2 AND status IN ('cancelled', 'interrupted')
                 AND inputs_sealed AND kind NOT IN ('scan', 'find_duplicates')",
            )
            .bind(id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 0 {
                let position = next_queue_position!(&mut *tx);
                sqlx::query(
                    "UPDATE queue_entries SET position = $2, merge_closed = TRUE WHERE job_id = $1",
                )
                .bind(id)
                .bind(position)
                .execute(&mut *tx)
                .await?;
                super::admission::close_bound_barriers!(&mut *tx, id, root);
                super::statistics::resume_job_statistics!(
                    &mut *tx,
                    id,
                    Timestamp::now().as_millisecond()
                );
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
        })
    }

    /// Apply restart semantics once before scheduling new work in this process.
    pub(crate) async fn recover_queue(&self, root: &str, now: i64) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            // A process may have stopped between sending a request and
            // committing its counters. An exchange shared with another job
            // can outlive cancellation and even a subsequent resume.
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
            sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL
                 WHERE root_key = $1 AND status = 'running' AND cancel_requested = 0
                 AND inputs_sealed AND kind NOT IN ('scan', 'find_duplicates')",
            )
            .bind(root)
            .execute(&mut *tx)
            .await?;
            // A current cleanup scan may start over before sealing. After
            // sealing, the same queue entry resumes its stored targets.
            sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL
                 WHERE root_key = $1 AND status = 'running' AND cancel_requested = 0
                   AND kind = 'scan' AND cleanup_scan IS NOT NULL",
            )
            .bind(root)
            .execute(&mut *tx)
            .await?;
            // Keep cancelled work dispatchable only to reconcile its published
            // checkpoint. A terminal parent with open proof can also reach this
            // path after the worker stopped before reconciling.
            sqlx::query(
                "UPDATE jobs SET status = 'running', cancel_requested = 1, reason = NULL, ended_at = NULL
                 WHERE root_key = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL
                   AND (cancel_requested = 1 OR status IN ('failed', 'cancelled', 'interrupted'))
                   AND EXISTS (SELECT 1 FROM cleanup_operations o JOIN cleanup_targets t ON t.operation_id = o.id
                               WHERE o.id = jobs.id AND o.status = 'running'
                                 AND t.checkpoint IS NOT NULL AND t.result IS NULL)",
            )
            .bind(root)
            .execute(&mut *tx)
            .await?;
            // An automatic phase sealed before cancellation can have zero
            // outstanding publications. Close it with the parent at startup.
            let cancelled_automatic: Vec<String> = sqlx::query_scalar(
                "UPDATE jobs SET revision = revision + 1
                 WHERE root_key = $1 AND cancel_requested = 1 AND EXISTS (
                     SELECT 1 FROM cleanup_operations o WHERE o.id = jobs.id AND o.status = 'running'
                 ) AND NOT EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.operation_id = jobs.id
                                   AND t.checkpoint IS NOT NULL AND t.result IS NULL)
                 RETURNING id",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            for id in cancelled_automatic {
                sqlx::query(
                    "UPDATE cleanup_operations
                     SET status = CASE WHEN error IS NULL THEN 'cancelled' ELSE 'interrupted' END,
                         cancel_requested = TRUE, finished_at = $2
                     WHERE id = $1 AND status = 'running'",
                )
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            let terminal: Vec<(String, String)> = sqlx::query_as(
                "UPDATE jobs SET status = CASE WHEN cancel_requested = 1 THEN 'cancelled' ELSE 'interrupted' END,
                    reason = CASE WHEN cancel_requested = 1 THEN NULL ELSE 'service_restarted' END,
                    ended_at = $2
                 WHERE root_key = $1 AND (status = 'running'
                    OR (status IN ('queued', 'waiting_for_writes') AND cancel_requested = 1))
                   AND NOT EXISTS (SELECT 1 FROM cleanup_operations o JOIN cleanup_targets t ON t.operation_id = o.id
                                   WHERE o.id = jobs.id AND o.status = 'running'
                                     AND t.checkpoint IS NOT NULL AND t.result IS NULL)
                 RETURNING id, status",
            )
            .bind(root)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
            for (id, status) in terminal {
                record_job_end!(&mut *tx, &id, now);
                clear_job_failure!(&mut *tx, &id);
                if status == "cancelled" {
                    delete_job_deferrals!(&mut *tx, &id);
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// After the workers drain, only these checkpoints might have already
    /// changed the filesystem. Other plans stay dormant until explicit resume.
    pub(crate) async fn marked_inputs(&self, job: &str) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let marked = sqlx::query_scalar(
                "SELECT path FROM file_intents WHERE job_id = $1
                    AND (inventory_source IS NOT NULL OR inventory_target IS NOT NULL)",
            )
            .bind(job)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(marked)
        })
    }

    pub(crate) async fn next_terminal_file_repair(
        &self,
        root: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        let (after_job, after_path) = after.unzip();
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let repair = sqlx::query_as(
                "SELECT f.job_id, f.path, f.payload FROM file_intents f
                 JOIN jobs j ON j.id = f.job_id
                 WHERE j.root_key = $1 AND j.status IN ('cancelled', 'failed', 'interrupted')
                   AND (f.inventory_source IS NOT NULL OR f.inventory_target IS NOT NULL)
                   AND (CAST($2 AS TEXT) IS NULL OR f.job_id > $2 OR (f.job_id = $2 AND f.path > $3))
                 ORDER BY f.job_id, f.path LIMIT 1",
            )
            .bind(root)
            .bind(after_job)
            .bind(after_path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(repair)
        })
    }

    /// Remove expired history in a short transaction, preserving jobs used by unfinished work.
    pub(crate) async fn prune_job_history(&self, cutoff: i64, limit: u32) -> Result<u64> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let expired: Vec<(String, String)> = sqlx::query_as(
                "UPDATE jobs SET status = status WHERE id IN (
                    SELECT j.id FROM jobs j
                    WHERE j.ended_at < $1 AND j.status IN ('completed', 'failed', 'cancelled', 'interrupted')
                    AND NOT EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id)
                    AND NOT EXISTS (SELECT 1 FROM archive_disposition_work d
                        WHERE d.job_id = j.id AND d.recovering)
                    AND NOT EXISTS (SELECT 1 FROM duplicate_groups d WHERE d.job_id = j.id AND d.action IS NOT NULL)
                    AND NOT EXISTS (SELECT 1 FROM duplicate_queue d WHERE d.job_id = j.id)
                    AND NOT EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.job_id = j.id
                        AND o.status IN ('queued', 'running'))
                    AND NOT EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.job_id = j.id AND t.checkpoint IS NOT NULL)
                    AND NOT EXISTS (SELECT 1 FROM source_runs r JOIN jobs child ON child.id = r.job_id
                        WHERE r.wait_for = j.id AND child.status IN ('queued', 'running', 'waiting_for_writes'))
                    AND NOT EXISTS (SELECT 1 FROM jobs child WHERE child.watch_batch_id = j.id AND child.id <> j.id)
                    ORDER BY j.ended_at, j.id LIMIT $2
                ) AND ended_at < $1 AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
                  RETURNING id, status",
            )
            .bind(cutoff)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            for (id, status) in &expired {
                if status != "completed" {
                    // Keep outcomes in the incremental baseline, but release
                    // claims that never produced a durable result.
                    sqlx::query(
                        "DELETE FROM source_action_seen WHERE job_id = $1 AND NOT EXISTS (
                            SELECT 1 FROM job_items i WHERE i.job_id = $1 AND i.path = source_action_seen.path
                         )",
                    )
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query("DELETE FROM jobs WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(u64::try_from(expired.len())?)
        })
    }

    pub async fn cancel_requested(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let requested = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND cancel_requested = 1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(requested)
        })
    }

    /// Durably reschedule one path. Consecutive busy retries double the delay.
    pub async fn defer_file(
        &self,
        job: &str,
        path: &str,
        reason: &str,
        delay_ms: i64,
    ) -> Result<()> {
        self.defer_file_with_fields(job, path, reason, delay_ms, &[])
            .await
    }

    pub async fn defer_file_with_fields(
        &self,
        job: &str,
        path: &str,
        reason: &str,
        delay_ms: i64,
        missing_fields: &[String],
    ) -> Result<()> {
        let retry = Retry {
            delay_ms,
            deadline: None,
        };
        self.defer_file_record(job, path, reason, retry, missing_fields, None)
            .await
            .map(|_| ())
    }

    pub async fn defer_busy(
        &self,
        job: &str,
        path: &str,
        delay_ms: i64,
        deadline: Option<i64>,
    ) -> Result<()> {
        let retry = Retry { delay_ms, deadline };
        self.defer_file_record(job, path, "file_busy", retry, &[], None)
            .await
            .map(|_| ())
    }

    pub async fn defer_reconciliation(
        &self,
        job: &str,
        path: &str,
        delay_ms: i64,
        diagnostic: &FileError,
    ) -> Result<bool> {
        let retry = Retry {
            delay_ms,
            deadline: None,
        };
        self.defer_file_record(job, path, "reconciling", retry, &[], Some(diagnostic))
            .await
    }

    async fn defer_file_record(
        &self,
        job: &str,
        path: &str,
        reason: &str,
        retry: Retry,
        missing_fields: &[String],
        diagnostic: Option<&FileError>,
    ) -> Result<bool> {
        let Retry { delay_ms, deadline } = retry;
        let missing_fields = serde_json::to_string(missing_fields)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Take the same job lock as cancellation before touching its waiting
            // rows. This also serializes two concurrent retries of the same path.
            let active = sqlx::query(
                "UPDATE jobs SET cancel_requested = cancel_requested
                 WHERE id = $1 AND status IN ('queued', 'running')",
            )
            .bind(job)
            .execute(&mut *tx)
            .await?;
            if active.rows_affected() == 0 {
                tx.commit().await?;
                return Ok(false);
            }
            let finished: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2)",
            )
            .bind(job)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            if finished {
                tx.commit().await?;
                return Ok(false);
            }
            let delay_ms = if reason == "file_busy" {
                let previous: Option<i64> = sqlx::query_scalar(
                    "SELECT delay_ms FROM job_deferred_files
                     WHERE job_id = $1 AND path = $2 AND reason = 'file_busy'",
                )
                .bind(job)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await?;
                previous
                    .map_or(delay_ms, |delay| delay.saturating_mul(2).max(delay_ms))
                    .clamp(1, MAX_FILE_BUSY_DELAY_MS)
            } else {
                delay_ms.max(0)
            };
            let retry_at = Timestamp::now()
                .as_millisecond()
                .saturating_add(delay_ms)
                .min(deadline.unwrap_or(i64::MAX));
            sqlx::query(
                "INSERT INTO job_deferred_files (job_id, path, reason, retry_at, delay_ms, missing_fields)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (job_id, path) DO UPDATE SET reason = excluded.reason,
                   retry_at = excluded.retry_at, delay_ms = excluded.delay_ms,
                   missing_fields = excluded.missing_fields",
            )
            .bind(job)
            .bind(path)
            .bind(reason)
            .bind(retry_at)
            .bind(delay_ms)
            .bind(&missing_fields)
            .execute(&mut *tx)
            .await?;
            let changed = if let Some(diagnostic) = diagnostic {
                sqlx::query(
                    "INSERT INTO job_reconciliation_details (job_id, path, diagnostic)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (job_id, path) DO UPDATE SET diagnostic = excluded.diagnostic
                     WHERE job_reconciliation_details.diagnostic IS DISTINCT FROM excluded.diagnostic",
                )
                .bind(job)
                .bind(path)
                .bind(serde_json::to_string(diagnostic)?)
                .execute(&mut *tx)
                .await?
                .rows_affected() != 0
            } else {
                false
            };
            tx.commit().await?;
            Ok(changed)
        })
    }

    pub async fn deferred_file(&self, job: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let exists = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM job_deferred_files WHERE job_id = $1 AND path = $2)",
            )
            .bind(job)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(exists)
        })
    }

    pub async fn next_deferred(
        &self,
        job: &str,
        after: Option<&str>,
        now_ms: i64,
        limit: u32,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query =
                sqlx::QueryBuilder::new("SELECT path FROM job_deferred_files WHERE job_id = ");
            query
                .push_bind(job)
                .push(" AND retry_at <= ")
                .push_bind(now_ms);
            if let Some(path) = after {
                query.push(" AND path > ").push_bind(path);
            }
            query
                .push(" ORDER BY path LIMIT ")
                .push_bind(i64::from(limit));
            let paths = query.build_query_scalar().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn earliest_deferred(&self, job: &str) -> Result<Option<i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let earliest = sqlx::query_scalar(
                "SELECT MIN(retry_at) FROM job_deferred_files WHERE job_id = $1",
            )
            .bind(job)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(earliest)
        })
    }

    pub async fn clear_deferred(&self, job: &str, path: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            delete_deferred!(&mut *tx, job, path);
            tx.commit().await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            jobs::{JobItem, JobKind, JobStatus},
            sources::{JobOrigin, Source, SourceRunMode, Trigger},
        },
    };

    fn archive_writer(directory: String) -> Result<crate::domain::jobs::Job> {
        let mut job = queued(JobKind::ArchiveMusic, directory)?;
        job.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}"#,
        )?);
        Ok(job)
    }

    #[tokio::test]
    async fn music_archive_recovers_a_sealed_file_queue_and_counts_physical_albums_once()
    -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let mut job = archive_writer("Inbox".into())?;
        job.archive_music = Some(serde_json::from_str(
            r#"{"albums":{"destination":"Albums"}}"#,
        )?);
        let root = "music";
        store.create_scoped(&job, root).await?;
        store.set_status(&job.id, JobStatus::Running, None).await?;
        store.seal_job_inputs(&job.id).await?;
        for directory in ["Albums/A", "Albums/B", "Albums/A"] {
            store.record_processed_album(&job.id, directory).await?;
        }
        store.recover_queue(root, 100_000).await?;
        let saved = store.get(&job.id).await?.unwrap();
        assert_eq!(saved.status, JobStatus::Queued);
        assert_eq!(saved.archive_music, job.archive_music);
        let stats = store.job_statistics(&job.id, 100_000).await?.unwrap();
        assert_eq!(stats.processed_albums, Some(2));
        assert!(!stats.usage_complete);
        store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await?;
        assert!(store.snapshot(&job.id).await?.unwrap().can_resume);
        assert!(store.resume(&job.id, root).await?);
        Ok(())
    }

    #[tokio::test]
    async fn restart_flags_outstanding_requests_even_after_the_sender_requeued() -> Result<()> {
        use crate::domain::{diagnostics::SourceUsage, stats::Provider};

        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let sender = queued(JobKind::Tag, String::new())?;
        let untouched = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&sender, root).await?;
        store.create_scoped(&untouched, root).await?;
        store
            .set_status(&sender.id, JobStatus::Running, None)
            .await?;
        store.seal_job_inputs(&sender.id).await?;
        store
            .record_source_usage(
                &sender.id,
                Provider::Musicbrainz,
                SourceUsage {
                    network_requests: 1,
                    ..Default::default()
                },
            )
            .await?;
        store
            .set_status(&sender.id, JobStatus::Cancelled, None)
            .await?;
        assert!(store.resume(&sender.id, root).await?);
        store.recover_queue(root, 100_000).await?;
        let stats = store.job_statistics(&sender.id, 100_000).await?.unwrap();
        assert_eq!(stats.network_requests, 1);
        assert!(!stats.usage_complete);
        assert!(!stats.stats_pending);
        assert!(
            store
                .job_statistics(&untouched.id, 100_000)
                .await?
                .unwrap()
                .usage_complete
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_and_resume_keep_only_the_original_unfinished_inputs() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let tag = queued(JobKind::Tag, String::new())?;
        let scan = queued(JobKind::Scan, String::new())?;
        let unfrozen = archive_writer(String::new())?;
        for job in [&tag, &scan, &unfrozen] {
            store.create_scoped(job, root).await?;
            store.set_status(&job.id, JobStatus::Running, None).await?;
        }
        store
            .freeze_file_inputs(
                &tag.id,
                root,
                &[("failed.wav".into(), None), ("waiting.wav".into(), None)],
            )
            .await?;
        store.seal_job_inputs(&tag.id).await?;
        store
            .put_item(
                &tag.id,
                &JobItem::failed("failed.wav".into(), "fixture_failure"),
            )
            .await?;

        let original_position = store.admission_queue().await?[0].position;
        let mut watching = queued(JobKind::Scan, String::new())?;
        watching.status = JobStatus::WaitingForWrites;
        store.create_scoped(&watching, root).await?;
        store.recover_queue(root, 100_000).await?;
        assert!(
            !store
                .job_statistics(&tag.id, 100_000)
                .await?
                .unwrap()
                .usage_complete
        );
        assert!(
            store
                .job_statistics(&watching.id, 100_000)
                .await?
                .unwrap()
                .usage_complete
        );
        assert_eq!(store.pending_ids().await?, std::slice::from_ref(&tag.id));
        let restarted = store.admission_queue().await?;
        assert_eq!(restarted[0].job.id, tag.id);
        assert_eq!(restarted[0].position, original_position);
        assert_eq!(restarted[1].job.id, watching.id);
        assert!(
            !store
                .claim_dispatch(&watching.id, restarted[1].position)
                .await?
        );
        for job in [&scan, &unfrozen] {
            let interrupted = store.snapshot(&job.id).await?.unwrap();
            assert_eq!(interrupted.status, JobStatus::Interrupted);
            assert!(!interrupted.can_resume);
            assert!(!store.resume(&job.id, root).await?);
        }

        assert!(store.request_cancel(&tag.id).await?);
        assert!(store.snapshot(&tag.id).await?.unwrap().can_resume);
        assert!(!store.resume(&tag.id, "another-root").await?);
        assert!(store.resume(&tag.id, root).await?);
        assert!(!store.resume(&tag.id, root).await?);
        let resumed = store.admission_queue().await?;
        assert_eq!(resumed[0].job.id, watching.id);
        assert_eq!(resumed[1].job.id, tag.id);
        assert!(resumed[1].position > resumed[0].position);
        assert!(!store.claim_dispatch(&tag.id, original_position).await?);
        assert!(store.claim_dispatch(&tag.id, resumed[1].position).await?);
        assert!(!store.cancel_requested(&tag.id).await?);
        store
            .freeze_file_inputs(&tag.id, root, &[("arrived_later.wav".into(), None)])
            .await?;
        assert_eq!(
            store.unfinished_job_input_paths(&tag.id, None, 20).await?,
            ["waiting.wav"]
        );
        assert_eq!(store.snapshot(&tag.id).await?.unwrap().failed, 1);
        store
            .save_intent(&tag.id, "waiting.wav", "unpublished")
            .await?;
        store
            .set_status(&tag.id, JobStatus::Cancelled, None)
            .await?;
        assert!(store.resume(&tag.id, root).await?);
        assert!(store.request_cancel(&tag.id).await?);
        assert!(store.pending_ids().await?.is_empty());
        assert_eq!(store.admission_queue().await?.len(), 1);
        assert_eq!(
            store.file_intent(&tag.id, "waiting.wav").await?.as_deref(),
            Some("unpublished")
        );
        assert!(store.snapshot(&tag.id).await?.unwrap().can_resume);
        Ok(())
    }

    #[tokio::test]
    async fn birthless_inputs_keep_first_evidence_without_trusting_inode_reuse() -> Result<()> {
        use crate::domain::{
            inventory::{InventoryObservation, ObservationChange},
            media::Media,
        };

        let store = Store::connect("sqlite::memory:").await?;
        let root = "library";
        let job = archive_writer("Inbox".into())?;
        store.create_scoped(&job, root).await?;
        let path = "Inbox/record.wav";
        let observation = InventoryObservation {
            path: path.into(),
            expected: None,
            change: ObservationChange::Read {
                identity: "10:20:-".into(),
                version: "current".into(),
                media: Media::default(),
            },
        };
        store.observe_file(root, &observation).await?;
        let temp = tempfile::tempdir()?;
        let original = temp.path().join("record.wav");
        std::fs::write(&original, b"audio")?;
        let audio = FileIdentity::from_file(&std::fs::File::open(&original)?)?;
        let stale = [(path.into(), "10:20:-".into(), Some("previous".into()))];
        let current = [(
            path.into(),
            "10:20:-".into(),
            Some(serde_json::to_string(&audio)?),
        )];
        store.freeze_manual_inputs(&job.id, root, &stale).await?;
        store.freeze_manual_inputs(&job.id, root, &current).await?;
        assert!(store.job_inventory_input(&job.id, path).await?.is_none());
        assert_eq!(
            store.frozen_file(&job.id, path).await?,
            Some(("10:20:-".into(), Some("previous".into())))
        );
        let matching = archive_writer("Inbox".into())?;
        store.create_scoped(&matching, root).await?;
        store
            .freeze_manual_inputs(&matching.id, root, &current)
            .await?;
        assert!(
            store
                .job_inventory_input(&matching.id, path)
                .await?
                .is_none()
        );
        let writer = archive_writer("Inbox".into())?;
        store.create_scoped(&writer, root).await?;
        let prior = store.inventory_path(root, path).await?.unwrap();
        let destination = "Out/moved.wav";
        let moved = InventoryObservation {
            path: destination.into(),
            expected: None,
            change: ObservationChange::Move {
                source: path.into(),
                prior: prior.clone(),
                identity: prior.identity.clone(),
                version: "post-move".into(),
                media: Media::default(),
            },
        };
        let item = JobItem {
            status: crate::domain::jobs::ItemStatus::Updated,
            reason: None,
            actual_path: destination.into(),
            ..JobItem::failed(path.into(), "unused")
        };
        store
            .complete_inventory_move(
                &writer.id,
                &item,
                (path, &audio),
                Some("post-move"),
                Some(&moved),
                false,
            )
            .await?;
        assert!(store.job_inventory_input(&job.id, path).await?.is_none());
        assert_eq!(
            store
                .job_inventory_input(&matching.id, path)
                .await?
                .unwrap()
                .file
                .id,
            prior.id
        );
        store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert!(store.frozen_file(&job.id, path).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn resumed_directory_covers_relocated_inputs_and_only_consumed_links() -> Result<()> {
        use crate::domain::{
            inventory::{InventoryObservation, ObservationChange},
            media::Media,
        };
        use crate::infrastructure::storage::ManagedLink;

        let store = Store::connect("sqlite::memory:").await?;
        let root = "library";
        let original = "Inbox/song.flac";
        let moved = "Sorted/Album/CD1/song.flac";
        let consumer = archive_writer("Inbox".into())?;
        store.create_scoped(&consumer, root).await?;
        let observation = InventoryObservation {
            path: original.into(),
            expected: None,
            change: ObservationChange::Read {
                identity: "physical".into(),
                version: "v1".into(),
                media: Media::default(),
            },
        };
        store.observe_file(root, &observation).await?;
        store
            .freeze_file_inputs(
                &consumer.id,
                root,
                &[(original.into(), Some("physical".into()))],
            )
            .await?;
        store.seal_job_inputs(&consumer.id).await?;
        assert!(store.request_cancel(&consumer.id).await?);
        let prior = store.inventory_path(root, original).await?.unwrap();
        let movement = InventoryObservation {
            path: moved.into(),
            expected: None,
            change: ObservationChange::Move {
                source: original.into(),
                prior,
                identity: "physical".into(),
                version: "v2".into(),
                media: Media::default(),
            },
        };
        store.observe_file(root, &movement).await?;
        for (key, target, link) in [
            (root, moved, "Remote/link.flac"),
            (root, "InboxSibling/song.flac", "Remote/sibling.flac"),
            ("other", moved, "Remote/foreign.flac"),
        ] {
            let alias = ManagedLink {
                link_path: link.into(),
                target_path: target.into(),
                receipt: "receipt".into(),
            };
            assert!(store.save_managed_link(key, &alias, None).await?);
        }
        let reader = queued(JobKind::Scan, "Sorted".into())?;
        store.create_scoped(&reader, root).await?;
        assert!(store.resume(&consumer.id, root).await?);
        let entries = store.admission_queue().await?;
        assert!(entries[0].extra_paths.is_empty());
        assert_eq!(entries[1].job.id, consumer.id);
        assert_eq!(entries[1].job.directory, "Inbox");
        assert!(entries[1].paths.is_none());
        assert_eq!(
            entries[1].extra_paths,
            ["Remote/link.flac", moved, "Sorted/Album/CD1/song.lrc"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn queued_deletion_uses_the_same_clock_and_protects_its_scan_until_release() -> Result<()>
    {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "music";
        let scan = queued(JobKind::FindDuplicates, String::new())?;
        store.create_scoped(&scan, root).await?;
        store
            .set_status(&scan.id, JobStatus::Completed, None)
            .await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::query(
            "INSERT INTO duplicate_groups (job_id, group_id, state, has_strict, has_weak, group_json, evidence)
             VALUES ($1, 'group', 'open', 1, 0, '{}', '{}')",
        )
        .bind(&scan.id)
        .execute(pool)
        .await?;
        let earlier = archive_writer("before".into())?;
        let later = queued(JobKind::Tag, "after".into())?;
        let paths = vec!["before/song.flac".into(), "copy/song.flac".into()];
        store.create_scoped(&earlier, root).await?;
        assert!(
            store
                .enqueue_deletion("delete", root, &scan.id, "group", &paths, "{}")
                .await?
        );
        store.create_scoped(&later, root).await?;
        let queue = store.admission_queue().await?;
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[0].job.id, earlier.id);
        assert_eq!(queue[1].job.id, scan.id);
        assert_eq!(queue[1].job.status, JobStatus::Queued);
        assert_eq!(queue[1].deletion.as_deref(), Some("delete"));
        assert_eq!(queue[1].paths.as_ref(), Some(&paths));
        assert_eq!(queue[2].job.id, later.id);
        assert_eq!(store.prune_job_history(i64::MAX, 10).await?, 0);
        assert!(store.claim_deletion("delete").await?.is_some());
        assert_eq!(
            store.admission_queue().await?[1].job.status,
            JobStatus::Running
        );
        assert_eq!(
            store.snapshot(&scan.id).await?.unwrap().status,
            JobStatus::Completed
        );
        assert!(!store.requeue_deletion("delete", Some("stale")).await?);
        assert!(!store.cancel_deletion("delete").await?);
        assert!(store.requeue_deletion("delete", None).await?);
        let waiting = store.admission_queue().await?;
        assert_eq!(waiting[1].position, queue[1].position);
        assert_eq!(waiting[1].job.status, JobStatus::Queued);
        assert!(store.claim_deletion("delete").await?.is_some());
        assert!(store.release_deletion("delete").await?);
        assert_eq!(store.prune_job_history(i64::MAX, 10).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn bounded_retention_protects_active_work_and_pending_receipts() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let completed = queued(JobKind::Scan, String::new())?;
        let pending = queued(JobKind::Tag, String::new())?;
        let active = archive_writer(String::new())?;
        for job in [&completed, &pending, &active] {
            store.create_scoped(job, root).await?;
        }
        store
            .put_item(
                &completed.id,
                &JobItem::failed("file.wav".into(), "old_result"),
            )
            .await?;
        store
            .set_status(&completed.id, JobStatus::Completed, None)
            .await?;
        store
            .save_intent(&pending.id, "file.wav", "receipt")
            .await?;
        store
            .set_status(&pending.id, JobStatus::Failed, Some("needs_repair"))
            .await?;
        assert_eq!(store.prune_job_history(i64::MIN, 1).await?, 0);
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert!(store.snapshot(&completed.id).await?.is_none());
        assert!(store.items(&completed.id, 0, 10, None).await?.is_empty());
        assert!(store.snapshot(&pending.id).await?.is_some());
        assert!(store.snapshot(&active.id).await?.is_some());

        store.clear_intent(&pending.id, "file.wav").await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 0);
        assert!(store.snapshot(&pending.id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn expired_move_history_prunes_with_unrelated_active_and_resumable_jobs() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let moved = archive_writer("Jazz".into())?;
        let active = queued(JobKind::Scan, "Podcasts".into())?;
        let recent = queued(JobKind::Tag, "Rock".into())?;
        for job in [&moved, &active, &recent] {
            store.create_scoped(job, root).await?;
        }
        store
            .set_status(&moved.id, JobStatus::Completed, None)
            .await?;
        store
            .set_status(&active.id, JobStatus::Running, None)
            .await?;
        store.seal_job_inputs(&recent.id).await?;
        assert!(store.request_cancel(&recent.id).await?);

        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::query("UPDATE jobs SET ended_at = 1 WHERE id = $1")
            .bind(&moved.id)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO job_move_receipts (root_key, old_path, identity, job_id, actual_path)
             VALUES ($1, 'Jazz/old.wav', 'old-identity', $2, 'Jazz/new.wav')",
        )
        .bind(root)
        .bind(&moved.id)
        .execute(pool)
        .await?;

        assert_eq!(store.prune_job_history(2, 10).await?, 1);
        assert!(store.snapshot(&moved.id).await?.is_none());
        assert_eq!(
            store.snapshot(&active.id).await?.unwrap().status,
            JobStatus::Running
        );
        assert!(store.snapshot(&recent.id).await?.unwrap().can_resume);
        Ok(())
    }

    #[tokio::test]
    async fn history_expiry_preserves_results_in_the_incremental_baseline() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: "test-library".into(),
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let new_run = || -> Result<_> {
            let mut job = queued(JobKind::Tag, String::new())?;
            job.origin = Some(JobOrigin {
                source_id: source.id.clone(),
                trigger: Trigger::Manual,
                batch_id: None,
            });
            Ok(job)
        };
        let expired = new_run()?;
        assert!(
            store
                .start_automation(&source, &expired, SourceRunMode::Incremental)
                .await?
        );
        let paths = [
            ("recorded.wav".into(), "version-a".into()),
            ("unfinished.wav".into(), "version-b".into()),
        ];
        assert_eq!(
            store
                .claim_source_page(&expired, &source.root_key, &paths)
                .await?
                .len(),
            2
        );
        store
            .put_item(
                &expired.id,
                &JobItem::failed("recorded.wav".into(), "read_failed"),
            )
            .await?;
        store
            .set_status(&expired.id, JobStatus::Failed, Some("fixture_failure"))
            .await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);

        let retry = new_run()?;
        assert!(
            store
                .start_automation(&source, &retry, SourceRunMode::Incremental)
                .await?
        );
        assert_eq!(
            store
                .claim_source_page(&retry, &source.root_key, &paths)
                .await?,
            ["unfinished.wav"]
        );
        Ok(())
    }
}
