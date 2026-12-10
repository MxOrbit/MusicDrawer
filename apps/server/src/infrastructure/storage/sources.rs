use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use sqlx::{ColumnIndex, Decode, Row, Type};

use crate::domain::{
    jobs::{ItemStatus, Job, JobItem, JobKind},
    sources::{Source, SourceRunMode},
};
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

use super::{Pool, Store, postgres, sqlite, status_name};

struct FileTransition<'a> {
    source: &'a str,
    original: &'a FileIdentity,
    replacement: Option<&'a FileObservation>,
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
    ($tx:ident, $source:expr, $job:expr, $mode:expr, $settings:expr, $wait:expr, $sealed:expr) => {{
        insert_job!(&mut *$tx, $job, Some($source.root_key.as_str()));
        sqlx::query(
            "INSERT INTO source_runs (job_id, source_id, action, mode, settings, grace_seconds,
                wait_for, catch_up, sealed) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(&$job.id)
        .bind(&$source.id)
        .bind(kind_name($job.kind))
        .bind($mode.as_str())
        .bind($settings)
        .bind(i64::from($source.config.grace_seconds))
        .bind($wait)
        .bind($wait.is_some())
        .bind($sealed)
        .execute(&mut *$tx)
        .await?;
    }};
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
                         AND j.status IN ('cancelled','failed'))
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
               AND substr($3, 1, length(directory) + 1) = directory || '/'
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

fn schedule_settings(source: &Source, kind: JobKind) -> Result<Option<String>> {
    source
        .config
        .rule(kind)
        .map(|rule| serde_json::to_string(&(&rule.action, rule.scope)))
        .transpose()
        .map_err(Into::into)
}

fn kind_name(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Scan => "scan",
        JobKind::Tag => "tag",
        JobKind::Rename => "rename",
        JobKind::GroupAlbums => "group_albums",
        JobKind::ArchiveTracks => "archive_tracks",
        JobKind::ArchiveAlbums => "archive_albums",
        JobKind::FindDuplicates => "find_duplicates",
        JobKind::Refine => "refine",
    }
}

impl Store {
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
            let rows = sqlx::query(
                "SELECT id, config, root_key, revision FROM sources WHERE root_key = $1 ORDER BY id",
            )
            .bind(root_key)
            .fetch_all(pool)
            .await?;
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

    pub async fn enqueue_watch_scan(
        &self,
        source: &Source,
        job: &Job,
        entries: &[(String, String)],
    ) -> Result<bool> {
        validate_submission(source, job)?;
        if !source.config.watch_enabled() {
            return Ok(false);
        }
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            if !guard_source!(tx, &source.id, &source.root_key, Some(source.revision)) {
                tx.commit().await?;
                return Ok(false);
            }
            let mut selected = Vec::new();
            for (path, version) in candidate_versions(entries) {
                if !shadowed_path!(tx, &source.root_key, &source.config.directory, path)
                    && !own_output!(tx, &source.root_key, path, version)
                    && claim_action!(tx, &source.id, "scan", path, version, &job.id)
                {
                    selected.push((path, version));
                }
            }
            if selected.is_empty() {
                tx.commit().await?;
                return Ok(false);
            }
            insert_run!(
                tx,
                source,
                job,
                SourceRunMode::Incremental,
                None::<&str>,
                None::<&str>,
                true
            );
            for (path, version) in selected {
                record_claim!(tx, &job.id, path, version);
            }
            tx.commit().await?;
            Ok(true)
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
                let settings = schedule_settings(source, job.kind)?;
                insert_run!(
                    tx,
                    source,
                    job,
                    mode,
                    settings.as_deref(),
                    None::<&str>,
                    false
                );
            }
            tx.commit().await?;
            Ok(current)
        })
    }

    /// A rule and due time can submit once. At most one follow-up waits for an
    /// overlapping run with the same saved settings.
    pub(crate) async fn schedule_automation(
        &self,
        source: &Source,
        job: &Job,
        mode: SourceRunMode,
        settings: &str,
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
            let active: Option<(String, bool)> = sqlx::query_as(
                "SELECT r.job_id, r.catch_up FROM source_runs r JOIN jobs j ON j.id = r.job_id
                 WHERE r.source_id = $1 AND r.action = $2 AND r.settings = $3
                   AND j.status IN ('queued','running')
                 ORDER BY r.catch_up DESC, j.created_at DESC, j.id DESC LIMIT 1",
            )
            .bind(&source.id)
            .bind(kind_name(job.kind))
            .bind(settings)
            .fetch_optional(&mut *tx)
            .await?;
            let enqueued = match active {
                Some((_, true)) => false,
                Some((wait_for, false)) if job.kind == JobKind::Tag => {
                    insert_run!(
                        tx,
                        source,
                        job,
                        SourceRunMode::Incremental,
                        Some(settings),
                        Some(wait_for.as_str()),
                        false
                    );
                    true
                }
                Some(_) => false,
                None => {
                    insert_run!(tx, source, job, mode, Some(settings), None::<&str>, false);
                    true
                }
            };
            tx.commit().await?;
            Ok(enqueued)
        })
    }

    pub(crate) async fn automation_ready(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM source_runs r JOIN jobs j ON j.id = r.wait_for
                 WHERE r.job_id = $1 AND j.status IN ('queued','running')",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?;
            Ok(waiting.is_none())
        })
    }

    pub(crate) async fn automation_grace(&self, id: &str) -> Result<Option<u64>> {
        with_pool!(&self.pool, pool, {
            let grace: Option<i64> =
                sqlx::query_scalar("SELECT grace_seconds FROM source_runs WHERE job_id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
            Ok(grace.map(u64::try_from).transpose()?)
        })
    }

    pub(crate) async fn automation_sealed(&self, id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let sealed: Option<bool> =
                sqlx::query_scalar("SELECT sealed FROM source_runs WHERE job_id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
            Ok(sealed.unwrap_or(false))
        })
    }

    pub async fn seal_automation(&self, id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            sqlx::query("UPDATE source_runs SET sealed = TRUE WHERE job_id = $1")
                .bind(id)
                .execute(pool)
                .await?;
            Ok(())
        })
    }

    pub(crate) async fn source_tag_pending(
        &self,
        root: &str,
        source: &str,
        path: &str,
        version: &str,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let pending: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM source_runs r JOIN jobs j ON j.id = r.job_id
                 JOIN source_claims c ON c.job_id = j.id
                 WHERE r.source_id = $1 AND r.action = 'tag' AND j.root_key = $2
                   AND c.path = $3 AND c.version = $4 AND j.status IN ('queued','running')
                   AND NOT EXISTS (SELECT 1 FROM job_items i WHERE i.job_id = j.id AND i.path = c.path)
                 LIMIT 1",
            )
            .bind(source)
            .bind(root)
            .bind(path)
            .bind(version)
            .fetch_optional(pool)
            .await?;
            Ok(pending.is_some())
        })
    }

    pub(crate) async fn stage_scan_entries(
        &self,
        scan: &str,
        entries: &[(String, String)],
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            for (path, version) in entries {
                sqlx::query(
                    "INSERT INTO source_scan_entries (job_id, path, version) VALUES ($1,$2,$3)
                     ON CONFLICT (job_id, path) DO NOTHING",
                )
                .bind(scan)
                .bind(path)
                .bind(version)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Publish a library scan and all runs it discovered atomically. This
    /// is safe to replay if execution stops before recording scan completion.
    pub(crate) async fn publish_scan_entries(
        &self,
        scan: &Job,
        root: &str,
        jobs: &[(Source, Vec<Job>)],
    ) -> Result<bool> {
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let current = sqlx::query(
                "UPDATE jobs SET status = status WHERE id = $1 AND root_key = $2
                 AND status = 'running' AND cancel_requested = 0",
            )
            .bind(&scan.id)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if current.rows_affected() == 0 {
                tx.commit().await?;
                return Ok(true);
            }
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
            if scan.origin.is_some() {
                sqlx::query(
                    "DELETE FROM source_scan_entries
                     WHERE job_id = $1 AND EXISTS (
                         SELECT 1 FROM sources WHERE root_key = $2 AND directory <> $3
                           AND ($3 = '' OR substr(directory, 1, length($3) + 1) = $3 || '/')
                           AND substr(source_scan_entries.path, 1, length(directory) + 1) = directory || '/'
                     )",
                )
                .bind(&scan.id)
                .bind(root)
                .bind(&scan.directory)
                .execute(&mut *tx)
                .await?;
            }
            for (source, jobs) in jobs {
                for job in jobs {
                    insert_run!(
                        tx,
                        source,
                        job,
                        SourceRunMode::Incremental,
                        None::<&str>,
                        None::<&str>,
                        true
                    );
                    let selected = sqlx::query(
                        "INSERT INTO source_claims (job_id, path, version)
                         SELECT $1, e.path, e.version FROM source_scan_entries e
                         WHERE e.job_id = $2
                           AND $3 = (
                               SELECT s.id FROM sources s
                               WHERE s.root_key = $4 AND (s.directory = ''
                                   OR substr(e.path, 1, length(s.directory) + 1) = s.directory || '/')
                               ORDER BY length(s.directory) DESC, s.id LIMIT 1
                           )
                           AND NOT EXISTS (
                               SELECT 1 FROM library_imports l WHERE l.root_key = $4 AND l.path = e.path
                           )
                           AND NOT EXISTS (
                               SELECT 1 FROM source_action_seen a
                               WHERE a.source_id = $3 AND a.action = $5
                                 AND a.path = e.path AND a.version = e.version
                           )",
                    )
                    .bind(&job.id)
                    .bind(&scan.id)
                    .bind(&source.id)
                    .bind(root)
                    .bind(kind_name(job.kind))
                    .execute(&mut *tx)
                    .await?;
                    if selected.rows_affected() == 0 {
                        sqlx::query("DELETE FROM jobs WHERE id = $1")
                            .bind(&job.id)
                            .execute(&mut *tx)
                            .await?;
                        continue;
                    }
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
            sqlx::query(
                "INSERT INTO library_imports (root_key, path, version)
                 SELECT $1,path,version FROM source_scan_entries WHERE job_id = $2
                 ON CONFLICT (root_key, path) DO UPDATE SET version = excluded.version",
            )
            .bind(root)
            .bind(&scan.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM source_scan_entries WHERE job_id = $1")
                .bind(&scan.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    /// Refresh a Tag claim after the caller reopens the same physical file.
    /// A later claim from another run must keep its own progress.
    pub(crate) async fn refresh_source_tag_version(
        &self,
        job: &Job,
        original: &str,
        observed_path: &str,
        previous: &str,
        version: &str,
    ) -> Result<bool> {
        let Some(origin) = &job.origin else {
            return Ok(false);
        };
        ensure!(
            job.kind == JobKind::Tag,
            "only tagging can refresh a source claim"
        );
        with_source_write!(&self.pool, tx, _pg, {
            let updated = sqlx::query(
                "UPDATE source_claims SET version = $4
                 WHERE job_id = $1 AND path = $2 AND version = $3
                   AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND status = 'running'
                               AND cancel_requested = 0)
                   AND NOT EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2)",
            )
            .bind(&job.id)
            .bind(original)
            .bind(previous)
            .bind(version)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 1 {
                sqlx::query(
                    "UPDATE source_action_seen SET version = $5
                     WHERE source_id = $1 AND job_id = $2 AND action = 'tag' AND version = $3
                       AND (path = $4 OR path = $6)",
                )
                .bind(&origin.source_id)
                .bind(&job.id)
                .bind(previous)
                .bind(original)
                .bind(version)
                .bind(observed_path)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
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
            .fetch_optional(pool)
            .await?;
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
        let Some(origin) = &job.origin else {
            return Ok(Vec::new());
        };
        let candidates = candidate_versions(candidates);
        let origin_json = serde_json::to_string(origin)?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root_key);
            let active = sqlx::query(
                "SELECT 1 FROM jobs WHERE id = $1 AND root_key = $2 AND origin = $3
                 AND selection IS NULL AND status IN ('queued', 'running')",
            )
            .bind(&job.id)
            .bind(root_key)
            .bind(&origin_json)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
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
            let source_exists = guard_source!(tx, &origin.source_id, root_key, None::<i64>);
            let mut paths = Vec::new();
            for (&path, &version) in &candidates {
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
                    if claimed == version {
                        paths.push(path.to_owned());
                    }
                    continue;
                }
                if sealed {
                    continue;
                }
                let should_claim = if mode == SourceRunMode::Imported.as_str() {
                    sqlx::query("SELECT 1 FROM library_imports WHERE root_key = $1 AND path = $2")
                        .bind(root_key)
                        .bind(path)
                        .fetch_optional(&mut *tx)
                        .await?
                        .is_some()
                } else {
                    true
                };
                let incremental = mode == SourceRunMode::Incremental.as_str();
                let changed = if should_claim && source_exists {
                    claim_action!(
                        tx,
                        &origin.source_id,
                        kind_name(job.kind),
                        path,
                        version,
                        &job.id
                    )
                } else {
                    !source_exists
                };
                if should_claim && (!incremental || changed) {
                    record_claim!(tx, &job.id, path, version);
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

    /// Check for a terminal item at the exact claimed path.
    pub async fn has_source_item(&self, job_id: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let exists = sqlx::query("SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2")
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

    /// Complete a mutation and record the verified identity of its actual output.
    pub async fn complete_intent_observed(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(id, item, output_version, None, true)
            .await
    }

    /// `source_path` identifies the physical move, while `item.path` remains the
    /// original job input and the key of its durable checkpoint.
    pub async fn complete_intent_observed_move_from(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        source_path: &str,
        identity: &FileIdentity,
    ) -> Result<()> {
        let change = FileTransition {
            source: source_path,
            original: identity,
            replacement: None,
        };
        self.put_item_observed(id, item, output_version, Some(change), true)
            .await
    }

    /// Record a result and any verified output while keeping the recovery checkpoint.
    pub async fn put_item_observed_retaining_intent(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(id, item, output_version, None, false)
            .await
    }

    pub async fn put_item_observed_move_from_retaining_intent(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        source_path: &str,
        identity: &FileIdentity,
    ) -> Result<()> {
        let change = FileTransition {
            source: source_path,
            original: identity,
            replacement: None,
        };
        self.put_item_observed(id, item, output_version, Some(change), false)
            .await
    }

    /// A verified tag write can replace the physical inode at the same path.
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
        self.put_item_observed(id, item, output_version, Some(change), true)
            .await
    }

    async fn put_item_observed(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        movement: Option<FileTransition<'_>>,
        clear_intent: bool,
    ) -> Result<()> {
        let version = output_version.filter(|_| !item.actual_path.is_empty());
        let movement = movement.filter(|change| {
            !item.actual_path.is_empty()
                && (change.source != item.actual_path || change.replacement.is_some())
        });
        if version.is_none() && movement.is_none() {
            return if clear_intent {
                self.complete_intent(id, item).await
            } else {
                self.put_item(id, item).await
            };
        }
        with_source_write!(&self.pool, tx, pg, {
            let root: Option<Option<String>> =
                sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(root) = root.flatten() {
                lock_root!(tx, pg, &root);
                if let Some(change) = movement {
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
                    sqlx::query(
                        "INSERT INTO library_imports (root_key, path, version)
                         SELECT root_key, $4, $5 FROM library_imports
                         WHERE root_key = $1 AND path = $2 AND version = $3
                         ON CONFLICT (root_key, path) DO UPDATE SET version = excluded.version",
                    )
                    .bind(&root)
                    .bind(&item.path)
                    .bind(previous)
                    .bind(&item.actual_path)
                    .bind(version)
                    .execute(&mut *tx)
                    .await?;
                    if item.path != item.actual_path {
                        sqlx::query(
                            "DELETE FROM library_imports WHERE root_key = $1 AND path = $2 AND version = $3",
                        )
                        .bind(&root)
                        .bind(&item.path)
                        .bind(previous)
                        .execute(&mut *tx)
                        .await?;
                    }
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
                    .bind(&root)
                    .bind(&item.actual_path)
                    .bind(version)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            write_item!(&mut *tx, id, item);
            if clear_intent {
                delete_intent!(&mut *tx, id, &item.path);
            }
            tx.commit().await?;
            Ok(())
        })
    }
}

fn candidate_versions(candidates: &[(String, String)]) -> BTreeMap<&str, &str> {
    // The last observation wins if a page includes the same path twice.
    candidates
        .iter()
        .map(|(path, version)| (path.as_str(), version.as_str()))
        .collect()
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
