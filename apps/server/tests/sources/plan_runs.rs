use super::*;
use musicdrawer::domain::rules::{RuleReference, TaskRule};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Workflow {
    pub(super) involved_files: i64,
    pub(super) steps: Vec<Step>,
}

#[derive(Deserialize)]
pub(super) struct Step {
    pub(super) key: String,
    pub(super) job: Job,
}

pub(super) async fn workflow(app: &Router, job: &Job) -> Result<Workflow> {
    assert_eq!(job.kind, JobKind::Workflow);
    let (status, body) = request(
        app,
        "GET",
        &format!("/api/jobs/{}/workflow", job.id),
        Value::Null,
    )
    .await?;
    ensure!(status == StatusCode::OK, "workflow: {status} {body}");
    Ok(serde_json::from_value(body)?)
}

async fn create_rule(app: &Router, config: Value) -> Result<TaskRule> {
    let (status, body) = request(
        app,
        "POST",
        "/api/rules",
        json!({"name":"Shared rule","config":config}),
    )
    .await?;
    ensure!(
        status == StatusCode::CREATED,
        "create rule: {status} {body}"
    );
    Ok(serde_json::from_value(body)?)
}

async fn references(app: &Router, rule: &TaskRule) -> Result<Vec<RuleReference>> {
    let (status, body) = request(
        app,
        "GET",
        &format!("/api/rules/{}/references", rule.id),
        Value::Null,
    )
    .await?;
    ensure!(status == StatusCode::OK, "rule references: {status} {body}");
    Ok(serde_json::from_value(body)?)
}

fn rule_step(id: &str, rule: &TaskRule, mode: &str) -> Value {
    json!({
        "id":id, "mode":mode,
        "task":{"kind":"rule","rule_id":rule.id,"task_kind":rule.config.kind()}
    })
}

fn archive_config(destination: &str) -> Value {
    json!({
        "kind":"archive_music",
        "archive_music":{"tracks":{
            "destination":destination, "output":"copy",
            "directory_template":"", "filename_template":"{title}"
        }}
    })
}

#[tokio::test]
async fn target_extras_apply_only_to_the_trigger_using_scan_mode() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    fs::create_dir(root.join("Shelf"))?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let mut step = inline_step("shelf", archive_config("Shelf"), "database");
    step["include_target_extras"] = json!(true);
    let mut archive = plan("archive", [step]);
    let mut scan = archive["triggers"][0].clone();
    scan["id"] = json!("scan");
    scan["overrides"] = json!([{"step_id":"shelf","mode":"scan"}]);
    archive["triggers"].as_array_mut().unwrap().push(scan);
    let source = create_source(&app, source_config("Inbox", 0, [archive])).await?;
    for (timer, extras) in [("daily", false), ("scan", true)] {
        let job = run(&app, &source, "archive", timer).await?;
        let finished = finish(&app, &job.id).await?;
        assert_eq!(
            finished.archive_music.unwrap().include_target_extras,
            extras
        );
    }
    Ok(())
}

#[tokio::test]
async fn rule_change_checks_every_referencing_directory_before_committing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for directory in ["Parent/Inbox", "Other", "Shelf", "Parking"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let mut config = archive_config("Shelf");
    let tracks = &mut config["archive_music"]["tracks"];
    tracks["output"] = json!("move");
    tracks["unit_selection"] = json!({
        "strategy":"best", "disposition":"move_to_directory", "directory":"Parking"
    });
    let rule = create_rule(&app, config.clone()).await?;
    let mut sources = Vec::new();
    for directory in ["Parent/Inbox", "Other"] {
        let archive = plan("archive", [rule_step("move", &rule, "full")]);
        sources.push(create_source(&app, source_config(directory, 0, [archive])).await?);
    }
    config["archive_music"]["tracks"]["unit_selection"]["directory"] = json!("Parent");
    let response = request(
        &app,
        "PUT",
        &format!("/api/rules/{}", rule.id),
        json!({"name":rule.name, "version":rule.version, "config":config}),
    )
    .await?;
    assert_eq!(
        response,
        (
            StatusCode::CONFLICT,
            json!({"code":"rule_directory_conflict"})
        )
    );
    assert_eq!(store.task_rule(&rule.id).await?, Some(rule));
    for source in sources {
        let queued = run(&app, &source, "archive", "daily").await?;
        let finished = finish(&app, &queued.id).await?;
        let tracks = finished.archive_music.unwrap().tracks.unwrap();
        assert_eq!(tracks.unit_selection.directory.as_deref(), Some("Parking"));
    }
    Ok(())
}

fn assert_affected(actual: &[String], expected: &[&Job]) {
    let mut actual = actual.iter().map(String::as_str).collect::<Vec<_>>();
    let mut expected = expected
        .iter()
        .map(|job| job.id.as_str())
        .collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn assert_archive_snapshot(job: &Job, rule: Option<&TaskRule>, target: &str) -> Result<()> {
    let origin = job.origin.as_ref().context("archive step origin")?;
    assert_eq!(origin.rule_id.as_deref(), rule.map(|rule| rule.id.as_str()));
    assert_eq!(origin.rule_version, rule.map(|rule| rule.version));
    let options = job.archive_music.as_ref().context("archive job options")?;
    let tracks = options.tracks.as_ref().context("track rule")?;
    assert_eq!(tracks.destination.as_deref(), Some(target));
    Ok(())
}

#[tokio::test]
async fn rule_and_source_changes_report_active_runs_and_keep_their_archive_snapshots() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for dir in ["A", "B", "Previous", "Next"] {
        fs::create_dir(root.join(dir))?;
    }
    let inputs = ["A/held.wav", "B/held.wav"];
    for (path, title) in inputs.into_iter().zip(["Title A", "Title B"]) {
        write_wav(&root.join(path), Some(title))?;
    }
    let before = inputs
        .map(|path| fs::read(root.join(path)))
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let original = create_rule(&app, archive_config("Previous")).await?;
    let a = create_source(
        &app,
        source_config(
            "A",
            0,
            [plan(
                "organize",
                [rule_step("archive", &original, "full"), scan_step()],
            )],
        ),
    )
    .await?;
    let b = create_source(
        &app,
        source_config(
            "B",
            0,
            [plan("weekly", [rule_step("archive", &original, "full")])],
        ),
    )
    .await?;
    let ref_a = RuleReference {
        directory: "A".into(),
        plan_id: "organize".into(),
        step_id: "archive".into(),
    };
    let ref_b = RuleReference {
        directory: "B".into(),
        plan_id: "weekly".into(),
        step_id: "archive".into(),
    };
    assert_eq!(references(&app, &original).await?, [ref_a, ref_b.clone()]);

    let locked = inputs
        .map(|path| fs::File::open(root.join(path)))
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;
    for file in &locked {
        flock(file, FlockOperation::NonBlockingLockExclusive)?;
    }
    let old_a = run(&app, &a, "organize", "daily").await?;
    let old_step = &workflow(&app, &old_a).await?.steps[0].job;
    wait_for_deferred(&store, old_step, &[inputs[0]]).await?;
    assert_archive_snapshot(old_step, Some(&original), "Previous")?;
    let old_b = run(&app, &b, "weekly", "daily").await?;
    assert_archive_snapshot(&old_b, Some(&original), "Previous")?;

    let rule_path = format!("/api/rules/{}", original.id);
    let (status, body) = request(
        &app,
        "PUT",
        &rule_path,
        json!({
            "version":original.version, "name":"New archive target", "config":archive_config("Next")
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let affected: Vec<String> = serde_json::from_value(body["affected_runs"].clone())?;
    assert_affected(&affected, &[&old_a, &old_b]);
    let updated: TaskRule = serde_json::from_value(body)?;
    assert_eq!(updated.version, original.version + 1);
    let new_a = run(&app, &a, "organize", "daily").await?;
    assert_archive_snapshot(
        &workflow(&app, &new_a).await?.steps[0].job,
        Some(&updated),
        "Next",
    )?;

    let mut config = serde_json::to_value(&b.config)?;
    config["plans"][0]["enabled"] = json!(false);
    let (b, affected) = update_source(&app, &b, config).await?;
    assert_affected(&affected, &[&old_b]);
    assert_eq!(
        request(&app, "POST", &run_path(&b, "weekly", "daily"), Value::Null)
            .await?
            .0,
        StatusCode::CONFLICT
    );

    let mut config = serde_json::to_value(&a.config)?;
    config["plans"][0]["steps"][0]["task"] = json!({"kind":"inline","config":updated.config});
    let (a, affected) = update_source(&app, &a, config).await?;
    assert_affected(&affected, &[&old_a, &new_a]);
    assert_eq!(references(&app, &updated).await?, [ref_b]);
    let rule_delete = format!("{rule_path}?version={}", updated.version);
    assert_eq!(
        request(&app, "DELETE", &rule_delete, Value::Null).await?,
        (StatusCode::CONFLICT, json!({"code":"rule_in_use"}))
    );

    let source_delete = format!("/api/sources/{}?revision={}", b.id, b.revision);
    assert_eq!(
        request(&app, "DELETE", &source_delete, Value::Null).await?,
        (StatusCode::OK, json!({"affected_runs":[old_b.id]}))
    );
    assert!(references(&app, &updated).await?.is_empty());
    let (status, body) = request(&app, "DELETE", &rule_delete, Value::Null).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let affected: Vec<String> = serde_json::from_value(body["affected_runs"].clone())?;
    assert_affected(&affected, &[&old_a, &old_b, &new_a]);

    for file in locked {
        flock(file, FlockOperation::Unlock)?;
    }
    let old_a = finish(&app, &old_a.id).await?;
    let old_b = finish(&app, &old_b.id).await?;
    let new_a = finish(&app, &new_a.id).await?;
    assert_archive_snapshot(
        &workflow(&app, &old_a).await?.steps[0].job,
        Some(&original),
        "Previous",
    )?;
    assert_archive_snapshot(&old_b, Some(&original), "Previous")?;
    assert_archive_snapshot(
        &workflow(&app, &new_a).await?.steps[0].job,
        Some(&updated),
        "Next",
    )?;
    for ((path, title), bytes) in inputs.into_iter().zip(["Title A", "Title B"]).zip(&before) {
        assert_eq!(&fs::read(root.join(path))?, bytes);
        assert_eq!(
            &fs::read(root.join(format!("Previous/{title}.wav")))?,
            bytes
        );
    }
    assert_eq!(fs::read(root.join("Next/Title A.wav"))?, before[0]);
    assert!(!root.join("Next/Title B.wav").exists());

    let inline = run(&app, &a, "organize", "daily").await?;
    let inline = finish(&app, &inline.id).await?;
    assert_archive_snapshot(&workflow(&app, &inline).await?.steps[0].job, None, "Next")?;
    Ok(())
}

#[tokio::test]
async fn pausing_a_trigger_and_then_its_source_keeps_already_admitted_runs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let path = "Inbox/held.wav";
    write_wav(&root.join(path), Some("Held"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let mut plan = plan("tag", [tag_step("tag", &["title"], "whole_directory")]);
    let mut other = plan["triggers"][0].clone();
    other["id"] = json!("other");
    plan["triggers"].as_array_mut().unwrap().push(other);
    let source = create_source(&app, source_config("Inbox", 0, [plan])).await?;

    let file = fs::File::open(root.join(path))?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    let daily = run(&app, &source, "tag", "daily").await?;
    wait_for_deferred(&store, &daily, &[path]).await?;
    let other = run(&app, &source, "tag", "other").await?;
    let mut config = serde_json::to_value(&source.config)?;
    config["plans"][0]["triggers"][1]["enabled"] = json!(false);
    let (source, affected) = update_source(&app, &source, config.clone()).await?;
    assert_affected(&affected, &[&other]);
    assert_eq!(
        request(
            &app,
            "POST",
            &run_path(&source, "tag", "other"),
            Value::Null
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );
    let still_enabled = run(&app, &source, "tag", "daily").await?;
    config["enabled"] = json!(false);
    let (source, affected) = update_source(&app, &source, config.clone()).await?;
    assert_affected(&affected, &[&daily, &other, &still_enabled]);
    assert!(source.config.plans[0].enabled);
    assert!(source.config.plans[0].triggers[0].enabled);
    assert!(!source.config.plans[0].triggers[1].enabled);
    assert_eq!(
        request(
            &app,
            "POST",
            &run_path(&source, "tag", "daily"),
            Value::Null
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );

    flock(file, FlockOperation::Unlock)?;
    for job in [&daily, &other, &still_enabled] {
        let done = finish(&app, &job.id).await?;
        assert_eq!(done.unchanged, 1);
        assert_eq!(item_paths(&items(&app, &done).await?), [path]);
    }
    config["enabled"] = json!(true);
    let (source, affected) = update_source(&app, &source, config).await?;
    assert!(affected.is_empty());
    let resumed = run(&app, &source, "tag", "daily").await?;
    assert_eq!(finish(&app, &resumed.id).await?.unchanged, 1);
    assert_eq!(
        request(
            &app,
            "POST",
            &run_path(&source, "tag", "other"),
            Value::Null
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(jobs(&app).await?.len(), 4);
    Ok(())
}

#[tokio::test]
async fn shared_tag_steps_keep_progress_by_directory_plan_and_step_after_reordering() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for dir in ["A", "B"] {
        fs::create_dir(root.join(dir))?;
        write_wav(&root.join(dir).join("song.wav"), Some("Song"))?;
    }
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let rule = create_rule(
        &app,
        json!({
            "kind":"tag","tagging":{"catalogs":["musicbrainz"],"fields":["title"]}
        }),
    )
    .await?;
    let first = rule_step("first", &rule, "incremental");
    let second = rule_step("second", &rule, "incremental");
    let a = create_source(
        &app,
        source_config(
            "A",
            0,
            [
                plan("tag", [first.clone()]),
                plan("separate", [first.clone()]),
            ],
        ),
    )
    .await?;
    let b = create_source(&app, source_config("B", 0, [plan("tag", [first.clone()])])).await?;
    for (source, plan, path) in [
        (&a, "tag", "A/song.wav"),
        (&a, "separate", "A/song.wav"),
        (&b, "tag", "B/song.wav"),
    ] {
        let queued = run(&app, source, plan, "daily").await?;
        assert_eq!(queued.kind, JobKind::Tag);
        let done = finish(&app, &queued.id).await?;
        assert_eq!(item_paths(&items(&app, &done).await?), [path]);
    }
    let mut config = serde_json::to_value(&a.config)?;
    config["plans"][0]["steps"] = json!([second, first]);
    let mut sweep = config["plans"][0]["triggers"][0].clone();
    sweep["id"] = json!("sweep");
    sweep["overrides"] = json!([{"step_id":"first","mode":"whole_directory"}]);
    config["plans"][0]["triggers"]
        .as_array_mut()
        .unwrap()
        .push(sweep);
    let (a, affected) = update_source(&app, &a, config.clone()).await?;
    assert!(affected.is_empty());
    let queued = run(&app, &a, "tag", "daily").await?;
    let done = finish(&app, &queued.id).await?;
    let detail = workflow(&app, &done).await?;
    assert_eq!(detail.involved_files, 1);
    assert_eq!(
        detail
            .steps
            .iter()
            .map(|step| step.key.as_str())
            .collect::<Vec<_>>(),
        ["second", "first"]
    );
    assert_eq!(
        item_paths(&items(&app, &detail.steps[0].job).await?),
        ["A/song.wav"]
    );
    assert!(items(&app, &detail.steps[1].job).await?.is_empty());

    config["plans"][0]["steps"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    let (a, affected) = update_source(&app, &a, config).await?;
    assert!(affected.is_empty());
    let queued = run(&app, &a, "tag", "sweep").await?;
    let done = finish(&app, &queued.id).await?;
    let detail = workflow(&app, &done).await?;
    assert_eq!(
        detail
            .steps
            .iter()
            .map(|step| step.key.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        item_paths(&items(&app, &detail.steps[0].job).await?),
        ["A/song.wav"]
    );
    assert!(items(&app, &detail.steps[1].job).await?.is_empty());

    let new = "A/new.wav";
    write_wav(&root.join(new), Some("New"))?;
    let queued = run(&app, &a, "tag", "daily").await?;
    let done = finish(&app, &queued.id).await?;
    let detail = workflow(&app, &done).await?;
    assert_eq!(detail.involved_files, 1);
    let mut ids = Vec::new();
    for step in &detail.steps {
        let rows = items(&app, &step.job).await?;
        assert_eq!(item_paths(&rows), [new]);
        ids.push(rows[0].file_id.clone().context("incremental file ID")?);
    }
    assert_eq!(ids[0], ids[1]);
    let queued = run(&app, &b, "tag", "daily").await?;
    let done = finish(&app, &queued.id).await?;
    assert!(items(&app, &done).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn run_now_keeps_the_due_tick_and_two_triggers_at_that_tick_remain_independent() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    write_wav(&root.join("Inbox/song.wav"), Some("Song"))?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let mut plan = plan(
        "organize",
        [scan_step(), tag_step("tag", &["title"], "whole_directory")],
    );
    let tick = jiff::Timestamp::now().as_millisecond() + 5_000;
    plan["triggers"][0]["schedule"] = json!({
        "kind":"interval", "minutes":60, "anchor_ms":tick, "timezone":"UTC"
    });
    let mut other = plan["triggers"][0].clone();
    other["id"] = json!("other");
    plan["triggers"].as_array_mut().unwrap().push(other);
    let source = create_source(&app, source_config("Inbox", 0, [plan])).await?;
    let manual = run(&app, &source, "organize", "daily").await?;
    assert_eq!(manual.origin.as_ref().unwrap().tick, None);
    assert!(
        manual.created_at < tick,
        "manual submission missed the scheduled tick"
    );

    let scheduled = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let history = jobs(&app).await?;
            let scheduled = history
                .into_iter()
                .filter(|job| {
                    job.origin
                        .as_ref()
                        .is_some_and(|origin| origin.trigger == Trigger::Schedule)
                })
                .collect::<Vec<_>>();
            if scheduled.len() >= 2 {
                return anyhow::Ok(scheduled);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    let mut triggers = Vec::new();
    for job in &scheduled {
        let origin = job.origin.as_ref().context("scheduled origin")?;
        triggers.push(origin.trigger_id.as_str());
        assert_eq!(origin.tick, Some(tick));
        let done = finish(&app, &job.id).await?;
        let detail = workflow(&app, &done).await?;
        assert_eq!(detail.involved_files, 1);
        assert_eq!(
            detail
                .steps
                .iter()
                .map(|step| step.key.as_str())
                .collect::<Vec<_>>(),
            ["scan", "tag"]
        );
    }
    triggers.sort_unstable();
    assert_eq!(triggers, ["daily", "other"]);
    finish(&app, &manual.id).await?;
    assert_job_count_stays(&app, 3).await?;
    Ok(())
}
