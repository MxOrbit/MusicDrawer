use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use sqlx::{ColumnIndex, Decode, Row, Type};

use crate::domain::{
    jobs::{ItemStatus, Job, JobItem, JobKind, TagSelection},
    sources::Source,
};

use super::{Pool, Store, postgres, sqlite, status_name};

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

macro_rules! claim_candidate {
    ($tx:ident, $source_id:expr, $root:expr, $path:expr, $version:expr) => {{
        let changed = sqlx::query(
            "INSERT INTO source_seen (source_id, path, version) VALUES ($1, $2, $3)
             ON CONFLICT (source_id, path) DO UPDATE SET version = excluded.version
             WHERE source_seen.version <> excluded.version",
        )
        .bind($source_id)
        .bind($path)
        .bind($version)
        .execute(&mut *$tx)
        .await?
        .rows_affected()
            == 1;
        changed && !own_output!($tx, $root, $path, $version)
    }};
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

impl Store {
    pub async fn sources(&self) -> Result<Vec<Source>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows =
                sqlx::query("SELECT id, config, root_key, revision FROM sources ORDER BY id")
                    .fetch_all(&mut *tx)
                    .await?;
            tx.commit().await?;
            rows.iter().map(decode_source).collect()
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

    pub async fn create_source(&self, source: &Source) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO sources (id, config, root_key, directory, revision)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&source.id)
            .bind(serde_json::to_string(&source.config)?)
            .bind(&source.root_key)
            .bind(&source.config.directory)
            .bind(source.revision)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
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

    /// Claim watch candidates and enqueue their exact selection in one transaction.
    pub async fn enqueue_source(
        &self,
        source: &Source,
        job: &Job,
        candidates: &[(String, String)],
        allow_empty: bool,
    ) -> Result<Option<Job>> {
        let candidates = candidate_versions(candidates);
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            if !guard_source!(tx, &source.id, &source.root_key, Some(source.revision)) {
                tx.commit().await?;
                return Ok(None);
            }
            validate_submission(source, job)?;
            let mut selected = Vec::new();
            for (&path, &version) in &candidates {
                if claim_candidate!(tx, &source.id, &source.root_key, path, version) {
                    selected.push((path, version));
                }
            }
            if selected.is_empty() && !allow_empty {
                tx.commit().await?;
                return Ok(None);
            }
            let mut queued = job.clone();
            queued.selection = Some(TagSelection::Paths {
                paths: selected
                    .iter()
                    .map(|(path, _)| (*path).to_owned())
                    .collect(),
            });
            insert_job!(&mut *tx, &queued, Some(source.root_key.as_str()));
            for (path, version) in selected {
                record_claim!(tx, &job.id, path, version);
            }
            tx.commit().await?;
            Ok(Some(queued))
        })
    }

    /// Queue a source scan before discovery. The worker claims finite pages.
    pub async fn start_source_scan(&self, source: &Source, job: &Job) -> Result<bool> {
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, &source.root_key);
            let current = guard_source!(tx, &source.id, &source.root_key, Some(source.revision));
            if current {
                validate_submission(source, job)?;
                let mut queued = job.clone();
                queued.selection = None;
                insert_job!(&mut *tx, &queued, Some(source.root_key.as_str()));
            }
            tx.commit().await?;
            Ok(current)
        })
    }

    /// Claim paths for a queued scan. Replaying a page returns unfinished claims.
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
            let source_exists = guard_source!(tx, &origin.source_id, root_key, None::<i64>);
            let mut paths = Vec::new();
            for (&path, &version) in &candidates {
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
                if source_exists && claim_candidate!(tx, &origin.source_id, root_key, path, version)
                {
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
        self.put_item_observed(id, item, output_version, true).await
    }

    /// Record a result and any verified output while keeping the recovery checkpoint.
    pub async fn put_item_observed_retaining_intent(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
    ) -> Result<()> {
        self.put_item_observed(id, item, output_version, false)
            .await
    }

    async fn put_item_observed(
        &self,
        id: &str,
        item: &JobItem,
        output_version: Option<&str>,
        clear_intent: bool,
    ) -> Result<()> {
        let Some(version) = output_version.filter(|_| !item.actual_path.is_empty()) else {
            return if clear_intent {
                self.complete_intent(id, item).await
            } else {
                self.put_item(id, item).await
            };
        };
        with_source_write!(&self.pool, tx, pg, {
            let root: Option<Option<String>> =
                sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(root) = root.flatten() {
                lock_root!(tx, pg, &root);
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
                .bind(root)
                .bind(&item.actual_path)
                .bind(version)
                .execute(&mut *tx)
                .await?;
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
