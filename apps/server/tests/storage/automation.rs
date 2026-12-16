use super::{Fixture, candidate, item, job, source};
use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        inventory::{InventoryObservation, ObservationChange},
        jobs::{Job, JobKind, JobStatus, JobTrigger, WorkflowStep},
        rules::{RuleConfig, RuleReference, TaskRule},
        sources::{
            AutomationPlan, JobOrigin, PlanStep, PlanTrigger, Schedule, Source, StepMode, StepTask,
            Trigger,
        },
        tagging::TaggingOptions,
    },
    infrastructure::storage::{RuleConflict, RuleDirectoryConflict, RuleInUse, Store},
};
use sqlx::Connection;

const ROOT: &str = "automation-contract";
const DIR: &str = "Inbox/现场";
const PATH: &str = "Inbox/现场/track.flac";
const RULE: &str = "automation-tag";

fn tagging_rule(version: i64, overwrite: bool) -> TaskRule {
    TaskRule {
        id: RULE.into(),
        version,
        name: format!("Tagging {version}"),
        config: RuleConfig::Tag {
            tagging: TaggingOptions {
                overwrite,
                ..Default::default()
            },
        },
    }
}

fn tag_step(id: &str, rule: &TaskRule) -> PlanStep {
    PlanStep {
        id: id.into(),
        task: StepTask::Rule {
            rule_id: rule.id.clone(),
            task_kind: JobKind::Tag,
        },
        mode: StepMode::Incremental,
        include_target_extras: false,
    }
}

fn plan(id: &str, steps: Vec<PlanStep>) -> AutomationPlan {
    AutomationPlan {
        id: id.into(),
        name: id.into(),
        enabled: true,
        steps,
        triggers: ["daily", "weekly"]
            .into_iter()
            .map(|id| PlanTrigger {
                id: id.into(),
                enabled: true,
                schedule: Schedule::Daily {
                    timezone: "UTC".into(),
                    time: "01:00".into(),
                },
                overrides: Vec::new(),
            })
            .collect(),
    }
}

fn prepare_run(
    id: &str,
    at: i64,
    source: &Source,
    plan: &AutomationPlan,
    trigger: usize,
    tick: Option<i64>,
    rule: &TaskRule,
) -> (Job, Vec<WorkflowStep>) {
    let trigger = &plan.triggers[trigger];
    let origin = JobOrigin {
        source_id: source.id.clone(),
        plan_id: plan.id.clone(),
        plan_name: plan.name.clone(),
        trigger_id: trigger.id.clone(),
        trigger: if tick.is_some() {
            Trigger::Schedule
        } else {
            Trigger::Manual
        },
        tick,
        schedule: Some(trigger.schedule.clone()),
        ignore: source.config.ignore.clone(),
        grace_seconds: source.config.grace_seconds,
        ..Default::default()
    };
    let mut run = job(id, at);
    run.directory.clone_from(&source.config.directory);
    run.trigger = if tick.is_some() {
        JobTrigger::Automatic
    } else {
        JobTrigger::Manual
    };
    run.kind = JobKind::Workflow;
    run.origin = Some(origin.clone());
    let steps = plan
        .steps
        .iter()
        .map(|step| {
            let mut child = run.clone();
            if plan.steps.len() > 1 {
                child.id = format!("{id}/{}", step.id);
            }
            child.kind = step.task.kind();
            let mut origin = JobOrigin {
                step_id: Some(step.id.clone()),
                mode: trigger.mode(step),
                ..origin.clone()
            };
            let config = match &step.task {
                StepTask::Scan {} => None,
                StepTask::Inline { config } => Some(config),
                StepTask::Rule { rule_id, .. } => {
                    assert_eq!(rule_id, &rule.id);
                    origin.rule_id = Some(rule.id.clone());
                    origin.rule_version = Some(rule.version);
                    Some(&rule.config)
                }
            };
            if let Some(RuleConfig::Tag { tagging }) = config {
                child.tagging.clone_from(tagging);
            }
            child.origin = Some(origin);
            WorkflowStep {
                key: step.id.clone(),
                job: child,
                files: None,
            }
        })
        .collect::<Vec<_>>();
    if let [only] = steps.as_slice() {
        run = only.job.clone();
    }
    (run, steps)
}

pub(super) async fn contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    conflicting_disposition_rolls_back_with_concurrent_reference(store).await?;
    let reopened = Store::connect(url).await?;
    let rule = tagging_rule(1, false);
    store.create_task_rule(&rule).await?;
    assert!(
        store
            .create_task_rule(&rule)
            .await
            .unwrap_err()
            .is::<RuleConflict>()
    );

    let mut folder = source("automation-folder", ROOT, DIR);
    let tag = tag_step("tag", &rule);
    folder.config.ignore = vec![".trash/**".into()];
    folder.config.plans = vec![
        plan("main", vec![tag.clone(), tag_step("tag-again", &rule)]),
        plan("secondary", vec![tag.clone()]),
    ];
    let mut invalid = folder.clone();
    invalid.config.plans[0].steps[0].task = StepTask::Rule {
        rule_id: rule.id.clone(),
        task_kind: JobKind::ArchiveMusic,
    };
    assert!(
        store
            .create_folder_automation(&invalid)
            .await
            .unwrap_err()
            .is::<RuleConflict>()
    );
    assert!(store.source(&folder.id).await?.is_none());
    assert!(store.create_folder_automation(&folder).await?);
    assert!(
        !reopened
            .create_folder_automation(&source("duplicate-directory", ROOT, DIR))
            .await?
    );
    let mut other = source("automation-other", "automation-other-root", DIR);
    other.config.ignore.clone_from(&folder.config.ignore);
    other.config.plans = vec![folder.config.plans[0].clone()];
    other.config.plans[0].steps.truncate(1);
    assert!(reopened.create_folder_automation(&other).await?);
    assert_eq!(reopened.sources_for_root(ROOT).await?, [folder.clone()]);

    let (main, steps) = prepare_run(
        "automation-main",
        100,
        &folder,
        &folder.config.plans[0],
        0,
        Some(100),
        &rule,
    );
    let (duplicate, duplicates) = prepare_run(
        "automation-duplicate",
        100,
        &folder,
        &folder.config.plans[0],
        0,
        Some(100),
        &rule,
    );
    let (first, second) = tokio::try_join!(
        store.enqueue_plan(&folder, &main, &steps, Some(100)),
        reopened.enqueue_plan(&folder, &duplicate, &duplicates, Some(100)),
    )?;
    let (main, steps, ignored) = match (first, second) {
        (true, false) => (main, steps, duplicate),
        (false, true) => (duplicate, duplicates, main),
        _ => anyhow::bail!("expected exactly one insertion per scheduled tick"),
    };
    assert!(store.get(&ignored.id).await?.is_none());
    let (other_tick, second_trigger) = prepare_run(
        "automation-other-trigger",
        101,
        &folder,
        &folder.config.plans[0],
        1,
        Some(100),
        &rule,
    );
    assert!(
        store
            .enqueue_plan(&folder, &other_tick, &second_trigger, Some(100))
            .await?
    );
    let (manual, manual_step) = prepare_run(
        "automation-manual",
        102,
        &folder,
        &folder.config.plans[1],
        0,
        None,
        &rule,
    );
    assert!(
        store
            .enqueue_plan(&folder, &manual, &manual_step, None)
            .await?
    );
    let (parallel, parallel_step) = prepare_run(
        "automation-parallel",
        103,
        &other,
        &other.config.plans[0],
        0,
        Some(100),
        &rule,
    );
    assert!(
        reopened
            .enqueue_plan(&other, &parallel, &parallel_step, Some(100))
            .await?
    );
    let queue = reopened.admission_queue().await?;
    assert!(queue.iter().any(|entry| entry.job.id == main.id));
    assert!(!queue.iter().any(|entry| entry.job.id == steps[0].job.id));
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let members: Vec<String> = sqlx::query_scalar(
            "SELECT step_id FROM workflow_steps WHERE run_id = $1 ORDER BY ordinal",
        )
        .bind(&main.id)
        .fetch_all(&mut *tx)
        .await?;
        assert_eq!(members, [steps[0].job.id.clone(), steps[1].job.id.clone()]);
        tx.commit().await?;
    });
    let latest = reopened.latest_plan_runs(&folder.id).await?;
    assert_eq!(
        latest
            .iter()
            .map(|result| (
                result.plan_id.as_str(),
                result.job_id.as_str(),
                result.status
            ))
            .collect::<Vec<_>>(),
        [
            ("main", other_tick.id.as_str(), JobStatus::Queued),
            ("secondary", manual.id.as_str(), JobStatus::Queued)
        ]
    );

    let candidates = [
        candidate(PATH, "v1"),
        candidate("Inbox/现场/.TRASH/a.flac", "skip"),
    ];
    for step in steps.iter().chain(&manual_step).chain(&parallel_step) {
        assert_eq!(
            store
                .claim_source_page(
                    &step.job,
                    if step.job.id == parallel.id {
                        &other.root_key
                    } else {
                        ROOT
                    },
                    &candidates
                )
                .await?,
            [PATH]
        );
    }
    assert_eq!(
        store
            .claim_source_page(&second_trigger[0].job, ROOT, &candidates)
            .await?,
        Vec::<String>::new()
    );
    store.put_item(&steps[0].job.id, &item(PATH)).await?;
    store.seal_automation(&steps[0].job.id).await?;
    assert!(
        reopened
            .unprocessed_source_paths(&steps[0].job.id, None, 10)
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened
            .unprocessed_source_paths(&steps[1].job.id, None, 10)
            .await?,
        [PATH]
    );

    let stale = folder.clone();
    folder.config.plans[0].triggers[1].enabled = false;
    assert_eq!(
        store.update_source(&folder).await?,
        Some(vec![other_tick.id.clone()])
    );
    folder.revision += 1;
    assert_eq!(reopened.update_source(&stale).await?, None);
    assert_eq!(store.delete_source(&stale).await?, None);
    let (stale_run, stale_steps) = prepare_run(
        "automation-stale",
        110,
        &stale,
        &stale.config.plans[0],
        0,
        Some(110),
        &rule,
    );
    assert!(
        !reopened
            .enqueue_plan(&stale, &stale_run, &stale_steps, Some(110))
            .await?
    );
    let (paused, paused_steps) = prepare_run(
        "automation-paused",
        111,
        &folder,
        &folder.config.plans[0],
        1,
        Some(111),
        &rule,
    );
    assert!(
        !store
            .enqueue_plan(&folder, &paused, &paused_steps, Some(111))
            .await?
    );

    folder.config.plans[0].steps.swap(0, 1);
    folder.config.plans[0].enabled = false;
    let mut affected = vec![main.id.clone(), other_tick.id.clone()];
    affected.sort();
    assert_eq!(reopened.update_source(&folder).await?, Some(affected));
    folder.revision += 1;
    let error = store
        .delete_task_rule(RULE, 1)
        .await
        .unwrap_err()
        .downcast::<RuleInUse>()?;
    assert_eq!(error.references.len(), 4);
    assert!(error.references.contains(&RuleReference {
        directory: DIR.into(),
        plan_id: "main".into(),
        step_id: "tag-again".into()
    }));
    folder.config.plans[0].enabled = true;
    assert!(store.update_source(&folder).await?.is_some());
    folder.revision += 1;
    let folder = reopened
        .source(&folder.id)
        .await?
        .context("missing resumed source")?;
    let updated = tagging_rule(2, true);
    let mut affected = vec![
        main.id.clone(),
        other_tick.id.clone(),
        manual.id.clone(),
        parallel.id.clone(),
    ];
    affected.sort();
    assert_eq!(store.update_task_rule(&updated).await?, affected);
    assert!(
        reopened
            .update_task_rule(&updated)
            .await
            .unwrap_err()
            .is::<RuleConflict>()
    );
    assert!(
        !reopened
            .get(&steps[0].job.id)
            .await?
            .unwrap()
            .tagging
            .overwrite
    );

    let at = 120;
    let (stale_rule, stale_steps) = prepare_run(
        "automation-stale-rule",
        at,
        &folder,
        &folder.config.plans[0],
        0,
        Some(at),
        &rule,
    );
    assert!(
        store
            .enqueue_plan(&folder, &stale_rule, &stale_steps, Some(at))
            .await
            .unwrap_err()
            .is::<RuleConflict>()
    );
    assert!(reopened.snapshot(&stale_rule.id).await?.is_none());
    let (collision, collision_steps) = prepare_run(
        &main.id,
        at,
        &folder,
        &folder.config.plans[0],
        0,
        Some(at),
        &updated,
    );
    assert!(
        store
            .enqueue_plan(&folder, &collision, &collision_steps, Some(at))
            .await
            .is_err()
    );
    let (resumed, reordered) = prepare_run(
        "automation-resumed",
        at,
        &folder,
        &folder.config.plans[0],
        0,
        Some(at),
        &updated,
    );
    assert!(
        reopened
            .enqueue_plan(&folder, &resumed, &reordered, Some(at))
            .await?
    );
    assert_eq!(reordered[0].key, "tag-again");
    assert!(
        store
            .get(&reordered[0].job.id)
            .await?
            .unwrap()
            .tagging
            .overwrite
    );
    for step in &reordered {
        assert!(
            store
                .claim_source_page(&step.job, ROOT, &candidates)
                .await?
                .is_empty()
        );
    }
    let (old_tick, old_steps) = prepare_run(
        "automation-old-tick",
        119,
        &folder,
        &folder.config.plans[0],
        0,
        Some(119),
        &updated,
    );
    assert!(
        !store
            .enqueue_plan(&folder, &old_tick, &old_steps, Some(119))
            .await?
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let stored: (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), MAX(due) FROM source_trigger_ticks
             WHERE source_id = 'automation-folder' AND plan_id = 'main' AND trigger_id = 'daily'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(stored, (1, at));
        let manual_ticks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM source_trigger_ticks
             WHERE source_id = 'automation-folder' AND plan_id = 'secondary'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(manual_ticks, 0);
        tx.commit().await?;
    });

    let mut folder = folder;
    for plan in &mut folder.config.plans {
        for step in &mut plan.steps {
            step.task = StepTask::Inline {
                config: updated.config.clone(),
            };
        }
    }
    assert!(store.update_source(&folder).await?.is_some());
    folder.revision += 1;
    assert_eq!(store.task_rule_references(RULE).await?.len(), 1);
    let (removed, deleted) = tokio::join!(
        store.delete_source(&other),
        reopened.delete_task_rule(RULE, 2),
    );
    assert_eq!(removed?, Some(vec![parallel.id.clone()]));
    let affected = match deleted {
        Ok(affected) => affected,
        Err(error) => {
            assert!(error.is::<RuleInUse>());
            store.delete_task_rule(RULE, 2).await?
        }
    };
    assert!(affected.contains(&parallel.id) && affected.contains(&resumed.id));
    assert_eq!(affected.len(), 5);
    assert!(reopened.task_rule_references(RULE).await?.is_empty());
    assert_eq!(store.delete_source(&folder).await?.unwrap().len(), 4);
    assert_eq!(
        store.get(&resumed.id).await?.unwrap().status,
        JobStatus::Queued
    );
    assert_eq!(
        store.get(&reordered[0].job.id).await?.unwrap().origin,
        reordered[0].job.origin
    );

    scan_import_contract(store, fixture).await?;
    Ok(())
}

async fn conflicting_disposition_rolls_back_with_concurrent_reference(store: &Store) -> Result<()> {
    let archive = |version, destination: &str| -> Result<TaskRule> {
        Ok(TaskRule {
            id: "shared-archive".into(),
            version,
            name: "Shared".into(),
            config: serde_json::from_value(serde_json::json!({
                "kind":"archive_music",
                "archive_music":{"tracks":{"destination":"Shelf","unit_selection":{
                    "strategy":"best","disposition":"move_to_directory","directory":destination
                }}}
            }))?,
        })
    };
    let rule = archive(1, "Parking")?;
    store.create_task_rule(&rule).await?;
    let mut folder = source("shared-folder", ROOT, DIR);
    let step = PlanStep {
        task: StepTask::Rule {
            rule_id: rule.id.clone(),
            task_kind: JobKind::ArchiveMusic,
        },
        mode: StepMode::Scan,
        ..tag_step("archive", &rule)
    };
    folder.config.plans.push(plan("daily", vec![step]));
    let conflict = archive(2, "Inbox")?;
    let (create, update) = tokio::join!(
        store.create_folder_automation(&folder),
        store.update_task_rule(&conflict)
    );
    match (create, update) {
        (Ok(true), Err(error)) => {
            assert!(error.is::<RuleDirectoryConflict>());
            assert_eq!(store.task_rule(&rule.id).await?, Some(rule.clone()));
            store.delete_source(&folder).await?.unwrap();
            store.delete_task_rule(&rule.id, 1).await?;
        }
        (Err(error), Ok(affected)) => {
            assert!(error.is::<RuleDirectoryConflict>());
            assert!(affected.is_empty());
            assert!(store.source(&folder.id).await?.is_none());
            store.delete_task_rule(&rule.id, 2).await?;
        }
        result => anyhow::bail!("conflicting changes were not serialized: {result:?}"),
    }
    Ok(())
}

async fn scan_import_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    let mut folder = source("automation-scan", "automation-scan-root", "");
    folder.config.plans = vec![plan(
        "scan",
        vec![PlanStep {
            id: "scan".into(),
            task: StepTask::Scan {},
            mode: StepMode::WholeDirectory,
            include_target_extras: false,
        }],
    )];
    assert!(store.create_folder_automation(&folder).await?);
    let (scan, steps) = prepare_run(
        "automation-scan-job",
        130,
        &folder,
        &folder.config.plans[0],
        0,
        None,
        &tagging_rule(1, false),
    );
    assert!(store.enqueue_plan(&folder, &scan, &steps, None).await?);
    assert!(store.pending_ids().await?.contains(&scan.id));
    store.set_status(&scan.id, JobStatus::Running, None).await?;
    let observation = InventoryObservation {
        path: "found.flac".into(),
        expected: None,
        change: ObservationChange::Read {
            identity: "scan-identity".into(),
            version: "scan-version".into(),
            media: Default::default(),
        },
    };
    store
        .record_scan_observation(
            &folder.root_key,
            &scan.id,
            &observation,
            &item(&observation.path),
        )
        .await?;
    store.finish_scan(&scan).await?;
    store.finish_scan(&scan).await?;
    let cancelled = Job {
        kind: JobKind::Scan,
        directory: String::new(),
        ..job("cancelled-scan-import", 131)
    };
    store.create_scoped(&cancelled, &folder.root_key).await?;
    store
        .set_status(&cancelled.id, JobStatus::Running, None)
        .await?;
    let extra = InventoryObservation {
        path: "cancelled.flac".into(),
        ..observation.clone()
    };
    store
        .record_scan_observation(&folder.root_key, &cancelled.id, &extra, &item(&extra.path))
        .await?;
    assert!(store.request_cancel(&cancelled.id).await?);
    store.finish_scan(&cancelled).await?;
    assert_eq!(
        store.snapshot(&cancelled.id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let imported: Option<String> = sqlx::query_scalar(
            "SELECT first_scan_job_id FROM inventory_files
             WHERE root_key = 'automation-scan-root' AND path = 'found.flac'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(imported, Some(scan.id.clone()));
        let not_imported: Option<String> = sqlx::query_scalar(
            "SELECT first_scan_job_id FROM inventory_files
             WHERE root_key = 'automation-scan-root' AND path = 'cancelled.flac'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(not_imported, None);
        let pending: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM inventory_scan_entries WHERE job_id = $1")
                .bind(&scan.id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(pending, 0);
        tx.commit().await?;
    });
    let latest = store.latest_plan_runs(&folder.id).await?;
    assert_eq!(latest[0].status, JobStatus::Completed);
    assert_eq!(latest[0].job_id, scan.id);
    Ok(())
}
