use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};

use super::{
    Pool, Store, decode_source,
    plans::{RuleVersions, lock_rule_versions, plan_run_origin, resolved_rules, write_plan},
    postgres, sqlite,
};
use crate::{
    domain::{
        jobs::{Job, JobKind, JobStatus, TagSelection, WorkflowStep},
        organization::ArchiveMode,
        sources::{ScanPublication, Source, Trigger, closest_source, contains_path},
    },
    infrastructure::storage::inventory::selected_inventory_ids,
};

const IMPORT_SCAN_ENTRIES: &str = "UPDATE inventory_files SET first_scan_job_id = $1
    WHERE root_key = $2 AND (first_scan_job_id IS NULL OR first_scan_job_id = '')
      AND availability = 'available'
      AND EXISTS (
          SELECT 1 FROM inventory_scan_entries e WHERE e.job_id = $1
            AND e.file_id = inventory_files.id AND e.file_revision = inventory_files.revision
      )";

fn reconcile_sources(root: &str, saved: &mut [Source], prepared: &[Source]) -> bool {
    let resolved: BTreeMap<_, _> = prepared
        .iter()
        .filter(|source| source.root_key == root)
        .map(|source| (source.id.as_str(), source))
        .collect();
    if resolved.len() != prepared.len() || resolved.len() != saved.len() {
        return false;
    }
    for source in saved {
        let Some(current) = resolved.get(source.id.as_str()) else {
            return false;
        };
        if current.revision != source.revision {
            return false;
        }
        source
            .config
            .directory
            .clone_from(&current.config.directory);
    }
    true
}

fn scan_rule_versions<'a>(
    sources: &[Source],
    publication: &'a ScanPublication,
) -> Result<Option<RuleVersions<'a>>> {
    let mut plans: BTreeMap<_, _> = sources
        .iter()
        .filter(|source| source.config.enabled)
        .flat_map(|source| {
            source.config.plans.iter().filter_map(move |plan| {
                plan.scan_trigger().map(|trigger| {
                    (
                        (source.id.as_str(), plan.id.as_str()),
                        (source, plan, trigger),
                    )
                })
            })
        })
        .collect();
    let mut versions = BTreeMap::new();
    for (run, steps) in &publication.batches {
        let origin = plan_run_origin(run, steps)?;
        let (source, plan, trigger) = plans
            .remove(&(origin.source_id.as_str(), origin.plan_id.as_str()))
            .context("unexpected scan event plan")?;
        ensure!(
            origin.trigger == Trigger::ScanAdded
                && origin.trigger_id == trigger.id
                && origin.schedule.is_none()
                && origin.tick.is_none()
                && origin.ignore == source.config.ignore
                && run.status == JobStatus::Queued
                && run.selection.is_none()
                && run.directory == source.config.directory,
            "listener run does not match its scan event"
        );
        for step in steps {
            let job = &step.job;
            ensure!(
                step.files.is_none()
                    && job.selection.is_none()
                    && job.status == JobStatus::Queued
                    && job.directory == run.directory
                    && job.origin.as_ref().is_some_and(|step_origin| {
                        step_origin.ignore == origin.ignore
                            && step_origin.excluded_directories == origin.excluded_directories
                    }),
                "listener step does not match its scan event"
            );
            if job.kind == JobKind::ArchiveMusic {
                ensure!(
                    job.archive_music.as_ref().is_some_and(|options| {
                        options.mode == ArchiveMode::Database && !options.include_target_extras
                    }),
                    "scan event archive requires database mode"
                );
            }
        }
        for (id, version) in resolved_rules(plan.listener_steps(), trigger, origin, steps)? {
            if let Some(previous) = versions.insert(id, version)
                && previous != version
            {
                // A shared rule changed between the application's reads.
                return Ok(None);
            }
        }
    }
    ensure!(plans.is_empty(), "incomplete scan event publication");
    Ok(Some(versions))
}

fn accepts_selection(kind: JobKind) -> bool {
    matches!(kind, JobKind::Tag | JobKind::ArchiveMusic)
}

macro_rules! queue_listener_batches {
    ($conn:expr, $pg:expr, $root:expr, $scan:expr, $batches:expr, $sources:expr, $imported:expr) => {{
        let mut inputs = BTreeMap::<_, Vec<_>>::new();
        for (id, path) in $imported {
            if let Some(owner) = closest_source($sources, path) {
                inputs
                    .entry(owner.id.as_str())
                    .or_default()
                    .push((id, path));
            }
        }
        for (run, steps) in $batches {
            let origin = run.origin.as_ref().context("missing listener run origin")?;
            let Some(inputs) = inputs.get(origin.source_id.as_str()) else {
                continue;
            };
            let mut scope = run.clone();
            scope.archive_music = None;
            let ignored = scope.automation_ignore();
            let ids: Vec<String> = inputs
                .iter()
                .filter(|(_, path)| !ignored(path))
                .map(|(id, _)| (*id).clone())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let selected: Vec<_> = steps
                .iter()
                .map(|step| WorkflowStep {
                    key: step.key.clone(),
                    job: step.job.clone(),
                    files: accepts_selection(step.job.kind).then(|| ids.clone()),
                })
                .collect();
            write_plan!($conn, $pg, $root, run, &selected);
            let inserted = sqlx::query(
                "INSERT INTO listener_batches (run_id, source_id, scan_id, input_count, ordinal)
                 SELECT $1, $2, $3, $4, position FROM queue_entries WHERE job_id = $1",
            )
            .bind(&run.id)
            .bind(&origin.source_id)
            .bind($scan)
            .bind(i64::try_from(ids.len())?)
            .execute($conn)
            .await?;
            ensure!(
                inserted.rows_affected() == 1,
                "listener batch is missing its queue entry"
            );
        }
    }};
}

// Start only from IDs claimed by this scan. If an original path was reused
// after a managed move, follow the displaced binding by ID to its current
// path, including chains of moves. Snapshot the chain before any upsert.
macro_rules! listener_bindings {
    ($pg:expr) => {{
        let mut query = sqlx::QueryBuilder::new(
            "WITH RECURSIVE bindings(file_id, path, file_revision, identity, version) AS MATERIALIZED (
                 SELECT f.id, f.path, f.revision, f.identity, f.version
                 FROM inventory_files f JOIN (",
        );
        query.push(selected_inventory_ids!($pg)).push(
            ") s ON s.id = f.id
                 WHERE f.root_key = $1 AND f.availability = 'available' AND NOT EXISTS (
                     SELECT 1 FROM job_inventory_inputs i WHERE i.job_id = $3 AND i.file_id = f.id
                 )
                 UNION
                 SELECT i.file_id, f.path, i.file_revision, i.identity, i.version
                 FROM bindings b
                 JOIN job_inventory_inputs i ON i.job_id = $3 AND i.path = b.path
                 JOIN inventory_files f ON f.id = i.file_id AND f.root_key = $1
                 WHERE f.availability IN ('available', 'unreadable') AND i.file_id <> b.file_id
             ) INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version) ",
        );
        query
    }};
}

macro_rules! extend_listener_inputs {
    ($conn:expr, $pg:expr, $root:expr, $job:expr, $run:expr, $imported:expr) => {{
        let scan = $job;
        let ignored = scan.automation_ignore();
        let ids: Vec<_> = $imported.iter()
            .filter(|(_, path)| contains_path(&scan.directory, path) && !ignored(path))
            .map(|(id, _)| id)
            .collect();
        if !ids.is_empty() {
            let downstream: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT j.id, j.selection FROM workflow_steps scan
                 JOIN workflow_steps later ON later.run_id = scan.run_id AND later.ordinal > scan.ordinal
                 JOIN jobs j ON j.id = later.step_id
                 WHERE scan.step_id = $1 AND scan.run_id = $2
                   AND j.status = 'queued' AND j.kind IN ('tag', 'archive_music')
                 ORDER BY later.ordinal",
            )
            .bind(&scan.id)
            .bind($run)
            .fetch_all($conn)
            .await?;
            let selected_ids = serde_json::to_string(&ids)?;
            for (step, selection) in downstream {
                // Keep the first displaced binding on the workflow parent.
                // Each scan's own results retain subsequent replacements.
                listener_bindings!($pg).push(
                    "SELECT $4, i.file_id, i.path, i.file_revision, i.identity, i.version
                     FROM bindings b JOIN job_inventory_inputs i ON i.job_id = $3 AND i.path = b.path
                     WHERE i.file_id <> b.file_id
                     ON CONFLICT (job_id, path) DO NOTHING",
                ).build()
                    .bind($root)
                    .bind(&selected_ids)
                    .bind(&step)
                    .bind($run)
                    .execute($conn)
                    .await?;
                let added: Vec<String> = listener_bindings!($pg).push(
                    "SELECT $3, file_id, path, file_revision, identity, version FROM bindings WHERE TRUE
                     ON CONFLICT (job_id, path) DO UPDATE SET
                         file_id = excluded.file_id, file_revision = excluded.file_revision,
                         identity = excluded.identity, version = excluded.version
                     RETURNING path",
                ).build_query_scalar()
                    .bind($root)
                    .bind(&selected_ids)
                    .bind(&step)
                    .fetch_all($conn)
                    .await?;
                if added.is_empty() {
                    continue;
                }
                let mut selection: TagSelection =
                    serde_json::from_str(selection.as_deref().context("missing listener selection")?)?;
                let TagSelection::Paths { paths } = &mut selection;
                paths.extend(added);
                paths.sort_unstable();
                paths.dedup();
                let count = i64::try_from(paths.len())?;
                sqlx::query(
                    "UPDATE jobs SET selection = $2, selected_count = $3, revision = revision + 1
                     WHERE id = $1",
                )
                    .bind(&step)
                    .bind(serde_json::to_string(&selection)?)
                    .bind(count)
                    .execute($conn)
                    .await?;
            }
        }
    }};
}

#[cfg(test)]
mod tests;

impl Store {
    /// Commit first imports and their listener work together. A stale snapshot
    /// leaves the scan running so the caller can resolve its publication again.
    pub async fn finish_scan(&self, job: &Job, publication: &ScanPublication) -> Result<bool> {
        with_source_write!(&self.pool, tx, pg, {
            let root: Option<Option<String>> = sqlx::query_scalar(
                "SELECT root_key FROM jobs WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NULL",
            )
            .bind(&job.id)
            .fetch_optional(&mut *tx)
            .await?;
            let root = root.flatten().context("scan missing root")?;
            lock_root!(tx, pg, &root);
            let state: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT j.status, b.run_id FROM jobs j
                 LEFT JOIN source_runs s ON s.job_id = j.id
                 LEFT JOIN listener_batches b ON b.run_id = s.run_id
                 WHERE j.id = $1",
            )
            .bind(&job.id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((state, listener_run)) = state else {
                tx.commit().await?;
                return Ok(true);
            };
            if state != "running" {
                tx.commit().await?;
                return Ok(true);
            }

            let mut sources = Vec::new();
            let mut current = true;
            if listener_run.is_none() {
                let rows = sqlx::query(
                    "SELECT id, config, root_key, revision FROM sources WHERE root_key = $1",
                )
                .bind(&root)
                .fetch_all(&mut *tx)
                .await?;
                sources = rows.iter().map(decode_source).collect::<Result<_>>()?;
                current = reconcile_sources(&root, &mut sources, &publication.sources);
                if current {
                    current = match scan_rule_versions(&sources, publication)? {
                        Some(versions) => lock_rule_versions!(&mut *tx, pg, versions),
                        None => false,
                    };
                }
            }

            // The queue lock orders completion with cancellation and makes the
            // new reservations visible at the same time as the scan releases its own.
            lock_queue!(&mut *tx);
            let now = jiff::Timestamp::now().as_millisecond();
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET status = CASE
                     WHEN cancel_requested = 1 THEN 'cancelled'
                     WHEN failed = 0 THEN 'completed'
                     WHEN updated + unchanged > 0 THEN 'partially_failed'
                     ELSE 'failed' END,
                     ended_at = $3
                 WHERE id = $1 AND root_key = $2 AND status = 'running'
                 RETURNING status",
            )
            .bind(&job.id)
            .bind(&root)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(status) = status else {
                tx.commit().await?;
                return Ok(true);
            };
            if status != "cancelled" {
                if !current {
                    tx.rollback().await?;
                    return Ok(false);
                }
                if listener_run.is_none() && publication.batches.is_empty() {
                    sqlx::query(IMPORT_SCAN_ENTRIES)
                        .bind(&job.id)
                        .bind(&root)
                        .execute(&mut *tx)
                        .await?;
                } else {
                    let mut update = sqlx::QueryBuilder::new(IMPORT_SCAN_ENTRIES);
                    let imported: Vec<(String, String)> = update
                        .push(" RETURNING id, path")
                        .build_query_as()
                        .bind(&job.id)
                        .bind(&root)
                        .fetch_all(&mut *tx)
                        .await?;
                    if let Some(run) = &listener_run {
                        extend_listener_inputs!(&mut *tx, pg, &root, job, run, imported);
                    } else {
                        queue_listener_batches!(
                            &mut *tx,
                            pg,
                            root.as_str(),
                            &job.id,
                            &publication.batches,
                            &sources,
                            &imported
                        );
                    }
                }
            }
            clear_job_failure!(&mut *tx, &job.id);
            crate::infrastructure::storage::queue::record_job_end!(&mut *tx, &job.id, now);
            delete_job_deferrals!(&mut *tx, &job.id);
            tx.commit().await?;
            Ok(true)
        })
    }
}
