use anyhow::Result;

use super::{Pool, Store, enum_value};
use crate::domain::diagnostics::SourceUsage;
use crate::domain::stats::{
    FileWaiting, JobStatistics, PATH_SAMPLE_LIMIT, Provider, ProviderFailure, ProviderStatistics,
    ResultTotals, StageTimings, WorkWaiting, WorkWaitingPath,
};

#[derive(Clone, Copy, Debug)]
pub enum Stage {
    Read,
    Write,
}

#[derive(Clone, Copy)]
pub(crate) enum RequestOutcome {
    Success,
    RateLimited,
    Failed(&'static str),
    HttpFailure(u16),
    Cancelled,
}

macro_rules! start_job_statistics {
    ($conn:expr, $id:expr, $at:expr) => {{
        let at: i64 = $at;
        let paused_at: Option<i64> = sqlx::query_scalar(
            "SELECT paused_at FROM job_statistics WHERE job_id = $1 AND paused_at IS NOT NULL",
        )
        .bind($id)
        .fetch_optional($conn)
        .await?;
        if let Some(paused_at) = paused_at {
            // Preserve elapsed time as of the pause, even when the clock moved backward.
            sqlx::query(
                "UPDATE job_file_statistics SET
                    started_at = $2 - CASE WHEN $3 > started_at THEN $3 - started_at ELSE 0 END,
                    waiting_since = CASE WHEN waiting_since IS NOT NULL THEN
                        $2 - CASE WHEN $3 > waiting_since THEN $3 - waiting_since ELSE 0 END
                    END
                 WHERE job_id = $1 AND finished_at IS NULL",
            )
            .bind($id)
            .bind(at)
            .bind(paused_at)
            .execute($conn)
            .await?;
        }
        sqlx::query(
            "INSERT INTO job_statistics (job_id, started_at, running_since, queued_ms)
             SELECT id, $2, $2, CASE WHEN $2 > created_at THEN $2 - created_at ELSE 0 END
             FROM jobs WHERE id = $1 AND status = 'running'
             ON CONFLICT (job_id) DO UPDATE SET
                queued_ms = job_statistics.queued_ms + CASE
                    WHEN job_statistics.queued_since IS NOT NULL THEN CASE
                        WHEN $2 > job_statistics.queued_since THEN $2 - job_statistics.queued_since ELSE 0 END
                    WHEN job_statistics.started_at IS NULL THEN excluded.queued_ms
                    ELSE 0 END,
                started_at = COALESCE(job_statistics.started_at, excluded.started_at),
                running_since = $2, queued_since = NULL, paused_at = NULL
             WHERE job_statistics.running_since IS NULL AND job_statistics.finished_at IS NULL",
        )
        .bind($id)
        .bind(at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use start_job_statistics;

macro_rules! finalize_job_statistics {
    ($conn:expr, $id:expr, $at:expr) => {{
        sqlx::query(
            "INSERT INTO job_statistics (job_id, finished_at, paused_at, queued_ms)
             SELECT id, $2, $2, CASE WHEN $2 > created_at THEN $2 - created_at ELSE 0 END
             FROM jobs WHERE id = $1 AND status IN (
                 'completed', 'partially_completed', 'partially_failed', 'failed', 'cancelled', 'interrupted'
             )
             ON CONFLICT (job_id) DO UPDATE SET
                running_ms = job_statistics.running_ms + CASE
                    WHEN $2 > job_statistics.running_since THEN $2 - job_statistics.running_since ELSE 0 END,
                queued_ms = job_statistics.queued_ms + CASE
                    WHEN job_statistics.queued_since IS NOT NULL THEN CASE
                        WHEN $2 > job_statistics.queued_since THEN $2 - job_statistics.queued_since ELSE 0 END
                    WHEN job_statistics.started_at IS NULL THEN excluded.queued_ms
                    ELSE 0 END,
                running_since = NULL, queued_since = NULL,
                paused_at = COALESCE(job_statistics.paused_at, excluded.paused_at),
                finished_at = excluded.finished_at
             WHERE job_statistics.finished_at IS NULL",
        )
        .bind($id)
        .bind($at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use finalize_job_statistics;

macro_rules! pause_job_statistics {
    ($conn:expr, $id:expr, $at:expr) => {{
        sqlx::query(
            "UPDATE job_statistics SET running_ms = running_ms + CASE
                WHEN $2 > running_since THEN $2 - running_since ELSE 0 END,
                running_since = NULL, paused_at = COALESCE(paused_at, $2)
             WHERE job_id = $1 AND running_since IS NOT NULL",
        )
        .bind($id)
        .bind($at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use pause_job_statistics;

macro_rules! resume_job_statistics {
    ($conn:expr, $id:expr, $at:expr) => {{
        sqlx::query(
            "INSERT INTO job_statistics (job_id, queued_since) VALUES ($1, $2)
             ON CONFLICT (job_id) DO UPDATE SET finished_at = NULL, queued_since = excluded.queued_since",
        )
        .bind($id)
        .bind($at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use resume_job_statistics;

macro_rules! insert_processed_album {
    ($conn:expr, $id:expr, $directory:expr) => {{
        sqlx::query(
            "INSERT INTO job_processed_albums (job_id, directory) VALUES ($1, $2)
             ON CONFLICT (job_id, directory) DO NOTHING",
        )
        .bind($id)
        .bind($directory)
        .execute($conn)
        .await?;
    }};
}
pub(super) use insert_processed_album;

impl Store {
    /// The queue needs counts, independently of file detail pages or provider history.
    pub(crate) async fn queue_waits(&self) -> Result<Vec<(String, String, i64)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT s.job_id, 'file_busy', COUNT(*) FROM job_file_statistics s
                 JOIN jobs j ON j.id = s.job_id
                 WHERE j.status = 'running' AND s.waiting_since IS NOT NULL
                 GROUP BY s.job_id
                 UNION ALL
                 SELECT d.job_id, d.reason, COUNT(*) FROM task_file_work d
                 JOIN jobs j ON j.id = d.job_id
                 WHERE j.status = 'running' AND d.reason IN ('write_grace', 'reconciling')
                 GROUP BY d.job_id, d.reason",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    /// Load service-wide cooldowns later than `now`, in UTC Unix milliseconds.
    pub async fn active_provider_cooldowns(&self, now: i64) -> Result<Vec<(Provider, i64)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let deadlines: Vec<(String, i64)> = sqlx::query_as(
                "SELECT provider, resume_at FROM provider_cooldowns WHERE resume_at > $1",
            )
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            deadlines
                .into_iter()
                .map(|(provider, resume_at)| Ok((enum_value(&provider)?, resume_at)))
                .collect()
        })
    }

    /// Persist and return the latest admission time in UTC Unix milliseconds.
    pub async fn extend_provider_cooldown(
        &self,
        provider: Provider,
        resume_at: i64,
    ) -> Result<i64> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let saved = sqlx::query_scalar(
                "INSERT INTO provider_cooldowns (provider, resume_at) VALUES ($1, $2)
                 ON CONFLICT (provider) DO UPDATE SET resume_at = CASE
                    WHEN excluded.resume_at > provider_cooldowns.resume_at THEN excluded.resume_at
                    ELSE provider_cooldowns.resume_at END
                 RETURNING resume_at",
            )
            .bind(provider.as_str())
            .bind(resume_at)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(saved)
        })
    }

    pub(crate) async fn start_file_statistics(&self, id: &str, path: &str, at: i64) -> Result<()> {
        self.start_file_statistics_batch(id, &[path], at).await
    }

    pub(crate) async fn start_file_statistics_batch(
        &self,
        id: &str,
        paths: &[&str],
        at: i64,
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO job_file_statistics (job_id, path, started_at) ",
            );
            query
                .push_values(paths, |mut row, &path| {
                    row.push_bind(id).push_bind(path).push_bind(at);
                })
                .push(" ON CONFLICT (job_id, path) DO NOTHING");
            query.build().execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn finish_file_statistics(&self, id: &str, path: &str, at: i64) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let at = file_clock!(&mut *tx, id, at);
            let started: Option<i64> = sqlx::query_scalar(
                "UPDATE job_file_statistics SET finished_at = $3
                 WHERE job_id = $1 AND path = $2 AND finished_at IS NULL
                 RETURNING started_at",
            )
            .bind(id)
            .bind(path)
            .bind(at)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(started) = started {
                let elapsed = elapsed_ms(at, started);
                sqlx::query(
                    "INSERT INTO job_statistics (job_id, timed_files, file_ms) VALUES ($1, 1, $2)
                     ON CONFLICT (job_id) DO UPDATE SET
                        timed_files = job_statistics.timed_files + 1,
                        file_ms = job_statistics.file_ms + excluded.file_ms",
                )
                .bind(id)
                .bind(elapsed)
                .execute(&mut *tx)
                .await?;
                let elapsed = close_file_wait!(&mut *tx, id, path, at);
                accumulate_file_wait!(&mut *tx, id, elapsed);
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn begin_file_wait(&self, id: &str, path: &str, at: i64) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_file_statistics (job_id, path, started_at, waiting_since)
                 VALUES ($1, $2, $3, $3)
                 ON CONFLICT (job_id, path) DO UPDATE SET waiting_since = excluded.waiting_since
                 WHERE job_file_statistics.waiting_since IS NULL
                   AND job_file_statistics.finished_at IS NULL",
            )
            .bind(id)
            .bind(path)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn end_file_wait(&self, id: &str, path: &str, at: i64) -> Result<()> {
        let begin = match &self.pool {
            Pool::Sqlite(_) => super::sqlite::WRITE_BEGIN,
            Pool::Postgres(_) => super::postgres::WRITE_BEGIN,
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            let at = file_clock!(&mut *tx, id, at);
            let elapsed = close_file_wait!(&mut *tx, id, path, at);
            accumulate_file_wait!(&mut *tx, id, elapsed);
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn record_stage_timings(&self, id: &str, stages: &StageTimings) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_statistics (job_id, read_ms, write_ms) VALUES ($1, $2, $3)
                 ON CONFLICT (job_id) DO UPDATE SET
                    read_ms = job_statistics.read_ms + excluded.read_ms,
                    write_ms = job_statistics.write_ms + excluded.write_ms",
            )
            .bind(id)
            .bind(stages.read_ms)
            .bind(stages.write_ms)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn record_provider_wait(
        &self,
        id: &str,
        provider: Provider,
        elapsed: i64,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_provider_statistics (job_id, provider, rate_wait_ms)
                 VALUES ($1, $2, $3) ON CONFLICT (job_id, provider) DO UPDATE
                 SET rate_wait_ms = job_provider_statistics.rate_wait_ms + excluded.rate_wait_ms",
            )
            .bind(id)
            .bind(provider.as_str())
            .bind(elapsed)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    /// Record usage at the point of use, including the start of each HTTP attempt.
    pub(crate) async fn record_source_usage(
        &self,
        id: &str,
        provider: Provider,
        usage: SourceUsage,
    ) -> Result<()> {
        let SourceUsage {
            network_requests,
            cache_hits,
            shared_requests,
            associations,
        } = usage;
        if network_requests == 0 && cache_hits == 0 && shared_requests == 0 && associations == 0 {
            return Ok(());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_provider_statistics
                    (job_id, provider, requests_started, cache_hits, shared_requests, associations)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (job_id, provider) DO UPDATE SET
                    requests_started = job_provider_statistics.requests_started + excluded.requests_started,
                    cache_hits = job_provider_statistics.cache_hits + excluded.cache_hits,
                    shared_requests = job_provider_statistics.shared_requests + excluded.shared_requests,
                    associations = job_provider_statistics.associations + excluded.associations",
            )
            .bind(id)
            .bind(provider.as_str())
            .bind(i64::from(network_requests))
            .bind(i64::from(cache_hits))
            .bind(i64::from(shared_requests))
            .bind(i64::from(associations))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn mark_usage_incomplete(&self, id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query("UPDATE jobs SET usage_complete = FALSE WHERE id = $1 AND usage_complete")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    /// The caller supplies the verified physical album output directory.
    pub(crate) async fn record_processed_album(&self, id: &str, directory: &str) -> Result<()> {
        if directory.is_empty() {
            return Ok(());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_processed_albums (job_id, directory)
                 SELECT id, $2 FROM jobs WHERE id = $1 AND kind = 'archive_music'
                 ON CONFLICT (job_id, directory) DO NOTHING",
            )
            .bind(id)
            .bind(directory)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn record_provider_request(
        &self,
        id: &str,
        path: &str,
        provider: Provider,
        elapsed: i64,
        at: i64,
        outcome: RequestOutcome,
    ) -> Result<()> {
        let reason = match outcome {
            RequestOutcome::Failed(reason) => Some(reason.to_owned()),
            RequestOutcome::HttpFailure(status) => Some(format!("http_{status}")),
            _ => None,
        };
        let failed = i64::from(reason.is_some());
        let limited = i64::from(matches!(outcome, RequestOutcome::RateLimited));
        let success = matches!(outcome, RequestOutcome::Success);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let provider = provider.as_str();
            sqlx::query(
                "INSERT INTO job_provider_statistics
                    (job_id, provider, requests, failures, consecutive_failures, rate_limited,
                     request_ms, last_reason, last_at, last_path)
                 VALUES ($1, $2, 1, $3, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (job_id, provider) DO UPDATE SET
                    requests = job_provider_statistics.requests + 1,
                    failures = job_provider_statistics.failures + excluded.failures,
                    consecutive_failures = CASE WHEN $9 THEN 0
                        ELSE job_provider_statistics.consecutive_failures + excluded.failures END,
                    rate_limited = job_provider_statistics.rate_limited + excluded.rate_limited,
                    request_ms = job_provider_statistics.request_ms + excluded.request_ms,
                    last_reason = COALESCE(excluded.last_reason, job_provider_statistics.last_reason),
                    last_at = COALESCE(excluded.last_at, job_provider_statistics.last_at),
                    last_path = COALESCE(excluded.last_path, job_provider_statistics.last_path)",
            )
            .bind(id)
            .bind(provider)
            .bind(failed)
            .bind(limited)
            .bind(elapsed)
            .bind(reason.as_deref())
            .bind(reason.as_ref().map(|_| at))
            .bind(reason.as_ref().map(|_| path))
            .bind(success)
            .execute(&mut *tx)
            .await?;
            if failed != 0 {
                let result = sqlx::query(
                    "INSERT INTO job_provider_failure_paths (job_id, provider, path)
                     VALUES ($1, $2, $3) ON CONFLICT (job_id, provider, path) DO NOTHING",
                )
                .bind(id)
                .bind(provider)
                .bind(path)
                .execute(&mut *tx)
                .await?;
                if result.rows_affected() != 0 {
                    sqlx::query(
                        "UPDATE job_provider_statistics SET failure_path_count = failure_path_count + 1
                         WHERE job_id = $1 AND provider = $2",
                    )
                    .bind(id)
                    .bind(provider)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn job_statistics(&self, id: &str, now: i64) -> Result<Option<JobStatistics>> {
        use sqlx::Row;
        // Every parameterized query runs on the same transaction, including
        // when PgBouncer uses transaction pooling with tracking disabled.
        let (read_begin, partial, fields) = match &self.pool {
            Pool::Sqlite(_) => ("BEGIN", PARTIAL_SQLITE, FIELDS_SQLITE),
            Pool::Postgres(_) => (
                "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
                PARTIAL_POSTGRES,
                FIELDS_POSTGRES,
            ),
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(read_begin).await?;
            let Some(row) = sqlx::query(
                "SELECT j.status, j.kind, j.usage_complete,
                        j.updated, j.unchanged, j.skipped, j.failed,
                        j.missing_tags, s.started_at, s.finished_at, s.timed_files, s.file_ms,
                        s.read_ms, s.file_wait_ms, s.write_ms, s.running_ms, s.queued_ms,
                        s.running_since, s.queued_since, s.paused_at
                 FROM jobs j LEFT JOIN job_statistics s ON s.job_id = j.id WHERE j.id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            else {
                tx.commit().await?;
                return Ok(None);
            };
            let started_at: Option<i64> = row.try_get("started_at")?;
            let finished_at: Option<i64> = row.try_get("finished_at")?;
            let paused_at: Option<i64> = row.try_get("paused_at")?;
            let status: String = row.try_get("status")?;
            let active = status == "running" && paused_at.is_none() && finished_at.is_none();
            let queued_since: Option<i64> = row.try_get("queued_since")?;
            let running_since: Option<i64> = row.try_get("running_since")?;
            let queued_ms = row.try_get::<Option<i64>, _>("queued_ms")?.unwrap_or(0)
                + queued_since.map_or(0, |since| elapsed_ms(now, since));
            let running_ms = row.try_get::<Option<i64>, _>("running_ms")?.unwrap_or(0)
                + running_since.map_or(0, |since| elapsed_ms(now, since));
            let kind: &str = row.try_get("kind")?;
            let processed_albums = if kind == "archive_music" {
                Some(
                    sqlx::query_scalar(
                        "SELECT COUNT(*) FROM job_processed_albums WHERE job_id = $1",
                    )
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?,
                )
            } else {
                None
            };
            // A recovery that runs after the music moved reports its folder
            // once, even if it fixed several attachments. A timed-out recovery
            // shares the busy reason with ordinary tracks.
            let folder_results: i64 = if processed_albums.is_some() {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM job_items i WHERE i.job_id = $1 AND i.file_id IS NULL
                     AND i.reason IN ('album_attachments_recovered', 'album_attachment_failed', 'file_busy_timeout')
                     AND (i.reason <> 'file_busy_timeout' OR EXISTS (
                         SELECT 1 FROM job_processed_albums a
                         WHERE a.job_id = i.job_id AND a.directory = i.path
                     ))",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?
            } else {
                0
            };
            let timed_files: i64 = row.try_get::<Option<i64>, _>("timed_files")?.unwrap_or(0);
            let file_ms: i64 = row.try_get::<Option<i64>, _>("file_ms")?.unwrap_or(0);
            let (count, live_file_wait_ms): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), CAST(COALESCE(SUM(
                    CASE WHEN $2 > waiting_since THEN $2 - waiting_since ELSE 0 END
                 ), 0) AS BIGINT)
                 FROM job_file_statistics WHERE job_id = $1 AND waiting_since IS NOT NULL",
            )
            .bind(id)
            .bind(
                paused_at
                    .or(finished_at)
                    .or(running_since.map(|_| now))
                    .unwrap_or(0),
            )
            .fetch_one(&mut *tx)
            .await?;
            let file_waiting = if active && count > 0 {
                let paths = sqlx::query_scalar(
                    "SELECT path FROM job_file_statistics
                     WHERE job_id = $1 AND waiting_since IS NOT NULL ORDER BY path LIMIT $2",
                )
                .bind(id)
                .bind(PATH_SAMPLE_LIMIT as i64)
                .fetch_all(&mut *tx)
                .await?;
                FileWaiting { count, paths }
            } else {
                FileWaiting::default()
            };
            let mut work_waiting = Vec::new();
            if active {
                let counts: Vec<(String, i64)> = sqlx::query_as(
                    "SELECT reason, COUNT(*) FROM task_file_work
                     WHERE job_id = $1 AND reason IN ('waiting_for_tags', 'write_grace', 'reconciling')
                     GROUP BY reason ORDER BY reason",
                )
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
                for (reason, count) in counts {
                    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                        "SELECT f.path, f.missing_fields, f.diagnostic FROM task_file_work f
                         WHERE f.job_id = $1 AND f.reason = $2 ORDER BY f.path LIMIT $3",
                    )
                    .bind(id)
                    .bind(&reason)
                    .bind(PATH_SAMPLE_LIMIT as i64)
                    .fetch_all(&mut *tx)
                    .await?;
                    let paths = rows
                        .into_iter()
                        .map(|(path, fields, diagnostic)| {
                            Ok(WorkWaitingPath {
                                path,
                                missing_fields: serde_json::from_str(&fields)?,
                                diagnostic: diagnostic
                                    .as_deref()
                                    .map(serde_json::from_str)
                                    .transpose()?,
                            })
                        })
                        .collect::<Result<_>>()?;
                    work_waiting.push(WorkWaiting {
                        reason: enum_value(&reason)?,
                        count,
                        paths,
                    });
                }
            }

            let mut providers = Vec::new();
            for metric in sqlx::query(
                "SELECT * FROM job_provider_statistics WHERE job_id = $1 ORDER BY provider",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?
            {
                let provider_name: &str = metric.try_get("provider")?;
                let last_failure = match (
                    metric.try_get("last_reason")?,
                    metric.try_get("last_at")?,
                    metric.try_get("last_path")?,
                ) {
                    (Some(reason), Some(at), Some(path)) => {
                        Some(ProviderFailure { reason, at, path })
                    }
                    (None, None, None) => None,
                    _ => anyhow::bail!("inconsistent provider failure in job {id}"),
                };
                let failure_path_count = metric.try_get("failure_path_count")?;
                let failure_paths = if failure_path_count == 0 {
                    Vec::new()
                } else {
                    sqlx::query_scalar(
                        "SELECT path FROM job_provider_failure_paths
                         WHERE job_id = $1 AND provider = $2 ORDER BY path LIMIT $3",
                    )
                    .bind(id)
                    .bind(provider_name)
                    .bind(PATH_SAMPLE_LIMIT as i64)
                    .fetch_all(&mut *tx)
                    .await?
                };
                let completed_requests: i64 = metric.try_get("requests")?;
                let requests = completed_requests.max(metric.try_get("requests_started")?);
                let request_ms = metric.try_get("request_ms")?;
                providers.push(ProviderStatistics {
                    provider: enum_value(provider_name)?,
                    requests,
                    cache_hits: metric.try_get("cache_hits")?,
                    shared_requests: metric.try_get("shared_requests")?,
                    associations: metric.try_get("associations")?,
                    failures: metric.try_get("failures")?,
                    consecutive_failures: metric.try_get("consecutive_failures")?,
                    rate_limited: metric.try_get("rate_limited")?,
                    request_ms,
                    rate_wait_ms: metric.try_get("rate_wait_ms")?,
                    average_request_ms: average(request_ms, completed_requests),
                    last_failure,
                    failure_path_count,
                    failure_paths,
                });
            }
            let partial_tag_files = sqlx::query_scalar(partial)
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            let rows: Vec<(String, String, i64)> =
                sqlx::query_as(fields).bind(id).fetch_all(&mut *tx).await?;
            let mut updated_fields = std::collections::BTreeMap::new();
            let mut remaining_fields = std::collections::BTreeMap::new();
            for (kind, field, count) in rows {
                match kind.as_str() {
                    "updated" => &mut updated_fields,
                    _ => &mut remaining_fields,
                }
                .insert(field, count);
            }
            let totals = ResultTotals {
                updated: row.try_get("updated")?,
                unchanged: row.try_get("unchanged")?,
                skipped: row.try_get("skipped")?,
                failed: row.try_get("failed")?,
                missing_tags: row.try_get("missing_tags")?,
            };
            let stats = JobStatistics {
                started_at,
                finished_at,
                queued_ms: (started_at.is_some() || queued_since.is_some()).then_some(queued_ms),
                duration_ms: started_at.map(|_| running_ms),
                average_file_ms: average(file_ms, timed_files),
                timed_files,
                processed_files: totals.updated + totals.unchanged + totals.skipped + totals.failed
                    - folder_results,
                processed_albums,
                network_requests: providers.iter().map(|entry| entry.requests).sum(),
                cache_hits: providers.iter().map(|entry| entry.cache_hits).sum(),
                shared_requests: providers.iter().map(|entry| entry.shared_requests).sum(),
                associations: providers.iter().map(|entry| entry.associations).sum(),
                usage_complete: row.try_get("usage_complete")?,
                stats_pending: false,
                totals,
                stages: StageTimings {
                    read_ms: row.try_get::<Option<i64>, _>("read_ms")?.unwrap_or(0),
                    file_wait_ms: row.try_get::<Option<i64>, _>("file_wait_ms")?.unwrap_or(0)
                        + live_file_wait_ms,
                    write_ms: row.try_get::<Option<i64>, _>("write_ms")?.unwrap_or(0),
                },
                providers,
                provider_waiting: Vec::new(),
                file_waiting,
                work_waiting,
                partial_tag_files,
                updated_fields,
                remaining_fields,
            };
            tx.commit().await?;
            Ok(Some(stats))
        })
    }
}

// Terminal repair may close a file or wait after the job was paused.
macro_rules! file_clock {
    ($conn:expr, $id:expr, $at:expr) => {{
        let paused_at: Option<i64> = sqlx::query_scalar(
            "SELECT paused_at FROM job_statistics WHERE job_id = $1 AND paused_at IS NOT NULL",
        )
        .bind($id)
        .fetch_optional($conn)
        .await?;
        paused_at.map_or($at, |paused_at| $at.min(paused_at))
    }};
}
use file_clock;

// Close and account the persisted interval in the same transaction. The
// predicate ensures that simultaneous/replayed closes only count it once.
macro_rules! close_file_wait {
    ($conn:expr, $id:expr, $path:expr, $at:expr) => {{
        let current: Option<i64> = sqlx::query_scalar(
            "SELECT waiting_since FROM job_file_statistics
             WHERE job_id = $1 AND path = $2 AND waiting_since IS NOT NULL",
        )
        .bind($id)
        .bind($path)
        .fetch_optional($conn)
        .await?;
        if let Some(started) = current {
            let result = sqlx::query(
                "UPDATE job_file_statistics SET waiting_since = NULL
                 WHERE job_id = $1 AND path = $2 AND waiting_since = $3",
            )
            .bind($id)
            .bind($path)
            .bind(started)
            .execute($conn)
            .await?;
            if result.rows_affected() == 1 {
                elapsed_ms($at, started)
            } else {
                0
            }
        } else {
            0
        }
    }};
}
use close_file_wait;

macro_rules! accumulate_file_wait {
    ($conn:expr, $id:expr, $elapsed:expr) => {{
        let elapsed = $elapsed;
        if elapsed > 0 {
            sqlx::query(
                "INSERT INTO job_statistics (job_id, file_wait_ms) VALUES ($1, $2)
                 ON CONFLICT (job_id) DO UPDATE SET
                    file_wait_ms = job_statistics.file_wait_ms + excluded.file_wait_ms",
            )
            .bind($id)
            .bind(elapsed)
            .execute($conn)
            .await?;
        }
    }};
}
use accumulate_file_wait;

const PARTIAL_SQLITE: &str = "SELECT COUNT(*) FROM job_items i JOIN jobs j ON j.id = i.job_id
     WHERE i.job_id = $1 AND j.kind = 'tag'
       AND json_array_length(i.updated_fields) > 0 AND json_array_length(i.missing) > 0";
const PARTIAL_POSTGRES: &str =
    "SELECT COUNT(*) FROM job_items i JOIN jobs j ON j.id = i.job_id
     WHERE i.job_id = $1 AND j.kind = 'tag'
       AND jsonb_array_length(i.updated_fields::jsonb) > 0 AND jsonb_array_length(i.missing::jsonb) > 0";

const FIELDS_SQLITE: &str = "SELECT 'updated', f.value, COUNT(DISTINCT i.path)
     FROM job_items i, json_each(i.updated_fields) f WHERE i.job_id = $1 GROUP BY f.value
     UNION ALL
     SELECT 'remaining', f.value, COUNT(DISTINCT i.path)
     FROM job_items i, json_each(i.missing) f WHERE i.job_id = $1 GROUP BY f.value";
const FIELDS_POSTGRES: &str = "SELECT 'updated', f.value, COUNT(DISTINCT i.path)
     FROM job_items i, jsonb_array_elements_text(i.updated_fields::jsonb) f(value)
     WHERE i.job_id = $1 GROUP BY f.value
     UNION ALL
     SELECT 'remaining', f.value, COUNT(DISTINCT i.path)
     FROM job_items i, jsonb_array_elements_text(i.missing::jsonb) f(value)
     WHERE i.job_id = $1 GROUP BY f.value";

fn elapsed_ms(end: i64, start: i64) -> i64 {
    end.saturating_sub(start).max(0)
}

fn average(total: i64, samples: i64) -> Option<f64> {
    (samples > 0).then(|| total as f64 / samples as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::jobs::{JobKind, JobStatus},
    };

    #[tokio::test]
    async fn resumed_timing_preserves_work_across_pause_queue_restart_and_late_close() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let url = format!("sqlite://{}/jobs.db?mode=rwc", directory.path().display());
        let store = Store::connect(&url).await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        let id = "paused";
        let mut job = queued(JobKind::Tag, String::new())?;
        job.id = id.into();
        job.created_at = 60;
        job.status = JobStatus::Running;
        store.create_scoped(&job, "root").await?;
        store.seal_job_inputs(id).await?;
        let mut tx = pool.begin().await?;
        start_job_statistics!(&mut *tx, id, 100_i64);
        tx.commit().await?;
        store
            .start_file_statistics(id, "continue.flac", 110)
            .await?;
        store.begin_file_wait(id, "continue.flac", 120).await?;
        store.start_file_statistics(id, "late.flac", 125).await?;
        store.begin_file_wait(id, "late.flac", 130).await?;

        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE jobs SET status = 'cancelled' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        finalize_job_statistics!(&mut *tx, id, 200_i64);
        finalize_job_statistics!(&mut *tx, id, 5_000_i64);
        tx.commit().await?;
        store.end_file_wait(id, "late.flac", 10_000).await?;
        store
            .finish_file_statistics(id, "late.flac", 10_000)
            .await?;
        let paused = store.job_statistics(id, 10_000).await?.unwrap();
        assert_eq!(
            (paused.queued_ms, paused.duration_ms),
            (Some(40), Some(100))
        );
        assert_eq!(paused.finished_at, Some(200));
        assert_eq!(paused.stages.file_wait_ms, 150);
        assert_eq!(paused.average_file_ms, Some(75.0));
        assert!(store.resume(id, "root").await?);
        drop(store);

        let reopened = Store::connect(&url).await?;
        let Pool::Sqlite(pool) = &reopened.pool else {
            unreachable!();
        };
        let queued_since: i64 =
            sqlx::query_scalar("SELECT queued_since FROM job_statistics WHERE job_id = $1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        let queued = reopened
            .job_statistics(id, queued_since + 30)
            .await?
            .unwrap();
        assert_eq!(
            (queued.queued_ms, queued.duration_ms),
            (Some(70), Some(100))
        );
        assert_eq!(queued.finished_at, None);
        assert_eq!(queued.stages.file_wait_ms, 150);
        assert_eq!(queued.file_waiting.count, 0);

        let started = queued_since + 30;
        let finished = started + 30;
        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE jobs SET status = 'running' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        start_job_statistics!(&mut *tx, id, started);
        start_job_statistics!(&mut *tx, id, started + 1);
        tx.commit().await?;
        let live = reopened.job_statistics(id, finished).await?.unwrap();
        assert_eq!((live.queued_ms, live.duration_ms), (Some(70), Some(130)));
        assert_eq!(live.file_waiting.count, 1);
        reopened
            .finish_file_statistics(id, "continue.flac", finished)
            .await?;

        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE jobs SET status = 'completed' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        finalize_job_statistics!(&mut *tx, id, finished);
        tx.commit().await?;
        let complete = reopened.job_statistics(id, finished + 500).await?.unwrap();
        assert_eq!(complete.started_at, Some(100));
        assert_eq!(
            (complete.queued_ms, complete.duration_ms),
            (Some(70), Some(130))
        );
        assert_eq!(complete.finished_at, Some(finished));
        assert_eq!(complete.average_file_ms, Some(97.5));
        assert_eq!(complete.stages.file_wait_ms, 180);
        Ok(())
    }

    #[tokio::test]
    async fn provider_usage_and_verified_group_outputs_survive_reopen_and_prune() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let url = format!("sqlite://{}/jobs.db?mode=rwc", directory.path().display());
        let store = Store::connect(&url).await?;
        let mut group = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        group.id = "group".into();
        group.created_at = 1;
        group.status = JobStatus::Running;
        group.archive_music = Some(serde_json::from_str(
            r#"{"albums":{"destination":"Albums"}}"#,
        )?);
        store.create_scoped(&group, "root").await?;
        let mut tag = queued(JobKind::Tag, "Inbox".into())?;
        tag.id = "tag".into();
        tag.created_at = 2;
        tag.status = JobStatus::Running;
        store.create_scoped(&tag, "root").await?;
        store.record_processed_album("group", "").await?;
        store
            .record_processed_album("tag", "Albums/Release")
            .await?;
        tokio::try_join!(
            store.record_processed_album("group", "Albums/Release"),
            store.record_processed_album("group", "Albums/Release"),
            store.record_processed_album("group", "Albums/Other"),
        )?;

        let catalog = Provider::Musicbrainz;
        let started = SourceUsage {
            network_requests: 1,
            ..SourceUsage::default()
        };
        store.record_source_usage("group", catalog, started).await?;
        let live = store.job_statistics("group", 100).await?.unwrap();
        assert_eq!(live.network_requests, 1);
        assert_eq!(live.providers[0].average_request_ms, None);
        store
            .record_provider_request(
                "group",
                "one.flac",
                catalog,
                40,
                100,
                RequestOutcome::Success,
            )
            .await?;
        tokio::try_join!(
            store.record_source_usage("group", catalog, started),
            store.record_source_usage(
                "group",
                catalog,
                SourceUsage {
                    cache_hits: 2,
                    shared_requests: 1,
                    associations: 1,
                    ..SourceUsage::default()
                },
            ),
            store.record_source_usage(
                "group",
                Provider::Lrclib,
                SourceUsage {
                    cache_hits: 3,
                    shared_requests: 4,
                    associations: 5,
                    ..SourceUsage::default()
                },
            ),
        )?;
        store
            .set_status("group", JobStatus::Cancelled, None)
            .await?;
        store.mark_usage_incomplete("tag").await?;
        store.mark_usage_incomplete("tag").await?;
        drop(store);

        let reopened = Store::connect(&url).await?;
        let saved = reopened.job_statistics("group", 200).await?.unwrap();
        assert!(saved.usage_complete);
        assert_eq!(saved.processed_albums, Some(2));
        assert_eq!(saved.network_requests, 2);
        assert_eq!(
            (saved.cache_hits, saved.shared_requests, saved.associations),
            (5, 5, 6)
        );
        let provider = saved
            .providers
            .iter()
            .find(|entry| entry.provider == catalog)
            .unwrap();
        assert_eq!(
            (
                provider.requests,
                provider.cache_hits,
                provider.shared_requests,
                provider.associations
            ),
            (2, 2, 1, 1)
        );
        assert_eq!(provider.average_request_ms, Some(40.0));
        let non_album = reopened.job_statistics("tag", 100).await?.unwrap();
        assert_eq!(non_album.processed_albums, None);
        assert!(!non_album.usage_complete);
        assert_eq!(reopened.prune_job_history(i64::MAX, 1).await?, 1);
        assert_eq!(reopened.job_statistics("group", 100).await?, None);
        let Pool::Sqlite(pool) = &reopened.pool else {
            unreachable!();
        };
        let (albums, usage): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM job_processed_albums),
                    (SELECT COUNT(*) FROM job_provider_statistics)",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!((albums, usage), (0, 0));
        Ok(())
    }
}
