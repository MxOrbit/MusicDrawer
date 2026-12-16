use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use sqlx::{ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, Row, Type};

use crate::domain::{
    inventory::{FileVersion, InventoryInput, InventoryObservation, ObservationChange, Publish},
    jobs::{Job, JobItem},
    source_cache::SourceLink,
    sources::{Source, SourceConfig, StepMode, contains_path},
};
use crate::infrastructure::discovery;
use crate::infrastructure::filesystem::{FileIdentity, FileObservation};

use super::{Pool, Store, postgres, sidecars::path_key, sqlite};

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

mod plans;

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

mod scan;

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

// The root lock protects the current plan configuration while a frozen job
// claims work. Paused steps keep their progress and retired steps may finish.
macro_rules! source_step_exists {
    ($tx:ident, $root:expr, $origin:expr, $step:expr) => {{
        let config: Option<String> =
            sqlx::query_scalar("SELECT config FROM sources WHERE id = $1 AND root_key = $2")
                .bind(&$origin.source_id)
                .bind($root)
                .fetch_optional(&mut *$tx)
                .await?;
        let config = config
            .as_deref()
            .map(serde_json::from_str::<SourceConfig>)
            .transpose()?;
        config.is_some_and(|config| {
            config.plans.iter().any(|plan| {
                plan.id == $origin.plan_id && plan.steps.iter().any(|step| step.id == $step)
            })
        })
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

macro_rules! claim_step {
    ($tx:ident, $origin:expr, $step:expr, $path:expr, $version:expr, $job:expr) => {
        sqlx::query(
            "INSERT INTO source_step_seen (source_id, plan_id, step_id, path, version, job_id)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (source_id, plan_id, step_id, path) DO UPDATE
             SET version = excluded.version, job_id = excluded.job_id
             WHERE source_step_seen.version <> excluded.version OR (
                 EXISTS (SELECT 1 FROM jobs j WHERE j.id = source_step_seen.job_id
                         AND j.status IN ('cancelled','failed','interrupted'))
                 AND NOT EXISTS (
                     SELECT 1 FROM job_items i WHERE i.job_id = source_step_seen.job_id
                       AND i.path = source_step_seen.path
                 )
             )",
        )
        .bind(&$origin.source_id)
        .bind(&$origin.plan_id)
        .bind($step)
        .bind($path)
        .bind($version)
        .bind($job)
        .execute(&mut *$tx)
        .await?
        .rows_affected()
            == 1
    };
}

impl Store {
    pub(crate) async fn settle_source_claim(
        &self,
        job: &Job,
        root: &str,
        path: &str,
        version: &str,
    ) -> Result<bool> {
        let origin = job.origin.as_ref().context("missing job origin")?;
        let step = origin
            .step_id
            .as_deref()
            .context("missing automation step")?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let incremental: bool = sqlx::query_scalar(
                "SELECT mode = 'incremental' FROM source_runs
                 WHERE job_id = $1 AND source_id = $2 AND plan_id = $3 AND step_id = $4",
            )
            .bind(&job.id)
            .bind(&origin.source_id)
            .bind(&origin.plan_id)
            .bind(step)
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
            let exists = source_step_exists!(tx, root, origin, step);
            let changed = !exists || claim_step!(tx, origin, step, path, version, &job.id);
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
                "UPDATE jobs SET inputs_sealed = CASE WHEN kind = 'archive_music' THEN inputs_sealed ELSE TRUE END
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
        let step = origin
            .step_id
            .as_deref()
            .context("missing automation step")?;
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root);
            let running = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND root_key = $2 AND status = 'running' AND cancel_requested = 0
                   AND EXISTS (SELECT 1 FROM source_runs WHERE job_id = $1
                       AND mode <> 'imported' AND source_id = $3 AND plan_id = $4 AND step_id = $5)",
            )
            .bind(&job.id)
            .bind(root)
            .bind(&origin.source_id)
            .bind(&origin.plan_id)
            .bind(step)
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
                    "UPDATE source_step_seen SET version = $5
                     WHERE source_id = $1 AND job_id = $2 AND version = $3 AND path = $4
                       AND plan_id = $6 AND step_id = $7",
                )
                .bind(&origin.source_id)
                .bind(&job.id)
                .bind(previous)
                .bind(path)
                .bind(version)
                .bind(&origin.plan_id)
                .bind(step)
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

    /// Claim a directory scan page with the observation captured for each file.
    pub async fn claim_observed_source_page(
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
        self.claim_source_candidates(job, root, BTreeMap::from([(path, candidate)]))
            .await
    }

    async fn claim_source_candidates<'a>(
        &self,
        job: &Job,
        root_key: &str,
        candidates: BTreeMap<&'a str, ClaimCandidate<'a>>,
    ) -> Result<bool> {
        let Some(origin) = &job.origin else {
            return Ok(false);
        };
        let step = origin
            .step_id
            .as_deref()
            .context("missing automation step")?;
        let origin_json = serde_json::to_string(origin)?;
        let ignored = job.automation_ignore();
        with_source_write!(&self.pool, tx, pg, {
            lock_root!(tx, pg, root_key);
            // Result publication locks the same row before recording a terminal item.
            let active = sqlx::query(
                "UPDATE jobs SET revision = revision WHERE id = $1 AND root_key = $2
                 AND origin = $3 AND selection IS NULL AND status IN ('queued', 'running')
                 AND cancel_requested = 0",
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
                return Ok(false);
            }
            let run: Option<(String, bool)> =
                sqlx::query_as("SELECT mode, sealed FROM source_runs WHERE job_id = $1")
                    .bind(&job.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((mode, sealed)) = run else {
                tx.commit().await?;
                return Ok(false);
            };
            let imported = mode == StepMode::Imported.as_str();
            let incremental = mode == StepMode::Incremental.as_str();
            let step_exists = source_step_exists!(tx, root_key, origin, step);
            let mut accepted = false;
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
                if !contains_path(&job.directory, path) || ignored(path) {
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
                        accepted = true;
                    }
                    continue;
                }
                if sealed {
                    continue;
                }
                if let Some(candidate) = evidence {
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
                    && step_exists
                {
                    claim_step!(tx, origin, step, path, version, &job.id)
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
                            bind_path_observation!(&mut *tx, &job.id, path, observation);
                        }
                    }
                    accepted = true;
                }
            }
            tx.commit().await?;
            Ok(accepted)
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
        if let Some(observation) = observation {
            ensure!(
                observation.path == item.actual_path
                    && match &observation.change {
                        ObservationChange::Move { source: from, .. } => from == source,
                        ObservationChange::Read { .. } => true,
                        _ => false,
                    },
                "inventory observation does not match the verified move"
            );
        }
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

    pub(crate) async fn complete_inventory_assembly(
        &self,
        id: &str,
        item: &JobItem,
        (source, original, replacement): (&str, &FileIdentity, &FileObservation),
        observation: &InventoryObservation,
        retain_intent: bool,
        archive_scope: Option<(&str, &str, &str)>,
    ) -> Result<()> {
        let version = match &observation.change {
            ObservationChange::Write { version, .. } if source == item.actual_path => version,
            ObservationChange::MoveAndWrite {
                source: before,
                version,
                ..
            } if before == source && source != item.actual_path => version,
            ObservationChange::Read { version, .. } => version,
            _ => anyhow::bail!("invalid archive assembly observation"),
        };
        ensure!(
            observation.path == item.actual_path && !original.same_file(&replacement.identity),
            "invalid archive assembly output"
        );
        self.put_item_observed(
            id,
            item,
            Some(version),
            Some(FileTransition {
                source,
                original,
                replacement: Some(replacement),
            }),
            !retain_intent,
            InventoryResult {
                observation: Some(observation),
                archive_scope,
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
    ) -> Result<FileVersion> {
        let ObservationChange::Read { .. } = &observation.change else {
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
            let root: String = sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            lock_root!(tx, pg, &root);
            if let Some(change) = &movement {
                let input_key = path_key(&item.path);
                let original = serde_json::to_string(change.original)?;
                // On a return move, retire the previous lookup for this identity.
                // A replay of A -> B must never retire a later B -> C.
                if change.source != item.actual_path && change.replacement.is_none() {
                    sqlx::query(
                        "UPDATE job_move_receipts SET source_key = NULL
                         WHERE root_key = $1 AND source_key = $2 AND old_path = $3 AND identity = $4
                           AND NOT EXISTS (SELECT 1 FROM job_move_receipts
                                           WHERE job_id = $5 AND input_key = $6)",
                    )
                    .bind(&root)
                    .bind(path_key(&item.actual_path))
                    .bind(&item.actual_path)
                    .bind(&original)
                    .bind(id)
                    .bind(&input_key)
                    .execute(&mut *tx)
                    .await?;
                }
                // Match a retry by physical source, then verify the full path,
                // owning input and output before allowing the transaction to finish.
                let recorded = sqlx::query(
                    "INSERT INTO job_move_receipts AS r
                        (job_id, input_key, original_path, root_key, source_key, old_path,
                         identity, actual_path, output_observation)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (root_key, source_key, identity) DO UPDATE SET actual_path = excluded.actual_path
                     WHERE r.old_path = excluded.old_path AND r.job_id = excluded.job_id
                       AND r.input_key = excluded.input_key AND r.original_path = excluded.original_path
                       AND r.actual_path = excluded.actual_path
                       AND r.output_observation IS NOT DISTINCT FROM excluded.output_observation",
                )
                .bind(id)
                .bind(input_key)
                .bind(&item.path)
                .bind(&root)
                .bind(path_key(change.source))
                .bind(change.source)
                .bind(original)
                .bind(&item.actual_path)
                .bind(change.replacement.map(serde_json::to_string).transpose()?)
                .execute(&mut *tx)
                .await?;
                ensure!(
                    recorded.rows_affected() == 1,
                    "verified job move disagrees with the existing receipt"
                );
            }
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
                    ObservationChange::Move { source, prior, .. }
                    | ObservationChange::MoveAndWrite { source, prior, .. } => {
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
                if let ObservationChange::Move { source, prior, .. }
                | ObservationChange::MoveAndWrite { source, prior, .. } = &observation.change
                {
                    record_own_removal!(&mut *tx, &root, source, &prior.id, id);
                }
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
                    "INSERT INTO source_step_seen (source_id, plan_id, step_id, path, version, job_id)
                     SELECT a.source_id, a.plan_id, a.step_id, $4, $5, a.job_id
                     FROM source_step_seen a JOIN sources s ON a.source_id = s.id
                     WHERE s.root_key = $1 AND a.path = $2 AND a.version = $3
                       AND (s.directory = '' OR substr($4, 1, length(s.directory) + 1) = s.directory || '/')
                     ON CONFLICT (source_id, plan_id, step_id, path) DO UPDATE SET
                         version = excluded.version, job_id = excluded.job_id",
                )
                .bind(&root)
                .bind(&item.path)
                .bind(previous)
                .bind(&item.actual_path)
                .bind(version)
                .execute(&mut *tx)
                .await?;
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
            jobs::{ItemStatus, JobKind, JobStatus, WorkflowStep},
            refinement::Catalog,
            rules::RuleConfig,
            source_cache::{Confidence, MatchedSource},
            sources::{
                AutomationPlan, JobOrigin, PlanStep, PlanTrigger, ScanPublication, Schedule,
                StepTask,
            },
        },
        infrastructure::filesystem::observe_identity,
    };

    const ROOT: &str = "test-library";
    const PATH: &str = "original.wav";

    fn tag_source(plans: &[(&str, StepMode)]) -> Source {
        Source {
            id: "source".into(),
            root_key: ROOT.into(),
            revision: 1,
            config: SourceConfig {
                plans: plans
                    .iter()
                    .map(|&(id, mode)| AutomationPlan {
                        id: id.into(),
                        name: id.into(),
                        enabled: true,
                        steps: vec![PlanStep {
                            id: "tag".into(),
                            task: StepTask::Inline {
                                config: RuleConfig::Tag {
                                    tagging: Default::default(),
                                },
                            },
                            mode,
                            include_target_extras: false,
                        }],
                        triggers: vec![PlanTrigger {
                            id: "daily".into(),
                            enabled: true,
                            schedule: Some(Schedule::Daily {
                                timezone: "UTC".into(),
                                time: "05:00".into(),
                            }),
                            event: None,
                            files: None,
                            overrides: Vec::new(),
                        }],
                    })
                    .collect(),
                ..Default::default()
            },
        }
    }

    async fn enqueue_tag(store: &Store, source: &Source, plan: usize) -> Result<Job> {
        let plan = &source.config.plans[plan];
        let trigger = &plan.triggers[0];
        let step = &plan.steps[0];
        let mut job = queued(JobKind::Tag, source.config.directory.clone())?;
        job.origin = Some(JobOrigin {
            source_id: source.id.clone(),
            plan_id: plan.id.clone(),
            plan_name: plan.name.clone(),
            trigger_id: trigger.id.clone(),
            schedule: trigger.schedule.clone(),
            step_id: Some(step.id.clone()),
            mode: step.mode,
            ..Default::default()
        });
        let steps = [WorkflowStep {
            key: step.id.clone(),
            job: job.clone(),
            files: None,
        }];
        assert!(store.enqueue_plan(source, &job, &steps, None).await?);
        Ok(job)
    }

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
    async fn moved_assembly_recovers_by_original_but_exposes_the_published_identity() -> Result<()>
    {
        let store = Store::connect("sqlite::memory:").await?;
        let writer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let source = "intermediate.wav";
        let item = updated_item("assembled.wav");
        std::fs::write(root.join(source), b"original")?;
        std::fs::write(root.join(&item.actual_path), b"assembled")?;
        let before = observe_identity(&root, source)?.identity;
        let output = observe_identity(&root, &item.actual_path)?;
        store.save_intent(&writer.id, PATH, "assembly").await?;
        let observation = InventoryObservation {
            path: item.actual_path.clone(),
            expected: None,
            change: ObservationChange::Read {
                identity: "assembled".into(),
                version: "published".into(),
                media: Default::default(),
            },
        };
        store
            .complete_inventory_assembly(
                &writer.id,
                &item,
                (source, &before, &output),
                &observation,
                true,
                None,
            )
            .await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        let (path, saved): (String, String) = sqlx::query_as(
            "SELECT actual_path, output_observation FROM job_move_receipts
             WHERE root_key = $1 AND source_key = $2 AND old_path = $3 AND identity = $4
               AND job_id = $5 AND original_path = $6",
        )
        .bind(ROOT)
        .bind(path_key(source))
        .bind(source)
        .bind(serde_json::to_string(&before)?)
        .bind(&writer.id)
        .bind(PATH)
        .fetch_one(pool)
        .await?;
        assert_eq!(path, item.actual_path);
        assert_eq!(saved, serde_json::to_string(&output)?);
        assert_eq!(
            store.job_file_moves(&writer.id).await?,
            [(PATH.into(), source.into(), path, output.identity.clone())]
        );
        for identity in [&before, &output.identity] {
            assert!(
                store
                    .complete_inventory_move(
                        &writer.id,
                        &item,
                        (source, identity),
                        None,
                        None,
                        false
                    )
                    .await
                    .is_err()
            );
        }
        assert!(store.file_intent(&writer.id, PATH).await?.is_some());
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
            let mut pending = queued(JobKind::ArchiveMusic, String::new())?;
            pending.archive_music = Some(serde_json::from_str(
                r#"{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}"#,
            )?);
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
            assert!(
                store
                    .cancel_confirmed(&pending.id, &Default::default())
                    .await?
                    .is_some()
            );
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
        let mut writer = queued(JobKind::ArchiveMusic, String::new())?;
        writer.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}"#,
        )?);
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
        assert!(
            store
                .cancel_confirmed(&pending.id, &Default::default())
                .await?
                .is_some()
        );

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
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM own_removals WHERE job_id = $1")
                .bind(&writer.id)
                .fetch_one(pool)
                .await?;
        assert_eq!(remaining, 0);
        assert!(store.job_file_moves(&writer.id).await?.is_empty());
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
    async fn observed_claim_fills_only_unbound_paths_in_its_directory_and_transaction() -> Result<()>
    {
        let store = Store::connect("sqlite::memory:").await?;
        let mut source = tag_source(&[("ordinary", StepMode::WholeDirectory)]);
        source.config.directory = "in".into();
        assert!(store.create_folder_automation(&source).await?);
        let job = enqueue_tag(&store, &source, 0).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join("first"), b"first")?;
        std::fs::write(root.join("second"), b"second")?;
        let first = observe_identity(&root, "first")?;
        let second = observe_identity(&root, "second")?;
        let path = "in/a.wav";
        store
            .freeze_file_inputs(&job.id, ROOT, &[(path.into(), None)])
            .await?;
        store
            .bind_file_observation(&job.id, "in/b.wav", &first)
            .await?;
        let page = [
            (path.into(), "a".into(), second.clone()),
            ("in/b.wav".into(), "b".into(), second.clone()),
            ("in-other/c.wav".into(), "c".into(), second.clone()),
        ];
        store
            .claim_observed_source_page(&job, "other", &page)
            .await?;
        assert!(matches!(
            store.bound_file_observation(&job.id, path).await?,
            Some(None)
        ));
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        sqlx::raw_sql(
            "CREATE TRIGGER hold_binding BEFORE INSERT ON job_path_identities
             WHEN NEW.path = 'in/b.wav' BEGIN SELECT RAISE(ABORT, 'blocked binding'); END;",
        )
        .execute(pool)
        .await?;
        let result = store.claim_observed_source_page(&job, ROOT, &page).await;
        sqlx::raw_sql("DROP TRIGGER hold_binding")
            .execute(pool)
            .await?;
        assert!(format!("{:#}", result.unwrap_err()).contains("blocked binding"));
        assert!(matches!(
            store.bound_file_observation(&job.id, path).await?,
            Some(None)
        ));
        assert!(store.source_version(&job.id, path).await?.is_none());
        store.claim_observed_source_page(&job, ROOT, &page).await?;
        let saved = store
            .bind_file_observation(&job.id, path, &first)
            .await?
            .unwrap();
        assert_eq!(saved.identity, second.identity);
        assert_eq!(saved.birth, second.birth);
        let existing = store
            .bound_file_observation(&job.id, "in/b.wav")
            .await?
            .flatten()
            .unwrap();
        assert_eq!(existing.identity, first.identity);
        assert_eq!(existing.birth, first.birth);
        assert!(
            store
                .bound_file_observation(&job.id, "in-other/c.wav")
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_claims_bind_at_exact_version_and_verified_write() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = tag_source(&[("ordinary", StepMode::WholeDirectory)]);
        assert!(store.create_folder_automation(&source).await?);
        let early = enqueue_tag(&store, &source, 0).await?;
        let stale = enqueue_tag(&store, &source, 0).await?;
        let exact = enqueue_tag(&store, &source, 0).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"original")?;
        let physical = observe_identity(&root, PATH)?;
        for (job, version) in [(&early, "before"), (&stale, "old")] {
            store
                .claim_observed_source_page(
                    job,
                    ROOT,
                    &[(PATH.into(), version.into(), physical.clone())],
                )
                .await?;
            assert_eq!(
                store.source_version(&job.id, PATH).await?.as_deref(),
                Some(version)
            );
            let bound = store
                .bound_file_observation(&job.id, PATH)
                .await?
                .flatten()
                .unwrap();
            assert_eq!(bound.identity, physical.identity);
            assert_eq!(bound.birth, physical.birth);
            assert!(store.job_inventory_input(&job.id, PATH).await?.is_none());
        }
        let original = register_file(&store, "pre-write-inode", "before").await?;
        store
            .claim_observed_source_page(
                &exact,
                ROOT,
                &[(PATH.into(), "before".into(), physical.clone())],
            )
            .await?;
        let exact_before = store
            .job_inventory_input(&exact.id, PATH)
            .await?
            .context("exact claim")?;
        assert_stable_input(&exact_before, &original.id);

        let writer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&writer, ROOT).await?;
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
        assert!(store.job_file_moves(&writer.id).await?.is_empty());
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        let (target, output, removed): (String, String, bool) = sqlx::query_as(
            "SELECT actual_path, output_observation,
                    EXISTS (SELECT 1 FROM own_removals WHERE root_key = $1 AND path = $2)
             FROM job_move_receipts WHERE root_key = $1 AND old_path = $2 AND identity = $3
               AND job_id = $4",
        )
        .bind(ROOT)
        .bind(PATH)
        .bind(serde_json::to_string(&physical.identity)?)
        .bind(&writer.id)
        .fetch_one(pool)
        .await?;
        assert!(!removed);
        assert_eq!(target, PATH);
        assert_eq!(output, serde_json::to_string(&staged)?);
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
        Ok(())
    }

    #[tokio::test]
    async fn imported_claim_keeps_its_scanned_identity_after_reopen_and_replacement() -> Result<()>
    {
        let database = tempfile::tempdir()?;
        let url = format!("sqlite://{}", database.path().join("jobs.db").display());
        let store = Store::connect(&url).await?;
        let source = tag_source(&[("import", StepMode::Imported)]);
        assert!(store.create_folder_automation(&source).await?);
        let scan = queued(JobKind::Scan, String::new())?;
        store.create_scoped(&scan, ROOT).await?;
        store.set_status(&scan.id, JobStatus::Running, None).await?;
        let observation = InventoryObservation {
            path: PATH.into(),
            expected: None,
            change: ObservationChange::Read {
                identity: "first-audio:1:-".into(),
                version: "first-version".into(),
                media: Default::default(),
            },
        };
        store
            .record_scan_observation(ROOT, &scan.id, &observation, &updated_item(PATH))
            .await?;
        assert!(
            store
                .imported_source_page(ROOT, "", "", 10)
                .await?
                .is_empty()
        );
        assert!(
            store
                .finish_scan(
                    &scan,
                    &ScanPublication {
                        sources: vec![source.clone()],
                        batches: Vec::new(),
                    }
                )
                .await?
        );
        let original = store
            .imported_source_page(ROOT, "", "", 10)
            .await?
            .remove(0);
        let run = enqueue_tag(&store, &source, 0).await?;
        store
            .claim_imported_source_page(&run, ROOT, &[(original.clone(), None)])
            .await?;
        store.seal_automation(&run.id).await?;
        drop(store);

        let store = Store::connect(&url).await?;
        let replacement = register_file(&store, "other-audio:2:-", "other-version").await?;
        assert_ne!(replacement.id, original.file.id);
        assert!(store.automation_sealed(&run.id).await?);
        assert_eq!(
            store.unprocessed_source_paths(&run.id, None, 10).await?,
            [PATH]
        );
        assert_eq!(
            store.job_inventory_input(&run.id, PATH).await?,
            Some(original.clone())
        );
        assert!(
            store
                .inventory_input(ROOT, &original.file.id)
                .await?
                .is_none()
        );
        assert!(!store.unbound_imported_claim(&run.id, PATH).await?);
        Ok(())
    }

    #[tokio::test]
    async fn history_expiry_releases_only_unfinished_step_claims() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = tag_source(&[("incremental", StepMode::Incremental)]);
        assert!(store.create_folder_automation(&source).await?);
        let expired = enqueue_tag(&store, &source, 0).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut page = Vec::new();
        for (path, version) in [("recorded.wav", "first"), ("unfinished.wav", "second")] {
            std::fs::write(root.join(path), version)?;
            page.push((path.into(), version.into(), observe_identity(&root, path)?));
        }
        store
            .claim_observed_source_page(&expired, ROOT, &page)
            .await?;
        assert_eq!(
            store
                .unprocessed_source_paths(&expired.id, None, 10)
                .await?,
            ["recorded.wav", "unfinished.wav"]
        );
        store
            .put_item(
                &expired.id,
                &JobItem::failed("recorded.wav".into(), "read_failed"),
            )
            .await?;
        store
            .set_status(&expired.id, JobStatus::Failed, Some("fixture_failure"))
            .await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert!(store.snapshot(&expired.id).await?.is_none());
        let retry = enqueue_tag(&store, &source, 0).await?;
        store
            .claim_observed_source_page(&retry, ROOT, &page)
            .await?;
        assert_eq!(
            store.unprocessed_source_paths(&retry.id, None, 10).await?,
            ["unfinished.wav"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn refreshing_a_claim_keeps_newer_seen_ownership_and_receipt_ancestry() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let source = tag_source(&[
            ("tracks", StepMode::WholeDirectory),
            ("companion", StepMode::WholeDirectory),
        ]);
        assert!(store.create_folder_automation(&source).await?);
        let audio = tempfile::tempdir()?;
        let root = audio.path().canonicalize()?;
        std::fs::write(root.join(PATH), b"audio")?;
        let observation = observe_identity(&root, PATH)?;
        let mut jobs = Vec::new();
        for (plan, version) in [(0, "original"), (0, "newer"), (1, "original")] {
            let job = enqueue_tag(&store, &source, plan).await?;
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
            "SELECT job_id, version FROM source_step_seen
             WHERE source_id = $1 AND path = $2 AND plan_id = 'tracks' AND step_id = 'tag'",
        )
        .bind(&source.id)
        .bind(PATH)
        .fetch_one(pool)
        .await?;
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
}
