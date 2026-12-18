#[allow(dead_code)]
mod fixture {
    use crate as musicdrawer;
    include!("../../../tests/job_queue/fixture.rs");
}

use crate::application::queued;
use crate::domain::jobs::{
    CancelPreview, Job, JobKind, JobRecovery, JobStatus, JobTrigger, RunResult, RunState,
    WorkflowStep,
};
use anyhow::{Result, ensure};
use axum::http::{Method, StatusCode};
use fixture::{DATE, Fixture, Search, TITLE, eventually, lock_audio};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;
use serde_json::{Value, json};

impl Fixture {
    async fn submit_steps(&self, directory: &str, mut steps: Vec<WorkflowStep>) -> Result<Job> {
        let mut run = queued(JobKind::Workflow, directory.into())?;
        run.trigger = JobTrigger::Automatic;
        for step in &mut steps {
            step.job.trigger = run.trigger;
        }
        self.store
            .create_workflow(&run, self.app.inventory_root_key()?, &steps)
            .await?;
        self.app.wake.notify_one();
        Ok(run)
    }
}

fn step(key: &str, kind: &str, directory: &str, options: Value) -> Result<WorkflowStep> {
    let kind = serde_json::from_value(json!(kind))?;
    let mut job = queued(kind, directory.into())?;
    job.archive_music = serde_json::from_value(options)?;
    Ok(WorkflowStep {
        key: key.into(),
        job,
        files: None,
    })
}

#[derive(Deserialize)]
struct Workflow {
    involved_files: i64,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    job: Job,
    cancelled_with_run: bool,
    attempts: Vec<Value>,
}

async fn summary(fixture: &Fixture, run: &Job) -> Result<Workflow> {
    fixture.get(&format!("/api/jobs/{}/workflow", run.id)).await
}

#[tokio::test]
async fn workflow_completion_reuses_the_committed_scan_after_a_dispatch_rollback() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    f.wav("Inbox/first.wav", TITLE, None, None)?;
    f.wav("Later/second.wav", TITLE, None, None)?;
    let first = step("first", "scan", "Inbox", Value::Null)?;
    let first_id = first.job.id.clone();
    sqlx::query(
        "CREATE TRIGGER reject_inbox_result BEFORE UPDATE ON task_work
         WHEN OLD.state = 'running' AND NEW.state = 'finished'
           AND EXISTS (SELECT 1 FROM jobs WHERE id = NEW.job_id AND directory = 'Inbox')
         BEGIN SELECT RAISE(ABORT, 'injected dispatch completion rollback'); END",
    )
    .execute(&f.sql)
    .await?;
    let run = f
        .submit_steps(
            "",
            vec![first, step("second", "scan", "Later", Value::Null)?],
        )
        .await?;
    eventually(
        "the scan receipt commits while its dispatch completion rolls back",
        || async {
            let current = summary(&f, &run).await?;
            if current.steps[0].job.run_status.result != Some(RunResult::Succeeded) {
                return Ok(None);
            }
            assert_eq!(current.steps[1].job.run_status.state, RunState::Queued);
            let state: String = sqlx::query_scalar("SELECT state FROM task_work WHERE job_id = $1")
                .bind(&first_id)
                .fetch_one(&f.sql)
                .await?;
            assert_eq!(state, "running");
            Ok(Some(()))
        },
    )
    .await?;
    assert_eq!(f.status(&run).await?.run_status.state, RunState::Queued);
    // This file would be counted if the scan executed again after its receipt.
    f.wav("Inbox/too-late.wav", TITLE, None, None)?;
    sqlx::query("DROP TRIGGER reject_inbox_result")
        .execute(&f.sql)
        .await?;
    f.finished(&run, JobStatus::Completed).await?;
    let current = summary(&f, &run).await?;
    assert_eq!(current.steps[0].job.processed(), 1);
    assert_eq!(current.steps[0].attempts.len(), 1);
    assert_eq!(
        current.steps[1].job.run_status.result,
        Some(RunResult::Succeeded)
    );
    assert_eq!(current.steps[1].attempts.len(), 1);
    Ok(())
}

#[tokio::test]
async fn freezes_and_releases_workflow_reservations_and_deduplicates_actual_step_results()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav("Inbox/first.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("Later/hold.wav", "Later", None, None)?;
    std::fs::create_dir(f.root.join("Archive"))?;
    std::fs::create_dir(f.root.join("Free"))?;
    let first = lock_audio(&f.root.join("Inbox/first.wav"))?;
    let last = lock_audio(&f.root.join("Later/hold.wav"))?;
    let run = f.submit_steps("Inbox", vec![
        step("scan", "scan", "Inbox", Value::Null)?,
        step("archive", "archive_music", "Inbox", json!({"tracks": {"destination": "Archive", "directory_template": "", "filename_template": null, "include_album_tracks": true}}))?,
        step("verify", "scan", "Archive", Value::Null)?,
        step("later", "scan", "Later", Value::Null)?,
    ]).await?;
    let overlapping = f
        .submit(json!({"kind":"scan","directory":"Archive"}))
        .await?;
    let free = f.submit(json!({"kind":"scan","directory":"Free"})).await?;
    f.wait_blockers(&overlapping, &[&run]).await?;
    f.finished(&free, JobStatus::Completed).await?;
    flock(first, FlockOperation::Unlock)?;
    f.finished(&overlapping, JobStatus::Completed).await?;
    // The two Archive scans can run concurrently once the archive writer finishes.
    // Keep Later locked so both readers must finish before the run can end.
    let progress = eventually("the workflow reaches the locked final scan", || async {
        let current = summary(&f, &run).await?;
        Ok(matches!(
            current.steps[3].job.run_status.state,
            RunState::Running | RunState::Waiting
        )
        .then_some(current))
    })
    .await?;
    assert!(
        progress.steps[..3]
            .iter()
            .all(|step| step.job.run_status.result == Some(RunResult::Succeeded))
    );
    assert!(f.root.join("Archive/first.wav").is_file());
    assert!(!f.root.join("Inbox/first.wav").exists());
    assert_eq!(progress.involved_files, 1);
    eventually("the held final step parks the workflow", || async {
        Ok((f.status(&run).await?.run_status.state == RunState::Waiting).then_some(()))
    })
    .await?;
    let history: Vec<Job> = f.get("/api/jobs?limit=100").await?;
    assert!(
        history
            .iter()
            .all(|job| progress.steps.iter().all(|step| job.id != step.job.id))
    );
    flock(last, FlockOperation::Unlock)?;
    f.finished(&run, JobStatus::Completed).await?;
    assert_eq!(summary(&f, &run).await?.involved_files, 2);
    Ok(())
}

#[tokio::test]
async fn confirmed_run_cancel_preserves_completed_steps_and_restarts_only_the_interrupted_scan()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav("A/first.wav", TITLE, None, None)?;
    f.wav("B/locked.wav", TITLE, None, None)?;
    f.wav("C/last.wav", TITLE, None, None)?;
    let lock = lock_audio(&f.root.join("B/locked.wav"))?;
    let run = f
        .submit_steps(
            "",
            vec![
                step("a", "scan", "A", Value::Null)?,
                step("b", "scan", "B", Value::Null)?,
                step("c", "scan", "C", Value::Null)?,
            ],
        )
        .await?;
    let (before, preview) = eventually("scan B holds the current attempt", || async {
        let current = summary(&f, &run).await?;
        if current.steps[1].attempts.is_empty() {
            return Ok(None);
        }
        let preview: CancelPreview = f
            .get(&format!("/api/jobs/{}/cancel-preview?scope=run", run.id))
            .await?;
        Ok((preview.step_id == current.steps[1].job.id).then_some((current, preview)))
    })
    .await?;
    assert_eq!(preview.recovery, JobRecovery::Restart);
    let _: Value = f
        .request(
            Method::POST,
            &format!("/api/jobs/{}/cancel", run.id),
            json!({"scope":"run"}),
            StatusCode::CONFLICT,
        )
        .await?;
    let _: Job = f
        .request(
            Method::POST,
            &format!("/api/jobs/{}/cancel", run.id),
            json!({"scope":"run", "confirmation":preview}),
            StatusCode::ACCEPTED,
        )
        .await?;
    let cancelled = f.finished(&run, JobStatus::Cancelled).await?;
    assert_eq!(cancelled.recovery, Some(JobRecovery::Restart));
    assert!(cancelled.can_resume);
    let stopped = summary(&f, &run).await?;
    assert_eq!(
        stopped.steps[0].job.run_status.result,
        Some(RunResult::Succeeded)
    );
    assert!(stopped.steps[1].cancelled_with_run);
    assert_eq!(stopped.steps[1].job.run_status.state, RunState::Cancelled);
    assert_eq!(stopped.steps[2].job.run_status.state, RunState::Queued);
    assert!(stopped.steps[2].attempts.is_empty());
    let _: Job = f
        .request(
            Method::POST,
            &format!("/api/jobs/{}/resume", run.id),
            json!(null),
            StatusCode::ACCEPTED,
        )
        .await?;
    eventually("the stopped step begins a second attempt", || async {
        let state = summary(&f, &run).await?;
        Ok((state.steps[1].job.run_status.state == RunState::Running
            && state.steps[1].attempts.len() == 2)
            .then_some(()))
    })
    .await?;
    let _: Value = f
        .post(
            &format!("/api/jobs/{}/cancel", run.id),
            json!({"scope":"run", "confirmation":preview}),
            StatusCode::CONFLICT,
        )
        .await?;
    flock(lock, FlockOperation::Unlock)?;
    f.finished(&run, JobStatus::Completed).await?;
    let continued = summary(&f, &run).await?;
    assert_eq!(continued.steps[0].attempts, before.steps[0].attempts);
    assert_eq!(continued.steps[1].attempts.len(), 2);
    assert_eq!(continued.steps[1].attempts[1]["reason"], "user_continued");
    ensure!(
        continued
            .steps
            .iter()
            .all(|step| step.job.run_status.result == Some(RunResult::Succeeded))
    );
    Ok(())
}

#[tokio::test]
async fn later_selected_step_follows_the_verified_move_and_leaves_a_same_path_replacement()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav("Source/song.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("Barrier/locked.wav", TITLE, None, None)?;
    for directory in ["Middle", "Destination"] {
        std::fs::create_dir(f.root.join(directory))?;
    }
    let initial = f
        .submit(json!({"kind":"scan","directory":"Source"}))
        .await?;
    f.finished(&initial, JobStatus::Completed).await?;
    let id = f.items(&initial).await?[0]
        .file_id
        .clone()
        .expect("stable inventory ID");
    let track = |destination| json!({"tracks": {"destination": destination, "directory_template": "", "filename_template": null, "include_album_tracks": true}});
    let lock = lock_audio(&f.root.join("Barrier/locked.wav"))?;
    let mut last = step("last", "archive_music", "", track("Destination"))?;
    last.files = Some(vec![id.clone()]);
    let run = f
        .submit_steps(
            "Source",
            vec![
                step("first", "archive_music", "Source", track("Middle"))?,
                step("barrier", "scan", "Barrier", Value::Null)?,
                last,
            ],
        )
        .await?;
    eventually(
        "initial archive publishes the original stable file",
        || async {
            let state = summary(&f, &run).await?;
            Ok((state.steps[0].job.run_status.result == Some(RunResult::Succeeded)).then_some(()))
        },
    )
    .await?;
    f.wav("Source/song.wav", "Replacement", None, None)?;
    let replacement = f.bytes("Source/song.wav")?;
    flock(lock, FlockOperation::Unlock)?;
    f.finished(&run, JobStatus::Completed).await?;
    let state = summary(&f, &run).await?;
    let result = f.items(&state.steps[2].job).await?;
    assert_eq!(result[0].file_id.as_deref(), Some(id.as_str()));
    assert_eq!(result[0].result.actual_path, "Destination/song.wav");
    assert_eq!(f.bytes("Source/song.wav")?, replacement);
    assert!(!f.root.join("Middle/song.wav").exists());
    Ok(())
}

#[tokio::test]
async fn a_stale_step_preview_does_not_cancel_the_new_step_and_step_cancel_keeps_the_rest()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    for directory in ["A", "B", "C"] {
        f.wav(&format!("{directory}/track.wav"), TITLE, None, None)?;
    }
    let locks = [
        lock_audio(&f.root.join("A/track.wav"))?,
        lock_audio(&f.root.join("B/track.wav"))?,
    ];
    let run = f
        .submit_steps(
            "",
            vec![
                step("a", "scan", "A", Value::Null)?,
                step("b", "scan", "B", Value::Null)?,
                step("c", "scan", "C", Value::Null)?,
            ],
        )
        .await?;
    let preview = format!("/api/jobs/{}/cancel-preview?scope=step", run.id);
    let cancel = format!("/api/jobs/{}/cancel", run.id);
    let current_preview = |index: usize| {
        let (f, run, preview) = (&f, &run, &preview);
        async move {
            eventually("the requested scan is in flight", || async {
                let state = summary(f, run).await?;
                let current = &state.steps[index];
                if current.job.run_status.state != RunState::Running || current.attempts.is_empty()
                {
                    return Ok(None);
                }
                Ok(Some(f.get::<CancelPreview>(preview).await?))
            })
            .await
        }
    };
    let stale = current_preview(0).await?;
    flock(&locks[0], FlockOperation::Unlock)?;
    let current = current_preview(1).await?;
    assert_ne!(stale.step_id, current.step_id);
    f.post::<Value>(
        &cancel,
        json!({"scope":"step", "confirmation":stale}),
        StatusCode::CONFLICT,
    )
    .await?;
    f.post::<Job>(
        &cancel,
        json!({"scope":"step", "confirmation":current}),
        StatusCode::ACCEPTED,
    )
    .await?;
    f.finished(&run, JobStatus::PartiallyCompleted).await?;
    let state = summary(&f, &run).await?;
    assert_eq!(
        state.steps[0].job.run_status.result,
        Some(RunResult::Succeeded)
    );
    assert_eq!(state.steps[1].job.run_status.state, RunState::Cancelled);
    assert!(!state.steps[1].cancelled_with_run);
    assert_eq!(
        state.steps[2].job.run_status.result,
        Some(RunResult::Succeeded)
    );
    Ok(())
}

#[tokio::test]
async fn file_failures_survive_step_cancellation_but_run_cancellation_takes_priority() -> Result<()>
{
    for (scope, with_success, expected) in [
        ("step", true, JobStatus::PartiallyFailed),
        ("step", false, JobStatus::Failed),
        ("run", true, JobStatus::Cancelled),
    ] {
        let fixture = Fixture::new(Search::Pause).await?;
        fixture.wav("Inbox/locked.wav", TITLE, None, None)?;
        let lock = lock_audio(&fixture.root.join("Inbox/locked.wav"))?;
        let bad = fixture.root.join("Inbox/bad.wav");
        std::fs::write(&bad, b"synthetic malformed audio")?;
        let next = if with_success {
            fixture.wav("Inbox/ok.wav", TITLE, None, None)?;
            "Inbox"
        } else {
            std::fs::create_dir(fixture.root.join("Empty"))?;
            "Empty"
        };
        let run = fixture
            .submit_steps(
                "",
                vec![
                    step("first", "scan", "Inbox", Value::Null)?,
                    step("second", "scan", next, Value::Null)?,
                ],
            )
            .await?;
        eventually("the first scan records its unlocked files", || async {
            let state = summary(&fixture, &run).await?;
            let first = &state.steps[0].job;
            Ok((first.failed == 1 && first.updated == i64::from(with_success)).then_some(()))
        })
        .await?;
        std::fs::remove_file(bad)?;
        let preview: CancelPreview = fixture
            .get(&format!(
                "/api/jobs/{}/cancel-preview?scope={scope}",
                run.id
            ))
            .await?;
        assert_eq!(preview.recovery, JobRecovery::Restart);
        fixture
            .post::<Job>(
                &format!("/api/jobs/{}/cancel", run.id),
                json!({"scope":scope, "confirmation":preview}),
                StatusCode::ACCEPTED,
            )
            .await?;
        flock(lock, FlockOperation::Unlock)?;
        fixture.finished(&run, expected).await?;
        let state = summary(&fixture, &run).await?;
        let first = &state.steps[0];
        assert_eq!(first.job.run_status.state, RunState::Cancelled);
        assert_eq!(first.job.failed, 1);
        assert_eq!(first.cancelled_with_run, scope == "run");
        assert_eq!(first.job.recovery, Some(JobRecovery::Restart));
        assert!(first.job.can_resume);
        let second = &state.steps[1];
        if scope == "run" {
            assert_eq!(second.job.run_status.state, RunState::Queued);
            assert!(second.attempts.is_empty());
        } else {
            assert_eq!(second.job.run_status.result, Some(RunResult::Succeeded));
            assert_eq!(second.job.failed, 0);
            assert_eq!(second.job.updated + second.job.unchanged > 0, with_success);
        }
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_a_step_keeps_its_scope_until_an_applied_move_is_recorded() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    let run = archive_with_pending_receipt(&f).await?;
    let preview: CancelPreview = f
        .get(&format!("/api/jobs/{}/cancel-preview?scope=step", run.id))
        .await?;
    f.post::<Job>(
        &format!("/api/jobs/{}/cancel", run.id),
        json!({"scope":"step","confirmation":preview}),
        StatusCode::ACCEPTED,
    )
    .await?;
    let reader = f
        .submit(json!({"kind":"scan","directory":"Destination"}))
        .await?;
    f.wait_blockers(&reader, &[&run]).await?;
    let state = summary(&f, &run).await?;
    assert_eq!(state.steps[1].job.run_status.state, RunState::Queued);
    sqlx::query("DROP TRIGGER hold_move_receipt")
        .execute(&f.sql)
        .await?;
    f.finished(&run, JobStatus::PartiallyCompleted).await?;
    f.finished(&reader, JobStatus::Completed).await?;
    assert!(f.root.join("Destination/raw.wav").is_file());
    assert!(!f.root.join("Inbox/raw.wav").exists());
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_intents WHERE job_id = $1")
        .bind(&state.steps[0].job.id)
        .fetch_one(&f.sql)
        .await?;
    assert_eq!(pending, 0);
    Ok(())
}

async fn archive_with_pending_receipt(f: &Fixture) -> Result<Job> {
    f.wav("Inbox/raw.wav", "Track", None, None)?;
    f.wav("Next/read.wav", "Next", None, None)?;
    std::fs::create_dir(f.root.join("Destination"))?;
    let scan = f.submit(json!({"kind":"scan","directory":"Inbox"})).await?;
    f.finished(&scan, JobStatus::Completed).await?;
    sqlx::query(
        "CREATE TRIGGER hold_move_receipt BEFORE INSERT ON archive_scope_targets
                 BEGIN SELECT RAISE(ABORT, 'hold workflow move receipt'); END",
    )
    .execute(&f.sql)
    .await?;
    let archive = step(
        "archive",
        "archive_music",
        "Inbox",
        json!({"tracks": {
            "destination":"Destination", "directory_template":"", "filename_template":null,
            "include_album_tracks":true
        }}),
    )?;
    let run = f
        .submit_steps(
            "",
            vec![archive, step("next", "scan", "Next", Value::Null)?],
        )
        .await?;
    eventually("archive output has been physically published", || async {
        Ok(f.root.join("Destination/raw.wav").is_file().then_some(()))
    })
    .await?;
    Ok(run)
}

#[test]
fn unreadable_published_receipt_keeps_the_step_interrupted_without_blocking_the_next_run()
-> Result<()> {
    let temp = std::sync::Arc::new(tempfile::tempdir()?);
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let first = runtime()?;
    let (run, archive) = first.block_on(async {
        let f = Fixture::open(temp.clone(), Search::Pause).await?;
        let run = archive_with_pending_receipt(&f).await?;
        let archive = summary(&f, &run).await?.steps[0].job.id.clone();
        let preview: CancelPreview = f
            .get(&format!("/api/jobs/{}/cancel-preview", run.id))
            .await?;
        f.post::<Job>(
            &format!("/api/jobs/{}/cancel", run.id),
            json!({"scope":"run", "confirmation":preview}),
            StatusCode::ACCEPTED,
        )
        .await?;
        let changed = sqlx::query("UPDATE file_intents SET payload = '{' WHERE job_id = $1")
            .bind(&archive)
            .execute(&f.sql)
            .await?
            .rows_affected();
        assert_eq!(changed, 1);
        sqlx::query("DROP TRIGGER hold_move_receipt")
            .execute(&f.sql)
            .await?;
        anyhow::Ok((run, archive))
    })?;
    drop(first);
    runtime()?.block_on(async {
        let f = Fixture::open(temp, Search::Pause).await?;
        let interrupted = f.finished(&run, JobStatus::Interrupted).await?;
        assert_eq!(interrupted.recovery, Some(JobRecovery::Unavailable));
        assert!(!interrupted.can_resume);
        assert!(
            interrupted
                .failure
                .is_some_and(|reason| reason.message.contains("Inbox/raw.wav"))
        );
        let state = summary(&f, &run).await?;
        assert_eq!(state.steps[0].job.run_status.state, RunState::Finished);
        assert_eq!(
            state.steps[0].job.run_status.result,
            Some(RunResult::Failed)
        );
        assert!(state.steps[0].job.run_status.reminders.needs_review > 0);
        assert_eq!(state.steps[1].job.run_status.state, RunState::Queued);
        assert!(state.steps[1].attempts.is_empty());
        let reader = f
            .submit(json!({"kind":"scan","directory":"Destination"}))
            .await?;
        let reader = f.finished(&reader, JobStatus::Failed).await?;
        assert_eq!(reader.run_status.reminders.needs_review, 1);
        let pending: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM file_intents WHERE job_id = $1")
                .bind(&archive)
                .fetch_one(&f.sql)
                .await?;
        assert_eq!(pending, 1);
        assert!(f.root.join("Destination/raw.wav").is_file());
        Ok(())
    })
}
