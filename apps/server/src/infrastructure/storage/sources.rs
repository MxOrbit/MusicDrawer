use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::{ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, Row, Type};

use crate::domain::{
    inventory::{FileVersion, InventoryInput, InventoryObservation, ObservationChange, Publish},
    jobs::{Job, JobItem, JobKind},
    source_cache::SourceLink,
    sources::{Source, SourceRunMode, contains_path},
};
use crate::infrastructure::discovery;
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

use super::{Pool, Store, kind_name, postgres, sqlite};

struct FileTransition<'a> {
    source: &'a str,
    original: &'a FileIdentity,
    replacement: Option<&'a FileObservation>,
}

#[derive(Default)]
struct InventoryResult<'a> {
    observation: Option<&'a InventoryObservation>,
    file_id: Option<&'a str>,
    links: &'a [SourceLink],
    archive_scope: Option<(&'a str, &'a str, &'a str)>,
}

struct ClaimCandidate<'a> {
    version: Option<&'a str>,
    observation: Option<&'a FileObservation>,
    imported: Option<&'a InventoryInput>,
}

pub(crate) struct SourceClaim {
    pub(crate) root_key: String,
    pub(crate) version: String,
    pub(crate) observation: Option<FileObservation>,
    pub(crate) imported: bool,
}

#[derive(Serialize, Deserialize)]
struct WatchSettings {
    revision: i64,
    quiet_seconds: u32,
}

macro_rules! with_source_write {
    ($pool:expr, $tx:ident, $is_postgres:ident, $body:block) => {{
        let $is_postgres = matches!($pool, Pool::Postgres(_));
        let begin = if $is_postgres {
            postgres::WRITE_BEGIN
        } else {
            sqlite::WRITE_BEGIN
        };
        with_pool!($pool, pool, {
            let mut $tx = pool.begin_with(begin).await?;
            $body
        })
    }};
}

macro_rules! lock_root {
    ($tx:ident, $is_postgres:ident, $root:expr) => {
        if $is_postgres {
            sqlx::query(postgres::LOCK_SOURCE_ROOT)
                .bind($root)
                .execute(&mut *$tx)
                .await?;
        }
    };
}

// Walk back only exact, verified transitions at this path. Cross-path moves
// are resolved by a bound inventory ID.
macro_rules! source_version_ancestors {
    ($root:literal, $path:literal, $version:literal) => {
        concat!(
            "WITH RECURSIVE prior_versions(version) AS (
                 SELECT CAST(",
            $version,
            " AS TEXT)
                 UNION
                 SELECT t.input_version FROM source_output_transitions t
                 JOIN prior_versions v ON v.version = t.output_version
                 WHERE t.root_key = ",
            $root,
            " AND t.input_path = ",
            $path,
            " AND t.output_path = ",
            $path,
            "
             ) "
        )
    };
}

macro_rules! guard_source {
    ($tx:ident, $id:expr, $root:expr, $revision:expr) => {{
        // The update takes a row lock until commit, including against an edit or deletion.
        sqlx::query(
            "UPDATE sources SET revision = revision WHERE id = $1 AND root_key = $2
             AND (CAST($3 AS BIGINT) IS NULL OR revision = $3)",
        )
        .bind($id)
        .bind($root)
        .bind($revision)
        .execute(&mut *$tx)
        .await?
        .rows_affected()
            == 1
    }};
}

macro_rules! own_output {
    ($tx:ident, $root:expr, $path:expr, $version:expr) => {
        sqlx::query("SELECT 1 FROM own_outputs WHERE root_key = $1 AND path = $2 AND version = $3")
            .bind($root)
            .bind($path)
            .bind($version)
            .fetch_optional(&mut *$tx)
            .await?
            .is_some()
    };
}

macro_rules! record_own_output {
    ($tx:ident, $root:expr, $path:expr, $version:expr) => {
        sqlx::query(
            "INSERT INTO own_outputs (root_key, path, version)
             SELECT $1, $2, $3 WHERE EXISTS (
                 SELECT 1 FROM sources
                 WHERE root_key = $1 AND (
                     directory = '' OR substr($2, 1, length(directory) + 1) = directory || '/'
                 )
             )
             ON CONFLICT (root_key, path, version) DO NOTHING",
        )
        .bind($root)
        .bind($path)
        .bind($version)
        .execute(&mut *$tx)
        .await?;
    };
}

macro_rules! record_claim {
    ($tx:ident, $job_id:expr, $path:expr, $version:expr) => {
        sqlx::query("INSERT INTO source_claims (job_id, path, version) VALUES ($1, $2, $3)")
            .bind($job_id)
            .bind($path)
            .bind($version)
            .execute(&mut *$tx)
            .await?;
    };
}

macro_rules! insert_run {
    ($tx:ident, $source:expr, $job:expr, $mode:expr, $settings:expr, $sealed:expr) => {{
        insert_job!(&mut *$tx, $job, Some($source.root_key.as_str()));
        sqlx::query(
            "INSERT INTO source_runs (job_id, source_id, action, mode, settings, grace_seconds,
                sealed) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(&$job.id)
        .bind(&$source.id)
        .bind(kind_name($job.kind))
        .bind($mode.as_str())
        .bind($settings)
        .bind(i64::from($source.config.grace_seconds))
        .bind($sealed)
        .execute(&mut *$tx)
        .await?;
        if $sealed && !matches!($job.kind, JobKind::ArchiveAlbums | JobKind::ArchiveMusic) {
            sqlx::query("UPDATE jobs SET inputs_sealed = TRUE WHERE id = $1")
                .bind(&$job.id)
                .execute(&mut *$tx)
                .await?;
        }
    }};
}

macro_rules! merge_automation {
    ($tx:ident, $source:expr, $job:expr, $mode:expr, $settings:expr) => {{
        lock_queue!(&mut *$tx);
        let merged: Option<String> = sqlx::query_scalar(
            "UPDATE jobs SET revision = revision + 1, status = $6, inputs_sealed = FALSE
             WHERE id = (
                 SELECT r.job_id FROM source_runs r
                 JOIN jobs j ON j.id = r.job_id
                 JOIN queue_entries q ON q.job_id = r.job_id
                 WHERE r.source_id = $1 AND r.action = $2 AND r.settings = $3
                   AND r.mode = $4 AND j.root_key = $5 AND j.trigger = $7 AND NOT q.merge_closed
                   AND j.status IN ('waiting_for_writes','queued') AND j.cancel_requested = 0
                   AND NOT EXISTS (SELECT 1 FROM job_statistics s
                                   WHERE s.job_id = j.id AND s.started_at IS NOT NULL)
                 ORDER BY q.position DESC LIMIT 1
             ) AND status IN ('waiting_for_writes','queued') AND cancel_requested = 0
             RETURNING id",
        )
        .bind(&$source.id)
        .bind(kind_name($job.kind))
        .bind($settings)
        .bind($mode.as_str())
        .bind(&$source.root_key)
        .bind(super::status_name($job.status))
        .bind(super::trigger_name($job.trigger))
        .fetch_optional(&mut *$tx)
        .await?;
        if let Some(id) = &merged {
            sqlx::query(
                "UPDATE queue_entries SET trigger_count = trigger_count + 1 WHERE job_id = $1",
            )
            .bind(id)
            .execute(&mut *$tx)
            .await?;
        }
        merged
    }};
}

macro_rules! discovered_files {
    () => {
        " FROM inventory_scan_entries e JOIN inventory_files f ON f.id = e.file_id
          WHERE e.job_id = $1 AND f.first_scan_job_id = $1
            AND f.revision = e.file_revision AND f.availability = 'available'
            AND e.source_version IS NOT NULL
            AND $2 = (
                SELECT s.id FROM sources s
                WHERE s.root_key = $3 AND (s.directory = ''
                    OR substr(f.path, 1, length(s.directory) + 1) = s.directory || '/')
                ORDER BY length(s.directory) DESC, s.id LIMIT 1
            )
            AND (NOT $4 OR NOT EXISTS (
                SELECT 1 FROM own_outputs o WHERE o.root_key = $3
                 AND o.path = f.path AND o.version = e.source_version
            ))"
    };
}

macro_rules! claim_action {
    ($tx:ident, $id:expr, $kind:expr, $path:expr, $version:expr, $job:expr) => {
        sqlx::query(
            "INSERT INTO source_action_seen (source_id, action, path, version, job_id)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (source_id, action, path) DO UPDATE
             SET version = excluded.version, job_id = excluded.job_id
             WHERE source_action_seen.version <> excluded.version OR (
                 EXISTS (SELECT 1 FROM jobs j WHERE j.id = source_action_seen.job_id
                         AND j.status IN ('cancelled','failed','interrupted'))
                 AND NOT EXISTS (
                     SELECT 1 FROM job_items i WHERE i.job_id = source_action_seen.job_id
                       AND i.path = source_action_seen.path
                 )
             )",
        )
        .bind($id)
        .bind($kind)
        .bind($path)
        .bind($version)
        .bind($job)
        .execute(&mut *$tx)
        .await?
        .rows_affected()
            == 1
    };
}

macro_rules! shadowed_path {
    ($tx:ident, $root:expr, $directory:expr, $path:expr) => {{
        let shadow: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM sources
             WHERE root_key = $1 AND directory <> $2
               AND ($2 = '' OR substr(directory, 1, length($2) + 1) = $2 || '/')
               AND ($3 = directory OR substr($3, 1, length(directory) + 1) = directory || '/')
             LIMIT 1",
        )
        .bind($root)
        .bind($directory)
        .bind($path)
        .fetch_optional(&mut *$tx)
        .await?;
        shadow.is_some()
    }};
}

impl Store {
    pub(crate) async fn settle_source_claim(
        &self,
        job: &Job,
        root: &str,
        path: &str,
        version: &str,
    ) -> Result<bool> {
        let source = &job.origin.as_ref().context("missing job origin")?.source_id;
        let action = kind_name(job.kind);
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let exists = guard_source!(tx, source, root, None::<i64>);
            let incremental: bool = sqlx::query_scalar(
                "SELECT mode = 'incremental' FROM source_runs
                 WHERE job_id = $1 AND source_id = $2 AND action = $3",
            )
            .bind(&job.id)
            .bind(source)
            .bind(action)
            .fetch_one(&mut *tx)
            .await?;
            let updated = sqlx::query(
                "UPDATE source_claims SET version = $3
                 WHERE job_id = $1 AND path = $2 AND version = ''
                   AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND root_key = $4
                               AND status = 'running' AND cancel_requested = 0)",
            )
            .bind(&job.id)
            .bind(path)
            .bind(version)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            ensure!(
                updated.rows_affected() == 1,
                "provisional source input changed"
            );
            let changed = !exists || claim_action!(tx, source, action, path, version, &job.id);
            if incremental && !changed {
                sqlx::query("DELETE FROM source_claims WHERE job_id = $1 AND path = $2")
                    .bind(&job.id)
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
                delete_deferred!(&mut *tx, &job.id, path);
            }
            tx.commit().await?;
            Ok(!incremental || changed)
        })
    }

    pub async fn source(&self, id: &str) -> Result<Option<Source>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row =
                sqlx::query("SELECT id, config, root_key, revision FROM sources WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            row.as_ref().map(decode_source).transpose()
        })
    }

    pub async fn create_folder_automation(&self, source: &Source) -> Result<bool> {
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            let result = sqlx::query(
                "INSERT INTO sources (id, config, root_key, directory, revision)
                 SELECT $1,$2,$3,$4,$5 WHERE NOT EXISTS (
                     SELECT 1 FROM sources WHERE root_key = $3 AND directory = $4
                 )",
            )
            .bind(&source.id)
            .bind(serde_json::to_string(&source.config)?)
            .bind(&source.root_key)
            .bind(&source.config.directory)
            .bind(source.revision)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }

    pub async fn sources_for_root(&self, root_key: &str) -> Result<Vec<Source>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT id, config, root_key, revision FROM sources WHERE root_key = $1 ORDER BY id",
            )
            .bind(root_key)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.iter().map(decode_source).collect()
        })
    }

    /// Update the rules at the caller's expected revision.
    pub async fn update_source(&self, source: &Source) -> Result<bool> {
        let next = source
            .revision
            .checked_add(1)
            .context("source revision overflow")?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE sources SET config = $2, revision = $3
                 WHERE id = $1 AND revision = $4 AND root_key = $5 AND directory = $6",
            )
            .bind(&source.id)
            .bind(serde_json::to_string(&source.config)?)
            .bind(next)
            .bind(source.revision)
            .bind(&source.root_key)
            .bind(&source.config.directory)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }

    pub async fn delete_source(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query("DELETE FROM sources WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }

    /// Record one observed event window and its scan inputs. The source root
    /// lock serializes collectors and source edits in both supported databases.
    pub async fn collect_watch_batch(
        &self,
        source: &Source,
        new_job: &Job,
        paths: &[(String, bool)],
        first_at: i64,
        last_at: i64,
    ) -> Result<Option<String>> {
        validate_submission(source, new_job)?;
        if !source.config.watch_enabled() {
            return Ok(None);
        }
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            if !guard_source!(tx, &source.id, &source.root_key, Some(source.revision)) {
                tx.commit().await?;
                return Ok(None);
            }
            let settings = serde_json::to_string(&WatchSettings {
                revision: source.revision,
                quiet_seconds: source.config.watch_quiet_seconds,
            })?;
            let existing =
                merge_automation!(tx, source, new_job, SourceRunMode::Incremental, &settings);
            let id = if let Some(id) = existing {
                sqlx::query("UPDATE source_runs SET sealed = FALSE WHERE job_id = $1")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                id
            } else {
                insert_run!(
                    tx,
                    source,
                    new_job,
                    SourceRunMode::Incremental,
                    Some(&settings),
                    false
                );
                sqlx::query(
                    "UPDATE jobs SET watch_batch_id = id, watch_first_event_at = $2, watch_last_event_at = $3
                     WHERE id = $1",
                )
                .bind(&new_job.id)
                .bind(first_at)
                .bind(last_at)
                .execute(&mut *tx)
                .await?;
                new_job.id.clone()
            };
            sqlx::query(
                "UPDATE jobs SET watch_last_event_at = $3
                 WHERE root_key = $1 AND status = 'waiting_for_writes'
                   AND id IN (SELECT job_id FROM source_runs WHERE source_id = $2)",
            )
            .bind(&source.root_key)
            .bind(&source.id)
            .bind(last_at)
            .execute(&mut *tx)
            .await?;
            for (path, counted) in paths {
                if shadowed_path!(tx, &source.root_key, &source.config.directory, path) {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO watch_batch_paths (job_id, path, counted) VALUES ($1, $2, $3)
                     ON CONFLICT (job_id, path) DO UPDATE
                     SET counted = watch_batch_paths.counted OR excluded.counted",
                )
                .bind(&id)
                .bind(path)
                .bind(counted)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE jobs SET watch_file_count = (
                    SELECT COUNT(*) FROM watch_batch_paths WHERE job_id = $1 AND counted
                 ) WHERE id = $1",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(Some(id))
        })
    }

    pub async fn seal_watch_batch(&self, source: &Source, id: &str) -> Result<bool> {
        if !source.config.watch_enabled() {
            return Ok(false);
        }
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            if !guard_source!(tx, &source.id, &source.root_key, Some(source.revision)) {
                tx.commit().await?;
                return Ok(false);
            }
            lock_queue!(&mut *tx);
            let sealed = sqlx::query(
                "UPDATE jobs SET status = 'queued', inputs_sealed = TRUE
                 WHERE id = $1 AND root_key = $2 AND status = 'waiting_for_writes'
                 AND EXISTS (SELECT 1 FROM source_runs r WHERE r.job_id = $1 AND r.source_id = $3)",
            )
            .bind(id)
            .bind(&source.root_key)
            .bind(&source.id)
            .execute(&mut *tx)
            .await?;
            if sealed.rows_affected() == 1 {
                sqlx::query("UPDATE source_runs SET sealed = TRUE WHERE job_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(sealed.rows_affected() == 1)
        })
    }

    pub(crate) async fn waiting_watch_sources(&self, root: &str) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let ids = sqlx::query_scalar(
                "SELECT DISTINCT r.source_id FROM jobs j JOIN source_runs r ON j.id = r.job_id
                 WHERE j.root_key = $1 AND j.status = 'waiting_for_writes'",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ids)
        })
    }

    pub(crate) async fn waiting_watch_batches(
        &self,
        source: &Source,
    ) -> Result<Vec<(String, u32)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT j.id, r.settings FROM jobs j JOIN source_runs r ON j.id = r.job_id
                 WHERE j.root_key = $1 AND r.source_id = $2 AND j.status = 'waiting_for_writes'",
            )
            .bind(&source.root_key)
            .bind(&source.id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.into_iter()
                .map(|(id, settings)| {
                    let quiet = settings
                        .map(|json| serde_json::from_str::<WatchSettings>(&json))
                        .transpose()?
                        .map_or(source.config.watch_quiet_seconds, |settings| {
                            settings.quiet_seconds
                        });
                    Ok((id, quiet))
                })
                .collect()
        })
    }

    pub(crate) async fn interrupt_watch_batch(&self, source: &str) -> Result<()> {
        let now = jiff::Timestamp::now().as_millisecond();
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let states: Vec<String> = sqlx::query_scalar(
                "UPDATE jobs SET status = 'interrupted', reason = 'watch_interrupted', ended_at = $2
                 WHERE status = 'waiting_for_writes'
                  AND EXISTS (SELECT 1 FROM source_runs r WHERE r.job_id = jobs.id AND r.source_id = $1)
                 RETURNING id",
            )
            .bind(source)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
            for id in states {
                super::queue::record_job_end!(&mut *tx, &id, now);
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn watch_batch_paths(&self, id: &str) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths = sqlx::query_scalar(
                "SELECT path FROM watch_batch_paths WHERE job_id = $1 ORDER BY path",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn start_automation(
        &self,
        source: &Source,
        job: &Job,
        mode: SourceRunMode,
    ) -> Result<bool> {
        validate_submission(source, job)?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            let current = guard_source!(tx, &source.id, &source.root_key, Some(source.revision));
            if current {
                insert_run!(tx, source, job, mode, None::<&str>, false);
            }
            tx.commit().await?;
            Ok(current)
        })
    }

    pub(crate) async fn schedule_automation(
        &self,
        source: &Source,
        job: &Job,
        mode: SourceRunMode,
        due: i64,
    ) -> Result<bool> {
        validate_submission(source, job)?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            if !guard_source!(tx, &source.id, &source.root_key, Some(source.revision)) {
                tx.commit().await?;
                return Ok(false);
            }
            let tick = sqlx::query(
                "INSERT INTO source_schedule_ticks (source_id, action, due) VALUES ($1,$2,$3)
                 ON CONFLICT (source_id, action) DO UPDATE SET due = excluded.due
                 WHERE source_schedule_ticks.due < excluded.due",
            )
            .bind(&source.id)
            .bind(kind_name(job.kind))
            .bind(due)
            .execute(&mut *tx)
            .await?;
            if tick.rows_affected() == 0 {
                tx.commit().await?;
                return Ok(false);
            }
            let settings = format!("schedule:{}", source.revision);
            let merged = merge_automation!(tx, source, job, mode, &settings);
            if merged.is_none() {
                insert_run!(tx, source, job, mode, Some(&settings), false);
            }
            tx.commit().await?;
            Ok(merged.is_none())
        })
    }

    pub(crate) async fn automation_grace(&self, id: &str) -> Result<Option<u64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let grace: Option<i64> =
                sqlx::query_scalar("SELECT grace_seconds FROM source_runs WHERE job_id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(grace.map(u64::try_from).transpose()?)
        })
    }

    pub(crate) async fn automation_sealed(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let sealed: Option<bool> =
                sqlx::query_scalar("SELECT sealed FROM source_runs WHERE job_id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(sealed.unwrap_or(false))
        })
    }

    pub(crate) async fn is_imported_run(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let imported = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM source_runs WHERE job_id = $1 AND mode = 'imported')",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(imported)
        })
    }

    pub(crate) async fn unbound_imported_claim(&self, job_id: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let unbound = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM source_runs WHERE job_id = $1 AND mode = 'imported')
                   AND NOT EXISTS (SELECT 1 FROM job_inventory_inputs WHERE job_id = $1 AND path = $2)",
            )
            .bind(job_id)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(unbound)
        })
    }

    pub(crate) async fn imported_source_page(
        &self,
        root: &str,
        directory: &str,
        after: &str,
        limit: u32,
    ) -> Result<Vec<InventoryInput>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, i64, String, String)> = sqlx::query_as(
                "SELECT path, id, revision, identity, version FROM inventory_files
                 WHERE root_key = $1 AND path > $2
                   AND ($3 = '' OR substr(path, 1, length($3) + 1) = $3 || '/')
                   AND first_scan_job_id IS NOT NULL AND availability IN ('available', 'unreadable')
                 ORDER BY path LIMIT $4",
            )
            .bind(root)
            .bind(after)
            .bind(directory)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows
                .into_iter()
                .map(|(path, id, revision, identity, version)| InventoryInput {
                    path,
                    file: FileVersion {
                        id,
                        revision,
                        identity,
                        version,
                    },
                })
                .collect())
        })
    }

    pub async fn seal_automation(&self, id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let changed = sqlx::query(
                "UPDATE jobs SET inputs_sealed = CASE WHEN kind IN ('archive_albums', 'archive_music') THEN inputs_sealed ELSE TRUE END
                 WHERE id = $1
                 AND status IN ('queued','running') AND cancel_requested = 0",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() == 1 {
                sqlx::query("UPDATE source_runs SET sealed = TRUE WHERE job_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Finalize first successful observations and all eligible actions with
    /// the scan's terminal state. A concurrent cancel can win before this lock.
    pub(crate) async fn publish_scan_entries(
        &self,
        scan: &Job,
        root: &str,
        jobs: &[(Source, Vec<Job>)],
    ) -> Result<bool> {
        let now = jiff::Timestamp::now().as_millisecond();
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sources WHERE root_key = $1")
                .bind(root)
                .fetch_one(&mut *tx)
                .await?;
            if count != i64::try_from(jobs.len())? {
                tx.commit().await?;
                return Ok(false);
            }
            for (source, _) in jobs {
                if !guard_source!(tx, &source.id, root, Some(source.revision)) {
                    tx.commit().await?;
                    return Ok(false);
                }
            }
            lock_queue!(&mut *tx);
            let active = sqlx::query(
                "UPDATE jobs SET status = status WHERE id = $1 AND root_key = $2
                 AND status = 'running' AND cancel_requested = 0",
            )
            .bind(&scan.id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if active.rows_affected() == 0 {
                let cancelled = sqlx::query(
                    "UPDATE jobs SET status = 'cancelled', ended_at = $2
                     WHERE id = $1 AND status = 'running' AND cancel_requested = 1",
                )
                .bind(&scan.id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                if cancelled.rows_affected() == 1 {
                    super::queue::record_job_end!(&mut *tx, &scan.id, now);
                    delete_job_deferrals!(&mut *tx, &scan.id);
                }
                tx.commit().await?;
                return Ok(true);
            }
            sqlx::query(
                "UPDATE inventory_files SET first_scan_job_id = $1
                 WHERE root_key = $2 AND first_scan_job_id IS NULL AND availability = 'available'
                   AND (CAST($3 AS TEXT) IS NULL OR NOT EXISTS (
                       SELECT 1 FROM sources s WHERE s.root_key = $2 AND s.directory <> $3
                       AND ($3 = '' OR substr(s.directory, 1, length($3) + 1) = $3 || '/')
                       AND substr(inventory_files.path, 1, length(s.directory) + 1) = s.directory || '/'
                   ))
                   AND EXISTS (
                       SELECT 1 FROM inventory_scan_entries e WHERE e.job_id = $1
                       AND e.file_id = inventory_files.id AND e.file_revision = inventory_files.revision
                   )",
            )
            .bind(&scan.id)
            .bind(root)
            .bind(scan.origin.as_ref().map(|_| scan.directory.as_str()))
            .execute(&mut *tx)
            .await?;
            let watch = scan.trigger == crate::domain::jobs::JobTrigger::Watch;
            for (source, jobs) in jobs {
                if jobs.is_empty() {
                    continue;
                }
                let discovered = sqlx::query(concat!("SELECT 1", discovered_files!(), " LIMIT 1"))
                    .bind(&scan.id)
                    .bind(&source.id)
                    .bind(root)
                    .bind(watch)
                    .fetch_optional(&mut *tx)
                    .await?;
                if discovered.is_none() {
                    continue;
                }
                for job in jobs {
                    insert_run!(
                        tx,
                        source,
                        job,
                        SourceRunMode::Incremental,
                        None::<&str>,
                        true
                    );
                    sqlx::query(concat!(
                        "INSERT INTO source_claims (job_id, path, version)
                         SELECT $5, f.path, e.source_version",
                        discovered_files!()
                    ))
                    .bind(&scan.id)
                    .bind(&source.id)
                    .bind(root)
                    .bind(watch)
                    .bind(&job.id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                         SELECT $1, f.id, f.path, 0, '', ''
                         FROM source_claims c JOIN inventory_files f ON f.root_key = $2 AND f.path = c.path
                         WHERE c.job_id = $1 AND f.first_scan_job_id = $3
                           AND f.version = c.version AND f.availability = 'available'",
                    )
                    .bind(&job.id)
                    .bind(root)
                    .bind(&scan.id)
                    .execute(&mut *tx)
                    .await?;
                    if job.kind == JobKind::ArchiveMusic {
                        sqlx::query("UPDATE jobs SET inputs_sealed = TRUE WHERE id = $1")
                            .bind(&job.id)
                            .execute(&mut *tx)
                            .await?;
                    } else {
                        sqlx::query(
                            "INSERT INTO source_action_seen (source_id, action, path, version, job_id)
                             SELECT $1,$2,path,version,$3 FROM source_claims WHERE job_id = $3
                             ON CONFLICT (source_id, action, path) DO UPDATE
                             SET version = excluded.version, job_id = excluded.job_id",
                        )
                        .bind(&source.id)
                        .bind(kind_name(job.kind))
                        .bind(&job.id)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
            sqlx::query("DELETE FROM inventory_scan_entries WHERE job_id = $1")
                .bind(&scan.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE jobs SET status = 'completed', ended_at = $2 WHERE id = $1")
                .bind(&scan.id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            clear_job_failure!(&mut *tx, &scan.id);
            super::queue::record_job_end!(&mut *tx, &scan.id, now);
            tx.commit().await?;
            Ok(true)
        })
    }

    /// Refresh a claim after the caller reopens the same physical file.
    /// A later claim from another run must keep its own progress.
    pub(crate) async fn refresh_source_version(
        &self,
        job: &Job,
        root: &str,
        path: &str,
        previous: &str,
        version: &str,
    ) -> Result<bool> {
        let Some(origin) = &job.origin else {
            return Ok(false);
        };
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let running = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND root_key = $2 AND status = 'running' AND cancel_requested = 0
                   AND EXISTS (SELECT 1 FROM source_runs WHERE job_id = $1
                       AND mode <> 'imported' AND source_id = $3 AND action = $4)",
            )
            .bind(&job.id)
            .bind(root)
            .bind(&origin.source_id)
            .bind(kind_name(job.kind))
            .execute(&mut *tx)
            .await?;
            if running.rows_affected() == 0 {
                tx.commit().await?;
                return Ok(false);
            }
            let updated = sqlx::query(
                "UPDATE source_claims SET version = $4
                 WHERE job_id = $1 AND path = $2 AND version = $3
                   AND NOT EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2)
                   AND NOT EXISTS (SELECT 1 FROM job_inventory_inputs WHERE job_id = $1 AND path = $2)",
            )
            .bind(&job.id)
            .bind(path)
            .bind(previous)
            .bind(version)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 1 {
                sqlx::query(
                    "UPDATE source_action_seen SET version = $5
                     WHERE source_id = $1 AND job_id = $2 AND version = $3 AND path = $4 AND action = $6",
                )
                .bind(&origin.source_id)
                .bind(&job.id)
                .bind(previous)
                .bind(path)
                .bind(version)
                .bind(kind_name(job.kind))
                .execute(&mut *tx)
                .await?;
                // A sibling may still have the discovery version when this job
                // publishes a replacement. Keep its path to that receipt.
                sqlx::query(
                    "INSERT INTO source_output_transitions (
                         root_key, input_path, input_version, output_path, output_version
                     ) VALUES ($1, $2, $3, $2, $4) ON CONFLICT DO NOTHING",
                )
                .bind(root)
                .bind(path)
                .bind(previous)
                .bind(version)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
        })
    }

    pub(crate) async fn source_claim(&self, job: &str, path: &str) -> Result<Option<SourceClaim>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, Option<String>, bool)> = sqlx::query_as(
                "SELECT j.root_key, c.version, p.identity, r.mode = 'imported'
                 FROM source_claims c JOIN jobs j ON j.id = c.job_id
                 JOIN source_runs r ON r.job_id = c.job_id
                 LEFT JOIN job_path_identities p ON p.job_id = c.job_id AND p.path = c.path
                 WHERE c.job_id = $1 AND c.path = $2",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            let Some((root_key, version, observation, imported)) = row else {
                return Ok(None);
            };
            Ok(Some(SourceClaim {
                root_key,
                version,
                observation: observation
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?,
                imported,
            }))
        })
    }

    pub(crate) async fn archive_has_source_claim(&self, job: &str, album: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let claimed = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM archive_album_inputs a
                    JOIN source_claims c ON c.job_id = a.job_id AND c.path = a.path
                    WHERE a.job_id = $1 AND a.album_root = $2
                 )",
            )
            .bind(job)
            .bind(album)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(claimed)
        })
    }

    /// An ordinary claim may have pinned the path before album capture. Keep its
    /// first physical observation and bind the exact inventory version seen during capture.
    pub(crate) async fn bind_captured_archive_claims(
        &self,
        job: &str,
        root: &str,
        inputs: &[(String, String, String)],
    ) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let payload = serde_json::to_string(inputs)?;
        let rows = match &self.pool {
            Pool::Sqlite(_) => "SELECT value ->> 0, value ->> 1, value ->> 2 FROM json_each($3)",
            Pool::Postgres(_) => {
                "SELECT value ->> 0, value ->> 1, value ->> 2 FROM jsonb_array_elements(CAST($3 AS jsonb))"
            }
        };
        let sql = format!(
            "WITH captured(path, identity, version) AS ({rows})
             INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
             SELECT $1, f.id, f.path, 0, '', '' FROM captured c
             JOIN inventory_files f ON f.path = c.path AND f.identity = c.identity AND f.version = c.version
             JOIN source_claims s ON s.job_id = $1 AND s.path = c.path
             JOIN job_path_identities p ON p.job_id = $1 AND p.path = c.path
             WHERE f.root_key = $2 AND f.availability IN ('available', 'unreadable')
             ON CONFLICT (job_id, path) DO NOTHING"
        );
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let active = sqlx::query(
                "UPDATE jobs SET revision = revision WHERE id = $1 AND root_key = $2
                 AND kind = 'archive_albums' AND archive_inputs_sealed = 0
                 AND status = 'running' AND cancel_requested = 0",
            )
            .bind(job)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if active.rows_affected() == 1 {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(job)
                    .bind(root)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn source_transition_matches(
        &self,
        root: &str,
        path: &str,
        previous: &str,
        current: &str,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let matches: Option<i32> = sqlx::query_scalar(
                "WITH RECURSIVE outputs(path, version) AS (
                     SELECT CAST($2 AS TEXT), CAST($3 AS TEXT)
                     UNION
                     SELECT t.output_path, t.output_version FROM source_output_transitions t
                     JOIN outputs o ON o.path = t.input_path AND o.version = t.input_version
                     WHERE t.root_key = $1
                 )
                 SELECT 1 FROM outputs WHERE path = $2 AND version = $4 LIMIT 1",
            )
            .bind(root)
            .bind(path)
            .bind(previous)
            .bind(current)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(matches.is_some())
        })
    }

    /// Claim paths for an automation run. Replaying a page returns unfinished claims.
    pub async fn claim_source_page(
        &self,
        job: &Job,
        root_key: &str,
        candidates: &[(String, String)],
    ) -> Result<Vec<String>> {
        let candidates = candidates
            .iter()
            .map(|(path, version)| {
                (
                    path.as_str(),
                    ClaimCandidate {
                        version: Some(version),
                        observation: None,
                        imported: None,
                    },
                )
            })
            .collect();
        self.claim_source_candidates(job, root_key, candidates)
            .await
    }

    pub(crate) async fn claim_observed_source_page(
        &self,
        job: &Job,
        root: &str,
        candidates: &[(String, String, FileObservation)],
    ) -> Result<()> {
        let candidates = candidates
            .iter()
            .map(|(path, version, observation)| {
                (
                    path.as_str(),
                    ClaimCandidate {
                        version: Some(version),
                        observation: Some(observation),
                        imported: None,
                    },
                )
            })
            .collect();
        self.claim_source_candidates(job, root, candidates).await?;
        Ok(())
    }

    pub(crate) async fn claim_imported_source_page(
        &self,
        job: &Job,
        root_key: &str,
        candidates: &[(InventoryInput, Option<discovery::FileObservation>)],
    ) -> Result<()> {
        let candidates = candidates
            .iter()
            .map(|(input, observed)| {
                (
                    input.path.as_str(),
                    ClaimCandidate {
                        version: observed.as_ref().map(|file| file.version.as_str()),
                        observation: None,
                        imported: Some(input),
                    },
                )
            })
            .collect();
        self.claim_source_candidates(job, root_key, candidates)
            .await?;
        Ok(())
    }

    pub(crate) async fn claim_changing_source(
        &self,
        job: &Job,
        root: &str,
        path: &str,
        observed: &FileObservation,
    ) -> Result<bool> {
        let candidate = ClaimCandidate {
            version: None,
            observation: Some(observed),
            imported: None,
        };
        let claimed = self
            .claim_source_candidates(job, root, BTreeMap::from([(path, candidate)]))
            .await?;
        Ok(!claimed.is_empty())
    }

    async fn claim_source_candidates<'a>(
        &self,
        job: &Job,
        root_key: &str,
        candidates: BTreeMap<&'a str, ClaimCandidate<'a>>,
    ) -> Result<Vec<String>> {
        let Some(origin) = &job.origin else {
            return Ok(Vec::new());
        };
        let origin_json = serde_json::to_string(origin)?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root_key);
            // Result publication locks the same row before recording a terminal item.
            let active = sqlx::query(
                "UPDATE jobs SET revision = revision WHERE id = $1 AND root_key = $2
                 AND origin = $3 AND selection IS NULL AND status IN ('queued', 'running')",
            )
            .bind(&job.id)
            .bind(root_key)
            .bind(&origin_json)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !active {
                tx.commit().await?;
                return Ok(Vec::new());
            }
            let run: Option<(String, bool)> =
                sqlx::query_as("SELECT mode, sealed FROM source_runs WHERE job_id = $1")
                    .bind(&job.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((mode, sealed)) = run else {
                tx.commit().await?;
                return Ok(Vec::new());
            };
            let imported = mode == SourceRunMode::Imported.as_str();
            let incremental = mode == SourceRunMode::Incremental.as_str();
            let source_exists = guard_source!(tx, &origin.source_id, root_key, None::<i64>);
            let mut paths = Vec::new();
            for (
                path,
                ClaimCandidate {
                    version,
                    observation,
                    imported: evidence,
                },
            ) in candidates
            {
                if imported != evidence.is_some() {
                    continue;
                }
                if shadowed_path!(tx, root_key, &job.directory, path) {
                    continue;
                }
                let (claimed, terminal): (Option<String>, bool) = sqlx::query_as(
                    "SELECT (SELECT version FROM source_claims WHERE job_id = $1 AND path = $2),
                            EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2)",
                )
                .bind(&job.id)
                .bind(path)
                .fetch_one(&mut *tx)
                .await?;
                if terminal {
                    continue;
                }
                if let Some(claimed) = claimed {
                    if claimed == version.unwrap_or_default() {
                        paths.push(path.to_owned());
                    }
                    continue;
                }
                if sealed {
                    continue;
                }
                if let Some(candidate) = evidence {
                    if !contains_path(&job.directory, path) {
                        continue;
                    }
                    // Recheck the confirmed ID and physical evidence under the
                    // root lock, and keep the actual discovery version for replay.
                    let inserted = sqlx::query(
                        "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                         SELECT $1, f.id, f.path, f.revision, f.identity, $6
                         FROM inventory_files f WHERE f.root_key = $2 AND f.path = $3
                           AND f.id = $4 AND f.identity = $5 AND ($7 OR f.version = $6)
                           AND f.first_scan_job_id IS NOT NULL AND f.availability IN ('available', 'unreadable')
                           AND NOT EXISTS (
                               SELECT 1 FROM job_inventory_inputs i WHERE i.job_id = $1 AND i.file_id = f.id
                           )",
                    )
                    .bind(&job.id)
                    .bind(root_key)
                    .bind(path)
                    .bind(&candidate.file.id)
                    .bind(&candidate.file.identity)
                    .bind(version.unwrap_or(&candidate.file.version))
                    .bind(!candidate.file.identity.ends_with(":-"))
                    .execute(&mut *tx)
                    .await?;
                    if inserted.rows_affected() == 0 {
                        continue;
                    }
                }
                let changed = if let Some(version) = version
                    && source_exists
                {
                    claim_action!(
                        tx,
                        &origin.source_id,
                        kind_name(job.kind),
                        path,
                        version,
                        &job.id
                    )
                } else {
                    true
                };
                if !incremental || changed {
                    record_claim!(tx, &job.id, path, version.unwrap_or_default());
                    if !imported {
                        let bound = sqlx::query(
                            "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                             SELECT $1, f.id, f.path, 0, '', ''
                             FROM inventory_files f
                             WHERE f.root_key = $2 AND f.path = $3 AND f.version = $4
                               AND f.availability IN ('available', 'unreadable')
                             ON CONFLICT (job_id, path) DO NOTHING",
                        )
                        .bind(&job.id)
                        .bind(root_key)
                        .bind(path)
                        .bind(version)
                        .execute(&mut *tx)
                        .await?;
                        if bound.rows_affected() == 0
                            && let Some(observation) = observation
                        {
                            sqlx::query(
                                "INSERT INTO job_path_identities (job_id, path, identity) VALUES ($1, $2, $3)
                                 ON CONFLICT (job_id, path) DO UPDATE SET identity = excluded.identity
                                 WHERE job_path_identities.identity IS NULL",
                            )
                            .bind(&job.id)
                            .bind(path)
                            .bind(serde_json::to_string(observation)?)
                            .execute(&mut *tx)
                            .await?;
                        }
                    }
                    paths.push(path.to_owned());
                }
            }
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn source_version(&self, job_id: &str, path: &str) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let version = sqlx::query_scalar(
                "SELECT version FROM source_claims WHERE job_id = $1 AND path = $2",
            )
            .bind(job_id)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(version)
        })
    }

    /// Check for a result at the original input path. Output paths are historical data.
    pub async fn has_input_item(&self, job_id: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let exists =
                sqlx::query("SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2 LIMIT 1")
                    .bind(job_id)
                    .bind(path)
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_some();
            tx.commit().await?;
            Ok(exists)
        })
    }

    /// Recover claimed paths whose terminal item has yet to be recorded.
    pub async fn unprocessed_source_paths(
        &self,
        job_id: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths = sqlx::query_scalar(
                "SELECT c.path FROM source_claims c
                 WHERE c.job_id = $1 AND (CAST($2 AS TEXT) IS NULL OR c.path > $2)
                   AND NOT EXISTS (
                       SELECT 1 FROM job_items i WHERE i.job_id = c.job_id AND i.path = c.path
                   )
                 ORDER BY c.path LIMIT $3",
            )
            .bind(job_id)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn is_own_output(&self, root_key: &str, path: &str, version: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let exists = own_output!(tx, root_key, path, version);
            tx.commit().await?;
            Ok(exists)
        })
    }

    /// Only call after a rooted observation confirmed the path is absent.
    pub(crate) async fn is_own_watch_removal(
        &self,
        root: &str,
        path: &str,
        known: bool,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let own = sqlx::query_scalar(
                "SELECT ($3 OR EXISTS (SELECT 1 FROM own_removals WHERE root_key = $1 AND path = $2)
                     OR EXISTS (SELECT 1 FROM job_move_receipts WHERE root_key = $1 AND old_path = $2))
                     AND NOT EXISTS (SELECT 1 FROM inventory_files WHERE root_key = $1
                         AND (path = $2 OR substr(path, 1, length($2) + 1) = $2 || '/')
                         AND availability IN ('available', 'unreadable'))",
            )
            .bind(root)
            .bind(path)
            .bind(known)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(own)
        })
    }

    /// Complete a mutation and record the verified identity of its actual output.
    pub async fn complete_intent_observed(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(
            id,
            item,
            output_version,
            None,
            true,
            InventoryResult::default(),
        )
        .await
    }

    /// Record a result and any verified output while keeping the recovery checkpoint.
    pub async fn put_item_observed_retaining_intent(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(
            id,
            item,
            output_version,
            None,
            false,
            InventoryResult::default(),
        )
        .await
    }

    /// A verified tag write can replace the physical inode at the same path.
    #[cfg(test)]
    pub(crate) async fn complete_intent_observed_replacement(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        source_path: &str,
        original: &FileIdentity,
        replacement: &FileObservation,
    ) -> Result<()> {
        let change = FileTransition {
            source: source_path,
            original,
            replacement: Some(replacement),
        };
        self.put_item_observed(
            id,
            item,
            output_version,
            Some(change),
            true,
            InventoryResult::default(),
        )
        .await
    }

    pub(crate) async fn complete_inventory_item(
        &self,
        id: &str,
        item: &JobItem,
        file_id: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(
            id,
            item,
            None,
            None,
            true,
            InventoryResult {
                file_id,
                ..Default::default()
            },
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn complete_inventory_replacement(
        &self,
        id: &str,
        item: &JobItem,
        source_path: &str,
        original: &FileIdentity,
        replacement: &FileObservation,
        observation: &InventoryObservation,
        links: &[SourceLink],
    ) -> Result<()> {
        let ObservationChange::Write { version, .. } = &observation.change else {
            anyhow::bail!("invalid inventory replacement receipt");
        };
        let change = FileTransition {
            source: source_path,
            original,
            replacement: Some(replacement),
        };
        let file_id = observation.expected.as_ref().map(|file| file.id.as_str());
        self.put_item_observed(
            id,
            item,
            Some(version),
            Some(change),
            true,
            InventoryResult {
                observation: Some(observation),
                file_id,
                links,
                ..Default::default()
            },
        )
        .await
    }

    /// Record a verified physical move. The result path stays keyed to the
    /// original job input while the receipt identifies the physical source.
    pub async fn complete_inventory_move(
        &self,
        id: &str,
        item: &JobItem,
        (source, original): (&str, &FileIdentity),
        output_version: Option<&str>,
        observation: Option<&InventoryObservation>,
        retain_intent: bool,
    ) -> Result<()> {
        let change = FileTransition {
            source,
            original,
            replacement: None,
        };
        let file_id = observation.and_then(|observation| match &observation.change {
            ObservationChange::Move { prior, .. } => Some(prior.id.as_str()),
            _ => observation.expected.as_ref().map(|file| file.id.as_str()),
        });
        self.put_item_observed(
            id,
            item,
            output_version,
            Some(change),
            !retain_intent,
            InventoryResult {
                observation,
                file_id,
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn complete_archive_scope_move(
        &self,
        id: &str,
        item: &JobItem,
        (source, original): (&str, &FileIdentity),
        observation: &InventoryObservation,
        archive_scope: (&str, &str, &str),
    ) -> Result<()> {
        let ObservationChange::Move { version, .. } = &observation.change else {
            anyhow::bail!("Expected a verified archive move");
        };
        self.put_item_observed(
            id,
            item,
            Some(version),
            Some(FileTransition {
                source,
                original,
                replacement: None,
            }),
            false,
            InventoryResult {
                observation: Some(observation),
                archive_scope: Some(archive_scope),
                ..Default::default()
            },
        )
        .await
    }

    /// Record a verified copy or refresh an output after its paired lyric
    /// arrived. The audio move, if any, already has its own receipt.
    pub(crate) async fn record_album_output(
        &self,
        root: &str,
        observation: &InventoryObservation,
        created: bool,
    ) -> Result<FileVersion> {
        let ObservationChange::Read { version, .. } = &observation.change else {
            anyhow::bail!("expected a verified album output");
        };
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let receipt = super::inventory::publish(&mut tx, root, observation).await?;
            let Publish::Applied {
                file_id: Some(id), ..
            } = receipt
            else {
                anyhow::bail!("album output inventory changed");
            };
            let (revision, identity, published_version): (i64, String, String) = sqlx::query_as(
                "SELECT revision, identity, version FROM inventory_files WHERE id = $1",
            )
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
            if created {
                record_own_output!(tx, root, &observation.path, version);
            }
            tx.commit().await?;
            Ok(FileVersion {
                id,
                revision,
                identity,
                version: published_version,
            })
        })
    }

    async fn put_item_observed(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        movement: Option<FileTransition<'_>>,
        clear_intent: bool,
        inventory: InventoryResult<'_>,
    ) -> Result<()> {
        let version = output_version.filter(|_| !item.actual_path.is_empty());
        let movement = movement.filter(|change| {
            !item.actual_path.is_empty()
                && (change.source != item.actual_path || change.replacement.is_some())
        });
        if version.is_none()
            && movement.is_none()
            && inventory.observation.is_none()
            && inventory.file_id.is_none()
        {
            return if clear_intent {
                self.complete_intent(id, item).await
            } else {
                self.put_item(id, item).await
            };
        }
        with_source_write!(&self.pool, tx, pg, {
            let mut file_id = inventory.file_id.map(ToOwned::to_owned);
            let mut replaced_id = None;
            let mut published_inventory = false;
            let root: Option<Option<String>> =
                sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            ensure!(
                inventory.links.is_empty() || root.as_ref().is_some_and(Option::is_some),
                "source links require a root-scoped inventory publication",
            );
            if let Some(root) = root.flatten() {
                lock_root!(tx, pg, &root);
                if let Some(observation) = inventory.observation {
                    let Publish::Applied {
                        file_id: published,
                        replaced_file_id,
                        ..
                    } = super::inventory::publish(&mut tx, &root, observation).await?
                    else {
                        anyhow::bail!("inventory changed before publishing verified mutation");
                    };
                    if !inventory.links.is_empty() {
                        let published = published
                            .as_deref()
                            .context("verified tag output has no inventory ID for source links")?;
                        for link in inventory.links {
                            super::source_links::upsert(&mut tx, &root, published, link).await?;
                        }
                    }
                    if let Some((scope, expected, proof)) = inventory.archive_scope
                        && published.as_deref() == Some(expected)
                    {
                        super::archive_scope::record_primary_archive_scope!(
                            &mut *tx,
                            &root,
                            scope,
                            expected,
                            &observation.path,
                            proof
                        );
                    }
                    let prior = match &observation.change {
                        ObservationChange::Move { source, prior, .. } => {
                            Some((source.as_str(), prior))
                        }
                        ObservationChange::Write { .. } => observation
                            .expected
                            .as_ref()
                            .map(|prior| (observation.path.as_str(), prior)),
                        _ => None,
                    };
                    if let (Some((path, prior)), Some(published)) = (prior, published.as_deref()) {
                        Box::pin(bind_pending_inputs(
                            &mut *tx,
                            pg,
                            &root,
                            id,
                            path,
                            (prior, movement.as_ref().map(|change| change.original)),
                            published,
                        ))
                        .await?;
                    }
                    file_id = published.or(file_id);
                    replaced_id = replaced_file_id;
                    published_inventory = true;
                    if let ObservationChange::Move { source, prior, .. } = &observation.change {
                        sqlx::query(
                            "INSERT INTO own_removals (root_key, path, file_id, job_id) VALUES ($1, $2, $3, $4)
                             ON CONFLICT (root_key, path) DO UPDATE SET file_id = excluded.file_id, job_id = excluded.job_id",
                        )
                        .bind(&root)
                        .bind(source)
                        .bind(&prior.id)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                if let Some(change) = movement.as_ref() {
                    sqlx::query(
                        "INSERT INTO job_move_receipts (root_key, old_path, identity, job_id, actual_path, output_version, output_observation)
                         VALUES ($1, $2, $3, $4, $5, $6, $7)
                         ON CONFLICT (root_key, old_path, identity) DO UPDATE SET
                           job_id = excluded.job_id, actual_path = excluded.actual_path,
                           output_version = excluded.output_version,
                           output_observation = excluded.output_observation",
                    )
                    .bind(&root)
                    .bind(change.source)
                    .bind(serde_json::to_string(change.original)?)
                    .bind(id)
                    .bind(&item.actual_path)
                    .bind(version)
                    .bind(change.replacement.map(serde_json::to_string).transpose()?)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(version) = version {
                    sqlx::query(
                        "INSERT INTO source_output_transitions (
                         root_key, input_path, input_version, output_path, output_version
                     )
                     SELECT $1, $2, version, $3, $4 FROM source_claims
                     WHERE job_id = $5 AND path = $2
                     ON CONFLICT DO NOTHING",
                    )
                    .bind(&root)
                    .bind(&item.path)
                    .bind(&item.actual_path)
                    .bind(version)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                    let input: Option<String> = sqlx::query_scalar(
                        "SELECT version FROM source_claims WHERE job_id = $1 AND path = $2",
                    )
                    .bind(id)
                    .bind(&item.path)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let previous = input.as_deref().unwrap_or(version);
                    sqlx::query(
                        "INSERT INTO source_action_seen (source_id, action, path, version, job_id)
                         SELECT a.source_id, a.action, $4, $5, a.job_id
                         FROM source_action_seen a JOIN sources s ON a.source_id = s.id
                         WHERE s.root_key = $1 AND a.path = $2 AND a.version = $3
                           AND (s.directory = '' OR substr($4, 1, length(s.directory) + 1) = s.directory || '/')
                         ON CONFLICT (source_id, action, path) DO UPDATE SET
                             version = excluded.version, job_id = excluded.job_id",
                    )
                    .bind(&root)
                    .bind(&item.path)
                    .bind(previous)
                    .bind(&item.actual_path)
                    .bind(version)
                    .execute(&mut *tx)
                    .await?;
                    record_own_output!(tx, &root, &item.actual_path, version);
                }
            }
            // Archive progress commits before optional secondaries. The
            // normal completion still owns the final result and intent.
            if inventory.archive_scope.is_none() {
                write_file_item!(
                    &mut *tx,
                    id,
                    item,
                    file_id.as_deref(),
                    replaced_id.as_deref(),
                    None
                );
            }
            if let Some(change) = movement.filter(|change| change.replacement.is_none()) {
                super::sidecars::record_job_file_move!(
                    &mut *tx,
                    id,
                    &item.path,
                    change.source,
                    &item.actual_path,
                    change.original
                );
            }
            if clear_intent {
                delete_intent!(&mut *tx, id, &item.path);
            } else if published_inventory && inventory.archive_scope.is_none() {
                sqlx::query(
                    "UPDATE file_intents SET inventory_source = NULL, inventory_target = NULL
                     WHERE job_id = $1 AND path = $2",
                )
                .bind(id)
                .bind(&item.path)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}

async fn bind_pending_inputs<C: sqlx::Connection>(
    conn: &mut C,
    is_postgres: bool,
    root: &str,
    writer: &str,
    path: &str,
    (prior, original): (&FileVersion, Option<&FileIdentity>),
    published: &str,
) -> Result<()>
where
    for<'c> &'c mut C: Executor<'c, Database = C::Database>,
    <C::Database as Database>::Arguments: IntoArguments<C::Database>,
    for<'a> &'a str: Encode<'a, C::Database> + Type<C::Database>,
{
    macro_rules! bind_waiting {
        ($saved_identity:literal, $lock:literal) => {
            concat!(
                source_version_ancestors!("$1", "$3", "$4"),
                "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                 SELECT j.id, $5, $3, 0, '', '' FROM jobs j
                 WHERE j.root_key = $1 AND j.id <> $2
                   AND j.status IN ('queued', 'running', 'cancelled', 'interrupted')
                   AND NOT EXISTS (SELECT 1 FROM job_items i WHERE i.job_id = j.id AND i.path = $3)
                   AND (
                       (j.origin IS NULL AND EXISTS (
                           SELECT 1 FROM job_path_identities p
                           LEFT JOIN job_frozen_files f ON f.job_id = p.job_id AND f.path = p.path
                           WHERE p.job_id = j.id AND p.path = $3 AND (
                               (f.physical_id = $6 AND (f.version = $7
                                OR (f.version IS NULL AND $6 NOT LIKE '%:-')))
                               OR (f.job_id IS NULL AND p.identity IS NOT NULL AND $7 <> 'null' AND ",
                $saved_identity,
                ")
                           )
                       ))
                       OR (j.origin IS NOT NULL AND EXISTS (
                           SELECT 1 FROM source_claims c WHERE c.job_id = j.id AND c.path = $3
                             AND c.version IN (SELECT version FROM prior_versions)
                       ) AND NOT EXISTS (
                           SELECT 1 FROM source_runs r WHERE r.job_id = j.id AND r.mode = 'imported'
                       ))
                   )",
                $lock,
                " ON CONFLICT (job_id, path) DO NOTHING"
            )
        };
    }

    // Keep each matched job alive until its new reference commits. SQLite's write transaction covers this.
    let sql = if is_postgres {
        bind_waiting!(
            "CAST(p.identity AS jsonb) -> 'identity' = CAST(CAST($7 AS TEXT) AS jsonb)",
            " FOR KEY SHARE OF j"
        )
    } else {
        bind_waiting!("json_extract(p.identity, '$.identity') = $7", "")
    };
    let audio_version = serde_json::to_string(&original)?;
    sqlx::query(sql)
        .bind(root)
        .bind(writer)
        .bind(path)
        .bind(prior.version.as_str())
        .bind(published)
        .bind(prior.identity.as_str())
        .bind(audio_version.as_str())
        .execute(conn)
        .await?;
    Ok(())
}

fn validate_submission(source: &Source, job: &Job) -> Result<()> {
    ensure!(
        job.origin
            .as_ref()
            .is_some_and(|origin| origin.source_id == source.id),
        "job origin does not match source"
    );
    Ok(())
}

fn decode_source<R: Row>(row: &R) -> Result<Source>
where
    for<'r> &'r str: ColumnIndex<R> + Decode<'r, R::Database> + Type<R::Database>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
{
    Ok(Source {
        id: row.try_get("id")?,
        config: serde_json::from_str(row.try_get("config")?)?,
        root_key: row.try_get("root_key")?,
        revision: row.try_get("revision")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            jobs::{ItemStatus, JobStatus},
            refinement::Catalog,
            source_cache::{Confidence, MatchedSource},
            sources::{JobOrigin, Trigger},
        },
        infrastructure::filesystem::observe_identity,
    };

    const ROOT: &str = "test-library";
    const PATH: &str = "original.wav";

    async fn register_file(store: &Store, identity: &str, version: &str) -> Result<FileVersion> {
        store
            .observe_file(
                ROOT,
                &InventoryObservation {
                    path: PATH.into(),
                    expected: store.inventory_path(ROOT, PATH).await?,
                    change: ObservationChange::Read {
                        identity: identity.into(),
                        version: version.into(),
                        media: Default::default(),
                    },
                },
            )
            .await?;
        store.inventory_path(ROOT, PATH).await?.context("test file")
    }

    fn updated_item(path: &str) -> JobItem {
        let mut item = JobItem::failed(PATH.into(), "fixture");
        item.actual_path = path.into();
        item.status = ItemStatus::Updated;
        item.reason = None;
        item
    }

    fn assert_stable_input(input: &InventoryInput, id: &str) {
        assert_eq!(input.path, PATH);
        assert_eq!(input.file.id, id);
        assert_eq!(
            (
                input.file.revision,
                input.file.identity.as_str(),
                input.file.version.as_str()
            ),
            (0, "", "")
        );
    }

    #[tokio::test]
    async fn archive_discovery_seals_claims_without_advancing_the_source_cursor() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: ROOT.into(),
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let scan = queued(JobKind::Scan, String::new())?;
        store.create_scoped(&scan, ROOT).await?;
        store.set_status(&scan.id, JobStatus::Running, None).await?;
        let observation = InventoryObservation {
            path: PATH.into(),
            expected: None,
            change: ObservationChange::Read {
                identity: "audio-inode".into(),
                version: "audio-version".into(),
                media: Default::default(),
            },
        };
        store
            .record_scan_observation(
                ROOT,
                &scan.id,
                &observation,
                &updated_item(PATH),
                Some("audio-version"),
            )
            .await?;
        let file = store
            .inventory_path(ROOT, PATH)
            .await?
            .context("scanned file")?;
        let mut archive = queued(JobKind::ArchiveMusic, String::new())?;
        archive.trigger = crate::domain::jobs::JobTrigger::Automatic;
        archive.origin = Some(JobOrigin {
            source_id: source.id.clone(),
            trigger: Trigger::Discovery,
            batch_id: None,
        });
        archive.archive_music = Some(serde_json::from_str(r#"{"mode":"database","tracks":{}}"#)?);
        let id = archive.id.clone();
        assert!(
            store
                .publish_scan_entries(&scan, ROOT, &[(source, vec![archive])])
                .await?
        );
        assert!(store.automation_sealed(&id).await?);
        assert!(store.job_inputs_sealed(&id).await?);
        assert_eq!(store.unprocessed_source_paths(&id, None, 10).await?, [PATH]);
        let input = store
            .job_inventory_input(&id, PATH)
            .await?
            .context("sealed discovery input")?;
        assert_stable_input(&input, &file.id);
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM source_action_seen")
            .fetch_one(pool)
            .await?;
        assert_eq!(seen, 0);
        Ok(())
    }

    #[tokio::test]
    async fn verified_tag_source_link_rolls_back_with_result_and_replays() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        let prior = register_file(&store, "prior-inode", "prior-version").await?;
        let writer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
        store.save_intent(&writer.id, PATH, "checkpoint").await?;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"original")?;
        std::fs::write(root.join("staged.wav"), b"replacement")?;
        let original = observe_identity(&root, PATH)?;
        let output = observe_identity(&root, "staged.wav")?;
        let media = crate::domain::media::Media {
            album: Some("Record".into()),
            ..Default::default()
        };
        let link = SourceLink::new(
            MatchedSource {
                catalog: Catalog::Musicbrainz,
                album_id: "release".into(),
                track_id: Some("recording".into()),
                confidence: Confidence::Relaxed,
            },
            &media,
        );
        let old_link = SourceLink::new(
            MatchedSource {
                catalog: Catalog::Musicbrainz,
                album_id: "previous-release".into(),
                track_id: None,
                confidence: Confidence::Strict,
            },
            &Default::default(),
        );
        assert!(store.save_source_link(ROOT, &prior, &old_link).await?);
        let observation = InventoryObservation {
            path: PATH.into(),
            expected: Some(prior.clone()),
            change: ObservationChange::Write {
                identity: "replacement-inode".into(),
                version: "replacement-version".into(),
                media,
            },
        };
        let item = updated_item(PATH);
        let links = std::slice::from_ref(&link);
        sqlx::raw_sql(
            "CREATE TRIGGER block_linked_result BEFORE INSERT ON job_items
             WHEN EXISTS (SELECT 1 FROM source_links WHERE file_id = NEW.file_id AND album_id = 'release')
             BEGIN SELECT RAISE(ABORT, 'linked result rejected'); END",
        )
        .execute(pool)
        .await?;
        let error = store
            .complete_inventory_replacement(
                &writer.id,
                &item,
                PATH,
                &original.identity,
                &output,
                &observation,
                links,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("linked result rejected"));
        assert_eq!(store.inventory_path(ROOT, PATH).await?, Some(prior.clone()));
        assert_eq!(
            store
                .source_links(ROOT, &prior.id, Catalog::Musicbrainz)
                .await?,
            [old_link]
        );
        assert_eq!(
            store.file_intent(&writer.id, PATH).await?.as_deref(),
            Some("checkpoint")
        );

        sqlx::raw_sql("DROP TRIGGER block_linked_result")
            .execute(pool)
            .await?;
        store
            .complete_inventory_replacement(
                &writer.id,
                &item,
                PATH,
                &original.identity,
                &output,
                &observation,
                links,
            )
            .await?;
        let published = store.inventory_path(ROOT, PATH).await?.unwrap();
        assert_eq!(published.id, prior.id);
        assert_eq!(published.identity, "replacement-inode");
        assert_eq!(
            store
                .source_links(ROOT, &published.id, Catalog::Musicbrainz)
                .await?,
            [link]
        );
        assert!(store.file_intent(&writer.id, PATH).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn later_write_receipt_only_binds_matching_frozen_audio_on_resume() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"first audio")?;
        let original = observe_identity(&root, PATH)?;
        std::fs::write(root.join(PATH), b"same inode, other audio")?;
        let replaced = observe_identity(&root, PATH)?;
        std::fs::write(root.join("tagged.wav"), b"tagged")?;
        let output = observe_identity(&root, "tagged.wav")?;
        let mut inputs = Vec::new();
        for (physical, evidence, should_bind) in [
            ("10:20:-", Some(&replaced.identity), true),
            ("10:20:-", Some(&original.identity), false),
            ("10:21:-", Some(&replaced.identity), false),
            ("10:20:-", None, false),
            ("10:20:1:2", None, false),
        ] {
            let pending = queued(JobKind::GroupAlbums, String::new())?;
            store.create_scoped(&pending, ROOT).await?;
            let frozen = [(
                PATH.to_owned(),
                physical.to_owned(),
                evidence.map(serde_json::to_string).transpose()?,
            )];
            store
                .freeze_manual_inputs(&pending.id, ROOT, &frozen)
                .await?;
            store.seal_job_inputs(&pending.id).await?;
            assert!(store.request_cancel(&pending.id).await?);
            inputs.push((pending.id, should_bind));
        }
        let writer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
        let prior = register_file(&store, "10:20:-", "version-with-lyrics").await?;
        store
            .complete_inventory_replacement(
                &writer.id,
                &updated_item(PATH),
                PATH,
                &replaced.identity,
                &output,
                &InventoryObservation {
                    path: PATH.into(),
                    expected: Some(prior.clone()),
                    change: ObservationChange::Write {
                        identity: "10:22:-".into(),
                        version: "after-write".into(),
                        media: Default::default(),
                    },
                },
                &[],
            )
            .await?;
        for (job, should_bind) in inputs {
            assert!(store.resume(&job, ROOT).await?);
            let input = store.job_inventory_input(&job, PATH).await?;
            assert_eq!(
                input.as_ref().map(|saved| &saved.file.id),
                should_bind.then_some(&prior.id),
                "frozen evidence {:?}",
                store.frozen_file(&job, PATH).await?
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_move_bindings_survive_history_expiry_and_resume() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let writer = queued(JobKind::GroupAlbums, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
        let pending = queued(JobKind::Tag, String::new())?;
        let terminal = queued(JobKind::Tag, String::new())?;
        let foreign = queued(JobKind::Tag, String::new())?;
        for (job, root) in [
            (&pending, ROOT),
            (&terminal, ROOT),
            (&foreign, "another-root"),
        ] {
            store.create_scoped(job, root).await?;
            store
                .freeze_file_inputs(&job.id, root, &[(PATH.into(), Some("physical".into()))])
                .await?;
            store.seal_job_inputs(&job.id).await?;
        }
        store
            .put_item(&terminal.id, &JobItem::failed(PATH.into(), "fixture"))
            .await?;
        store.request_cancel(&pending.id).await?;

        let superseded = register_file(&store, "superseded", "previous").await?;
        let prebound = queued(JobKind::Tag, String::new())?;
        store
            .create_inventory_job(&prebound, ROOT, std::slice::from_ref(&superseded.id))
            .await?;
        let original = register_file(&store, "physical", "pre-move").await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"fixture")?;
        let physical = observe_identity(&root, PATH)?.identity;
        let destination = "moved.wav";
        store
            .complete_inventory_move(
                &writer.id,
                &updated_item(destination),
                (PATH, &physical),
                Some("post-move"),
                Some(&InventoryObservation {
                    path: destination.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: PATH.into(),
                        prior: original.clone(),
                        identity: original.identity.clone(),
                        version: "post-move".into(),
                        media: Default::default(),
                    },
                }),
                false,
            )
            .await?;

        // Expire only the completed writer, leaving the cancelled job eligible for Resume.
        store
            .set_status(&writer.id, JobStatus::Completed, None)
            .await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        sqlx::query("UPDATE jobs SET ended_at = 0 WHERE id = $1")
            .bind(&writer.id)
            .execute(pool)
            .await?;
        assert_eq!(store.prune_job_history(1, 10).await?, 1);
        assert!(
            store
                .file_transition(ROOT, PATH, &physical)
                .await?
                .is_none()
        );
        assert!(store.resume(&pending.id, ROOT).await?);
        let input = store
            .job_inventory_input(&pending.id, PATH)
            .await?
            .context("resumable target")?;
        assert_stable_input(&input, &original.id);
        let prebound = store
            .job_inventory_input(&prebound.id, PATH)
            .await?
            .context("existing binding")?;
        assert_eq!(prebound.file.id, superseded.id);
        assert_eq!(
            store
                .inventory_input(ROOT, &input.file.id)
                .await?
                .unwrap()
                .path,
            destination
        );
        assert!(
            store
                .job_inventory_input(&terminal.id, PATH)
                .await?
                .is_none()
        );
        assert!(
            store
                .job_inventory_input(&foreign.id, PATH)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_claims_bind_at_exact_version_and_verified_write() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: ROOT.into(),
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let new_job = || -> Result<Job> {
            let mut job = queued(JobKind::Tag, String::new())?;
            job.origin = Some(JobOrigin {
                source_id: source.id.clone(),
                trigger: Trigger::Manual,
                batch_id: None,
            });
            Ok(job)
        };
        let (early, stale, exact, imported) = (new_job()?, new_job()?, new_job()?, new_job()?);
        for job in [&early, &stale, &exact] {
            assert!(
                store
                    .start_automation(&source, job, SourceRunMode::WholeDirectory)
                    .await?
            );
        }
        assert!(
            store
                .start_automation(&source, &imported, SourceRunMode::Imported)
                .await?
        );
        for (job, version) in [(&early, "before"), (&stale, "old")] {
            assert_eq!(
                store
                    .claim_source_page(job, ROOT, &[(PATH.into(), version.into())])
                    .await?,
                [PATH]
            );
            assert!(store.job_inventory_input(&job.id, PATH).await?.is_none());
        }
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        sqlx::query("INSERT INTO source_claims (job_id, path, version) VALUES ($1, $2, 'before')")
            .bind(&imported.id)
            .bind(PATH)
            .execute(pool)
            .await?;
        let original = register_file(&store, "pre-write-inode", "before").await?;
        assert_eq!(
            store
                .claim_source_page(&exact, ROOT, &[(PATH.into(), "before".into())])
                .await?,
            [PATH]
        );
        let exact_before = store
            .job_inventory_input(&exact.id, PATH)
            .await?
            .context("exact claim")?;
        assert_stable_input(&exact_before, &original.id);

        let writer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"original")?;
        let physical = observe_identity(&root, PATH)?;
        std::fs::write(root.join("staged.wav"), b"replacement")?;
        let staged = observe_identity(&root, "staged.wav")?;
        store
            .complete_intent_observed_replacement(
                &writer.id,
                &updated_item(PATH),
                None,
                PATH,
                &physical.identity,
                &staged,
            )
            .await?;
        assert!(store.job_inventory_input(&early.id, PATH).await?.is_none());
        store
            .complete_inventory_replacement(
                &writer.id,
                &updated_item(PATH),
                PATH,
                &physical.identity,
                &staged,
                &InventoryObservation {
                    path: PATH.into(),
                    expected: Some(original.clone()),
                    change: ObservationChange::Write {
                        identity: "post-write-inode".into(),
                        version: "after".into(),
                        media: Default::default(),
                    },
                },
                &[],
            )
            .await?;
        let early = store
            .job_inventory_input(&early.id, PATH)
            .await?
            .context("early claim")?;
        assert_stable_input(&early, &original.id);
        assert_eq!(
            store.job_inventory_input(&exact.id, PATH).await?,
            Some(exact_before)
        );
        assert!(store.job_inventory_input(&stale.id, PATH).await?.is_none());
        assert!(store.unbound_imported_claim(&imported.id, PATH).await?);
        assert!(store.is_own_output(ROOT, PATH, "after").await?);
        Ok(())
    }

    #[tokio::test]
    async fn refreshing_a_claim_keeps_newer_seen_ownership_and_receipt_ancestry() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: ROOT.into(),
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let audio = tempfile::tempdir()?;
        let root = audio.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"audio")?;
        let observation = observe_identity(&root, PATH)?;
        let mut jobs = Vec::new();
        for (kind, version) in [
            (JobKind::GroupAlbums, "original"),
            (JobKind::GroupAlbums, "newer"),
            (JobKind::Tag, "original"),
        ] {
            let mut job = queued(kind, String::new())?;
            job.origin = Some(JobOrigin {
                source_id: source.id.clone(),
                trigger: Trigger::Manual,
                batch_id: None,
            });
            assert!(
                store
                    .start_automation(&source, &job, SourceRunMode::WholeDirectory)
                    .await?
            );
            store
                .claim_observed_source_page(
                    &job,
                    ROOT,
                    &[(PATH.into(), version.into(), observation.clone())],
                )
                .await?;
            jobs.push(job);
        }
        let [old, newer, tag] = jobs.as_slice() else {
            unreachable!();
        };
        let claim = store
            .source_claim(&old.id, PATH)
            .await?
            .context("source claim")?;
        assert_eq!(claim.observation.unwrap().identity, observation.identity);
        assert!(store.job_inventory_input(&old.id, PATH).await?.is_none());
        store.set_status(&old.id, JobStatus::Running, None).await?;
        assert!(
            store
                .refresh_source_version(old, ROOT, PATH, "original", "edited")
                .await?
        );
        assert!(
            !store
                .refresh_source_version(old, ROOT, PATH, "original", "stale")
                .await?
        );
        assert_eq!(
            store.source_version(&old.id, PATH).await?.as_deref(),
            Some("edited")
        );
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        let seen: (String, String) = sqlx::query_as(
            "SELECT job_id, version FROM source_action_seen WHERE source_id = $1 AND path = $2 AND action = 'group_albums'",
        ).bind(&source.id).bind(PATH).fetch_one(pool).await?;
        assert_eq!(seen, (newer.id.clone(), "newer".into()));
        assert_eq!(
            store.source_version(&tag.id, PATH).await?.as_deref(),
            Some("original")
        );

        let prior = register_file(&store, "pre-write-inode", "edited").await?;
        let publication = InventoryObservation {
            path: PATH.into(),
            expected: Some(prior.clone()),
            change: ObservationChange::Write {
                identity: "post-write-inode".into(),
                version: "output".into(),
                media: Default::default(),
            },
        };
        store
            .complete_inventory_replacement(
                &old.id,
                &updated_item(PATH),
                PATH,
                &observation.identity,
                &observation,
                &publication,
                &[],
            )
            .await?;
        assert!(
            store
                .source_transition_matches(ROOT, PATH, "original", "output")
                .await?
        );
        let bound = store
            .job_inventory_input(&tag.id, PATH)
            .await?
            .context("pending tag binding")?;
        assert_stable_input(&bound, &prior.id);
        assert!(store.job_inventory_input(&newer.id, PATH).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn album_capture_binds_preobserved_claim_only_at_exact_version() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: ROOT.into(),
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let mut album = queued(JobKind::ArchiveAlbums, String::new())?;
        album.origin = Some(JobOrigin {
            source_id: source.id.clone(),
            trigger: Trigger::Manual,
            batch_id: None,
        });
        assert!(
            store
                .start_automation(&source, &album, SourceRunMode::WholeDirectory)
                .await?
        );
        store
            .set_status(&album.id, JobStatus::Running, None)
            .await?;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"audio")?;
        let observation = observe_identity(&root, PATH)?;
        store
            .claim_observed_source_page(
                &album,
                ROOT,
                &[(PATH.into(), "discovered".into(), observation)],
            )
            .await?;
        let current = register_file(&store, "same-album-inode", "captured").await?;
        store
            .freeze_file_inputs(&album.id, ROOT, &[(PATH.into(), None)])
            .await?;
        for (identity, version) in [
            ("same-album-inode", "discovered"),
            ("other-inode", "captured"),
        ] {
            store
                .bind_captured_archive_claims(
                    &album.id,
                    ROOT,
                    &[(PATH.into(), identity.into(), version.into())],
                )
                .await?;
            assert!(store.job_inventory_input(&album.id, PATH).await?.is_none());
        }
        store
            .bind_captured_archive_claims(
                &album.id,
                ROOT,
                &[(PATH.into(), "same-album-inode".into(), "captured".into())],
            )
            .await?;
        let bound = store
            .job_inventory_input(&album.id, PATH)
            .await?
            .context("captured archive binding")?;
        assert_stable_input(&bound, &current.id);
        Ok(())
    }
}
