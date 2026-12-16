mod postgres;
mod schema;
mod sqlite;

use anyhow::{Result, bail, ensure};
use serde::de::DeserializeOwned;
use sqlx::{ColumnIndex, Decode, PgPool, Row, SqlitePool, Type};
use std::collections::BTreeMap;

use crate::domain::{
    diagnostics::{FileError, JobFileDetails},
    jobs::{
        ItemStatus, Job, JobItem, JobKind, JobStatus, JobTrigger, PreferenceUpdate, WatchBatch,
    },
};

pub use admission::AdmissionEntry;
pub use album_directories::AlbumDirectory;
pub use archive_outputs::ArchiveOutputRecord;
pub use archive_scope::ArchiveScopeTarget;
pub use inventory::InventorySelectionChanged;
pub use managed_links::ManagedLink;
pub use source_cache::{SourceCacheEntry, SourceCacheKind};
pub use source_links::SourceAlbumCandidate;
pub(crate) use statistics::RequestOutcome;
pub use statistics::Stage;
pub use task_rules::{RuleConflict, RuleInUse};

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

macro_rules! write_job_failure {
    ($conn:expr, $job:expr, $failure:expr) => {{
        sqlx::query(
            "INSERT INTO job_failures (job_id, failure) VALUES ($1, $2)
             ON CONFLICT (job_id) DO UPDATE SET failure = excluded.failure
             WHERE job_failures.failure IS DISTINCT FROM excluded.failure",
        )
        .bind($job)
        .bind(serde_json::to_string($failure)?)
        .execute($conn)
        .await?
    }};
}

macro_rules! clear_job_failure {
    ($conn:expr, $job:expr) => {{
        sqlx::query("DELETE FROM job_failures WHERE job_id = $1")
            .bind($job)
            .execute($conn)
            .await?;
    }};
}

macro_rules! begin_write {
    ($pool:expr, $connection:ident, $tx:ident, $body:block) => {{
        let begin = if matches!($pool, Pool::Postgres(_)) {
            $crate::infrastructure::storage::postgres::WRITE_BEGIN
        } else {
            $crate::infrastructure::storage::sqlite::WRITE_BEGIN
        };
        with_pool!($pool, $connection, {
            let mut $tx = $connection.begin_with(begin).await?;
            $body
        })
    }};
}

macro_rules! lock_inventory_root {
    ($tx:ident, $is_postgres:ident, $root:expr) => {
        if $is_postgres {
            sqlx::query($crate::infrastructure::storage::postgres::LOCK_SOURCE_ROOT)
                .bind($root)
                .execute(&mut *$tx)
                .await?;
        }
    };
}

macro_rules! with_inventory_write {
    ($pool:expr, $tx:ident, $is_postgres:ident, $root:expr, $body:block) => {{
        let $is_postgres = matches!($pool, Pool::Postgres(_));
        let begin = if $is_postgres {
            super::postgres::WRITE_BEGIN
        } else {
            super::sqlite::WRITE_BEGIN
        };
        with_pool!($pool, pool, {
            let mut $tx = pool.begin_with(begin).await?;
            lock_inventory_root!($tx, $is_postgres, $root);
            $body
        })
    }};
}

macro_rules! insert_inventory_input {
    ($conn:expr, $id:expr, $input:expr) => {{
        let input = $input;
        sqlx::query(
            "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind($id)
        .bind(&input.file.id)
        .bind(&input.path)
        .bind(input.file.revision)
        .bind(&input.file.identity)
        .bind(&input.file.version)
        .execute($conn)
        .await?;
    }};
}

macro_rules! write_file_item {
    ($conn:expr, $id:expr, $item:expr, $file_id:expr, $replaced_file_id:expr, $change:expr) => {{
        let item = $item;
        let file_id: Option<&str> = $file_id;
        let replaced_file_id: Option<&str> = $replaced_file_id;
        let change: Option<$crate::domain::inventory::InventoryChange> = $change;
        Box::pin($crate::infrastructure::storage::write_file_result(
            $conn,
            $id,
            item,
            file_id,
            replaced_file_id,
            change,
        ))
        .await?;
        delete_deferred!($conn, $id, &item.path);
    }};
}

macro_rules! write_item {
    ($conn:expr, $id:expr, $item:expr) => {
        write_file_item!($conn, $id, $item, None, None, None)
    };
}

macro_rules! lock_queue {
    ($conn:expr) => {{
        sqlx::query("UPDATE queue_clock SET last_position = last_position WHERE singleton = 1")
            .execute($conn)
            .await?;
    }};
}

macro_rules! pending_publication {
    () => {
        "(EXISTS (SELECT 1 FROM file_intents WHERE job_id = $1
                    AND (inventory_source IS NOT NULL OR inventory_target IS NOT NULL))
          OR EXISTS (SELECT 1 FROM archive_disposition_work WHERE job_id = $1 AND recovering)
          OR EXISTS (SELECT 1 FROM duplicate_groups WHERE job_id = $1 AND action IS NOT NULL))"
    };
}

macro_rules! next_queue_position {
    ($conn:expr) => {{
        let position: i64 = sqlx::query_scalar(
            "UPDATE queue_clock SET last_position = last_position + 1
             WHERE singleton = 1 RETURNING last_position",
        )
        .fetch_one($conn)
        .await?;
        position
    }};
}

macro_rules! close_merge_barriers {
    ($conn:expr, $root:expr, $scope:expr) => {{
        Box::pin($crate::infrastructure::storage::admission::close_merges(
            $conn,
            $root,
            $crate::infrastructure::storage::admission::Barrier::Known($scope),
        ))
        .await?;
    }};
    ($conn:expr, $root:expr, $job:expr, $paths:expr, $relocated:expr) => {{
        Box::pin($crate::infrastructure::storage::admission::close_merges(
            $conn,
            $root,
            $crate::infrastructure::storage::admission::Barrier::Job($job, $paths, $relocated),
        ))
        .await?;
    }};
}

macro_rules! insert_job {
    ($conn:expr, $job:expr, $root_key:expr) => {{
        let job = $job;
        anyhow::ensure!(
            job.kind != $crate::domain::jobs::JobKind::LibraryDelete,
            "library deletion requires a confirmed cleanup plan"
        );
        let root: Option<&str> = $root_key;
        insert_job_unchecked_barrier!($conn, job, root);
        if let Some(root) = root {
            let paths = job.selection.as_ref().map(|selection| match selection {
                $crate::domain::jobs::TagSelection::Paths { paths } => paths.as_slice(),
            });
            close_merge_barriers!($conn, root, job, paths, Vec::new());
        }
    }};
}

macro_rules! insert_job_unchecked_barrier {
    ($conn:expr, $job:expr, $root_key:expr) => {{
        let job = $job;
        let position = next_queue_position!($conn);
        insert_job_record!($conn, job, $root_key);
        sqlx::query(
            "INSERT INTO queue_entries (job_id, position, trigger_count) VALUES ($1, $2, $3)",
        )
        .bind(&job.id)
        .bind(position)
        .bind(job.trigger_count)
        .execute($conn)
        .await?;
    }};
}

macro_rules! insert_job_record {
    ($conn:expr, $job:expr, $root_key:expr) => {{
        let job = $job;
        sqlx::query(
            "INSERT INTO jobs (
                id, kind, directory, archive_music, created_at, status, reason, root_key,
                tagging, selection, origin, duplicates,
                trigger, watch_batch_id, watch_first_event_at, watch_last_event_at, watch_file_count,
                selected_count, cleanup_scan
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                       $16, $17, $18, $19)",
        )
        .bind(&job.id)
        .bind($crate::infrastructure::storage::kind_name(job.kind))
        .bind(&job.directory)
        .bind($crate::infrastructure::storage::encode_archive_music(job)?)
        .bind(job.created_at)
        .bind($crate::infrastructure::storage::status_name(job.status))
        .bind(job.reason.as_deref())
        .bind($root_key)
        .bind(serde_json::to_string(&job.tagging)?)
        .bind(
            job.selection
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(job.origin.as_ref().map(serde_json::to_string).transpose()?)
        .bind(
            job.duplicates
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind($crate::infrastructure::storage::trigger_name(job.trigger))
        .bind(
            job.origin
                .as_ref()
                .and_then(|origin| origin.batch_id.as_deref()),
        )
        .bind(job.watch_batch.map(|batch| batch.first_event_at))
        .bind(job.watch_batch.map(|batch| batch.last_event_at))
        .bind(job.watch_batch.map_or(0, |batch| batch.file_count))
        .bind(if job.kind == $crate::domain::jobs::JobKind::LibraryDelete {
            job.selected_count
        } else {
            job.selection.as_ref().map(|selection| match selection {
                $crate::domain::jobs::TagSelection::Paths { paths } => paths.len() as i64,
            })
        })
        .bind($crate::infrastructure::storage::encode_cleanup_scan(job)?)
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

mod admission;
mod admission_deletions;
mod album_directories;
mod album_work;
mod archive_disposition;
mod archive_outputs;
mod archive_scope;
mod cleanup;
mod duplicates;
pub(crate) mod inventory;
mod managed_links;
mod preferences;
mod queue;
mod recovery;
mod refinement;
mod sidecars;
mod source_cache;
mod source_links;
mod sources;
mod statistics;
mod task_rules;
mod timeouts;
mod workflows;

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
        self.insert_job(job, None, PreferenceUpdate::default())
            .await
    }

    pub async fn create_scoped(&self, job: &Job, root_key: &str) -> Result<()> {
        self.create_scoped_with_preferences(job, root_key, PreferenceUpdate::default())
            .await
    }

    pub(crate) async fn create_scoped_with_preferences(
        &self,
        job: &Job,
        root_key: &str,
        preferences: PreferenceUpdate,
    ) -> Result<()> {
        self.insert_job(job, Some(root_key), preferences).await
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

    async fn insert_job(
        &self,
        job: &Job,
        root_key: Option<&str>,
        preferences: PreferenceUpdate,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            insert_job!(&mut *tx, job, root_key);
            preferences::update!(&mut *tx, job, preferences);
            tx.commit().await?;
            Ok(())
        })
    }

    /// Page active jobs first, then terminal history, with newest jobs first within each group.
    pub async fn list_job_page(&self, offset: u32, limit: u32) -> Result<Vec<Job>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT id, kind, directory, archive_music, cleanup_scan, tagging, origin,
                        duplicates, CAST(NULL AS TEXT) AS selection, selected_count, created_at, status, reason,
                        updated, unchanged, skipped, failed, missing_tags, trigger, watch_first_event_at,
                        watch_last_event_at, watch_file_count, revision, inputs_sealed,
                        (SELECT trigger_count FROM queue_entries WHERE job_id = jobs.id) AS trigger_count,
                        (SELECT failure FROM job_failures WHERE job_id = jobs.id) AS failure
                 FROM jobs WHERE NOT EXISTS (SELECT 1 FROM workflow_steps s WHERE s.step_id = jobs.id)
                 ORDER BY CASE WHEN status IN ('waiting_for_writes', 'queued', 'running') THEN 0 ELSE 1 END,
                                    created_at DESC, id DESC
                 LIMIT $1 OFFSET $2",
            ).bind(i64::from(limit)).bind(i64::from(offset)).fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter().map(decode_job).collect()
        })
    }

    pub async fn get(&self, id: &str) -> Result<Option<Job>> {
        self.read_job(
            "SELECT *, (SELECT trigger_count FROM queue_entries WHERE job_id = jobs.id) AS trigger_count,
                    (SELECT failure FROM job_failures WHERE job_id = jobs.id) AS failure
             FROM jobs WHERE id = $1",
            id,
        )
        .await
    }

    /// Read the public job state without fetching the persisted selection.
    pub async fn snapshot(&self, id: &str) -> Result<Option<Job>> {
        self.read_job(
            "SELECT id, kind, directory, archive_music, cleanup_scan, tagging, origin, duplicates,
                    CAST(NULL AS TEXT) AS selection, selected_count,
                    created_at, status, reason, updated, unchanged, skipped, failed, missing_tags,
                    trigger, watch_first_event_at, watch_last_event_at, watch_file_count,
                    revision, inputs_sealed,
                    (SELECT trigger_count FROM queue_entries WHERE job_id = jobs.id) AS trigger_count,
                    (SELECT failure FROM job_failures WHERE job_id = jobs.id) AS failure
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
        self.transition_job(id, status, reason, None).await
    }

    pub async fn fail_job(&self, id: &str, reason: &str, failure: &FileError) -> Result<()> {
        self.transition_job(id, JobStatus::Failed, Some(reason), Some(failure))
            .await
    }

    pub(crate) async fn interrupt_job(
        &self,
        id: &str,
        reason: &str,
        failure: &FileError,
    ) -> Result<()> {
        self.transition_job(id, JobStatus::Interrupted, Some(reason), Some(failure))
            .await
    }

    pub(crate) async fn record_job_retry(&self, id: &str, failure: &FileError) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let locked = sqlx::query(
                "UPDATE jobs SET revision = revision WHERE id = $1
                 AND status IN ('queued', 'running') AND cancel_requested = 0",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            let changed = locked.rows_affected() != 0
                && write_job_failure!(&mut *tx, id, failure).rows_affected() != 0;
            if changed {
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(changed)
        })
    }

    async fn transition_job(
        &self,
        id: &str,
        status: JobStatus,
        reason: Option<&str>,
        failure: Option<&FileError>,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let now = jiff::Timestamp::now().as_millisecond();
            // Decide completion and cancellation under the same row lock used by
            // request_cancel. Retrying a runner must not revive a terminal job.
            let effective: Option<(String, String)> = sqlx::query_as(
                "UPDATE jobs SET
                    status = CASE
                        WHEN status NOT IN ('queued', 'running') THEN status
                        WHEN cancel_requested = 1 AND $2 NOT IN ('running', 'interrupted') THEN 'cancelled'
                        WHEN $2 = 'completed' AND failed > 0 THEN
                            CASE WHEN updated + unchanged > 0 OR EXISTS (
                                SELECT 1 FROM job_move_receipts r WHERE r.job_id = jobs.id
                                  AND r.old_path <> r.actual_path
                            ) OR EXISTS (
                                SELECT 1 FROM job_file_moves m WHERE m.job_id = jobs.id
                                  AND m.source_path <> m.target_path
                            ) THEN 'partially_failed' ELSE 'failed' END
                        ELSE $2
                    END,
                    reason = CASE
                        WHEN status NOT IN ('queued', 'running') THEN reason
                        WHEN cancel_requested = 1 AND $2 NOT IN ('running', 'interrupted') THEN NULL
                        ELSE $3
                    END,
                    cancel_requested = CASE
                        WHEN status IN ('queued', 'running') AND $2 = 'cancelled' THEN 1
                        ELSE cancel_requested
                    END,
                    ended_at = CASE
                        WHEN status IN ('queued', 'running') AND $2 <> 'running'
                        THEN COALESCE(ended_at, $4)
                        ELSE ended_at
                    END
                 WHERE id = $1 AND (NOT $5 OR status IN ('queued', 'running')) RETURNING status, kind",
            )
            .bind(id)
            .bind(status_name(status))
            .bind(reason)
            .bind(now)
            .bind(failure.is_some())
            .fetch_optional(&mut *tx)
            .await?;
            let Some((effective, kind)) = effective.as_ref() else {
                let exists: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1)")
                        .bind(id)
                        .fetch_one(&mut *tx)
                        .await?;
                ensure!(exists, "job {id} does not exist");
                tx.commit().await?;
                return Ok(());
            };
            let effective = effective.as_str();
            if kind == "library_delete"
                && matches!(effective, "cancelled" | "failed" | "interrupted")
            {
                cleanup::finish_stopped_library_delete!(
                    &mut *tx,
                    id,
                    effective,
                    now,
                    failure.map(|failure| failure.message.as_str())
                );
            }
            match effective {
                "running" => statistics::start_job_statistics!(&mut *tx, id, now),
                "completed"
                | "partially_completed"
                | "partially_failed"
                | "cancelled"
                | "failed"
                | "interrupted" => {
                    statistics::finalize_job_statistics!(&mut *tx, id, now);
                    if let Some(failure) =
                        failure.filter(|_| matches!(effective, "failed" | "interrupted"))
                    {
                        write_job_failure!(&mut *tx, id, failure);
                    } else {
                        clear_job_failure!(&mut *tx, id);
                    }
                }
                _ => {}
            }
            if effective == "cancelled" {
                delete_job_deferrals!(&mut *tx, id);
            }
            if status == JobStatus::Completed
                && matches!(effective, "completed" | "partially_failed" | "failed")
            {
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
                sqlx::query(
                    "UPDATE refinement_confirmations SET payload = ''
                     WHERE job_id = $1 AND NOT EXISTS (SELECT 1 FROM refinement_inputs WHERE job_id = $1)",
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
        begin_write!(&self.pool, pool, tx, {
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
                "SELECT i.*, f.media FROM job_items i LEFT JOIN inventory_files f ON f.id = i.file_id
                 WHERE i.job_id = $1 AND (i.reason = $4 OR (
                     $4 = 'missing_tags' AND i.missing <> '[]'
                     AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND kind = 'archive_music')
                 ) OR EXISTS (
                     SELECT 1 FROM job_album_actions a WHERE a.result_id = i.id AND a.reason = $4
                 )) ORDER BY i.path LIMIT $2 OFFSET $3"
            } else {
                "SELECT i.*, f.media FROM job_items i LEFT JOIN inventory_files f ON f.id = i.file_id
                 WHERE i.job_id = $1 ORDER BY i.path LIMIT $2 OFFSET $3"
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

    pub async fn job_file_details(
        &self,
        root: &str,
        job_id: &str,
        row_id: &str,
    ) -> Result<Option<JobFileDetails>> {
        let row: Option<(String, String, Option<String>)> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT i.path, i.actual_path, d.details FROM job_items i
                 JOIN jobs j ON j.id = i.job_id
                 LEFT JOIN job_file_details d ON d.result_id = i.id
                 WHERE j.root_key = $1 AND i.job_id = $2 AND i.id = $3",
            )
            .bind(root)
            .bind(job_id)
            .bind(row_id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row
        });
        let Some((path, actual_path, saved)) = row else {
            return Ok(None);
        };
        let mut details: JobFileDetails = saved
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        if let Some(selection) = &details.archive_selection
            && (path == selection.winner
                || selection.candidates.iter().any(|peer| peer.path == path))
        {
            let loser = (path != selection.winner).then_some(actual_path.as_str());
            details.archive_deletion_previews = self
                .archive_deletion_previews(root, job_id, &selection.winner, loser)
                .await?;
        }
        Ok(Some(details))
    }

    pub async fn reason_counts(&self, id: &str) -> Result<BTreeMap<String, i64>> {
        use crate::domain::organization::album_root_for;
        use futures_util::TryStreamExt;
        use std::collections::HashSet;

        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut counts = BTreeMap::new();
            let mut folders = HashSet::new();
            {
                let mut rows = sqlx::query_as::<_, (String, i64, Option<String>)>(
                    "SELECT reason, COUNT(*), CASE WHEN reason = 'album_mixed_releases'
                        THEN actual_path END AS mixed_path
                     FROM job_items WHERE job_id = $1 AND reason IS NOT NULL
                     GROUP BY reason, mixed_path
                     UNION ALL
                     SELECT a.reason, COUNT(*), NULL FROM job_album_actions a
                     JOIN job_items i ON i.id = a.result_id
                     WHERE i.job_id = $1 AND i.reason IS DISTINCT FROM a.reason GROUP BY a.reason
                     UNION ALL
                     SELECT 'missing_tags', COUNT(*), NULL FROM job_items i
                     WHERE i.job_id = $1 AND i.reason IS DISTINCT FROM 'missing_tags'
                       AND i.missing <> '[]'
                       AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND kind = 'archive_music')
                     HAVING COUNT(*) > 0",
                )
                .bind(id)
                .fetch(&mut *tx);
                while let Some((reason, count, path)) = rows.try_next().await? {
                    *counts.entry(reason).or_insert(0) += count;
                    if let Some(path) = path {
                        folders.insert(album_root_for(&path));
                    }
                }
            }
            if !folders.is_empty() {
                counts.insert("album_mixed_directories".into(), folders.len() as i64);
            }
            tx.commit().await?;
            Ok(counts)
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
        begin_write!(&self.pool, pool, tx, {
            write_item!(&mut *tx, id, item);
            delete_intent!(&mut *tx, id, &item.path);
            tx.commit().await?;
            Ok(())
        })
    }
}

fn encode_archive_music(job: &Job) -> Result<Option<String>> {
    match (job.kind, job.archive_music.as_ref()) {
        (JobKind::ArchiveMusic, Some(options)) => Ok(Some(serde_json::to_string(options)?)),
        (JobKind::ArchiveMusic, None) => bail!("missing music archive options"),
        _ => Ok(None),
    }
}

fn encode_cleanup_scan(job: &Job) -> Result<Option<String>> {
    if job.kind == JobKind::CleanupScan {
        return Ok(Some(serde_json::to_string(
            &job.cleanup_scan.clone().unwrap_or_default(),
        )?));
    }
    ensure!(
        job.cleanup_scan.is_none(),
        "unexpected cleanup scan options"
    );
    Ok(None)
}

fn kind_name(kind: JobKind) -> &'static str {
    match kind {
        // Both read-only scans share a storage family. The persisted options
        // distinguish cleanup discovery from an inventory scan.
        JobKind::Scan | JobKind::CleanupScan => "scan",
        JobKind::LibraryDelete => "library_delete",
        JobKind::Tag => "tag",
        JobKind::ArchiveMusic => "archive_music",
        JobKind::FindDuplicates => "find_duplicates",
        JobKind::Refine => "refine",
        JobKind::Workflow => "workflow",
    }
}

fn status_name(status: JobStatus) -> &'static str {
    match status {
        JobStatus::WaitingForWrites => "waiting_for_writes",
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::PartiallyCompleted => "partially_completed",
        JobStatus::PartiallyFailed => "partially_failed",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
        JobStatus::Interrupted => "interrupted",
    }
}

fn trigger_name(trigger: JobTrigger) -> &'static str {
    match trigger {
        JobTrigger::Manual => "manual",
        JobTrigger::Automatic => "automatic",
        JobTrigger::Watch => "watch",
    }
}

fn item_status_name(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Updated => "updated",
        ItemStatus::Unchanged => "unchanged",
        ItemStatus::Skipped => "skipped",
        ItemStatus::Failed => "failed",
    }
}

fn like_pattern(search: &str) -> String {
    format!(
        "%{}%",
        search
            .replace('!', "!!")
            .replace('%', "!%")
            .replace('_', "!_")
    )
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
    for<'r> bool: Decode<'r, R::Database> + Type<R::Database>,
{
    let kind: JobKind = enum_value(row.try_get("kind")?)?;
    let cleanup_scan: Option<&str> = row.try_get("cleanup_scan")?;
    let kind = if kind == JobKind::Scan && cleanup_scan.is_some() {
        JobKind::CleanupScan
    } else {
        kind
    };
    let status: JobStatus = enum_value(row.try_get("status")?)?;
    let first: Option<i64> = row.try_get("watch_first_event_at")?;
    let last: Option<i64> = row.try_get("watch_last_event_at")?;
    let watch_batch = match (first, last) {
        (Some(first_event_at), Some(last_event_at)) => Some(WatchBatch {
            first_event_at,
            last_event_at,
            file_count: row.try_get("watch_file_count")?,
        }),
        _ => None,
    };
    let sealed: bool = row.try_get("inputs_sealed")?;
    let tagging: Option<&str> = row.try_get("tagging")?;
    let selection: Option<&str> = row.try_get("selection")?;
    let archive_music: Option<&str> = row.try_get("archive_music")?;
    let origin: Option<&str> = row.try_get("origin")?;
    let duplicates: Option<&str> = row.try_get("duplicates")?;
    Ok(Job {
        id: row.try_get("id")?,
        kind,
        directory: row.try_get("directory")?,
        archive_music: archive_music.map(serde_json::from_str).transpose()?,
        cleanup_scan: cleanup_scan.map(serde_json::from_str).transpose()?,
        tagging: tagging
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default(),
        selection: selection.map(serde_json::from_str).transpose()?,
        selected_count: row.try_get("selected_count")?,
        origin: origin.map(serde_json::from_str).transpose()?,
        duplicates: duplicates.map(serde_json::from_str).transpose()?,
        trigger: enum_value(row.try_get("trigger")?)?,
        trigger_count: row.try_get::<Option<i64>, _>("trigger_count")?.unwrap_or(1),
        watch_batch,
        progress: None,
        recovery: None,
        can_resume: sealed
            && matches!(status, JobStatus::Cancelled | JobStatus::Interrupted)
            && !matches!(
                kind,
                JobKind::Scan | JobKind::CleanupScan | JobKind::FindDuplicates
            ),
        revision: row.try_get("revision")?,
        created_at: row.try_get("created_at")?,
        status,
        reason: row.try_get("reason")?,
        failure: row
            .try_get::<Option<&str>, _>("failure")?
            .map(serde_json::from_str)
            .transpose()?,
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
        details: None,
    })
}

async fn write_file_result<C: sqlx::Connection>(
    conn: &mut C,
    job: &str,
    item: &JobItem,
    file_id: Option<&str>,
    replaced_file_id: Option<&str>,
    change: Option<crate::domain::inventory::InventoryChange>,
) -> Result<()>
where
    for<'c> &'c mut C: sqlx::Executor<'c, Database = C::Database>,
    <C::Database as sqlx::Database>::Arguments: sqlx::IntoArguments<C::Database>,
    for<'a> &'a str: sqlx::Encode<'a, C::Database> + Decode<'a, C::Database> + Type<C::Database>,
    for<'a> String: sqlx::Encode<'a, C::Database> + Decode<'a, C::Database> + Type<C::Database>,
    for<'a> Option<&'a str>: sqlx::Encode<'a, C::Database> + Type<C::Database>,
    usize: ColumnIndex<<C::Database as sqlx::Database>::Row>,
{
    // Result counters already serialize writes on their job row. Acquire
    // that row before resolving an existing result so two publishers cannot
    // choose different row IDs for the same file or anonymous input.
    let writable: Option<String> =
        sqlx::query_scalar("UPDATE jobs SET revision = revision WHERE id = $1 RETURNING id")
            .bind(job)
            .fetch_optional(&mut *conn)
            .await?;
    ensure!(writable.is_some(), "job result parent does not exist");
    let frozen: Option<String> = sqlx::query_scalar(
        "SELECT file_id FROM job_inventory_inputs WHERE job_id = $1 AND path = $2",
    )
    .bind(job)
    .bind(&item.path)
    .fetch_optional(&mut *conn)
    .await?;
    if let (Some(supplied), Some(frozen)) = (file_id, frozen.as_deref()) {
        ensure!(
            supplied == frozen,
            "result no longer identifies the frozen file"
        );
    }
    let file_id = file_id.or(frozen.as_deref());
    for id in [file_id, replaced_file_id].into_iter().flatten() {
        let correct_root: Option<String> = sqlx::query_scalar(
            "SELECT f.id FROM inventory_files f
             JOIN jobs j ON j.root_key = f.root_key WHERE j.id = $1 AND f.id = $2",
        )
        .bind(job)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        ensure!(
            correct_root.is_some(),
            "result file belongs to a different music root"
        );
    }
    // When an input moves and its previous path is reused, both physical
    // files retain their own rows. A proven same-path replacement can reuse
    // the old row to carry the single result linking both identities.
    let previous: Option<(String, String)> = sqlx::query_as(
        "SELECT id, path FROM (
            SELECT id, path, 0 AS priority FROM job_items WHERE job_id = $1 AND file_id = $3
            UNION ALL
            SELECT id, path, 1 AS priority FROM job_items
             WHERE job_id = $1 AND file_id = $4 AND path = $2
            UNION ALL
            SELECT id, path, 2 AS priority FROM job_items
             WHERE job_id = $1 AND path = $2 AND file_id IS NULL
         ) AS candidates ORDER BY priority LIMIT 1",
    )
    .bind(job)
    .bind(&item.path)
    .bind(file_id)
    .bind(replaced_file_id)
    .fetch_optional(&mut *conn)
    .await?;
    let existing = previous.is_some();
    let (row_id, path) =
        previous.unwrap_or_else(|| (uuid::Uuid::new_v4().to_string(), item.path.clone()));
    let changed: Option<String> = sqlx::query_scalar(
        "INSERT INTO job_items
            (id, job_id, path, actual_path, file_id, replaced_file_id, observation,
             status, reason, missing, links, updated_fields)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (id) DO UPDATE SET
            actual_path = excluded.actual_path,
            file_id = COALESCE(excluded.file_id, job_items.file_id),
            replaced_file_id = COALESCE(excluded.replaced_file_id, job_items.replaced_file_id),
            observation = COALESCE(excluded.observation, job_items.observation),
            status = excluded.status, reason = excluded.reason, missing = excluded.missing,
            links = excluded.links, updated_fields = excluded.updated_fields
         WHERE (job_items.actual_path IS DISTINCT FROM excluded.actual_path
                OR (excluded.file_id IS NOT NULL AND job_items.file_id IS DISTINCT FROM excluded.file_id)
                OR (excluded.replaced_file_id IS NOT NULL AND job_items.replaced_file_id IS DISTINCT FROM excluded.replaced_file_id)
                OR (excluded.observation IS NOT NULL AND job_items.observation IS DISTINCT FROM excluded.observation)
                OR job_items.status IS DISTINCT FROM excluded.status
                OR job_items.reason IS DISTINCT FROM excluded.reason
                OR job_items.missing IS DISTINCT FROM excluded.missing
                OR job_items.links IS DISTINCT FROM excluded.links
                OR job_items.updated_fields IS DISTINCT FROM excluded.updated_fields)
         RETURNING id",
    )
    .bind(&row_id)
    .bind(job)
    .bind(path)
    .bind(&item.actual_path)
    .bind(file_id)
    .bind(replaced_file_id)
    .bind(change.map(inventory::change_name))
    .bind(item_status_name(item.status))
    .bind(item.reason.as_deref())
    .bind(serde_json::to_string(&item.missing)?)
    .bind(serde_json::to_string(&item.links)?)
    .bind(serde_json::to_string(&item.updated_fields)?)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(details) = item.details.as_deref() {
        let mut details = details.clone();
        if existing {
            let prior: Option<String> =
                sqlx::query_scalar("SELECT details FROM job_file_details WHERE result_id = $1")
                    .bind(&row_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if let Some(prior) = prior {
                let prior: JobFileDetails = serde_json::from_str(&prior)?;
                sidecars::merge_attachments(&mut details, &prior.attachments, prior.partial_album);
            }
        }
        if write_result_details(conn, &row_id, &details).await? && changed.is_none() {
            sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                .bind(job)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

async fn write_result_details<C>(
    conn: &mut C,
    row_id: &str,
    details: &JobFileDetails,
) -> Result<bool>
where
    C: sqlx::Connection,
    for<'c> &'c mut C: sqlx::Executor<'c, Database = C::Database>,
    <C::Database as sqlx::Database>::Arguments: sqlx::IntoArguments<C::Database>,
    for<'a> &'a str: sqlx::Encode<'a, C::Database> + Type<C::Database>,
    for<'a> String: sqlx::Encode<'a, C::Database> + Decode<'a, C::Database> + Type<C::Database>,
    usize: ColumnIndex<<C::Database as sqlx::Database>::Row>,
{
    let changed: Option<String> = if *details == JobFileDetails::default() {
        sqlx::query_scalar("DELETE FROM job_file_details WHERE result_id = $1 RETURNING result_id")
            .bind(row_id)
            .fetch_optional(&mut *conn)
            .await?
    } else {
        sqlx::query_scalar(
            "INSERT INTO job_file_details (result_id, details) VALUES ($1, $2)
             ON CONFLICT (result_id) DO UPDATE SET details = excluded.details
             WHERE job_file_details.details IS DISTINCT FROM excluded.details
             RETURNING result_id",
        )
        .bind(row_id)
        .bind(serde_json::to_string(details)?)
        .fetch_optional(&mut *conn)
        .await?
    };
    if changed.is_none() {
        return Ok(false);
    }
    sqlx::query("DELETE FROM job_album_actions WHERE result_id = $1")
        .bind(row_id)
        .execute(&mut *conn)
        .await?;
    for reason in details.album_reasons() {
        sqlx::query("INSERT INTO job_album_actions (result_id, reason) VALUES ($1, $2)")
            .bind(row_id)
            .bind(reason)
            .execute(&mut *conn)
            .await?;
    }
    Ok(true)
}
