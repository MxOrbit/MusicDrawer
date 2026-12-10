mod migrate;
mod postgres;
mod sqlite;

use anyhow::{Result, bail, ensure};
use serde::de::DeserializeOwned;
use sqlx::{ColumnIndex, Decode, PgPool, Row, SqlitePool, Type};
use std::collections::BTreeMap;

use crate::domain::jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus};

pub use managed_links::ManagedLink;
pub(crate) use statistics::RequestOutcome;
pub use statistics::Stage;

#[derive(Clone)]
pub struct Store {
    pool: Pool,
}

#[derive(Clone)]
enum Pool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

// Compile shared queries against both typed drivers. PostgreSQL needs startup
// options that SQLx's Any driver cannot carry.
macro_rules! with_pool {
    ($pool:expr, $connection:ident, $body:block) => {
        match $pool {
            Pool::Sqlite($connection) => $body,
            Pool::Postgres($connection) => $body,
        }
    };
}

macro_rules! delete_deferred {
    ($conn:expr, $job:expr, $path:expr) => {{
        sqlx::query("DELETE FROM job_deferred_files WHERE job_id = $1 AND path = $2")
            .bind($job)
            .bind($path)
            .execute($conn)
            .await?;
    }};
}

macro_rules! delete_job_deferrals {
    ($conn:expr, $job:expr) => {{
        sqlx::query("DELETE FROM job_deferred_files WHERE job_id = $1")
            .bind($job)
            .execute($conn)
            .await?;
    }};
}

macro_rules! write_item {
    ($conn:expr, $id:expr, $item:expr) => {{
        let item = $item;
            sqlx::query(
                "INSERT INTO job_items (job_id, path, actual_path, status, reason, missing, media, links, updated_fields)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (job_id, path) DO UPDATE SET actual_path = excluded.actual_path,
                   status = excluded.status, reason = excluded.reason, missing = excluded.missing,
                   media = excluded.media, links = excluded.links, updated_fields = excluded.updated_fields",
            )
            .bind($id)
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
            .bind(serde_json::to_string(&item.links)?)
            .bind(serde_json::to_string(&item.updated_fields)?)
            .execute($conn)
            .await?;
        delete_deferred!($conn, $id, &item.path);
    }};
}

macro_rules! insert_job {
    ($conn:expr, $job:expr, $root_key:expr) => {{
        let job = $job;
        sqlx::query(
            "INSERT INTO jobs (
                id, kind, directory, options, created_at, status, reason, root_key,
                tagging, selection, archive, origin, group_albums, archive_albums, duplicates
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(&job.id)
        .bind(match job.kind {
            JobKind::Scan => "scan",
            JobKind::Rename => "rename",
            JobKind::Tag => "tag",
            JobKind::ArchiveTracks => "archive_tracks",
            JobKind::GroupAlbums => "group_albums",
            JobKind::ArchiveAlbums => "archive_albums",
            JobKind::FindDuplicates => "find_duplicates",
            JobKind::Refine => "refine",
        })
        .bind(&job.directory)
        .bind(serde_json::to_string(&job.options)?)
        .bind(job.created_at)
        .bind(status_name(job.status))
        .bind(job.reason.as_deref())
        .bind($root_key)
        .bind(serde_json::to_string(&job.tagging)?)
        .bind(
            job.selection
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(
            job.archive
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(job.origin.as_ref().map(serde_json::to_string).transpose()?)
        .bind(
            job.group_albums
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(
            job.archive_albums
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(
            job.duplicates
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .execute($conn)
        .await?;
    }};
}

macro_rules! delete_intent {
    ($conn:expr, $id:expr, $path:expr) => {{
        sqlx::query("DELETE FROM file_intents WHERE job_id = $1 AND path = $2")
            .bind($id)
            .bind($path)
            .execute($conn)
            .await?;
    }};
}

mod album_directories;
mod archive_albums;
mod duplicates;
mod managed_links;
mod queue;
mod refinement;
mod sources;
mod statistics;

impl Store {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = match url.split_once(':').map(|(scheme, _)| scheme) {
            Some("sqlite") => Pool::Sqlite(sqlite::connect(url).await?),
            Some("postgres" | "postgresql") => Pool::Postgres(postgres::connect(url).await?),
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
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let key: Option<Option<String>> =
                sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(key.flatten())
        })
    }

    async fn insert_job(&self, job: &Job, root_key: Option<&str>) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            insert_job!(&mut *tx, job, root_key);
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn list(&self) -> Result<Vec<Job>> {
        self.read_jobs(
            "SELECT id, kind, directory, options, tagging, archive, origin, group_albums, archive_albums, duplicates,
                    CAST(NULL AS TEXT) AS selection,
                    created_at, status, reason, updated, unchanged, skipped, failed, missing_tags
             FROM jobs WHERE status IN ('queued', 'running') OR id IN (
                SELECT id FROM jobs WHERE status NOT IN ('queued', 'running')
                ORDER BY created_at DESC, id DESC LIMIT 100
             ) ORDER BY created_at DESC, id DESC",
        )
        .await
    }

    async fn read_jobs(&self, query: &'static str) -> Result<Vec<Job>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(query).fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter().map(decode_job).collect()
        })
    }

    pub async fn get(&self, id: &str) -> Result<Option<Job>> {
        self.read_job("SELECT * FROM jobs WHERE id = $1", id).await
    }

    /// Read the public job state without fetching the persisted selection.
    pub async fn snapshot(&self, id: &str) -> Result<Option<Job>> {
        self.read_job(
            "SELECT id, kind, directory, options, tagging, archive, origin, group_albums, archive_albums, duplicates,
                    CAST(NULL AS TEXT) AS selection,
                    created_at, status, reason, updated, unchanged, skipped, failed, missing_tags
             FROM jobs WHERE id = $1",
            id,
        )
        .await
    }

    async fn read_job(&self, query: &'static str, id: &str) -> Result<Option<Job>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(query).bind(id).fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            row.as_ref().map(decode_job).transpose()
        })
    }

    pub async fn set_status(
        &self,
        id: &str,
        status: JobStatus,
        reason: Option<&str>,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Decide completion and cancellation under the same row lock used by
            // request_cancel. Retrying a runner must not revive a terminal job.
            let effective: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET
                    status = CASE
                        WHEN status NOT IN ('queued', 'running') THEN status
                        WHEN cancel_requested = 1 AND $2 IN ('completed', 'failed') THEN 'cancelled'
                        ELSE $2
                    END,
                    reason = CASE
                        WHEN status NOT IN ('queued', 'running') THEN reason
                        WHEN cancel_requested = 1 AND $2 IN ('completed', 'failed') THEN NULL
                        ELSE $3
                    END,
                    cancel_requested = CASE
                        WHEN status IN ('queued', 'running') AND $2 = 'cancelled' THEN 1
                        ELSE cancel_requested
                    END
                 WHERE id = $1 RETURNING status",
            )
            .bind(id)
            .bind(status_name(status))
            .bind(reason)
            .fetch_optional(&mut *tx)
            .await?;
            ensure!(effective.is_some(), "job {id} does not exist");
            match effective.as_deref() {
                Some("running") => statistics::start_job_statistics!(
                    &mut *tx,
                    id,
                    jiff::Timestamp::now().as_millisecond()
                ),
                Some("completed" | "cancelled" | "failed") => statistics::finalize_job_statistics!(
                    &mut *tx,
                    id,
                    jiff::Timestamp::now().as_millisecond()
                ),
                _ => {}
            }
            if effective.as_deref() == Some("cancelled") {
                delete_job_deferrals!(&mut *tx, id);
            }
            if status == JobStatus::Completed && effective.as_deref() == Some("completed") {
                // Only discard an edit once its original path has a durable result
                // and no checkpoint still needs reconciliation.
                sqlx::query(
                    "DELETE FROM refinement_inputs WHERE job_id = $1
                     AND EXISTS (
                         SELECT 1 FROM job_items i WHERE i.job_id = $1 AND i.path = refinement_inputs.path
                     ) AND NOT EXISTS (
                         SELECT 1 FROM file_intents f WHERE f.job_id = $1 AND f.path = refinement_inputs.path
                     )",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn put_item(&self, id: &str, item: &JobItem) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            write_item!(&mut *tx, id, item);
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn items(
        &self,
        id: &str,
        offset: u32,
        limit: u32,
        reason: Option<&str>,
    ) -> Result<Vec<JobItem>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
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
        })
    }

    pub async fn search_items(
        &self,
        id: &str,
        offset: u32,
        limit: u32,
        reason: Option<&str>,
        search: &str,
    ) -> Result<Vec<JobItem>> {
        let search = search.trim();
        if search.is_empty() {
            return self.items(id, offset, limit, reason).await;
        }

        let pattern = format!(
            "%{}%",
            search
                .replace('!', "!!")
                .replace('%', "!%")
                .replace('_', "!_")
        );
        macro_rules! search_sql {
            ($media:literal) => {
                concat!("SELECT * FROM job_items WHERE job_id = $1 AND (reason = $4 OR CAST($4 AS TEXT) IS NULL) AND (",
                    "lower(path) LIKE lower($5) ESCAPE '!' OR lower(actual_path) LIKE lower($5) ESCAPE '!' OR ",
                    "lower(", $media, " ->> 'title') LIKE lower($5) ESCAPE '!' OR ",
                    "lower(", $media, " ->> 'artist') LIKE lower($5) ESCAPE '!' OR ",
                    "lower(", $media, " ->> 'album') LIKE lower($5) ESCAPE '!') ORDER BY path LIMIT $2 OFFSET $3")
            };
        }
        let sql = match &self.pool {
            Pool::Sqlite(_) => search_sql!("media"),
            Pool::Postgres(_) => search_sql!("CAST(media AS json)"),
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(sql)
                .bind(id)
                .bind(i64::from(limit))
                .bind(i64::from(offset))
                .bind(reason)
                .bind(pattern)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            rows.iter().map(decode_item).collect()
        })
    }

    pub async fn has_item(&self, id: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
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
        })
    }

    pub async fn reason_counts(&self, id: &str) -> Result<BTreeMap<String, i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let counts: Vec<(String, i64)> = sqlx::query_as(
                "SELECT reason, COUNT(*) FROM job_items
                 WHERE job_id = $1 AND reason IS NOT NULL GROUP BY reason",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(counts.into_iter().collect())
        })
    }

    pub async fn save_intent(&self, id: &str, path: &str, payload: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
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
        })
    }

    pub async fn file_intent(&self, id: &str, path: &str) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload = sqlx::query_scalar(
                "SELECT payload FROM file_intents WHERE job_id = $1 AND path = $2",
            )
            .bind(id)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(payload)
        })
    }

    /// Remove only a checkpoint that the caller has verified can be abandoned.
    pub async fn clear_intent(&self, id: &str, path: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            delete_intent!(&mut *tx, id, path);
            tx.commit().await?;
            Ok(())
        })
    }

    /// Read at most one intent, starting strictly after the optional path cursor.
    pub async fn next_intent(
        &self,
        id: &str,
        after: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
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
        })
    }

    pub async fn complete_intent(&self, id: &str, item: &JobItem) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            write_item!(&mut *tx, id, item);
            delete_intent!(&mut *tx, id, &item.path);
            tx.commit().await?;
            Ok(())
        })
    }
}

fn status_name(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

fn enum_value<T: DeserializeOwned>(value: &str) -> Result<T> {
    use serde::de::value::{Error, StrDeserializer};
    Ok(T::deserialize(StrDeserializer::<Error>::new(value))?)
}

fn decode_job<R: Row>(row: &R) -> Result<Job>
where
    for<'r> &'r str: ColumnIndex<R> + Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<&'r str>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
{
    let tagging: Option<&str> = row.try_get("tagging")?;
    let selection: Option<&str> = row.try_get("selection")?;
    let archive: Option<&str> = row.try_get("archive")?;
    let origin: Option<&str> = row.try_get("origin")?;
    let group_albums: Option<&str> = row.try_get("group_albums")?;
    let archive_albums: Option<&str> = row.try_get("archive_albums")?;
    let duplicates: Option<&str> = row.try_get("duplicates")?;
    Ok(Job {
        id: row.try_get("id")?,
        kind: enum_value(row.try_get("kind")?)?,
        directory: row.try_get("directory")?,
        options: serde_json::from_str(row.try_get("options")?)?,
        tagging: tagging
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default(),
        selection: selection.map(serde_json::from_str).transpose()?,
        archive: archive.map(serde_json::from_str).transpose()?,
        origin: origin.map(serde_json::from_str).transpose()?,
        group_albums: group_albums.map(serde_json::from_str).transpose()?,
        archive_albums: archive_albums.map(serde_json::from_str).transpose()?,
        duplicates: duplicates.map(serde_json::from_str).transpose()?,
        created_at: row.try_get("created_at")?,
        status: enum_value(row.try_get("status")?)?,
        reason: row.try_get("reason")?,
        updated: row.try_get("updated")?,
        unchanged: row.try_get("unchanged")?,
        skipped: row.try_get("skipped")?,
        failed: row.try_get("failed")?,
        missing_tags: row.try_get("missing_tags")?,
    })
}

fn decode_item<R: Row>(row: &R) -> Result<JobItem>
where
    for<'r> &'r str: ColumnIndex<R> + Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<&'r str>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
{
    let media: Option<&str> = row.try_get("media")?;
    Ok(JobItem {
        path: row.try_get("path")?,
        actual_path: row.try_get("actual_path")?,
        status: enum_value(row.try_get("status")?)?,
        reason: row.try_get("reason")?,
        missing: serde_json::from_str(row.try_get("missing")?)?,
        updated_fields: serde_json::from_str(row.try_get("updated_fields")?)?,
        media: media.map(serde_json::from_str).transpose()?,
        links: serde_json::from_str(row.try_get("links")?)?,
    })
}
