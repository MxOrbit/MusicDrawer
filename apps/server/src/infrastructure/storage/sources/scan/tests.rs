use super::*;
use crate::{
    application::queued,
    domain::{
        inventory::{InventoryObservation, ObservationChange, Publish},
        jobs::{JobItem, JobTrigger},
        organization::MusicArchiveOptions,
        rules::{RuleConfig, TaskRule},
        sources::{
            AutomationPlan, JobOrigin, PlanStep, PlanTrigger, ScanEvent, SourceConfig, StepMode,
            StepTask,
        },
    },
};

const ROOT: &str = "scan-test-root";

fn step(id: &str, task: StepTask, mode: StepMode) -> PlanStep {
    PlanStep {
        id: id.into(),
        task,
        mode,
        include_target_extras: false,
    }
}

fn tag() -> RuleConfig {
    RuleConfig::Tag {
        tagging: Default::default(),
    }
}

fn source(id: &str, directory: &str, steps: Vec<PlanStep>) -> Source {
    let trigger = PlanTrigger {
        id: "new".into(),
        enabled: true,
        schedule: None,
        event: Some(ScanEvent::ScanAdded),
        files: None,
        overrides: Vec::new(),
    };
    Source {
        id: id.into(),
        root_key: ROOT.into(),
        revision: 1,
        config: SourceConfig {
            directory: directory.into(),
            plans: vec![AutomationPlan {
                id: "import".into(),
                name: "Import".into(),
                enabled: true,
                steps,
                triggers: vec![
                    PlanTrigger {
                        id: "disabled".into(),
                        enabled: false,
                        ..trigger.clone()
                    },
                    trigger.clone(),
                    PlanTrigger {
                        id: "another".into(),
                        ..trigger
                    },
                ],
            }],
            ..Default::default()
        },
    }
}

fn publication(sources: &[Source], rule_version: i64) -> Result<ScanPublication> {
    let mut batches = Vec::new();
    for source in sources.iter().filter(|source| source.config.enabled) {
        for plan in &source.config.plans {
            let trigger = plan.scan_trigger().context("scan trigger")?;
            let origin = JobOrigin {
                source_id: source.id.clone(),
                plan_id: plan.id.clone(),
                plan_name: plan.name.clone(),
                trigger_id: trigger.id.clone(),
                trigger: Trigger::ScanAdded,
                ignore: source.config.ignore.clone(),
                ..Default::default()
            };
            let mut steps = Vec::new();
            for config in plan.listener_steps() {
                let mut job = queued(config.task.kind(), source.config.directory.clone())?;
                job.trigger = JobTrigger::Automatic;
                let mut step_origin = JobOrigin {
                    step_id: Some(config.id.clone()),
                    mode: trigger.mode(config),
                    ..origin.clone()
                };
                match &config.task {
                    StepTask::Rule { rule_id, .. } => {
                        step_origin.rule_id = Some(rule_id.clone());
                        step_origin.rule_version = Some(rule_version);
                    }
                    StepTask::Inline {
                        config: RuleConfig::ArchiveMusic { archive_music },
                    } => {
                        let mut options = MusicArchiveOptions::from((**archive_music).clone());
                        options.mode = ArchiveMode::Database;
                        job.archive_music = Some(options);
                    }
                    _ => {}
                }
                job.origin = Some(step_origin);
                steps.push(WorkflowStep {
                    key: config.id.clone(),
                    job,
                    files: None,
                });
            }
            let run = if let [step] = steps.as_slice() {
                step.job.clone()
            } else {
                let mut run = queued(JobKind::Workflow, source.config.directory.clone())?;
                run.trigger = JobTrigger::Automatic;
                run.origin = Some(origin);
                run
            };
            batches.push((run, steps));
        }
    }
    Ok(ScanPublication {
        sources: sources.to_vec(),
        batches,
    })
}

async fn scan(store: &Store) -> Result<Job> {
    let scan = queued(JobKind::Scan, String::new())?;
    store.create_scoped(&scan, ROOT).await?;
    store.set_status(&scan.id, JobStatus::Running, None).await?;
    Ok(scan)
}

async fn observe(store: &Store, scan: &Job, path: &str) -> Result<()> {
    observe_identity(store, scan, path, format!("identity:{path}")).await
}

async fn observe_identity(store: &Store, scan: &Job, path: &str, identity: String) -> Result<()> {
    store
        .record_scan_observation(
            ROOT,
            &scan.id,
            &InventoryObservation {
                path: path.into(),
                expected: store.inventory_path(ROOT, path).await?,
                change: ObservationChange::Read {
                    identity,
                    version: "initial".into(),
                    media: Default::default(),
                },
            },
            &JobItem::failed(path.into(), "fixture"),
        )
        .await?;
    Ok(())
}

async fn selected(store: &Store, job: &Job) -> Result<Vec<String>> {
    let job = store.get(&job.id).await?.context("saved job")?;
    let TagSelection::Paths { paths } = job.selection.context("saved selection")?;
    assert_eq!(job.selected_count, Some(i64::try_from(paths.len())?));
    Ok(paths)
}

#[tokio::test]
async fn first_imports_publish_to_their_closest_enabled_owner_once() -> Result<()> {
    let store = Store::connect("sqlite::memory:").await?;
    let tag_step = step(
        "tag",
        StepTask::Inline { config: tag() },
        StepMode::Incremental,
    );
    let mut outer = source("outer", "", vec![tag_step.clone()]);
    outer.config.ignore = vec!["ignored/**".into()];
    let mut another = outer.config.plans[0].clone();
    another.id = "another-plan".into();
    outer.config.plans.push(another);
    let inner = source("inner", "Child", vec![tag_step.clone()]);
    let mut paused = source("paused", "Child/Paused", vec![tag_step]);
    paused.config.enabled = false;
    let sources = [outer, inner, paused];
    for source in &sources {
        assert!(store.create_folder_automation(source).await?);
    }
    let publication = publication(&sources, 0)?;
    let first = scan(&store).await?;
    for path in [
        "song.flac",
        "Child/song.flac",
        "Child/Paused/song.flac",
        "ignored/song.flac",
        "changed.flac",
    ] {
        observe(&store, &first, path).await?;
    }
    let Pool::Sqlite(pool) = &store.pool else {
        unreachable!()
    };
    sqlx::query(
        "UPDATE inventory_files SET revision = revision + 1, version = 'later'
         WHERE root_key = $1 AND path = 'changed.flac'",
    )
    .bind(ROOT)
    .execute(pool)
    .await?;
    assert!(store.finish_scan(&first, &publication).await?);
    assert!(
        store
            .finish_scan(&first, &ScanPublication::default())
            .await?
    );
    let metadata: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT b.source_id, b.scan_id, b.input_count, b.ordinal - q.position
         FROM listener_batches b JOIN queue_entries q ON q.job_id = b.run_id ORDER BY b.ordinal",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        metadata,
        [
            ("outer".to_owned(), first.id.clone(), 1, 0),
            ("outer".to_owned(), first.id.clone(), 1, 0),
            ("inner".to_owned(), first.id.clone(), 1, 0),
        ]
    );
    for ((run, _), expected) in
        publication
            .batches
            .iter()
            .zip(["song.flac", "song.flac", "Child/song.flac"])
    {
        assert_eq!(selected(&store, run).await?, [expected]);
    }

    let repeated = scan(&store).await?;
    observe(&store, &repeated, "song.flac").await?;
    assert!(store.finish_scan(&repeated, &publication).await?);
    let cancelled = scan(&store).await?;
    observe(&store, &cancelled, "cancelled.flac").await?;
    assert!(
        store
            .cancel_confirmed(&cancelled.id, &Default::default())
            .await?
            .is_some()
    );
    assert!(
        store
            .finish_scan(&cancelled, &ScanPublication::default())
            .await?
    );
    assert_eq!(
        store.snapshot(&cancelled.id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(store.admission_queue().await?.len(), 3);
    assert_eq!(store.imported_source_page(ROOT, "", "", 10).await?.len(), 4);
    Ok(())
}

#[tokio::test]
async fn stale_sources_and_rules_leave_first_import_and_queue_unpublished() -> Result<()> {
    let store = Store::connect("sqlite::memory:").await?;
    let mut rule = TaskRule {
        id: "metadata".into(),
        version: 1,
        name: "Metadata".into(),
        config: tag(),
    };
    store.create_task_rule(&rule).await?;
    let task = StepTask::Rule {
        rule_id: rule.id.clone(),
        task_kind: JobKind::Tag,
    };
    let mut source = source(
        "source",
        "",
        vec![
            step("first", task.clone(), StepMode::Incremental),
            step("duplicate", task, StepMode::WholeDirectory),
        ],
    );
    assert!(store.create_folder_automation(&source).await?);
    let old = publication(std::slice::from_ref(&source), rule.version)?;
    let scan = scan(&store).await?;
    observe(&store, &scan, "song.flac").await?;
    assert!(
        !store
            .finish_scan(&scan, &ScanPublication::default())
            .await?
    );
    source.config.grace_seconds += 1;
    store
        .update_source(&source)
        .await?
        .context("update source")?;
    source.revision += 1;
    assert!(!store.finish_scan(&scan, &old).await?);

    let old_rule = publication(std::slice::from_ref(&source), rule.version)?;
    rule.version += 1;
    store.update_task_rule(&rule).await?;
    assert!(!store.finish_scan(&scan, &old_rule).await?);
    assert_eq!(
        store.snapshot(&scan.id).await?.unwrap().status,
        JobStatus::Running
    );
    assert!(matches!(store.admission_queue().await?.as_slice(), [only] if only.job.id == scan.id));
    assert!(
        store
            .imported_source_page(ROOT, "", "", 10)
            .await?
            .is_empty()
    );

    let current = publication(&[source], rule.version)?;
    let Pool::Sqlite(pool) = &store.pool else {
        unreachable!()
    };
    sqlx::query(
        "CREATE TRIGGER reject_listener_insert BEFORE INSERT ON listener_batches
         BEGIN SELECT RAISE(ABORT, 'fixture'); END",
    )
    .execute(pool)
    .await?;
    assert!(store.finish_scan(&scan, &current).await.is_err());
    assert!(matches!(store.admission_queue().await?.as_slice(), [only] if only.job.id == scan.id));
    assert!(
        store
            .imported_source_page(ROOT, "", "", 10)
            .await?
            .is_empty()
    );
    sqlx::query("DROP TRIGGER reject_listener_insert")
        .execute(pool)
        .await?;
    assert!(store.finish_scan(&scan, &current).await?);
    let (run, steps) = &current.batches[0];
    assert_eq!(steps.len(), 1);
    assert!(matches!(store.admission_queue().await?.as_slice(), [only] if only.job.id == run.id));
    assert_eq!(selected(&store, run).await?, ["song.flac"]);
    Ok(())
}

fn listener_source() -> Result<Source> {
    let tagging = StepTask::Inline { config: tag() };
    let archive = StepTask::Inline {
        config: serde_json::from_str(
            r#"{"kind":"archive_music","archive_music":{"tracks":{"filename_template":"{title}"}}}"#,
        )?,
    };
    Ok(source(
        "source",
        "",
        vec![
            step("before", tagging.clone(), StepMode::WholeDirectory),
            step("scan", StepTask::Scan {}, StepMode::WholeDirectory),
            step("after", tagging, StepMode::WholeDirectory),
            step("archive", archive, StepMode::Full),
        ],
    ))
}

#[tokio::test]
async fn listener_scan_adds_inputs_to_pending_steps_and_keeps_the_original_bindings() -> Result<()>
{
    let store = Store::connect("sqlite::memory:").await?;
    let source = listener_source()?;
    assert!(store.create_folder_automation(&source).await?);
    let publication = publication(&[source], 0)?;
    let external = scan(&store).await?;
    for index in 0..5 {
        observe(&store, &external, &format!("{index:02}.flac")).await?;
    }
    assert!(store.finish_scan(&external, &publication).await?);
    let (run, steps) = &publication.batches[0];
    let original = store
        .job_inventory_input(&steps[2].job.id, "00.flac")
        .await?;
    assert!(original.is_some());
    store.set_status(&run.id, JobStatus::Running, None).await?;
    let before = store
        .claim_workflow_step(&run.id)
        .await?
        .context("first step")?;
    store
        .set_status(&before.id, JobStatus::Completed, None)
        .await?;
    let child = store
        .claim_workflow_step(&run.id)
        .await?
        .context("second step")?;
    assert_eq!(child.id, steps[1].job.id);
    assert!(child.selection.is_none());
    for index in 0..20 {
        observe(&store, &child, &format!("{index:02}.flac")).await?;
    }
    assert!(
        store
            .finish_scan(&child, &ScanPublication::default())
            .await?
    );
    assert!(
        store
            .finish_scan(&child, &ScanPublication::default())
            .await?
    );
    assert_eq!(selected(&store, &before).await?.len(), 5);
    assert!(matches!(store.admission_queue().await?.as_slice(), [only] if only.job.id == run.id));
    let expected: Vec<_> = (0..20).map(|index| format!("{index:02}.flac")).collect();
    for step in &steps[2..] {
        assert_eq!(selected(&store, &step.job).await?, expected);
        for path in &expected {
            assert!(
                store
                    .job_inventory_input(&step.job.id, path)
                    .await?
                    .is_some()
            );
        }
    }
    assert_eq!(
        store
            .job_inventory_input(&steps[2].job.id, "00.flac")
            .await?,
        original
    );
    Ok(())
}

#[tokio::test]
async fn listener_scan_binds_replacements_and_follows_displaced_ids_after_moves() -> Result<()> {
    let store = Store::connect("sqlite::memory:").await?;
    let source = listener_source()?;
    assert!(store.create_folder_automation(&source).await?);
    let publication = publication(&[source], 0)?;
    let external = scan(&store).await?;
    for path in ["a.flac", "b.flac", "replaced.flac"] {
        observe(&store, &external, path).await?;
    }
    assert!(store.finish_scan(&external, &publication).await?);
    let (run, steps) = &publication.batches[0];
    store.set_status(&run.id, JobStatus::Running, None).await?;
    let before = store.claim_workflow_step(&run.id).await?.unwrap();
    let original = store.job_inventory_inputs(&before.id, None, 10).await?;
    store
        .set_status(&before.id, JobStatus::Completed, None)
        .await?;
    let child = store.claim_workflow_step(&run.id).await?.unwrap();

    // Both original files are still active. Reusing A must also move B's
    // binding out of the way, without handing either ID to the new file.
    for (from, to) in [("b.flac", "c.flac"), ("a.flac", "b.flac")] {
        let prior = store.inventory_path(ROOT, from).await?.unwrap();
        store
            .observe_file(
                ROOT,
                &InventoryObservation {
                    path: to.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: from.into(),
                        identity: prior.identity.clone(),
                        version: prior.version.clone(),
                        prior,
                        media: Default::default(),
                    },
                },
            )
            .await?;
    }
    observe_identity(&store, &child, "a.flac", "new-a".into()).await?;
    observe_identity(&store, &child, "replaced.flac", "replacement".into()).await?;
    let replacement = store.inventory_path(ROOT, "replaced.flac").await?.unwrap();
    assert_ne!(replacement.id, original[2].file.id);
    assert!(
        store
            .finish_scan(&child, &ScanPublication::default())
            .await?
    );
    assert_eq!(
        store.job_inventory_inputs(&run.id, None, 10).await?,
        original
    );
    assert_eq!(
        store.job_inventory_inputs(&before.id, None, 10).await?,
        original
    );
    let expected = ["a.flac", "b.flac", "c.flac", "replaced.flac"];
    for step in &steps[2..] {
        assert_eq!(selected(&store, &step.job).await?, expected);
        let inputs = store.job_inventory_inputs(&step.job.id, None, 10).await?;
        assert_eq!(inputs.len(), expected.len());
        assert_eq!(
            inputs[0].file,
            store.inventory_path(ROOT, "a.flac").await?.unwrap()
        );
        assert_eq!(inputs[1].file, original[0].file);
        assert_eq!(inputs[2].file, original[1].file);
        assert_eq!(inputs[3].file, replacement);
    }

    let tag = store.claim_workflow_step(&run.id).await?.unwrap();
    let unverified = InventoryObservation {
        path: "replaced.flac".into(),
        expected: Some(replacement.clone()),
        change: ObservationChange::Read {
            identity: "another-replacement".into(),
            version: "initial".into(),
            media: Default::default(),
        },
    };
    assert_eq!(
        store
            .observe_job_file(ROOT, &tag.id, &unverified.path, &unverified)
            .await?,
        Publish::Stale
    );
    let item = JobItem::failed("replaced.flac".into(), "fixture");
    assert!(
        store
            .put_file_item(&tag.id, Some(&original[2].file.id), &item)
            .await
            .is_err()
    );
    store
        .put_file_item(&tag.id, Some(&replacement.id), &item)
        .await?;
    Ok(())
}
