use anyhow::Result;

use super::{Pool, Store, enum_value};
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
        sqlx::query(
            "INSERT INTO job_statistics (job_id, started_at)
             SELECT id, $2 FROM jobs WHERE id = $1 AND status = 'running'
             ON CONFLICT (job_id) DO UPDATE SET
                started_at = COALESCE(job_statistics.started_at, excluded.started_at)",
        )
        .bind($id)
        .bind($at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use start_job_statistics;

macro_rules! finalize_job_statistics {
    ($conn:expr, $id:expr, $at:expr) => {{
        sqlx::query(
            "INSERT INTO job_statistics (job_id, finished_at)
             SELECT id, $2 FROM jobs WHERE id = $1 AND status IN ('completed', 'failed', 'cancelled')
             ON CONFLICT (job_id) DO UPDATE SET
                finished_at = COALESCE(job_statistics.finished_at, excluded.finished_at)",
        )
        .bind($id)
        .bind($at)
        .execute($conn)
        .await?;
    }};
}
pub(super) use finalize_job_statistics;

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
                 SELECT d.job_id, d.reason, COUNT(*) FROM job_deferred_files d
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
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_file_statistics (job_id, path, started_at) VALUES ($1, $2, $3)
                 ON CONFLICT (job_id, path) DO NOTHING",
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

    pub(crate) async fn finish_file_statistics(&self, id: &str, path: &str, at: i64) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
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
            let elapsed = close_file_wait!(&mut *tx, id, path, at);
            accumulate_file_wait!(&mut *tx, id, elapsed);
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn record_stage(&self, id: &str, stage: Stage, elapsed: i64) -> Result<()> {
        let (read, write) = match stage {
            Stage::Read => (elapsed, 0),
            Stage::Write => (0, elapsed),
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_statistics (job_id, read_ms, write_ms) VALUES ($1, $2, $3)
                 ON CONFLICT (job_id) DO UPDATE SET
                    read_ms = job_statistics.read_ms + excluded.read_ms,
                    write_ms = job_statistics.write_ms + excluded.write_ms",
            )
            .bind(id)
            .bind(read)
            .bind(write)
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
                "SELECT j.created_at, j.status, j.updated, j.unchanged, j.skipped, j.failed,
                        j.missing_tags, s.started_at, s.finished_at, s.timed_files, s.file_ms,
                        s.read_ms, s.file_wait_ms, s.write_ms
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
            let status: String = row.try_get("status")?;
            let active = matches!(status.as_str(), "queued" | "running") && finished_at.is_none();
            let created_at: i64 = row.try_get("created_at")?;
            let timed_files: i64 = row.try_get::<Option<i64>, _>("timed_files")?.unwrap_or(0);
            let file_ms: i64 = row.try_get::<Option<i64>, _>("file_ms")?.unwrap_or(0);
            let (count, live_file_wait_ms): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), CAST(COALESCE(SUM(
                    CASE WHEN $2 > waiting_since THEN $2 - waiting_since ELSE 0 END
                 ), 0) AS BIGINT)
                 FROM job_file_statistics WHERE job_id = $1 AND waiting_since IS NOT NULL",
            )
            .bind(id)
            .bind(finished_at.or(active.then_some(now)).unwrap_or(0))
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
                    "SELECT reason, COUNT(*) FROM job_deferred_files
                     WHERE job_id = $1 AND reason IN ('waiting_for_tags', 'write_grace', 'reconciling')
                     GROUP BY reason ORDER BY reason",
                )
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
                for (reason, count) in counts {
                    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                        "SELECT f.path, f.missing_fields, d.diagnostic FROM job_deferred_files f
                         LEFT JOIN job_reconciliation_details d
                           ON f.reason = 'reconciling' AND d.job_id = f.job_id AND d.path = f.path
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
                let requests = metric.try_get("requests")?;
                let request_ms = metric.try_get("request_ms")?;
                providers.push(ProviderStatistics {
                    provider: enum_value(provider_name)?,
                    requests,
                    failures: metric.try_get("failures")?,
                    consecutive_failures: metric.try_get("consecutive_failures")?,
                    rate_limited: metric.try_get("rate_limited")?,
                    request_ms,
                    rate_wait_ms: metric.try_get("rate_wait_ms")?,
                    average_request_ms: average(request_ms, requests),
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
            let stats = JobStatistics {
                started_at,
                finished_at,
                queued_ms: started_at.map(|started| elapsed_ms(started, created_at)),
                duration_ms: started_at
                    .map(|started| elapsed_ms(finished_at.unwrap_or(now), started)),
                average_file_ms: average(file_ms, timed_files),
                timed_files,
                totals: ResultTotals {
                    updated: row.try_get("updated")?,
                    unchanged: row.try_get("unchanged")?,
                    skipped: row.try_get("skipped")?,
                    failed: row.try_get("failed")?,
                    missing_tags: row.try_get("missing_tags")?,
                },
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
