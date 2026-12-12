use anyhow::Result;
use jiff::Timestamp;

use super::{Pool, Store};
use crate::domain::diagnostics::FileError;
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

const MAX_FILE_BUSY_DELAY_MS: i64 = 60_000;

macro_rules! record_job_end {
    ($conn:expr, $id:expr, $now:expr) => {{
        sqlx::query(
            "INSERT INTO job_statistics (job_id, finished_at) VALUES ($1, $2)
             ON CONFLICT (job_id) DO UPDATE SET
                finished_at = COALESCE(job_statistics.finished_at, excluded.finished_at)",
        )
        .bind($id)
        .bind($now)
        .execute($conn)
        .await?;
    }};
}
pub(super) use record_job_end;

impl Store {
    /// Save the chosen paths and verified inventory IDs before processing begins.
    pub(crate) async fn freeze_file_inputs(
        &self,
        id: &str,
        root: &str,
        inputs: &[(String, Option<String>)],
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            let capturing = sqlx::query(
                "UPDATE jobs SET inputs_sealed = inputs_sealed WHERE id = $1 AND root_key = $2
                 AND (NOT inputs_sealed OR (kind = 'archive_albums' AND archive_inputs_sealed = 0))
                 AND status IN ('queued', 'running') AND cancel_requested = 0",
            )
            .bind(id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if capturing.rows_affected() == 1 {
                for (path, identity) in inputs {
                    let inserted = sqlx::query(
                        "INSERT INTO job_path_identities (job_id, path) VALUES ($1, $2)
                         ON CONFLICT (job_id, path) DO NOTHING",
                    )
                    .bind(id)
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
                    if inserted.rows_affected() == 1
                        && let Some(identity) =
                            identity.as_ref().filter(|value| !value.ends_with(":-"))
                    {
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
                "SELECT id FROM jobs WHERE status IN ('queued', 'running') ORDER BY created_at, id",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ids)
        })
    }

    /// Cancel an idle queued job immediately. Keep running work and saved writes
    /// dispatchable until the runner can safely acknowledge the request.
    pub async fn request_cancel(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let now = Timestamp::now().as_millisecond();
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET cancel_requested = 1, status = CASE
                     WHEN status = 'waiting_for_writes' OR (status = 'queued'
                      AND NOT EXISTS (SELECT 1 FROM file_intents WHERE job_id = $1)
                      AND NOT EXISTS (SELECT 1 FROM archive_album_groups WHERE job_id = $1 AND intent IS NOT NULL)
                      AND NOT EXISTS (SELECT 1 FROM duplicate_groups WHERE job_id = $1 AND action IS NOT NULL))
                     THEN 'cancelled' ELSE status END
                 WHERE id = $1 AND status IN ('waiting_for_writes', 'queued', 'running', 'cancelled')
                 RETURNING status",
            )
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
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let updated = sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL, cancel_requested = 0
                 WHERE id = $1 AND root_key = $2 AND status IN ('cancelled', 'interrupted')
                 AND inputs_sealed AND kind NOT IN ('scan', 'find_duplicates')
                 AND (kind <> 'archive_albums' OR archive_inputs_sealed = 1)",
            )
            .bind(id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 0 {
                sqlx::query("UPDATE job_statistics SET finished_at = NULL WHERE job_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
        })
    }

    /// Apply restart semantics once before scheduling new work in this process.
    pub(crate) async fn recover_queue(&self, root: &str, now: i64) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "UPDATE jobs SET status = 'queued', reason = NULL, ended_at = NULL
                 WHERE root_key = $1 AND status = 'running' AND cancel_requested = 0
                 AND inputs_sealed AND kind NOT IN ('scan', 'find_duplicates')
                 AND (kind <> 'archive_albums' OR archive_inputs_sealed = 1)",
            )
            .bind(root)
            .execute(&mut *tx)
            .await?;
            let terminal: Vec<(String, String)> = sqlx::query_as(
                "UPDATE jobs SET status = CASE WHEN cancel_requested = 1 THEN 'cancelled' ELSE 'interrupted' END,
                    reason = CASE WHEN cancel_requested = 1 THEN NULL ELSE 'service_restarted' END,
                    ended_at = $2
                 WHERE root_key = $1 AND (status IN ('running', 'waiting_for_writes')
                    OR (status = 'queued' AND cancel_requested = 1)) RETURNING id, status",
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
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let expired: Vec<(String, String)> = sqlx::query_as(
                "UPDATE jobs SET status = status WHERE id IN (
                    SELECT j.id FROM jobs j
                    WHERE j.ended_at < $1 AND j.status IN ('completed', 'failed', 'cancelled', 'interrupted')
                    AND NOT EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id)
                    AND NOT EXISTS (SELECT 1 FROM archive_album_groups a WHERE a.job_id = j.id AND a.intent IS NOT NULL)
                    AND NOT EXISTS (SELECT 1 FROM duplicate_groups d WHERE d.job_id = j.id AND d.action IS NOT NULL)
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
        self.defer_file_record(job, path, reason, delay_ms, missing_fields, None)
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
        self.defer_file_record(job, path, "reconciling", delay_ms, &[], Some(diagnostic))
            .await
    }

    async fn defer_file_record(
        &self,
        job: &str,
        path: &str,
        reason: &str,
        delay_ms: i64,
        missing_fields: &[String],
        diagnostic: Option<&FileError>,
    ) -> Result<bool> {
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
            let retry_at = Timestamp::now().as_millisecond().saturating_add(delay_ms);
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

    #[tokio::test]
    async fn restart_and_resume_keep_only_the_original_unfinished_inputs() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let tag = queued(JobKind::Tag, String::new())?;
        let scan = queued(JobKind::Scan, String::new())?;
        let unfrozen = queued(JobKind::Rename, String::new())?;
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

        store.recover_queue(root, 100_000).await?;
        assert_eq!(store.pending_ids().await?, std::slice::from_ref(&tag.id));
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
        assert!(!store.cancel_requested(&tag.id).await?);
        store
            .freeze_file_inputs(&tag.id, root, &[("arrived_later.wav".into(), None)])
            .await?;
        assert_eq!(
            store.unfinished_job_input_paths(&tag.id, None, 20).await?,
            ["waiting.wav"]
        );
        assert_eq!(store.snapshot(&tag.id).await?.unwrap().failed, 1);
        Ok(())
    }

    #[tokio::test]
    async fn bounded_retention_protects_active_work_and_pending_receipts() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "test-library";
        let completed = queued(JobKind::Scan, String::new())?;
        let pending = queued(JobKind::Tag, String::new())?;
        let active = queued(JobKind::Rename, String::new())?;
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
        let moved = queued(JobKind::Rename, "Jazz".into())?;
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
