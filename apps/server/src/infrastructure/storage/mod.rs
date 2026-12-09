mod migrate;
mod postgres;
mod sqlite;

use anyhow::{Result, bail, ensure};
use serde::de::DeserializeOwned;
use sqlx::{Any, AnyPool, Row, Transaction, any::AnyRow};

use crate::domain::jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus};

#[derive(Clone)]
pub struct Store {
    pool: AnyPool,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self> {
        sqlx::any::install_default_drivers();
        let pool = match url.split_once(':').map(|(scheme, _)| scheme) {
            Some("sqlite") => sqlite::connect(url).await?,
            Some("postgres" | "postgresql") => postgres::connect(url).await?,
            _ => bail!("expected a SQLite or PostgreSQL database URL"),
        };
        Ok(Self { pool })
    }

    pub async fn create(&self, job: &Job) -> Result<()> {
        self.insert_job(job, None).await
    }

    pub async fn create_scoped(&self, job: &Job, root_key: &str) -> Result<()> {
        self.insert_job(job, Some(root_key)).await
    }

    pub async fn root_key(&self, id: &str) -> Result<Option<String>> {
        let mut tx = self.pool.begin().await?;
        let key: Option<Option<String>> =
            sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(key.flatten())
    }

    async fn insert_job(&self, job: &Job, root_key: Option<&str>) -> Result<()> {
        let tagging = serde_json::to_string(&job.tagging)?;
        let selection = job
            .selection
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, reason, root_key, tagging, selection)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&job.id)
        .bind(match job.kind {
            JobKind::Scan => "scan",
            JobKind::Rename => "rename",
            JobKind::Tag => "tag",
        })
        .bind(&job.directory)
        .bind(serde_json::to_string(&job.options)?)
        .bind(job.created_at)
        .bind(status_name(job.status))
        .bind(job.reason.as_deref())
        .bind(root_key)
        .bind(tagging)
        .bind(selection)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<Job>> {
        self.read_jobs(
            "SELECT id, kind, directory, options, tagging, CAST(NULL AS TEXT) AS selection,
                    created_at, status, reason, updated, unchanged, skipped, failed, missing_tags
             FROM jobs ORDER BY created_at DESC, id DESC LIMIT 100",
        )
        .await
    }

    pub async fn pending(&self) -> Result<Vec<Job>> {
        self.read_jobs(
            "SELECT * FROM jobs WHERE status IN ('queued', 'running') ORDER BY created_at, id",
        )
        .await
    }

    async fn read_jobs(&self, query: &'static str) -> Result<Vec<Job>> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(query).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows.iter().map(decode_job).collect()
    }

    pub async fn get(&self, id: &str) -> Result<Option<Job>> {
        self.read_job("SELECT * FROM jobs WHERE id = $1", id).await
    }

    /// Read the public job state without fetching the persisted selection.
    pub async fn snapshot(&self, id: &str) -> Result<Option<Job>> {
        self.read_job(
            "SELECT id, kind, directory, options, tagging, CAST(NULL AS TEXT) AS selection,
                    created_at, status, reason, updated, unchanged, skipped, failed, missing_tags
             FROM jobs WHERE id = $1",
            id,
        )
        .await
    }

    async fn read_job(&self, query: &'static str, id: &str) -> Result<Option<Job>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(query).bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        row.as_ref().map(decode_job).transpose()
    }

    pub async fn set_status(
        &self,
        id: &str,
        status: JobStatus,
        reason: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query("UPDATE jobs SET status = $2, reason = $3 WHERE id = $1")
            .bind(id)
            .bind(status_name(status))
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        ensure!(result.rows_affected() == 1, "job {id} does not exist");
        tx.commit().await?;
        Ok(())
    }

    pub async fn put_item(&self, id: &str, item: &JobItem) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        write_item(&mut tx, id, item).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn items(
        &self,
        id: &str,
        offset: u32,
        limit: u32,
        reason: Option<&str>,
    ) -> Result<Vec<JobItem>> {
        let mut tx = self.pool.begin().await?;
        let sql = if reason.is_some() {
            "SELECT * FROM job_items WHERE job_id = $1 AND reason = $4 ORDER BY path LIMIT $2 OFFSET $3"
        } else {
            "SELECT * FROM job_items WHERE job_id = $1 ORDER BY path LIMIT $2 OFFSET $3"
        };
        let mut query = sqlx::query(sql)
            .bind(id)
            .bind(i64::from(limit))
            .bind(i64::from(offset));
        if let Some(reason) = reason {
            query = query.bind(reason);
        }
        let rows = query.fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows.iter().map(decode_item).collect()
    }

    pub async fn has_item(&self, id: &str, path: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            // Separate point lookups let SQLite use both covering indexes.
            "SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2
             UNION ALL SELECT 1 FROM job_items WHERE job_id = $1 AND actual_path = $2 LIMIT 1",
        )
        .bind(id)
        .bind(path)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.is_some())
    }

    pub async fn save_intent(&self, id: &str, path: &str, payload: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO file_intents (job_id, path, payload) VALUES ($1, $2, $3)
             ON CONFLICT (job_id, path) DO UPDATE SET payload = excluded.payload",
        )
        .bind(id)
        .bind(path)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Read at most one intent, starting strictly after the optional path cursor.
    pub async fn next_intent(
        &self,
        id: &str,
        after: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        let mut tx = self.pool.begin().await?;
        let query = if let Some(after) = after {
            sqlx::query_as(
                "SELECT path, payload FROM file_intents WHERE job_id = $1 AND path > $2
                 ORDER BY path LIMIT 1",
            )
            .bind(id)
            .bind(after)
        } else {
            sqlx::query_as(
                "SELECT path, payload FROM file_intents WHERE job_id = $1 ORDER BY path LIMIT 1",
            )
            .bind(id)
        };
        let row = query.fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn complete_intent(&self, id: &str, item: &JobItem) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        write_item(&mut tx, id, item).await?;
        sqlx::query("DELETE FROM file_intents WHERE job_id = $1 AND path = $2")
            .bind(id)
            .bind(&item.path)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn write_item(tx: &mut Transaction<'_, Any>, id: &str, item: &JobItem) -> Result<()> {
    sqlx::query(
        "INSERT INTO job_items (job_id, path, actual_path, status, reason, missing, media)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (job_id, path) DO UPDATE SET actual_path = excluded.actual_path,
           status = excluded.status, reason = excluded.reason, missing = excluded.missing, media = excluded.media",
    )
    .bind(id)
    .bind(&item.path)
    .bind(&item.actual_path)
    .bind(match item.status {
        ItemStatus::Updated => "updated",
        ItemStatus::Unchanged => "unchanged",
        ItemStatus::Skipped => "skipped",
        ItemStatus::Failed => "failed",
    })
    .bind(item.reason.as_deref())
    .bind(serde_json::to_string(&item.missing)?)
    .bind(item.media.as_ref().map(serde_json::to_string).transpose()?)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn status_name(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
    }
}

fn enum_value<T: DeserializeOwned>(row: &AnyRow, column: &str) -> Result<T> {
    Ok(T::deserialize(serde::de::value::StrDeserializer::<
        serde::de::value::Error,
    >::new(row.try_get(column)?))?)
}

fn decode_job(row: &AnyRow) -> Result<Job> {
    let tagging: Option<&str> = row.try_get("tagging")?;
    let selection: Option<&str> = row.try_get("selection")?;
    Ok(Job {
        id: row.try_get("id")?,
        kind: enum_value(row, "kind")?,
        directory: row.try_get("directory")?,
        options: serde_json::from_str(row.try_get("options")?)?,
        tagging: tagging
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default(),
        selection: selection.map(serde_json::from_str).transpose()?,
        created_at: row.try_get("created_at")?,
        status: enum_value(row, "status")?,
        reason: row.try_get("reason")?,
        updated: row.try_get("updated")?,
        unchanged: row.try_get("unchanged")?,
        skipped: row.try_get("skipped")?,
        failed: row.try_get("failed")?,
        missing_tags: row.try_get("missing_tags")?,
    })
}

fn decode_item(row: &AnyRow) -> Result<JobItem> {
    let media: Option<&str> = row.try_get("media")?;
    Ok(JobItem {
        path: row.try_get("path")?,
        actual_path: row.try_get("actual_path")?,
        status: enum_value(row, "status")?,
        reason: row.try_get("reason")?,
        missing: serde_json::from_str(row.try_get("missing")?)?,
        media: media.map(serde_json::from_str).transpose()?,
    })
}
