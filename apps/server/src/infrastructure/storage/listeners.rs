use anyhow::Result;
use serde::Serialize;
use sqlx::Row;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Pool, Store, decode_job};
use crate::domain::{
    jobs::Job,
    sources::{PlanTrigger, Source, SourceConfig},
};

#[derive(Clone, Debug, Serialize, ToSchema)]
pub(crate) struct ListenerBatch {
    pub(crate) job: Job,
    #[schema(required = true)]
    pub(crate) scan_id: Option<String>,
    pub(crate) input_count: i64,
    #[schema(required = true)]
    pub(crate) ended_at: Option<i64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub(crate) struct ListenerIncident {
    pub(crate) id: String,
    pub(crate) message: String,
}

pub(crate) struct ListenerSummary {
    pub(crate) source_id: String,
    pub(crate) config: Option<SourceConfig>,
    pub(crate) incident: Option<ListenerIncident>,
    pub(crate) current: Option<ListenerBatch>,
    pub(crate) backlog: i64,
    pub(crate) latest: Option<ListenerBatch>,
}

pub(crate) fn listener_configured(config: &SourceConfig) -> bool {
    config
        .plans
        .iter()
        .any(|plan| plan.triggers.iter().any(PlanTrigger::is_listener))
}

pub(crate) fn listener_enabled(config: &SourceConfig) -> bool {
    config.enabled
        && config.plans.iter().any(|plan| {
            plan.enabled
                && plan
                    .triggers
                    .iter()
                    .any(|trigger| trigger.enabled && trigger.is_listener())
        })
}

macro_rules! insert_listener_batch {
    ($conn:expr, $run:expr, $source:expr, $scan:expr, $count:expr) => {{
        let inserted = sqlx::query(
            "INSERT INTO listener_batches (run_id, source_id, scan_id, input_count, ordinal)
             SELECT $1, $2, $3, $4, position FROM queue_entries WHERE job_id = $1",
        )
        .bind($run)
        .bind($source)
        .bind($scan)
        .bind($count)
        .execute($conn)
        .await?;
        anyhow::ensure!(
            inserted.rows_affected() == 1,
            "listener batch is missing its queue entry"
        );
    }};
}
pub(super) use insert_listener_batch;

// Clear the incident as part of a pause so a quick re-enable also starts
// a fresh episode. The source update already holds the source write lock.
macro_rules! clear_paused_listener_incident {
    ($conn:expr, $source:expr, $previous:expr) => {{
        use $crate::infrastructure::storage::listeners::listener_enabled;
        let source = $source;
        if listener_enabled($previous) && !listener_enabled(&source.config) {
            sqlx::query("DELETE FROM listener_incidents WHERE source_id = $1")
                .bind(&source.id)
                .execute($conn)
                .await?;
        }
    }};
}
pub(in crate::infrastructure::storage) use clear_paused_listener_incident;

fn incident(id: Option<String>, message: Option<String>) -> Option<ListenerIncident> {
    id.zip(message)
        .map(|(id, message)| ListenerIncident { id, message })
}

macro_rules! batch_columns {
    () => {
        "j.id, j.kind, j.directory, j.archive_music, j.cleanup_scan, j.tagging, j.origin,
         j.duplicates, CAST(NULL AS TEXT) AS selection, j.selected_count, j.created_at,
         j.status, j.reason, j.updated, j.unchanged, j.skipped, j.failed, j.missing_tags,
         j.trigger, j.revision, j.inputs_sealed, j.ended_at, b.scan_id, b.input_count,
         (SELECT failure FROM job_failures WHERE job_id = j.id) AS failure"
    };
}

macro_rules! decode_batch {
    ($row:expr) => {
        ListenerBatch {
            job: decode_job($row)?,
            scan_id: $row.try_get("scan_id")?,
            input_count: $row.try_get("input_count")?,
            ended_at: $row.try_get("ended_at")?,
        }
    };
}

impl Store {
    pub(crate) async fn listener_summaries(&self, root: &str) -> Result<Vec<ListenerSummary>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // A continued job has a new queue position and keeps its trigger ordinal.
            let rows = sqlx::query(concat!(
                "WITH active_batches AS (
                    SELECT b.source_id, b.run_id,
                           ROW_NUMBER() OVER (
                               PARTITION BY b.source_id
                               ORDER BY CASE j.status WHEN 'running' THEN 0 ELSE 1 END,
                                        COALESCE(q.position, b.ordinal), b.ordinal
                           ) AS active_rank,
                           COUNT(*) OVER (PARTITION BY b.source_id) - 1 AS backlog
                    FROM jobs j JOIN listener_batches b ON b.run_id = j.id
                    LEFT JOIN queue_entries q ON q.job_id = j.id
                    WHERE j.root_key = $1 AND j.status IN ('queued', 'running')
                 ), listener_sources AS (
                    SELECT id AS source_id FROM sources WHERE root_key = $1
                    UNION
                    SELECT b.source_id FROM listener_batches b JOIN jobs j ON j.id = b.run_id
                    WHERE j.root_key = $1
                 ), heads AS (
                    SELECT ls.source_id, s.config AS source_config, i.incident_id, i.message,
                           a.run_id AS current_id, COALESCE(a.backlog, 0) AS backlog,
                           (
                               SELECT recent.run_id FROM listener_batches recent
                               WHERE recent.source_id = ls.source_id
                                 AND (SELECT j.root_key FROM jobs j WHERE j.id = recent.run_id) = $1
                               ORDER BY recent.ordinal DESC LIMIT 1
                           ) AS latest_id
                    FROM listener_sources ls
                    LEFT JOIN sources s ON s.id = ls.source_id AND s.root_key = $1
                    LEFT JOIN listener_incidents i ON i.source_id = s.id
                    LEFT JOIN active_batches a ON a.source_id = ls.source_id AND a.active_rank = 1
                 )
                 SELECT h.*, ",
                batch_columns!(),
                " FROM heads h
                  LEFT JOIN listener_batches b ON b.run_id IN (h.current_id, h.latest_id)
                  LEFT JOIN jobs j ON j.id = b.run_id
                  ORDER BY h.source_id",
            ))
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            let mut summaries: Vec<ListenerSummary> = Vec::new();
            for row in &rows {
                let source_id: &str = row.try_get("source_id")?;
                if summaries
                    .last()
                    .is_none_or(|summary| summary.source_id != source_id)
                {
                    let config: Option<&str> = row.try_get("source_config")?;
                    summaries.push(ListenerSummary {
                        source_id: source_id.to_owned(),
                        config: config.map(serde_json::from_str).transpose()?,
                        incident: incident(row.try_get("incident_id")?, row.try_get("message")?),
                        current: None,
                        backlog: row.try_get("backlog")?,
                        latest: None,
                    });
                }
                if let Some(id) = row.try_get::<Option<&str>, _>("id")? {
                    let summary = summaries.last_mut().expect("summary for this row");
                    let is_latest = row.try_get::<Option<&str>, _>("latest_id")? == Some(id);
                    let is_current = row.try_get::<Option<&str>, _>("current_id")? == Some(id);
                    let batch = decode_batch!(row);
                    if is_latest {
                        summary.latest = Some(batch.clone());
                    }
                    if is_current {
                        summary.current = Some(batch);
                    }
                }
            }
            Ok(summaries)
        })
    }

    pub(crate) async fn listener_batches(
        &self,
        root: &str,
        source: &str,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ListenerBatch>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Use the source's ordinal index to page before reading job details.
            let rows = sqlx::query(concat!(
                "WITH page AS (
                    SELECT run_id, scan_id, input_count, ordinal FROM listener_batches
                    WHERE source_id = $1
                      AND (SELECT j.root_key FROM jobs j WHERE j.id = listener_batches.run_id) = $2
                    ORDER BY ordinal DESC LIMIT $3 OFFSET $4
                 )
                 SELECT ",
                batch_columns!(),
                " FROM page b JOIN jobs j ON j.id = b.run_id ORDER BY b.ordinal DESC",
            ))
            .bind(source)
            .bind(root)
            .bind(i64::from(limit))
            .bind(i64::from(offset))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.iter().map(|row| Ok(decode_batch!(row))).collect()
        })
    }

    pub(crate) async fn listener_health_sources(
        &self,
        root: &str,
    ) -> Result<Vec<(Source, Option<ListenerIncident>)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT s.id, s.config, s.revision, i.incident_id, i.message
                 FROM sources s LEFT JOIN listener_incidents i ON i.source_id = s.id
                 WHERE s.root_key = $1",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        Source {
                            id: row.try_get("id")?,
                            config: serde_json::from_str(row.try_get("config")?)?,
                            root_key: root.to_owned(),
                            revision: row.try_get("revision")?,
                        },
                        incident(row.try_get("incident_id")?, row.try_get("message")?),
                    ))
                })
                .collect()
        })
    }

    pub(crate) async fn sync_listener_incident(
        &self,
        source: &Source,
        previous: Option<&ListenerIncident>,
        failure: Option<&str>,
    ) -> Result<()> {
        // Ordinary polling only reads. Keep the first message and ID for
        // the duration of the outage, including across server restarts.
        if previous.is_some() == failure.is_some() {
            return Ok(());
        }
        let select = match &self.pool {
            Pool::Sqlite(_) => {
                "SELECT revision FROM sources WHERE id = $1 AND root_key = $2 AND revision = $3"
            }
            Pool::Postgres(_) => {
                "SELECT revision FROM sources WHERE id = $1 AND root_key = $2 AND revision = $3 FOR UPDATE"
            }
        };
        begin_write!(&self.pool, pool, tx, {
            let revision: Option<i64> = sqlx::query_scalar(select)
                .bind(&source.id)
                .bind(&source.root_key)
                .bind(source.revision)
                .fetch_optional(&mut *tx)
                .await?;
            // A path check begun before a config update must not publish a
            // result for the newer subscription.
            if revision.is_some() {
                if let Some(message) = failure {
                    sqlx::query(
                        "INSERT INTO listener_incidents (source_id, incident_id, message)
                         VALUES ($1, $2, $3) ON CONFLICT (source_id) DO NOTHING",
                    )
                    .bind(&source.id)
                    .bind(Uuid::new_v4().to_string())
                    .bind(message)
                    .execute(&mut *tx)
                    .await?;
                } else if let Some(previous) = previous {
                    sqlx::query(
                        "DELETE FROM listener_incidents WHERE source_id = $1 AND incident_id = $2",
                    )
                    .bind(&source.id)
                    .bind(&previous.id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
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
        domain::jobs::{JobKind, JobStatus},
    };

    #[tokio::test]
    async fn listener_history_pages_and_current_survive_source_deletion() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "inbox".into(),
            config: SourceConfig {
                directory: "inbox".into(),
                ..SourceConfig::default()
            },
            root_key: "test-root".into(),
            revision: 1,
        };
        assert!(store.create_folder_automation(&source).await?);
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        let mut tx = pool.begin().await?;
        // Opposing ID and creation order ensure listeners use trigger order.
        for (ordinal, id, status) in [
            (1_i64, "z-queued", JobStatus::Queued),
            (2, "y-first-running", JobStatus::Running),
            (3, "x-second-running", JobStatus::Running),
            (4, "w-finished", JobStatus::Completed),
        ] {
            let mut job = queued(JobKind::Workflow, source.config.directory.clone())?;
            job.id = id.into();
            job.created_at = 10 - ordinal;
            job.status = status;
            insert_job_record!(&mut *tx, &job, Some(source.root_key.as_str()));
            sqlx::query("INSERT INTO queue_entries (job_id, position) VALUES ($1, $2)")
                .bind(id)
                .bind(ordinal + 10)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO listener_batches (run_id, source_id, scan_id, input_count, ordinal)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id)
            .bind(&source.id)
            .bind((ordinal != 4).then(|| format!("scan-{ordinal}")))
            .bind(15_i64)
            .bind(ordinal)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE jobs SET ended_at = 5000, updated = 12, unchanged = 3 WHERE id = 'w-finished'",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let manual = queued(JobKind::Scan, source.config.directory.clone())?;
        store.create_scoped(&manual, &source.root_key).await?;
        let ordinary_page = store.list_job_page(0, 1).await?;
        assert_eq!(ordinary_page[0].id, manual.id);
        assert!(store.list_job_page(1, 1).await?.is_empty());

        let summary = store.listener_summaries(&source.root_key).await?.remove(0);
        assert_eq!(summary.backlog, 2);
        assert_eq!(summary.current.unwrap().job.id, "y-first-running");
        let latest = summary.latest.unwrap();
        assert_eq!(latest.job.id, "w-finished");
        assert_eq!((latest.job.updated, latest.job.unchanged), (12, 3));
        assert_eq!((latest.ended_at, latest.input_count), (Some(5000), 15));
        assert_eq!(latest.scan_id, None);
        assert_eq!(
            store
                .listener_batches(&source.root_key, &source.id, 1, 2)
                .await?
                .into_iter()
                .map(|batch| batch.job.id)
                .collect::<Vec<_>>(),
            ["x-second-running", "y-first-running"],
        );
        assert!(
            store
                .listener_batches("other-root", &source.id, 0, 10)
                .await?
                .is_empty()
        );

        store
            .set_status("y-first-running", JobStatus::Completed, None)
            .await?;
        sqlx::query("UPDATE jobs SET status = 'queued' WHERE id = 'x-second-running'")
            .execute(pool)
            .await?;
        let waiting = store.listener_summaries(&source.root_key).await?.remove(0);
        assert_eq!(waiting.current.unwrap().job.id, "z-queued");
        sqlx::query("UPDATE queue_entries SET position = 20 WHERE job_id = 'z-queued'")
            .execute(pool)
            .await?;
        assert!(store.delete_source(&source).await?.is_some());
        let deleted = store.listener_summaries(&source.root_key).await?.remove(0);
        assert!(deleted.config.is_none());
        assert_eq!(deleted.current.unwrap().job.id, "x-second-running");
        assert_eq!(deleted.backlog, 1);
        assert_eq!(
            store
                .listener_batches(&source.root_key, &source.id, 0, 10)
                .await?
                .len(),
            4
        );

        assert_eq!(store.prune_job_history(5001, 10).await?, 1);
        let page = store
            .listener_batches(&source.root_key, &source.id, 0, 10)
            .await?;
        assert_eq!(page.len(), 3);
        assert_eq!(page[0].scan_id.as_deref(), Some("scan-3"));
        Ok(())
    }
}
