use anyhow::Result;
use sqlx::{ColumnIndex, Decode, Row, Type};
use task_engine::{Clock, SystemClock, Work};

use super::{Pool, Store, decode_job, enum_value, recovery::job_recovery};
use crate::domain::jobs::{Job, JobKind, JobRecovery, JobStatus, RunReminders};

pub(super) const JOB_SNAPSHOT_QUERY: &str =
    "SELECT id, kind, directory, archive_music, cleanup_scan, tagging, origin, duplicates,
            CAST(NULL AS TEXT) AS selection, selected_count,
            created_at, status, reason, updated, unchanged, skipped, failed, missing_tags,
            trigger, revision, ended_at,
            (SELECT failure FROM job_failures WHERE job_id = jobs.id) AS failure
     FROM jobs WHERE id = $1";

const WORKFLOW_STATUS_STEP_QUERY: &str =
    "SELECT j.id, CASE WHEN j.kind = 'scan' AND j.cleanup_scan IS NOT NULL
                       THEN 'cleanup_scan' ELSE j.kind END AS kind,
            j.status, j.updated + j.unchanged + j.skipped + j.failed AS processed,
            j.selected_count
     FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
     WHERE s.run_id = $1 AND j.status IN ('queued', 'running', 'interrupted')
     ORDER BY s.ordinal LIMIT 1";

pub(crate) struct RunStatusStep {
    pub(crate) id: String,
    pub(crate) kind: JobKind,
    pub(crate) status: JobStatus,
    pub(crate) processed: i64,
    pub(crate) selected_count: Option<i64>,
}

pub(crate) struct RunStatusFacts {
    pub(crate) status: JobStatus,
    pub(crate) duplicate_group_count: Option<i64>,
    pub(crate) step_status: Option<JobStatus>,
    pub(crate) work: Option<Work>,
    pub(crate) file_retry: Option<Work>,
    pub(crate) cancelling: bool,
    pub(crate) recovering: bool,
    pub(crate) has_failure: bool,
    pub(crate) has_confirmed_work: bool,
    pub(crate) has_completed_part: bool,
    pub(crate) reminders: RunReminders,
}

pub(crate) struct JobStatusSnapshot {
    pub(crate) job: Job,
    pub(crate) ended_at: Option<i64>,
    pub(crate) step: Option<RunStatusStep>,
    pub(crate) facts: RunStatusFacts,
}

macro_rules! workflow_recovery {
    ($conn:expr, $id:expr) => {{
        let paused: Option<(String, bool)> = sqlx::query_as(
            "SELECT s.step_id, EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = s.step_id)
             FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
             WHERE s.run_id = $1 AND (s.cancelled_with_run OR j.status = 'interrupted')
             ORDER BY s.ordinal LIMIT 1",
        )
        .bind($id)
        .fetch_optional($conn)
        .await?;
        match paused {
            Some((step, true)) => job_recovery!($conn, &step),
            Some((_, false)) => JobRecovery::Resume,
            None => {
                let queued: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
                     WHERE s.run_id = $1 AND j.status = 'queued') AND EXISTS (
                         SELECT 1 FROM jobs WHERE id = $1 AND status = 'cancelled')",
                )
                .bind($id)
                .fetch_one($conn)
                .await?;
                if queued {
                    JobRecovery::Resume
                } else {
                    JobRecovery::Unavailable
                }
            }
        }
    }};
}

impl Store {
    pub(crate) async fn job_status_snapshot(&self, id: &str) -> Result<Option<JobStatusSnapshot>> {
        let begin = match &self.pool {
            Pool::Sqlite(_) => "BEGIN",
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        };
        with_pool!(&self.pool, pool, {
            // Terminal results, counters, and recovery must describe the same commit.
            let mut tx = pool.begin_with(begin).await?;
            let row = sqlx::query(JOB_SNAPSHOT_QUERY)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(row) = row else {
                tx.commit().await?;
                return Ok(None);
            };
            let mut job = decode_job(&row)?;
            let ended_at = row.try_get("ended_at")?;
            let step = if job.kind == JobKind::Workflow && !job.status.is_terminal() {
                let row = sqlx::query(WORKFLOW_STATUS_STEP_QUERY)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                row.map(|row| -> Result<RunStatusStep> {
                    Ok(RunStatusStep {
                        id: row.try_get("id")?,
                        kind: enum_value(row.try_get("kind")?)?,
                        status: enum_value(row.try_get("status")?)?,
                        processed: row.try_get("processed")?,
                        selected_count: row.try_get("selected_count")?,
                    })
                })
                .transpose()?
            } else {
                None
            };
            let row = sqlx::query(self.status_query())
                .bind(id)
                .bind(step.as_ref().map(|step| step.id.as_str()))
                .bind(SystemClock.now())
                .fetch_one(&mut *tx)
                .await?;
            let facts = decode_status_facts(&row)?;
            if job.reports_recovery() {
                let capability = if job.kind == JobKind::Workflow {
                    workflow_recovery!(&mut *tx, id)
                } else {
                    job_recovery!(&mut *tx, id)
                };
                job.can_resume = capability != JobRecovery::Unavailable;
                job.recovery = Some(capability);
            }
            tx.commit().await?;
            Ok(Some(JobStatusSnapshot {
                job,
                ended_at,
                step,
                facts,
            }))
        })
    }

    pub(crate) async fn run_status_facts(
        &self,
        id: &str,
        current_step: Option<&str>,
    ) -> Result<Option<RunStatusFacts>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(self.status_query())
                .bind(id)
                .bind(current_step)
                .bind(SystemClock.now())
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            row.as_ref().map(decode_status_facts).transpose()
        })
    }

    fn status_query(&self) -> &'static str {
        match &self.pool {
            Pool::Sqlite(_) => SQLITE_STATUS,
            Pool::Postgres(_) => POSTGRES_STATUS,
        }
    }
}

fn decode_status_facts<R: Row>(row: &R) -> Result<RunStatusFacts>
where
    for<'r> &'r str: ColumnIndex<R> + Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<&'r str>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> bool: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<i64>: Decode<'r, R::Database> + Type<R::Database>,
{
    let payload: Option<&str> = row.try_get("payload")?;
    let file_retry: Option<&str> = row.try_get("file_retry")?;
    let step_status: Option<&str> = row.try_get("step_status")?;
    Ok(RunStatusFacts {
        status: enum_value(row.try_get("status")?)?,
        duplicate_group_count: row.try_get("duplicate_group_count")?,
        step_status: step_status.map(enum_value).transpose()?,
        work: payload.map(serde_json::from_str).transpose()?,
        file_retry: file_retry.map(serde_json::from_str).transpose()?,
        cancelling: row.try_get("cancelling")?,
        recovering: row.try_get("recovering")?,
        has_failure: row.try_get("has_failure")?,
        has_confirmed_work: row.try_get("has_confirmed_work")?,
        has_completed_part: row.try_get("has_completed_part")?,
        reminders: RunReminders {
            needs_review: row.try_get("needs_review")?,
            related_incomplete: row.try_get("related_incomplete")?,
        },
    })
}

// Only affected file results enter the identity aggregation. Cleanup counts are
// updated in the receipt transaction. Rows are needed for the exceptional cases.
macro_rules! status_sql {
    ($receipt:literal, $dependency:literal, $retry:literal) => {
        concat!(
            "WITH subject AS (
                SELECT id, status, reason, kind, cancel_requested = 1 AS cancelling FROM jobs WHERE id = $1
                UNION ALL
                SELECT id, status, CAST(NULL AS TEXT), 'cleanup_operation', cancel_requested
                FROM cleanup_operations WHERE id = $1 AND position IS NOT NULL
                UNION ALL
                SELECT id, CASE WHEN started THEN 'running' ELSE 'queued' END,
                    CAST(NULL AS TEXT), 'duplicate_operation', FALSE FROM duplicate_queue WHERE id = $1
             ), members AS (
                SELECT j.id, j.kind, j.cleanup_scan, j.status, j.updated, j.unchanged, j.failed, j.skipped
                FROM subject s JOIN jobs j ON j.id = s.id WHERE s.kind <> 'workflow'
                UNION ALL
                SELECT j.id, j.kind, j.cleanup_scan, j.status, j.updated, j.unchanged, j.failed, j.skipped
                FROM subject s JOIN workflow_steps ws ON ws.run_id = s.id
                JOIN jobs j ON j.id = ws.step_id
             ), cleanup AS (
                SELECT o.id, o.status, o.error, o.cleaned, o.freed_bytes, o.failed, o.invalidated
                FROM members m JOIN cleanup_operations o ON o.id = m.id AND o.position IS NULL
                WHERE (m.kind = 'scan' AND m.cleanup_scan IS NOT NULL)
                    OR (m.kind = 'library_delete' AND EXISTS (
                        SELECT 1 FROM library_delete_confirmations c WHERE c.job_id = m.id))
                UNION ALL
                SELECT o.id, o.status, o.error, o.cleaned, o.freed_bytes, o.failed, o.invalidated
                FROM subject s JOIN cleanup_operations o ON o.id = s.id WHERE s.kind = 'cleanup_operation'
             ), warnings AS (
                SELECT i.job_id AS owner, i.id AS row_id, i.file_id,
                    COALESCE(NULLIF(i.path, ''), NULLIF(i.actual_path, '')) AS path,
                    i.reason = 'recovery_unavailable' AS review
                FROM members m JOIN job_items i ON i.job_id = m.id
                WHERE i.reason IN ('recovery_unavailable', 'archive_dependency_failed')
                UNION ALL
                SELECT o.id, o.id || '/' || CAST(t.ordinal AS TEXT), CAST(NULL AS TEXT),
                    NULLIF(t.path, ''), TRUE
                FROM cleanup o JOIN cleanup_targets t ON t.operation_id = o.id
                WHERE o.status = 'interrupted' AND t.checkpoint IS NOT NULL AND t.result IS NULL
                UNION ALL
                SELECT o.id, o.id || '/' || CAST(t.ordinal AS TEXT), CAST(NULL AS TEXT),
                    NULLIF(t.path, ''), TRUE
                FROM cleanup o JOIN cleanup_targets t ON t.operation_id = o.id
                WHERE o.error IS NOT NULL AND o.failed > 0 AND t.result IS NOT NULL AND ", $receipt, "
                UNION ALL
                SELECT o.id, o.id || '/' || CAST(t.ordinal AS TEXT), CAST(NULL AS TEXT),
                    NULLIF(t.path, ''), FALSE
                FROM cleanup o JOIN cleanup_targets t ON t.operation_id = o.id
                WHERE o.invalidated > 0 AND t.result IS NOT NULL AND ", $dependency, "
             ), identified_paths AS (
                SELECT anon.path, MIN(i.file_id) AS file_id
                FROM (SELECT DISTINCT path FROM warnings WHERE file_id IS NULL AND path IS NOT NULL) anon
                JOIN members m ON TRUE JOIN job_items i ON i.job_id = m.id AND i.path = anon.path
                WHERE i.file_id IS NOT NULL
                GROUP BY anon.path HAVING MIN(i.file_id) = MAX(i.file_id) AND COUNT(i.replaced_file_id) = 0
             ), affected AS (
                SELECT MAX(CASE WHEN w.review THEN 1 ELSE 0 END) AS review
                FROM warnings w LEFT JOIN identified_paths p ON p.path = w.path AND w.file_id IS NULL
                GROUP BY COALESCE('file:' || COALESCE(w.file_id, p.file_id),
                                  'path:' || w.path, 'row:' || w.row_id)
             ), interrupted AS (
                SELECT id FROM members WHERE status = 'interrupted'
                UNION SELECT id FROM cleanup WHERE status = 'interrupted'
             )
             SELECT s.status, runtime.status AS step_status, work.payload,
                    CASE WHEN s.kind = 'find_duplicates' AND s.status IN ('completed', 'partially_failed')
                         THEN (SELECT COUNT(*) FROM duplicate_groups g WHERE g.job_id = s.id)
                    END AS duplicate_group_count,
                    CASE WHEN s.status IN ('queued', 'running') AND NOT s.cancelling
                        AND COALESCE(runtime.status IN ('queued', 'running') AND runtime.cancel_requested = 0, TRUE)
                        AND work.state IN ('pending', 'running') AND s.id IN (work.step_id, work.run_id)
                        AND (work.step_id = work.run_id OR work.step_id = (
                            SELECT ws.step_id FROM workflow_steps ws
                            JOIN jobs child ON child.id = ws.step_id
                            JOIN jobs parent ON parent.id = ws.run_id
                            WHERE ws.run_id = work.run_id AND parent.status IN ('queued', 'running')
                                AND parent.cancel_requested = 0 AND child.status IN ('queued', 'running', 'interrupted')
                            ORDER BY ws.ordinal LIMIT 1
                        )) THEN (
                        SELECT f.payload FROM task_file_work f
                        WHERE f.job_id = work.job_id AND f.reason = 'retrying' AND f.retry_at > $3
                            AND ", $retry, "
                        ORDER BY f.retry_at, f.stage, f.path LIMIT 1
                    ) END AS file_retry,
                    (s.cancelling OR COALESCE(runtime.cancel_requested = 1, FALSE)) AS cancelling,
                    EXISTS (SELECT 1 FROM run_attempts a WHERE a.job_id = COALESCE(runtime.id, s.id)
                            AND a.ended_at IS NULL AND a.reason IN ('service_restarted', 'user_continued')) AS recovering,
                    (EXISTS (SELECT 1 FROM members WHERE failed > 0 OR status IN ('failed', 'partially_failed'))
                     OR EXISTS (SELECT 1 FROM cleanup WHERE failed > 0 OR status = 'failed')) AS has_failure,
                    (EXISTS (SELECT 1 FROM members WHERE updated + unchanged > 0 OR status = 'partially_failed')
                     OR EXISTS (SELECT 1 FROM members m JOIN job_move_receipts r ON r.job_id = m.id
                                WHERE r.old_path <> r.actual_path)
                     OR EXISTS (SELECT 1 FROM cleanup WHERE cleaned > 0 OR freed_bytes > 0)) AS has_confirmed_work,
                    (s.status = 'cancelled' AND EXISTS (SELECT 1 FROM members m WHERE m.status IN ('completed', 'partially_completed')
                             OR (m.skipped > 0 AND m.skipped > (SELECT COUNT(*) FROM job_items i
                                 WHERE i.job_id = m.id AND i.status = 'skipped'
                                     AND i.reason IN ('archive_dependency_failed', 'recovery_unavailable')))
                    )) AS has_completed_part,
                    (SELECT COUNT(*) FROM affected WHERE review = 1)
                    + (SELECT COUNT(*) FROM interrupted i WHERE NOT EXISTS (
                        SELECT 1 FROM warnings w WHERE w.owner = i.id AND w.review))
                    + CASE WHEN s.kind = 'workflow' AND s.status = 'interrupted'
                        AND (s.reason IS DISTINCT FROM 'workflow_step_interrupted'
                            OR NOT EXISTS (SELECT 1 FROM interrupted)) THEN 1 ELSE 0 END AS needs_review,
                    (SELECT COUNT(*) FROM affected WHERE review = 0) AS related_incomplete
             FROM subject s
             LEFT JOIN jobs runtime ON runtime.id = COALESCE(CAST($2 AS TEXT), s.id)
             LEFT JOIN task_work work ON work.step_id = COALESCE(runtime.id, s.id)"
        )
    };
}

const SQLITE_STATUS: &str = status_sql!(
    "CASE WHEN json_valid(t.result) THEN json_extract(t.result, '$.operation_id') = o.id
       AND json_extract(t.result, '$.outcome') = 'failed'
       AND json_extract(t.result, '$.reason') = 'interrupted' ELSE FALSE END",
    "CASE WHEN json_valid(t.result) THEN json_extract(t.result, '$.operation_id') = o.id
       AND json_extract(t.result, '$.outcome') = 'invalidated'
       AND json_extract(t.result, '$.reason') = 'dependency_blocked' ELSE FALSE END",
    "CASE WHEN json_valid(f.payload) THEN json_extract(f.payload, '$.spec.id.step') = work.step_id
       AND json_extract(f.payload, '$.status.Waiting.Retry.not_before') = f.retry_at
       AND json_extract(f.payload, '$.last_retry.failure.kind.Retry') IS NOT NULL ELSE FALSE END"
);

const POSTGRES_STATUS: &str = status_sql!(
    "CAST(t.result AS jsonb) ->> 'operation_id' = o.id
       AND CAST(t.result AS jsonb) ->> 'outcome' = 'failed'
       AND CAST(t.result AS jsonb) ->> 'reason' = 'interrupted'",
    "CAST(t.result AS jsonb) ->> 'operation_id' = o.id
       AND CAST(t.result AS jsonb) ->> 'outcome' = 'invalidated'
       AND CAST(t.result AS jsonb) ->> 'reason' = 'dependency_blocked'",
    "CAST(f.payload AS jsonb) #>> '{spec,id,step}' = work.step_id
       AND CAST(f.payload AS jsonb) #>> '{status,Waiting,Retry,not_before}' = CAST(f.retry_at AS TEXT)
       AND CAST(f.payload AS jsonb) #>> '{last_retry,failure,kind,Retry}' IS NOT NULL"
);

#[cfg(test)]
mod tests {
    use task_engine::{
        Failure, FailureKind, Report, ResourceReason, ResourceWait, RetryClass, Terminal, Wake,
        WorkId, WorkSpec,
    };

    use super::*;
    use crate::{
        application::queued,
        domain::jobs::{ItemStatus, Job, JobItem, WorkflowStep},
    };

    fn queued_archive() -> Result<Job> {
        let mut job = queued(JobKind::ArchiveMusic, String::new())?;
        job.archive_music = Some(serde_json::from_str(r#"{"tracks":{}}"#)?);
        Ok(job)
    }

    #[tokio::test]
    async fn run_status_selects_the_earliest_live_retry_of_the_current_step() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let run = queued(JobKind::Workflow, String::new())?;
        let steps = [
            WorkflowStep {
                key: "first".into(),
                job: queued_archive()?,
                files: None,
            },
            WorkflowStep {
                key: "second".into(),
                job: queued_archive()?,
                files: None,
            },
        ];
        store.create_workflow(&run, "music", &steps).await?;
        let head = &steps[0].job.id;
        let following = &steps[1].job.id;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        let deadline = 60_000;
        for (step, stage, path, at) in [
            (head, "execute", "expired.wav", 50_000),
            (head, "execute", "rate-limited.wav", 51_000),
            (head, "execute", "finished.wav", 52_000),
            (following, "execute", "future-step.wav", 53_000),
            (head, "execute", "later.wav", 61_000),
            (head, "execute", "b.wav", deadline),
            (head, "execute", "a.wav", deadline),
            (
                head,
                "archive_album_lookup",
                "checkpoint/Musicbrainz",
                deadline,
            ),
        ] {
            let mut work = Work::new(WorkSpec {
                id: WorkId {
                    run: run.id.clone(),
                    step: step.clone(),
                    stage: stage.into(),
                    item: path.into(),
                },
                input_version: step.clone(),
                dependencies: Vec::new(),
                discovery_deadline: None,
            });
            let now = at - 5_000;
            let claim = work
                .apply_readiness(work.readiness(now, |_| None, |_| 0), now)
                .unwrap();
            let report = Report::verified_failure(
                claim,
                Failure {
                    kind: FailureKind::Retry(RetryClass::Upstream),
                    detail: "HTTP 502".into(),
                },
            );
            assert!(work.complete(&report, now, 0));
            if path == "finished.wav" {
                work.settle(Some(Terminal::Succeeded));
            } else if path == "rate-limited.wav" {
                work.reopen(false);
                let claim = work
                    .apply_readiness(work.readiness(now, |_| None, |_| 0), now)
                    .unwrap();
                let report = Report::resource_wait(
                    claim,
                    ResourceWait {
                        reason: ResourceReason::RateLimited("MusicBrainz".into()),
                        wake: Wake::At(at),
                    },
                );
                assert!(work.complete(&report, now, 0));
            }
            // The scheduling label can survive a resource report or a terminal
            // result. The status payload determines whether a retry is waiting.
            sqlx::query("INSERT INTO task_file_work (job_id, stage, path, payload, reason, retry_at, delay_ms)
                         VALUES ($1, $2, $3, $4, 'retrying', $5, 5000)")
                .bind(step).bind(stage).bind(path).bind(serde_json::to_string(&work)?).bind(at)
                .execute(pool).await?;
        }
        let read = |id, step| async move {
            let row = sqlx::query(SQLITE_STATUS)
                .bind(id)
                .bind(step)
                .bind(50_000_i64)
                .fetch_one(pool)
                .await?;
            decode_status_facts(&row)
        };
        // Use a fixed snapshot time so the expiry boundary and tie are exact.
        assert!(read(&run.id, Some(following)).await?.file_retry.is_none());
        assert!(read(following, None).await?.file_retry.is_none());
        let retry = read(&run.id, Some(head)).await?.file_retry.unwrap();
        assert_eq!(retry.spec().id.stage, "archive_album_lookup");
        assert_eq!(retry.last_retry().unwrap().not_before, deadline);
        store
            .clear_file_retry(head, "archive_album_lookup", "checkpoint/Musicbrainz")
            .await?;
        let retry = read(&run.id, Some(head)).await?.file_retry.unwrap();
        assert_eq!(retry.spec().id.item, "a.wav");

        sqlx::query("UPDATE jobs SET cancel_requested = 1 WHERE id = $1")
            .bind(head)
            .execute(pool)
            .await?;
        assert!(read(&run.id, Some(head)).await?.file_retry.is_none());
        store.set_status(head, JobStatus::Cancelled, None).await?;
        assert!(read(head, None).await?.file_retry.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn run_status_aggregates_the_ten_thousand_item_example() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let job = queued_archive()?;
        store.create_scoped(&job, "music").await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        sqlx::query(
            "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 10000)
             INSERT INTO job_items (id, job_id, path, actual_path, status, reason, missing)
             SELECT 'item-' || n, $1, 'song-' || n, 'song-' || n,
               CASE WHEN n <= 9950 THEN 'updated' WHEN n <= 9980 OR n BETWEEN 9991 AND 9998
                    THEN 'skipped' ELSE 'failed' END,
               CASE WHEN n BETWEEN 9951 AND 9980 THEN 'no_match'
                    WHEN n BETWEEN 9981 AND 9990 THEN 'read_failed'
                    WHEN n BETWEEN 9991 AND 9998 THEN 'archive_dependency_failed'
                    WHEN n >= 9999 THEN 'recovery_unavailable' END, '[]'
             FROM numbers",
        )
        .bind(&job.id)
        .execute(pool)
        .await?;
        store
            .set_status(&job.id, JobStatus::Completed, None)
            .await?;
        let facts = store.run_status_facts(&job.id, None).await?.unwrap();
        assert_eq!(facts.status, JobStatus::PartiallyFailed);
        assert_eq!(
            facts.reminders,
            RunReminders {
                needs_review: 2,
                related_incomplete: 8
            }
        );
        assert!(facts.has_failure && facts.has_confirmed_work);
        Ok(())
    }

    #[tokio::test]
    async fn run_status_deduplicates_reminders_by_identity_across_steps() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let run = queued(JobKind::Workflow, String::new())?;
        let steps = (0..3)
            .map(|idx| {
                Ok(WorkflowStep {
                    key: format!("step-{idx}"),
                    job: queued_archive()?,
                    files: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        store.create_workflow(&run, "music", &steps).await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        sqlx::query(
            "INSERT INTO inventory_files (id, root_key, path, revision, availability)
             VALUES ('physical', 'music', 'old.wav', 1, 'removed'),
                    ('replacement', 'music', 'old.wav', 2, 'removed')",
        )
        .execute(pool)
        .await?;
        for (step, id, path, reason) in [
            (0, "physical", "old.wav", "archive_dependency_failed"),
            (1, "physical", "moved.wav", "recovery_unavailable"),
            (2, "replacement", "old.wav", "archive_dependency_failed"),
        ] {
            sqlx::query(
                "INSERT INTO job_items (id, job_id, file_id, path, actual_path, status, reason, missing)
                 VALUES ($1 || '/' || $2, $1, $2, $3, $3, 'failed', $4, '[]')",
            )
            .bind(&steps[step].job.id)
            .bind(id)
            .bind(path)
            .bind(reason)
            .execute(pool)
            .await?;
        }
        for (step, path, reason) in [
            (2, "moved.wav", "archive_dependency_failed"),
            (0, "匿名.wav", "archive_dependency_failed"),
            (1, "匿名.wav", "recovery_unavailable"),
            (2, "独立.wav", "archive_dependency_failed"),
        ] {
            let mut item = JobItem::failed(path.into(), reason);
            if reason == "archive_dependency_failed" {
                item.status = ItemStatus::Skipped;
            }
            store.put_item(&steps[step].job.id, &item).await?;
        }
        store
            .set_status(&steps[1].job.id, JobStatus::Interrupted, None)
            .await?;
        store
            .set_status(
                &run.id,
                JobStatus::Interrupted,
                Some("workflow_step_interrupted"),
            )
            .await?;
        let facts = store.run_status_facts(&run.id, None).await?.unwrap();
        assert_eq!(
            facts.reminders,
            RunReminders {
                needs_review: 2,
                related_incomplete: 2
            }
        );
        assert!(facts.has_failure && !facts.has_confirmed_work);
        Ok(())
    }
}
