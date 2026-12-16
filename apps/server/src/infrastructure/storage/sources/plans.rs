use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};

use super::super::{
    Pool, Store, enum_value,
    listeners::{clear_paused_listener_incident, insert_listener_batch},
    task_rules::{RuleConflict, check_rule_directories, lock_task_rule, task_rule_kind_name},
};
use crate::{
    domain::{
        jobs::{Job, JobKind, JobStatus, TagSelection, WorkflowStep},
        sources::{
            JobOrigin, PlanResult, PlanStep, PlanTrigger, Source, SourceConfig, StepMode, StepTask,
            Trigger, contains_path,
        },
    },
    infrastructure::discovery::valid_segment,
};

// Root, source, then rule rows in ID order. Rule writers never take a root
// or source lock. The queue lock is only needed to publish jobs.
macro_rules! source_for_update {
    ($conn:expr, $pg:expr, $source:expr) => {{
        let query = if $pg {
            "SELECT config FROM sources WHERE id = $1 AND root_key = $2 AND revision = $3 FOR UPDATE"
        } else {
            "SELECT config FROM sources WHERE id = $1 AND root_key = $2 AND revision = $3"
        };
        let config: Option<String> = sqlx::query_scalar(query)
            .bind(&$source.id)
            .bind(&$source.root_key)
            .bind($source.revision)
            .fetch_optional($conn)
            .await?;
        config.as_deref().map(serde_json::from_str::<SourceConfig>).transpose()?
    }};
}

#[derive(Clone, Copy)]
struct Reference<'a> {
    plan: &'a str,
    step: &'a str,
    rule: &'a str,
    kind: JobKind,
}

fn references(config: &SourceConfig) -> Vec<Reference<'_>> {
    config
        .plans
        .iter()
        .flat_map(|plan| {
            plan.steps.iter().filter_map(|step| match &step.task {
                StepTask::Rule { rule_id, task_kind } => Some(Reference {
                    plan: &plan.id,
                    step: &step.id,
                    rule: rule_id,
                    kind: *task_kind,
                }),
                _ => None,
            })
        })
        .collect()
}

macro_rules! sync_rule_references {
    ($conn:expr, $pg:expr, $source:expr, $old:expr) => {{
        let source = $source;
        let before = $old.map(references).unwrap_or_default();
        let after = references(&source.config);
        let referenced_ids: BTreeSet<_> = before.iter().chain(&after).map(|reference| reference.rule).collect();
        let mut rules = BTreeMap::new();
        for id in referenced_ids {
            if let Some(rule) = lock_task_rule!($conn, $pg, id) {
                rules.insert(id, rule);
            }
        }
        for reference in &after {
            let (_, kind, config) = rules.get(reference.rule).ok_or(RuleConflict)?;
            if kind != task_rule_kind_name(reference.kind) {
                return Err(RuleConflict.into());
            }
            if reference.kind == JobKind::ArchiveMusic {
                check_rule_directories(
                    &serde_json::from_str(config)?,
                    [source.config.directory.as_str()],
                )?;
            }
        }
        if !before.is_empty() {
            sqlx::query("DELETE FROM task_rule_references WHERE source_id = $1")
                .bind(&source.id)
                .execute($conn)
                .await?;
        }
        for reference in after {
            sqlx::query(
                "INSERT INTO task_rule_references (source_id, directory, plan_id, step_id, rule_id, kind)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&source.id)
            .bind(&source.config.directory)
            .bind(reference.plan)
            .bind(reference.step)
            .bind(reference.rule)
            .bind(task_rule_kind_name(reference.kind))
            .execute($conn)
            .await?;
        }
    }};
}

macro_rules! active_source_runs {
    ($conn:expr, $source:expr) => {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT r.job_id, r.plan_id, r.trigger_id FROM source_runs r JOIN jobs j ON j.id = r.job_id
             WHERE r.source_id = $1 AND r.job_id = r.run_id
               AND j.status IN ('queued', 'running')
             ORDER BY r.job_id",
        )
        .bind($source)
        .fetch_all($conn)
        .await?
    };
}

// Trigger edits affect just their own runs. Changes to the common ordered
// steps or to the plan or folder settings affect all underlying triggers.
fn affects_run(old: &SourceConfig, new: &SourceConfig, plan_id: &str, trigger_id: &str) -> bool {
    let Some(before) = old.plans.iter().find(|plan| plan.id == plan_id) else {
        return false;
    };
    let Some(trigger) = before
        .triggers
        .iter()
        .find(|trigger| trigger.id == trigger_id)
    else {
        return false;
    };
    if old.enabled != new.enabled
        || old.grace_seconds != new.grace_seconds
        || old.ignore != new.ignore
        || (trigger.files.is_some() && old.quiet != new.quiet)
    {
        return true;
    }
    let Some(after) = new.plans.iter().find(|plan| plan.id == plan_id) else {
        return true;
    };
    before.name != after.name
        || before.enabled != after.enabled
        || before.steps != after.steps
        || Some(trigger)
            != after
                .triggers
                .iter()
                .find(|trigger| trigger.id == trigger_id)
}

macro_rules! remove_retired_progress {
    ($conn:expr, $source:expr, $old:expr) => {{
        let source = $source;
        for plan in &$old.plans {
            let next = source.config.plans.iter().find(|next| next.id == plan.id);
            for step in &plan.steps {
                if next.is_none_or(|next| !next.steps.iter().any(|next| next.id == step.id)) {
                    sqlx::query("DELETE FROM source_step_seen WHERE source_id = $1 AND plan_id = $2 AND step_id = $3")
                        .bind(&source.id)
                        .bind(&plan.id)
                        .bind(&step.id)
                        .execute($conn)
                        .await?;
                }
            }
            for trigger in &plan.triggers {
                if next.is_none_or(|next| !next.triggers.iter().any(|next| next.id == trigger.id)) {
                    sqlx::query(
                        "DELETE FROM source_trigger_ticks WHERE source_id = $1 AND plan_id = $2 AND trigger_id = $3",
                    )
                    .bind(&source.id)
                    .bind(&plan.id)
                    .bind(&trigger.id)
                    .execute($conn)
                    .await?;
                }
            }
        }
    }};
}

macro_rules! write_plan {
    ($conn:expr, $pg:expr, $root:expr, $run:expr, $steps:expr) => {{
        let run = $run;
        let steps = $steps;
        $crate::infrastructure::storage::workflows::write_workflow!($conn, $pg, $root, run, steps);
        let parent = (steps.len() > 1).then_some(run);
        for job in parent.into_iter().chain(steps.iter().map(|step| &step.job)) {
            let origin = job
                .origin
                .as_ref()
                .context("missing automation job origin")?;
            sqlx::query(
                "INSERT INTO source_runs (job_id, run_id, source_id, plan_id, trigger_id, step_id,
                    rule_id, rule_version, mode) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            )
            .bind(&job.id)
            .bind(&run.id)
            .bind(&origin.source_id)
            .bind(&origin.plan_id)
            .bind(&origin.trigger_id)
            .bind(origin.step_id.as_deref())
            .bind(origin.rule_id.as_deref())
            .bind(origin.rule_version)
            .bind(origin.mode.as_str())
            .execute($conn)
            .await?;
        }
    }};
}
pub(super) use write_plan;

pub(super) type RuleVersions<'a> = BTreeMap<&'a str, (i64, JobKind)>;

macro_rules! lock_rule_versions {
    ($conn:expr, $pg:expr, $versions:expr) => {{
        use $crate::infrastructure::storage::task_rules::{
            RuleConflict, lock_task_rule, task_rule_kind_name,
        };
        let mut current = true;
        for (id, (version, kind)) in $versions {
            match lock_task_rule!($conn, $pg, id) {
                Some((saved_version, saved_kind, _)) if saved_version == version => {
                    anyhow::ensure!(saved_kind == task_rule_kind_name(kind), RuleConflict);
                }
                _ => {
                    current = false;
                    break;
                }
            }
        }
        current
    }};
}
pub(super) use lock_rule_versions;

pub(super) fn plan_run_origin<'a>(run: &'a Job, steps: &[WorkflowStep]) -> Result<&'a JobOrigin> {
    let origin = run
        .origin
        .as_ref()
        .context("missing automation run origin")?;
    match steps {
        [] => anyhow::bail!("an automation run must have steps"),
        [step] => ensure!(
            run == &step.job,
            "single-step automation must use its step as the run"
        ),
        _ => ensure!(
            run.kind == JobKind::Workflow
                && origin.step_id.is_none()
                && origin.rule_id.is_none()
                && origin.rule_version.is_none(),
            "multi-step automation requires a workflow run"
        ),
    }
    Ok(origin)
}

pub(super) fn resolved_rules<'a, 'config>(
    mut configs: impl Iterator<Item = &'config PlanStep>,
    trigger: &PlanTrigger,
    origin: &JobOrigin,
    steps: &'a [WorkflowStep],
) -> Result<RuleVersions<'a>> {
    let mut rules = BTreeMap::new();
    for step in steps {
        let config = configs.next().context("unexpected automation step")?;
        let job = &step.job;
        let step_origin = job
            .origin
            .as_ref()
            .context("missing automation step origin")?;
        ensure!(
            step.key == config.id
                && step_origin.step_id.as_deref() == Some(config.id.as_str())
                && step_origin.source_id == origin.source_id
                && step_origin.plan_id == origin.plan_id
                && step_origin.trigger_id == origin.trigger_id
                && step_origin.trigger == origin.trigger
                && step_origin.file_event == origin.file_event
                && step_origin.event_paths == origin.event_paths
                && step_origin.event_identities == origin.event_identities
                && step_origin.mode == trigger.mode(config)
                && step_origin.mode.applicable(config.task.kind()),
            "automation step does not match its plan"
        );
        let kind = match &config.task {
            StepTask::Scan {} => JobKind::Scan,
            StepTask::Inline { config } => config.kind(),
            StepTask::Rule { rule_id, task_kind } => {
                let (Some(id), Some(version)) =
                    (step_origin.rule_id.as_deref(), step_origin.rule_version)
                else {
                    return Err(RuleConflict.into());
                };
                if id != rule_id || *task_kind != job.kind {
                    return Err(RuleConflict.into());
                }
                if let Some(previous) = rules.insert(id, (version, *task_kind))
                    && previous != (version, *task_kind)
                {
                    return Err(RuleConflict.into());
                }
                continue;
            }
        };
        ensure!(
            job.kind == kind && step_origin.rule_id.is_none() && step_origin.rule_version.is_none(),
            "automation step does not match its task"
        );
    }
    ensure!(configs.next().is_none(), "incomplete automation run");
    Ok(rules)
}

fn file_input_count(
    config: &SourceConfig,
    trigger: &PlanTrigger,
    origin: &JobOrigin,
    run: &Job,
    steps: &[WorkflowStep],
) -> Result<i64> {
    let filter = trigger.files.as_ref().context("missing file trigger")?;
    let event = origin.file_event.as_ref().context("missing file event")?;
    ensure!(
        event.count > 0
            && event.first_at <= event.last_at
            && &event.filter == filter
            && event.scope == filter.scope
            && event.quiet == config.quiet
            && origin.ignore == config.ignore
            && origin.grace_seconds == config.grace_seconds
            && origin.event_paths.iter().all(|path| {
                contains_path(&config.directory, path)
                    && (path.is_empty() || path.split('/').all(valid_segment))
            })
            && run.status == JobStatus::Queued,
        "listener run does not match its file event"
    );
    let mut scanned = false;
    for step in steps {
        let job = &step.job;
        let step_origin = job
            .origin
            .as_ref()
            .context("missing listener step origin")?;
        ensure!(
            job.status == JobStatus::Queued
                && step_origin.ignore == origin.ignore
                && step_origin.excluded_directories == origin.excluded_directories
                && step_origin.grace_seconds == origin.grace_seconds,
            "listener step does not match its file event"
        );
        if scanned && job.kind == JobKind::Tag && step_origin.mode == StepMode::Imported {
            ensure!(
                step.files.is_none()
                    && matches!(&job.selection, Some(TagSelection::Paths { paths }) if paths.is_empty()),
                "an imported listener step after a scan must start with an empty selection"
            );
        }
        scanned |= job.kind == JobKind::Scan;
    }
    Ok(i64::try_from(event.count)?)
}

impl Store {
    pub async fn create_folder_automation(&self, source: &Source) -> Result<bool> {
        with_inventory_write!(&self.pool, tx, pg, &source.root_key, {
            let inserted = sqlx::query(
                "INSERT INTO sources (id, config, root_key, directory, revision)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(&source.id)
            .bind(serde_json::to_string(&source.config)?)
            .bind(&source.root_key)
            .bind(&source.config.directory)
            .bind(source.revision)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if inserted {
                sync_rule_references!(&mut *tx, pg, source, None::<&SourceConfig>);
            }
            tx.commit().await?;
            Ok(inserted)
        })
    }

    /// Compare against the caller's old revision and return affected active run IDs.
    pub async fn update_source(&self, source: &Source) -> Result<Option<Vec<String>>> {
        let next = source
            .revision
            .checked_add(1)
            .context("source revision overflow")?;
        with_inventory_write!(&self.pool, tx, pg, &source.root_key, {
            let Some(old) = source_for_update!(&mut *tx, pg, source) else {
                tx.commit().await?;
                return Ok(None);
            };
            if old.directory != source.config.directory {
                tx.commit().await?;
                return Ok(None);
            }
            sync_rule_references!(&mut *tx, pg, source, Some(&old));
            remove_retired_progress!(&mut *tx, source, old);
            sqlx::query("UPDATE sources SET config = $2, revision = $3 WHERE id = $1")
                .bind(&source.id)
                .bind(serde_json::to_string(&source.config)?)
                .bind(next)
                .execute(&mut *tx)
                .await?;
            clear_paused_listener_incident!(&mut *tx, source, &old);
            let affected = active_source_runs!(&mut *tx, &source.id)
                .into_iter()
                .filter(|(_, plan, trigger)| affects_run(&old, &source.config, plan, trigger))
                .map(|(id, _, _)| id)
                .collect();
            tx.commit().await?;
            Ok(Some(affected))
        })
    }

    pub async fn delete_source(&self, source: &Source) -> Result<Option<Vec<String>>> {
        with_inventory_write!(&self.pool, tx, pg, &source.root_key, {
            let Some(old) = source_for_update!(&mut *tx, pg, source) else {
                tx.commit().await?;
                return Ok(None);
            };
            for id in references(&old)
                .into_iter()
                .map(|reference| reference.rule)
                .collect::<BTreeSet<_>>()
            {
                lock_task_rule!(&mut *tx, pg, id);
            }
            let affected = active_source_runs!(&mut *tx, &source.id)
                .into_iter()
                .map(|(id, _, _)| id)
                .collect();
            sqlx::query("DELETE FROM sources WHERE id = $1")
                .bind(&source.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(Some(affected))
        })
    }

    /// A false result means a stale or disabled source, or a tick already submitted.
    pub async fn enqueue_plan(
        &self,
        source: &Source,
        run: &Job,
        steps: &[WorkflowStep],
        tick: Option<i64>,
    ) -> Result<bool> {
        self.enqueue_plan_at(source, &source.config.directory, run, steps, tick)
            .await
    }

    pub(crate) async fn enqueue_plan_at(
        &self,
        source: &Source,
        configured_directory: &str,
        run: &Job,
        steps: &[WorkflowStep],
        tick: Option<i64>,
    ) -> Result<bool> {
        let origin = plan_run_origin(run, steps)?;
        ensure!(
            origin.source_id == source.id
                && origin.trigger != Trigger::ScanAdded
                && (origin.trigger == Trigger::Schedule) == tick.is_some()
                && (origin.trigger == Trigger::Filesystem) == origin.file_event.is_some()
                && (origin.trigger == Trigger::Filesystem || origin.event_paths.is_empty()),
            "automation run origin does not match its submission"
        );
        with_inventory_write!(&self.pool, tx, pg, &source.root_key, {
            let Some(mut config) = source_for_update!(&mut *tx, pg, source) else {
                tx.commit().await?;
                return Ok(false);
            };
            ensure!(
                config.directory == configured_directory,
                "automation source directory changed"
            );
            if origin.trigger == Trigger::Filesystem {
                config.directory.clone_from(&source.config.directory);
            }
            let plan = config
                .plans
                .iter()
                .find(|plan| config.enabled && plan.enabled && plan.id == origin.plan_id);
            let Some((plan, trigger)) = plan.and_then(|plan| {
                plan.triggers
                    .iter()
                    .find(|trigger| {
                        trigger.enabled
                            && trigger.id == origin.trigger_id
                            && trigger.event.is_none()
                            && match origin.trigger {
                                Trigger::Filesystem => {
                                    trigger.files.is_some() && trigger.schedule.is_none()
                                }
                                _ => trigger.schedule.is_some() && trigger.files.is_none(),
                            }
                    })
                    .map(|trigger| (plan, trigger))
            }) else {
                tx.commit().await?;
                return Ok(false);
            };
            ensure!(
                run.directory == config.directory
                    && steps
                        .iter()
                        .all(|step| step.job.directory == config.directory),
                "automation job directory does not match its source"
            );
            let file_count = if origin.trigger == Trigger::Filesystem {
                ensure!(
                    origin.plan_name == plan.name
                        && origin.schedule.is_none()
                        && origin.tick.is_none(),
                    "listener run does not match its plan"
                );
                Some(file_input_count(&config, trigger, origin, run, steps)?)
            } else {
                None
            };
            if let Some(due) = tick {
                let tick = sqlx::query(
                    "INSERT INTO source_trigger_ticks (source_id, plan_id, trigger_id, due)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (source_id, plan_id, trigger_id) DO UPDATE SET due = excluded.due
                     WHERE source_trigger_ticks.due < excluded.due",
                )
                .bind(&source.id)
                .bind(&origin.plan_id)
                .bind(&origin.trigger_id)
                .bind(due)
                .execute(&mut *tx)
                .await?;
                if tick.rows_affected() == 0 {
                    tx.commit().await?;
                    return Ok(false);
                }
            }
            let versions = if file_count.is_some() {
                resolved_rules(plan.listener_steps(), trigger, origin, steps)?
            } else {
                resolved_rules(plan.steps.iter(), trigger, origin, steps)?
            };
            ensure!(lock_rule_versions!(&mut *tx, pg, versions), RuleConflict);
            lock_queue!(&mut *tx);
            write_plan!(&mut *tx, pg, source.root_key.as_str(), run, steps);
            if let Some(count) = file_count {
                // The placeholder has a complete (empty) set of bindings. A
                // preceding scan may append verified bindings while it is queued.
                sqlx::query(
                    "UPDATE jobs SET inputs_sealed = TRUE
                     WHERE selection IS NOT NULL AND selected_count = 0 AND kind = 'tag'
                       AND id IN (
                           SELECT job_id FROM source_runs WHERE run_id = $1 AND mode = 'imported'
                       )",
                )
                .bind(&run.id)
                .execute(&mut *tx)
                .await?;
                insert_listener_batch!(&mut *tx, &run.id, &source.id, None::<&str>, count);
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    pub async fn latest_plan_runs(&self, source_id: &str) -> Result<Vec<PlanResult>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT plan_id, job_id, status FROM (
                     SELECT r.plan_id, r.job_id, j.status,
                            ROW_NUMBER() OVER (PARTITION BY r.plan_id ORDER BY j.created_at DESC, j.id DESC) AS rank
                     FROM source_runs r JOIN jobs j ON j.id = r.job_id
                     WHERE r.source_id = $1 AND r.job_id = r.run_id
                 ) ranked WHERE rank = 1 ORDER BY plan_id",
            )
            .bind(source_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.into_iter()
                .map(|(plan_id, job_id, status)| {
                    Ok(PlanResult {
                        plan_id,
                        job_id,
                        status: enum_value(&status)?,
                    })
                })
                .collect()
        })
    }
}
