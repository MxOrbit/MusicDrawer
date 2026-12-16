use super::{Fixture, admitted_job_ids, item, job, observe_identity, source};
use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        inventory::{InventoryObservation, ObservationChange},
        jobs::{Job, JobKind, JobStatus, JobTrigger, TagSelection, WorkflowStep},
        rules::{RuleConfig, RuleReference, TaskRule},
        sources::{
            AutomationPlan, FileCondition, FileEventKind, FileEventRecord, FileScope, FileTrigger,
            JobOrigin, PlanStep, PlanTrigger, ScanEvent, ScanPublication, Schedule, Source,
            StepMode, StepTask, Trigger,
        },
        tagging::TaggingOptions,
    },
    infrastructure::storage::{RuleConflict, RuleDirectoryConflict, RuleInUse, Store},
};
use sqlx::{Connection, Row};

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
                schedule: Some(Schedule::Daily {
                    timezone: "UTC".into(),
                    time: "01:00".into(),
                }),
                event: None,
                files: None,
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
    let file_event = trigger.files.clone().map(|filter| FileEventRecord {
        kind: FileEventKind::Created,
        path: format!("{}/Album/download.done", source.config.directory),
        from: None,
        first_at: at - 17,
        last_at: at - 10,
        count: 3,
        scope: filter.scope,
        filter,
        quiet: source.config.quiet,
    });
    let origin = JobOrigin {
        source_id: source.id.clone(),
        plan_id: plan.id.clone(),
        plan_name: plan.name.clone(),
        trigger_id: trigger.id.clone(),
        trigger: if trigger.is_scan_event() {
            Trigger::ScanAdded
        } else if file_event.is_some() {
            Trigger::Filesystem
        } else if tick.is_some() {
            Trigger::Schedule
        } else {
            Trigger::Manual
        },
        event_paths: file_event
            .iter()
            .map(|_| format!("{}/Album", source.config.directory))
            .collect(),
        file_event,
        tick,
        schedule: trigger.schedule.clone(),
        ignore: source.config.ignore.clone(),
        grace_seconds: source.config.grace_seconds,
        ..Default::default()
    };
    let mut run = job(id, at);
    run.directory.clone_from(&source.config.directory);
    run.trigger = if tick.is_some() || trigger.is_listener() {
        JobTrigger::Automatic
    } else {
        JobTrigger::Manual
    };
    run.kind = JobKind::Workflow;
    run.origin = Some(origin.clone());
    let configs: Vec<_> = if trigger.is_listener() {
        plan.listener_steps().collect()
    } else {
        plan.steps.iter().collect()
    };
    let mut scanned = false;
    let steps = configs
        .iter()
        .map(|step| {
            let mut child = run.clone();
            if configs.len() > 1 {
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
            if origin.trigger == Trigger::Filesystem
                && scanned
                && child.kind == JobKind::Tag
                && origin.mode == StepMode::Imported
            {
                child.selection = Some(TagSelection::Paths { paths: vec![] });
                child.selected_count = Some(0);
            }
            scanned |= child.kind == JobKind::Scan;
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

    let audio = tempfile::tempdir()?;
    let root = audio.path().canonicalize()?;
    std::fs::create_dir_all(root.join(DIR).join(".TRASH"))?;
    let mut candidates = Vec::new();
    for (path, version) in [(PATH, "v1"), ("Inbox/现场/.TRASH/a.flac", "skip")] {
        std::fs::write(root.join(path), version)?;
        candidates.push((path.into(), version.into(), observe_identity(&root, path)?));
    }
    for step in steps.iter().chain(&manual_step).chain(&parallel_step) {
        let key = if step.job.id == parallel.id {
            &other.root_key
        } else {
            ROOT
        };
        store
            .claim_observed_source_page(&step.job, key, &candidates)
            .await?;
        assert_eq!(
            reopened
                .unprocessed_source_paths(&step.job.id, None, 10)
                .await?,
            [PATH]
        );
        assert_eq!(
            fixture.stored_identity(&step.job.id, PATH).await?,
            Some(candidates[0].2.identity.clone())
        );
    }
    store
        .claim_observed_source_page(&second_trigger[0].job, ROOT, &candidates)
        .await?;
    assert!(
        reopened
            .source_version(&second_trigger[0].job.id, PATH)
            .await?
            .is_none()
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
        store
            .claim_observed_source_page(&step.job, ROOT, &candidates)
            .await?;
        assert!(reopened.source_version(&step.job.id, PATH).await?.is_none());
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

    scan_import_contract(store, &reopened, fixture).await?;
    file_event_contract(url, store, fixture).await?;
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

async fn scan_import_contract(
    store: &Store,
    reopened: &Store,
    fixture: &mut Fixture,
) -> Result<()> {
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
    let mut listener = plan(
        "listener",
        vec![PlanStep {
            id: "new-tracks".into(),
            task: StepTask::Inline {
                config: tagging_rule(1, false).config,
            },
            mode: StepMode::WholeDirectory,
            include_target_extras: false,
        }],
    );
    listener
        .steps
        .insert(0, folder.config.plans[0].steps[0].clone());
    listener.triggers.truncate(1);
    listener.triggers[0].schedule = None;
    listener.triggers[0].event = Some(ScanEvent::ScanAdded);
    folder.config.plans.push(listener);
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
    assert!(admitted_job_ids(store).await?.contains(&scan.id));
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
    let mut publication = ScanPublication {
        sources: vec![folder.clone()],
        batches: vec![prepare_run(
            "listener-run",
            131,
            &folder,
            &folder.config.plans[1],
            0,
            None,
            &tagging_rule(1, false),
        )],
    };
    publication.sources[0].revision += 1;
    assert!(!store.finish_scan(&scan, &publication).await?);
    assert_eq!(
        store.snapshot(&scan.id).await?.unwrap().status,
        JobStatus::Running
    );
    publication.sources[0].revision = folder.revision;
    assert!(store.finish_scan(&scan, &publication).await?);
    assert!(reopened.finish_scan(&scan, &publication).await?);
    let batch = reopened.get("listener-run").await?.unwrap();
    let internal = &publication.batches[0].1[0].job;
    let downstream = &publication.batches[0].1[1].job;
    assert_eq!(
        reopened.get(&downstream.id).await?.unwrap().selected_count,
        Some(1)
    );
    assert_eq!(batch.origin.unwrap().trigger, Trigger::ScanAdded);
    assert!(
        !reopened
            .list_job_page(0, 100)
            .await?
            .iter()
            .any(|job| job.id == batch.id)
    );
    store
        .set_status(&batch.id, JobStatus::Running, None)
        .await?;
    store
        .set_status(&internal.id, JobStatus::Running, None)
        .await?;
    let discovered = InventoryObservation {
        path: "inside.flac".into(),
        expected: None,
        change: ObservationChange::Read {
            identity: "inside-identity".into(),
            version: "inside-version".into(),
            media: Default::default(),
        },
    };
    store
        .record_scan_observation(
            &folder.root_key,
            &internal.id,
            &discovered,
            &item(&discovered.path),
        )
        .await?;
    assert!(
        store
            .finish_scan(internal, &ScanPublication::default())
            .await?
    );
    assert_eq!(
        reopened.get(&downstream.id).await?.unwrap().selected_count,
        Some(2)
    );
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
    assert!(
        store
            .cancel_confirmed(&cancelled.id, &Default::default())
            .await?
            .is_some()
    );
    assert!(store.finish_scan(&cancelled, &publication).await?);
    assert_eq!(
        store.snapshot(&cancelled.id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let batches: Vec<(String, i64)> = sqlx::query_as(
            "SELECT scan_id, input_count FROM listener_batches WHERE source_id = $1",
        )
        .bind(&folder.id)
        .fetch_all(&mut *tx)
        .await?;
        assert_eq!(batches, [(scan.id.clone(), 1)]);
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
    assert_eq!(latest.len(), 2);
    assert_eq!(latest[0].job_id, batch.id);
    assert_eq!(latest[1].status, JobStatus::Completed);
    assert_eq!(latest[1].job_id, scan.id);
    Ok(())
}

async fn file_event_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let mut folder = source("automation-files", "automation-files-root", "Downloads");
    folder.config.ignore = vec![".cache/**".into()];
    let mut rule = tagging_rule(1, false);
    rule.id = "filesystem-tag-rule".into();
    store.create_task_rule(&rule).await?;
    let scan = PlanStep {
        id: "scan".into(),
        task: StepTask::Scan {},
        mode: StepMode::WholeDirectory,
        include_target_extras: false,
    };
    let mut imported = tag_step("new-files", &rule);
    imported.mode = StepMode::Imported;
    let scope_tag = |id: &str| PlanStep {
        id: id.into(),
        task: StepTask::Inline {
            config: rule.config.clone(),
        },
        mode: StepMode::WholeDirectory,
        include_target_extras: false,
    };
    let mut listeners = plan(
        "mixed",
        vec![
            scope_tag("before-scan"),
            scan,
            imported.clone(),
            PlanStep {
                id: "same-rule".into(),
                ..imported
            },
            scope_tag("event-scope"),
        ],
    );
    let filter = FileTrigger {
        groups: vec![FileCondition {
            events: vec![FileEventKind::Created],
            categories: vec![],
            include: vec!["*.done".into()],
            paths: vec![],
        }],
        exclude: vec![],
        scope: FileScope::Tree,
        include_unmatched: true,
    };
    for id in ["marker", "other-marker"] {
        listeners.triggers.push(PlanTrigger {
            id: id.into(),
            enabled: true,
            schedule: None,
            event: None,
            files: Some(filter.clone()),
            overrides: vec![],
        });
    }
    folder.config.plans.push(listeners);
    assert!(store.create_folder_automation(&folder).await?);

    let prepare = |folder: &Source, id, trigger, rule: &TaskRule| {
        prepare_run(
            id,
            200,
            folder,
            &folder.config.plans[0],
            trigger,
            None,
            rule,
        )
    };
    let (first, steps) = prepare(&folder, "marker-batch", 2, &rule);
    let (second, retry) = prepare(&folder, "other-marker-batch", 3, &rule);
    assert_eq!(
        steps
            .iter()
            .map(|step| step.key.as_str())
            .collect::<Vec<_>>(),
        ["before-scan", "scan", "new-files", "event-scope"]
    );
    let imported = &steps[2].job;
    assert!(store.enqueue_plan(&folder, &first, &steps, None).await?);
    // Fail the last insert of the second batch, after writing its queue and steps.
    fixture
        .execute("CREATE UNIQUE INDEX reject_equal_input_count ON listener_batches (input_count)")
        .await?;
    let queue = admitted_job_ids(store).await?;
    assert!(
        store
            .enqueue_plan(&folder, &second, &retry, None)
            .await
            .is_err()
    );
    assert_eq!(admitted_job_ids(store).await?, queue);
    assert!(store.get(&second.id).await?.is_none());
    for step in &retry {
        assert!(store.get(&step.job.id).await?.is_none());
    }
    fixture
        .execute("DROP INDEX reject_equal_input_count")
        .await?;
    assert!(store.enqueue_plan(&folder, &second, &retry, None).await?);
    let reopened = Store::connect(url).await?;

    for layer in 0..3 {
        let enabled = folder.clone();
        let (stale, stale_steps) = prepare(&enabled, "stale-file-batch", 2, &rule);
        let flag = match layer {
            0 => &mut folder.config.enabled,
            1 => &mut folder.config.plans[0].enabled,
            _ => &mut folder.config.plans[0].triggers[2].enabled,
        };
        *flag = false;
        assert!(
            store
                .update_source(&folder)
                .await?
                .unwrap()
                .contains(&first.id)
        );
        folder.revision += 1;
        let (paused, paused_steps) = prepare(&folder, "paused-file-batch", 2, &rule);
        assert!(
            !reopened
                .enqueue_plan(&folder, &paused, &paused_steps, None)
                .await?
        );
        folder.config.clone_from(&enabled.config);
        assert!(store.update_source(&folder).await?.is_some());
        folder.revision += 1;
        assert!(
            !store
                .enqueue_plan(&enabled, &stale, &stale_steps, None)
                .await?
        );
    }

    folder.config.quiet.seconds += 1;
    let mut affected = store.update_source(&folder).await?.unwrap();
    affected.sort();
    assert_eq!(affected, [first.id.clone(), second.id.clone()]);
    folder.revision += 1;
    let (bad_quiet, bad_quiet_steps) = prepare(&folder, "wrong-quiet-batch", 2, &rule);
    let mut bad_quiet = bad_quiet;
    bad_quiet
        .origin
        .as_mut()
        .unwrap()
        .file_event
        .as_mut()
        .unwrap()
        .quiet
        .seconds -= 1;
    assert!(
        store
            .enqueue_plan(&folder, &bad_quiet, &bad_quiet_steps, None)
            .await
            .is_err()
    );

    let mut updated = rule.clone();
    updated.version += 1;
    updated.config = tagging_rule(2, true).config;
    assert!(store.update_task_rule(&updated).await?.contains(&first.id));
    let (stale_rule, stale_steps) = prepare(&folder, "file-batch-with-stale-rule", 2, &rule);
    assert!(
        store
            .enqueue_plan(&folder, &stale_rule, &stale_steps, None)
            .await
            .unwrap_err()
            .is::<RuleConflict>()
    );
    assert_eq!(reopened.get(&first.id).await?.unwrap().origin, first.origin);
    let saved = reopened.get(&imported.id).await?.unwrap();
    assert_eq!(saved.origin, imported.origin);
    assert!(!saved.tagging.overwrite);
    assert_eq!(saved.selection, Some(TagSelection::Paths { paths: vec![] }));
    assert_eq!(saved.selected_count, Some(0));

    // The first scan supplies one new ID. The second sees the same file and
    // leaves its Imported step empty. Both event scopes stay as submitted.
    for (run, steps) in [(&first, &steps), (&second, &retry)] {
        let scan = &steps[1].job;
        store.set_status(&run.id, JobStatus::Running, None).await?;
        store.set_status(&scan.id, JobStatus::Running, None).await?;
        let path = "Downloads/Album/found.flac";
        let expected = store.inventory_path(&folder.root_key, path).await?;
        assert_eq!(expected.is_some(), run.id == second.id);
        store
            .record_scan_observation(
                &folder.root_key,
                &scan.id,
                &InventoryObservation {
                    path: path.into(),
                    expected,
                    change: ObservationChange::Read {
                        identity: "filesystem-identity".into(),
                        version: "filesystem-version".into(),
                        media: Default::default(),
                    },
                },
                &item(path),
            )
            .await?;
        assert!(store.finish_scan(scan, &ScanPublication::default()).await?);
        let imported = reopened.get(&steps[2].job.id).await?.unwrap();
        let paths = if run.id == first.id {
            vec![path.into()]
        } else {
            vec![]
        };
        assert_eq!(imported.selected_count, Some(i64::try_from(paths.len())?));
        assert_eq!(imported.selection, Some(TagSelection::Paths { paths }));
        for step in [&steps[0], &steps[3]] {
            let job = reopened.get(&step.job.id).await?.unwrap();
            assert_eq!(job.selection, None);
            assert_eq!(job.origin, step.job.origin);
        }
    }
    assert!(
        reopened
            .list_job_page(0, 100)
            .await?
            .iter()
            .all(|job| job.id != first.id && job.id != second.id)
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let batches: Vec<(String, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT b.run_id, b.scan_id, b.input_count, b.ordinal - q.position
             FROM listener_batches b JOIN queue_entries q ON q.job_id = b.run_id
             WHERE b.source_id = $1 ORDER BY b.ordinal DESC",
        )
        .bind(&folder.id)
        .fetch_all(&mut *tx)
        .await?;
        assert_eq!(batches, [(second.id, None, 3, 0), (first.id, None, 3, 0)]);
        let sealed: Vec<bool> =
            sqlx::query_scalar("SELECT inputs_sealed FROM jobs WHERE id IN ($1, $2)")
                .bind(&imported.id)
                .bind(&retry[2].job.id)
                .fetch_all(&mut *tx)
                .await?;
        assert_eq!(sealed, [true, true]);
        tx.commit().await?;
    });
    listener_history_index(fixture).await?;
    Ok(())
}

async fn listener_history_index(fixture: &mut Fixture) -> Result<()> {
    let (explain, column) = match fixture {
        Fixture::Sqlite(_) => ("EXPLAIN QUERY PLAN", 3),
        Fixture::Postgres(_) => ("EXPLAIN", 0),
    };
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::query(
            "WITH RECURSIVE sample(n) AS (
                 SELECT 1 UNION ALL SELECT n + 1 FROM sample WHERE n < 4096
             )
             INSERT INTO jobs (id, root_key, kind, directory, created_at, status, tagging)
             SELECT 'history-' || n, $1, 'tag', 'Other', n, 'completed', $2 FROM sample",
        )
        .bind(ROOT)
        .bind(serde_json::to_string(&TaggingOptions::default())?)
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(
            "INSERT INTO listener_batches (run_id, source_id, scan_id, input_count, ordinal)
             SELECT id, 'other-history', NULL, 1, created_at
             FROM jobs WHERE id LIKE 'history-%';
             ANALYZE listener_batches",
        )
        .execute(&mut *tx)
        .await?;
        let mut query = sqlx::QueryBuilder::new(explain);
        let plan = query
            .push(
                " SELECT run_id FROM listener_batches
                  WHERE source_id = 'automation-files' ORDER BY ordinal DESC LIMIT 2",
            )
            .build()
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| row.try_get::<String, _>(column))
            .collect::<sqlx::Result<Vec<_>>>()?;
        tx.rollback().await?;
        assert!(
            plan.iter()
                .any(|row| row.contains("listener_batches_by_source")),
            "{plan:?}"
        );
    });
    Ok(())
}
