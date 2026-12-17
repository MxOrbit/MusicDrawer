use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result};
use task_engine::{
    Clock, Failure, Readiness, Report, ResourceReason, ResourceWait, RetryClass, Status,
    SystemClock, Terminal, Wake, Work, WorkId, WorkSpec,
};

use super::{Pool, Store};
use crate::domain::diagnostics::FileError;

const EXECUTE: &str = "execute";
const MAX_BUSY_DELAY_MS: i64 = 60_000;

struct Resource<'a> {
    reason: &'a str,
    delay_ms: i64,
    deadline: Option<i64>,
    timeout_ms: Option<i64>,
    missing_fields: &'a [String],
    diagnostic: Option<&'a FileError>,
}

impl Resource<'_> {
    fn file_busy(timeout: Duration) -> Self {
        Self {
            reason: "file_busy",
            delay_ms: 250,
            deadline: None,
            timeout_ms: (!timeout.is_zero()).then(|| {
                i64::try_from(timeout.as_millis())
                    .unwrap_or(i64::MAX)
                    .max(1)
            }),
            missing_fields: &[],
            diagnostic: None,
        }
    }
}

enum FileOwner<'a> {
    Job(&'a str),
    Cleanup { operation: &'a str, ordinal: i64 },
}

enum Suspension<'a> {
    Failure(&'a Failure),
    Resource(Resource<'a>),
}

impl Store {
    pub async fn retry_file(
        &self,
        job: &str,
        stage: &str,
        path: &str,
        failure: &Failure,
    ) -> Result<Option<i64>> {
        self.retry_file_with_input(job, stage, path, failure, None)
            .await
    }

    pub(crate) async fn retry_file_with_input(
        &self,
        job: &str,
        stage: &str,
        path: &str,
        failure: &Failure,
        input_version: Option<&str>,
    ) -> Result<Option<i64>> {
        Ok(self
            .suspend_file(
                FileOwner::Job(job),
                stage,
                path,
                Suspension::Failure(failure),
                input_version,
            )
            .await?
            .0)
    }

    pub(crate) async fn wait_for_file_read(
        &self,
        job: &str,
        stage: &str,
        path: &str,
        timeout: Duration,
        input_version: Option<&str>,
    ) -> Result<Option<i64>> {
        Ok(self
            .suspend_file(
                FileOwner::Job(job),
                stage,
                path,
                Suspension::Resource(Resource::file_busy(timeout)),
                input_version,
            )
            .await?
            .0)
    }

    pub(crate) async fn wait_for_cleanup_target(
        &self,
        operation: &str,
        ordinal: i64,
        timeout: Duration,
    ) -> Result<Option<i64>> {
        self.suspend_cleanup_target(
            operation,
            ordinal,
            Suspension::Resource(Resource::file_busy(timeout)),
        )
        .await
    }

    pub(crate) async fn retry_cleanup_target(
        &self,
        operation: &str,
        ordinal: i64,
        failure: &Failure,
    ) -> Result<Option<i64>> {
        self.suspend_cleanup_target(operation, ordinal, Suspension::Failure(failure))
            .await
    }

    async fn suspend_cleanup_target(
        &self,
        operation: &str,
        ordinal: i64,
        suspension: Suspension<'_>,
    ) -> Result<Option<i64>> {
        Ok(self
            .suspend_file(
                FileOwner::Cleanup { operation, ordinal },
                &Self::cleanup_target_stage(operation),
                &ordinal.to_string(),
                suspension,
                None,
            )
            .await?
            .0)
    }

    pub async fn defer_file_with_fields(
        &self,
        job: &str,
        path: &str,
        reason: &str,
        delay_ms: i64,
        missing_fields: &[String],
    ) -> Result<()> {
        self.suspend_file(
            FileOwner::Job(job),
            EXECUTE,
            path,
            Suspension::Resource(Resource {
                reason,
                delay_ms,
                deadline: None,
                timeout_ms: None,
                missing_fields,
                diagnostic: None,
            }),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn defer_busy(
        &self,
        job: &str,
        path: &str,
        delay_ms: i64,
        deadline: Option<i64>,
    ) -> Result<()> {
        self.suspend_file(
            FileOwner::Job(job),
            EXECUTE,
            path,
            Suspension::Resource(Resource {
                reason: "file_busy",
                delay_ms,
                deadline,
                timeout_ms: None,
                missing_fields: &[],
                diagnostic: None,
            }),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn defer_reconciliation(
        &self,
        job: &str,
        path: &str,
        delay_ms: i64,
        diagnostic: &FileError,
    ) -> Result<bool> {
        Ok(self
            .suspend_file(
                FileOwner::Job(job),
                EXECUTE,
                path,
                Suspension::Resource(Resource {
                    reason: "reconciling",
                    delay_ms,
                    deadline: None,
                    timeout_ms: None,
                    missing_fields: &[],
                    diagnostic: Some(diagnostic),
                }),
                None,
            )
            .await?
            .1)
    }

    /// Store a wake time and the engine's report decision in the same
    /// transaction. The settled failure stays due until its item is committed.
    async fn suspend_file(
        &self,
        owner: FileOwner<'_>,
        stage: &str,
        path: &str,
        suspension: Suspension<'_>,
        input_version: Option<&str>,
    ) -> Result<(Option<i64>, bool)> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Serialize a report with cancellation, result publication, and
            // any other report for this file in the step.
            let (job, step, run, binding) = match owner {
                FileOwner::Job(job) => {
                    let run: Option<String> = sqlx::query_scalar(
                        "UPDATE jobs SET cancel_requested = cancel_requested
                         WHERE id = $1 AND status IN ('queued', 'running')
                         RETURNING COALESCE((SELECT run_id FROM task_work WHERE step_id = $1), id)",
                    )
                    .bind(job)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some(run) = run else {
                        tx.commit().await?;
                        return Ok((None, false));
                    };
                    if stage == EXECUTE {
                        let finished: bool = sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2)",
                        )
                        .bind(job)
                        .bind(path)
                        .fetch_one(&mut *tx)
                        .await?;
                        if finished {
                            tx.commit().await?;
                            return Ok((None, false));
                        }
                    }
                    (job.to_owned(), job, run, None)
                }
                FileOwner::Cleanup { operation, ordinal } => {
                    let parent: Option<String> = sqlx::query_scalar(
                        "UPDATE jobs SET revision = revision
                         WHERE id = (SELECT job_id FROM cleanup_operations WHERE id = $1)
                         RETURNING id",
                    )
                    .bind(operation)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some(job) = parent else {
                        tx.commit().await?;
                        return Ok((None, false));
                    };
                    let target: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
                        "SELECT COALESCE(w.run_id, o.id), t.path, t.member_id,
                                CASE WHEN t.member_id IS NULL THEN c.stamp ELSE m.stamp END
                         FROM cleanup_operations o
                         JOIN cleanup_targets t ON t.operation_id = o.id
                         JOIN jobs j ON j.id = o.job_id
                         JOIN cleanup_candidates c ON c.job_id = t.job_id AND c.id = t.candidate_id
                         LEFT JOIN cleanup_members m ON m.job_id = t.job_id AND m.candidate_id = c.id AND m.id = t.member_id
                         LEFT JOIN task_work w ON w.step_id = o.id
                         WHERE o.id = $1 AND t.ordinal = $2 AND o.status = 'running' AND t.result IS NULL
                           AND (t.checkpoint IS NOT NULL OR (NOT o.cancel_requested
                               AND (o.position IS NOT NULL OR (j.status = 'running' AND j.cancel_requested = 0))))",
                    )
                    .bind(operation)
                    .bind(ordinal)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some((run, target, member, stamp)) = target else {
                        tx.commit().await?;
                        return Ok((None, false));
                    };
                    (
                        job,
                        operation,
                        run,
                        Some(serde_json::to_string(&(target, member, stamp))?),
                    )
                }
            };
            let input_version = binding.as_deref().or(input_version);
            let previous: Option<SavedWork> = sqlx::query_as(
                "SELECT payload, reason, delay_ms, wait_started_at, diagnostic
                 FROM task_file_work WHERE job_id = $1 AND stage = $2 AND path = $3",
            )
            .bind(&job)
            .bind(stage)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            let now = SystemClock.now();
            let mut work = previous
                .as_ref()
                .map(|row| serde_json::from_str::<Work>(&row.0))
                .transpose()?
                .unwrap_or_else(|| {
                    Work::new(WorkSpec {
                        id: WorkId {
                            run,
                            step: step.into(),
                            stage: stage.into(),
                            item: path.into(),
                        },
                        input_version: input_version.unwrap_or(step).into(),
                        dependencies: Vec::new(),
                        discovery_deadline: None,
                    })
                });
            anyhow::ensure!(
                input_version.is_none_or(|version| work.spec().input_version == version),
                "file retry input no longer matches its stored evidence"
            );
            let record = match suspension {
                Suspension::Failure(failure) => suspend_failure(&mut work, failure, now),
                Suspension::Resource(resource) => {
                    suspend_resource(&mut work, resource, previous.as_ref(), now)?
                }
            };
            let Some(record) = record else {
                tx.commit().await?;
                return Ok((None, false));
            };
            let diagnostic_changed = record.diagnostic.is_some()
                && record.diagnostic.as_ref() != previous.as_ref().and_then(|row| row.4.as_ref());
            sqlx::query(
                "INSERT INTO task_file_work
                   (job_id, stage, path, payload, reason, retry_at, delay_ms, wait_started_at,
                    missing_fields, diagnostic)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 ON CONFLICT (job_id, stage, path) DO UPDATE SET payload = excluded.payload,
                   reason = excluded.reason, retry_at = excluded.retry_at,
                   delay_ms = excluded.delay_ms, wait_started_at = excluded.wait_started_at,
                   missing_fields = excluded.missing_fields, diagnostic = excluded.diagnostic",
            )
            .bind(&job)
            .bind(stage)
            .bind(path)
            .bind(serde_json::to_string(&work)?)
            .bind(record.reason)
            .bind(record.retry_at)
            .bind(record.delay_ms)
            .bind(record.wait_started_at)
            .bind(serde_json::to_string(record.missing_fields)?)
            .bind(&record.diagnostic)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok((
                matches!(work.status(), Status::Waiting(_)).then_some(record.retry_at),
                diagnostic_changed,
            ))
        })
    }

    async fn file_work(&self, job: &str, stage: &str, path: &str) -> Result<Option<Work>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload: Option<String> = sqlx::query_scalar(
                "SELECT payload FROM task_file_work WHERE job_id = $1 AND stage = $2 AND path = $3",
            )
            .bind(job)
            .bind(stage)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(payload.as_deref().map(serde_json::from_str).transpose()?)
        })
    }

    pub(crate) async fn file_retry_input(
        &self,
        job: &str,
        stage: &str,
        path: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .file_work(job, stage, path)
            .await?
            .map(|work| work.spec().input_version.clone()))
    }

    pub(crate) async fn file_retry_available(
        &self,
        job: &str,
        stage: &str,
        path: &str,
        class: RetryClass,
    ) -> Result<bool> {
        let work = self.file_work(job, stage, path).await?;
        if work
            .as_ref()
            .is_some_and(|work| matches!(work.status(), Status::Finished(_)))
        {
            return Ok(false);
        }
        let mut budget = work
            .map(|work| work.retry_budget().clone())
            .unwrap_or_default();
        Ok(budget.schedule(class, SystemClock.now(), 0).is_some())
    }

    pub(crate) async fn file_retry_failure(
        &self,
        job: &str,
        stage: &str,
        path: &str,
    ) -> Result<Option<Failure>> {
        Ok(self
            .file_work(job, stage, path)
            .await?
            .and_then(|work| match work.status() {
                Status::Finished(Terminal::Failed(failure) | Terminal::RetryExhausted(failure)) => {
                    Some(failure.clone())
                }
                _ => None,
            }))
    }

    pub async fn file_retry_at(&self, job: &str, stage: &str, path: &str) -> Result<Option<i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let at = sqlx::query_scalar(
                "SELECT retry_at FROM task_file_work WHERE job_id = $1 AND stage = $2 AND path = $3",
            )
            .bind(job)
            .bind(stage)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(at)
        })
    }

    pub(crate) async fn file_waits(&self, job: &str, stage: &str) -> Result<HashMap<String, i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, i64)> = sqlx::query_as(
                "SELECT path, retry_at FROM task_file_work WHERE job_id = $1 AND stage = $2",
            )
            .bind(job)
            .bind(stage)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows.into_iter().collect())
        })
    }

    pub async fn deferred_file(&self, job: &str, path: &str) -> Result<bool> {
        Ok(self.file_retry_at(job, EXECUTE, path).await?.is_some())
    }

    pub async fn scheduled_file_work(
        &self,
        job: &str,
        active: &[&str],
        limit: u32,
    ) -> Result<Vec<(String, i64)>> {
        let query = match &self.pool {
            Pool::Sqlite(_) => {
                "SELECT path, retry_at FROM task_file_work WHERE job_id = $1 AND stage = 'execute'
                 AND path NOT IN (SELECT value FROM json_each($2)) ORDER BY retry_at, path LIMIT $3"
            }
            Pool::Postgres(_) => {
                "SELECT path, retry_at FROM task_file_work WHERE job_id = $1 AND stage = 'execute'
                 AND path NOT IN (SELECT jsonb_array_elements_text(CAST($2 AS jsonb)))
                 ORDER BY retry_at, path LIMIT $3"
            }
        };
        let active = serde_json::to_string(active)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let scheduled = sqlx::query_as(query)
                .bind(job)
                .bind(&active)
                .bind(i64::from(limit))
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(scheduled)
        })
    }

    pub async fn earliest_deferred(&self, job: &str) -> Result<Option<i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let at = sqlx::query_scalar(
                "SELECT MIN(retry_at) FROM task_file_work WHERE job_id = $1 AND stage = 'execute'",
            )
            .bind(job)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(at)
        })
    }

    pub(crate) async fn clear_file_retry(&self, job: &str, stage: &str, path: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "DELETE FROM task_file_work WHERE job_id = $1 AND stage = $2 AND path = $3",
            )
            .bind(job)
            .bind(stage)
            .bind(path)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn clear_deferred(&self, job: &str, path: &str) -> Result<()> {
        self.clear_file_retry(job, EXECUTE, path).await
    }
}

type SavedWork = (String, String, i64, Option<i64>, Option<String>);

struct WakeRecord<'a> {
    reason: &'a str,
    retry_at: i64,
    delay_ms: i64,
    wait_started_at: Option<i64>,
    missing_fields: &'a [String],
    diagnostic: Option<String>,
}

fn suspend_failure(work: &mut Work, failure: &Failure, now: i64) -> Option<WakeRecord<'static>> {
    let readiness = work.readiness(now, |_| None, |_| 0);
    if let Readiness::Pending(Some(not_before)) = readiness {
        // A duplicate report cannot spend another retry before its wake time.
        return Some(WakeRecord {
            reason: "retrying",
            retry_at: not_before,
            delay_ms: not_before.saturating_sub(now),
            wait_started_at: None,
            missing_fields: &[],
            diagnostic: None,
        });
    }
    let claim = work.apply_readiness(readiness, now)?;
    let sample = uuid::Uuid::new_v4().as_u128() as u64;
    let report = Report::verified_failure(claim, failure.clone());
    work.complete(&report, now, sample);
    let retry_at = work
        .last_retry()
        .filter(|_| matches!(work.status(), Status::Waiting(_)))
        .map_or(now, |retry| retry.not_before);
    Some(WakeRecord {
        reason: "retrying",
        retry_at,
        delay_ms: retry_at.saturating_sub(now),
        wait_started_at: None,
        missing_fields: &[],
        diagnostic: None,
    })
}

fn suspend_resource<'a>(
    work: &mut Work,
    resource: Resource<'a>,
    previous: Option<&SavedWork>,
    now: i64,
) -> Result<Option<WakeRecord<'a>>> {
    if matches!(work.status(), Status::Finished(_) | Status::Cancelled) {
        return Ok(None);
    }
    let busy = (resource.reason == "file_busy")
        .then(|| previous.filter(|row| row.1 == "file_busy"))
        .flatten();
    let since = busy.and_then(|row| row.3).unwrap_or(now);
    let expiry = resource
        .timeout_ms
        .map(|timeout| since.saturating_add(timeout));
    if expiry.is_some_and(|at| now >= at) {
        return Ok(None);
    }
    let delay = if resource.reason == "file_busy" && work.spec().id.stage == EXECUTE {
        busy.map_or(resource.delay_ms, |row| {
            row.2.saturating_mul(2).max(resource.delay_ms)
        })
        .clamp(1, MAX_BUSY_DELAY_MS)
    } else {
        resource.delay_ms.max(0)
    };
    let retry_at = now
        .saturating_add(delay)
        .min(expiry.or(resource.deadline).unwrap_or(i64::MAX))
        .max(now);
    // An observed change in resource availability can update its wake
    // condition while retaining all ordinary retry counts.
    work.reopen(false);
    let started = now.saturating_sub(1);
    let claim = work
        .apply_readiness(work.readiness(started, |_| None, |_| 0), started)
        .context("could not claim file resource wait")?;
    let report = Report::resource_wait(
        claim,
        ResourceWait {
            reason: ResourceReason::Contention(resource.reason.into()),
            wake: Wake::At(retry_at),
        },
    );
    work.complete(&report, now, 0);
    Ok(Some(WakeRecord {
        reason: resource.reason,
        retry_at,
        delay_ms: delay,
        wait_started_at: (resource.reason == "file_busy").then_some(since),
        missing_fields: resource.missing_fields,
        diagnostic: resource.diagnostic.map(serde_json::to_string).transpose()?,
    }))
}
