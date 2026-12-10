use anyhow::Result;
use jiff::Timestamp;

use super::{Pool, Store, status_name};
use crate::domain::jobs::{Job, JobKind};
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

const MAX_FILE_BUSY_DELAY_MS: i64 = 60_000;

impl Store {
    /// Publish an explicit job together with its first observed input identities.
    pub(crate) async fn create_scoped_with_file_identities(
        &self,
        job: &Job,
        root_key: &str,
        inputs: &[(String, Option<FileObservation>)],
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            insert_job!(&mut *tx, job, Some(root_key));
            for (path, identity) in inputs {
                sqlx::query(
                    "INSERT INTO job_path_identities (job_id, path, identity) VALUES ($1, $2, $3)
                     ON CONFLICT (job_id, path) DO NOTHING",
                )
                .bind(&job.id)
                .bind(path)
                .bind(identity.as_ref().map(serde_json::to_string).transpose()?)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Persist the first verified identity of a job input. A later observation
    /// returns the original value so a replacement cannot rebind the input.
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
                 ON CONFLICT (job_id, path) DO NOTHING",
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

    /// A source claim carries the path-independent monitor version. An exact
    /// version match can recover its file identity even when no binding was saved.
    pub(crate) async fn moved_identity_for_version(
        &self,
        root_key: &str,
        old_path: &str,
        version: &str,
    ) -> Result<Option<FileIdentity>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let identities: Vec<String> = sqlx::query_scalar(
                "SELECT identity FROM job_move_receipts
                 WHERE root_key = $1 AND old_path = $2 AND output_version = $3
                   AND output_observation IS NULL LIMIT 2",
            )
            .bind(root_key)
            .bind(old_path)
            .bind(version)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            match identities.as_slice() {
                [identity] => Ok(Some(serde_json::from_str(identity)?)),
                _ => Ok(None),
            }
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
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET cancel_requested = 1, status = CASE
                     WHEN status = 'queued'
                      AND NOT EXISTS (SELECT 1 FROM file_intents WHERE job_id = $1)
                      AND NOT EXISTS (SELECT 1 FROM archive_album_groups WHERE job_id = $1 AND intent IS NOT NULL)
                      AND NOT EXISTS (SELECT 1 FROM duplicate_groups WHERE job_id = $1 AND action IS NOT NULL)
                     THEN 'cancelled' ELSE status END
                 WHERE id = $1 AND status IN ('queued', 'running', 'cancelled')
                 RETURNING status",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if status.as_deref() == Some("cancelled") {
                super::statistics::finalize_job_statistics!(
                    &mut *tx,
                    id,
                    Timestamp::now().as_millisecond()
                );
                delete_job_deferrals!(&mut *tx, id);
            }
            tx.commit().await?;
            Ok(status.is_some())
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
                return Ok(());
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
                return Ok(());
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
            tx.commit().await?;
            Ok(())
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
