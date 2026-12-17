#[path = "job_queue/fixture.rs"]
mod fixture;
#[path = "sources/plans.rs"]
mod source_plans;

use std::{fs, time::Duration};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{
    DATE, Fixture, NEW_TITLE, QueueNode, RETRY_AFTER, Search, TITLE, eventually, in_place_archive,
    in_place_archive_request, lock_audio, lock_directory, tag_request, tagging, tags,
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
};
use musicdrawer::domain::jobs::{RunResult, RunState};
use musicdrawer::domain::{
    jobs::{ItemStatus, Job, JobKind, JobStatus},
    sources::Source,
    stats::Provider,
    tagging::TagField,
};
use serde_json::{Value, json};
use source_plans::{inline_step, plan, run_path, source_config};

const LOCKED: &str = "Inbox/stalled.wav";
const SIBLING: &str = "Inbox/ready.wav";
const OTHER: &str = "Elsewhere/independent.wav";

#[tokio::test]
async fn provider_cooldown_lends_the_slots_held_by_four_wire_requests() -> Result<()> {
    let f = Fixture::new(Search::PauseThenCooldown(120)).await?;
    f.wav(OTHER, TITLE, None, None)?;
    f.wav(LOCKED, TITLE, None, None)?;
    let before = f.bytes(LOCKED)?;
    let lock = lock_audio(&f.root.join(LOCKED))?;
    let archive = f
        .submit(in_place_archive_request("Inbox", "{title}"))
        .await?;
    f.wait_reason(&archive, LOCKED, "file_busy").await?;
    let mut tags_in_flight = Vec::new();
    for number in 0..4 {
        let directory = format!("Tag{number}");
        let path = format!("{directory}/track.wav");
        f.wav(&path, TITLE, None, None)?;
        let mut unique = tags(TITLE, None, None);
        unique.set_album(format!("Release {number}"));
        unique.save_to_path(f.root.join(&path), WriteOptions::default())?;
        tags_in_flight.push(
            f.submit(tag_request(&directory, &["artwork", "lyrics"]))
                .await?,
        );
    }

    eventually("four active provider requests", || async {
        Ok((f.catalog.requests() == 4).then_some(()))
    })
    .await?;
    let scan = f
        .submit(json!({"kind":"scan", "directory":"Elsewhere"}))
        .await?;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(250),
            f.finished(&scan, JobStatus::Completed)
        )
        .await
        .is_err()
    );
    f.wait_blockers(&scan, &[]).await?;

    drop(lock);
    f.cancel(&archive).await?;
    tokio::time::timeout(
        Duration::from_secs(2),
        f.finished(&archive, JobStatus::Cancelled),
    )
    .await??;
    assert_eq!(f.bytes(LOCKED)?, before);
    assert!(!f.root.join("Inbox/Song.wav").exists());
    f.wait_blockers(&scan, &[]).await?;

    for _ in &tags_in_flight {
        f.catalog.release();
    }
    for tag in &tags_in_flight {
        eventually("tag fully waiting on Retry-After", || async {
            let waiting = f.status(tag).await?.run_status.state == RunState::Waiting;
            Ok((waiting && !f.stats(tag).await?.provider_waiting.is_empty()).then_some(()))
        })
        .await?;
    }
    assert_eq!(f.finished(&scan, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.catalog.requests(), 4);
    for tag in &tags_in_flight {
        f.cancel(tag).await?;
        f.finished(tag, JobStatus::Cancelled).await?;
        assert_eq!(f.store.job_attempts(&tag.id).await?.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn locked_file_yields_to_both_its_job_and_a_later_job_and_rechecks_local_tags() -> Result<()>
{
    let f = Fixture::new(Search::Reply).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    f.wav(SIBLING, TITLE, Some("Complete"), Some(DATE))?;
    f.wav(OTHER, TITLE, None, None)?;
    let mut lock = lock_audio(&f.root.join(LOCKED))?;
    let tag = f
        .submit(tag_request("Inbox", &["date", "album_artist"]))
        .await?;
    f.wait_reason(&tag, LOCKED, "file_busy").await?;

    let stats = eventually("one completed sibling and one waiting file", || async {
        let stats = f.stats(&tag).await?;
        Ok((stats.totals.unchanged == 1 && stats.file_waiting.count == 1).then_some(stats))
    })
    .await?;
    assert_eq!(stats.file_waiting.paths, [LOCKED]);
    eventually("the busy file to appear in the global queue", || async {
        let queue: Vec<QueueNode> = f.get("/api/queue").await?;
        Ok(queue
            .iter()
            .any(|node| node.job_id == tag.id && node.file_waiting == 1)
            .then_some(()))
    })
    .await?;
    assert_eq!(
        (
            stats.totals.updated,
            stats.totals.skipped,
            stats.totals.failed
        ),
        (0, 0, 0)
    );
    assert_eq!(f.items(&tag).await?[0].result.path, SIBLING);
    assert_eq!(f.catalog.requests(), 0);

    let archive = f
        .submit(in_place_archive_request("Elsewhere", "{title}"))
        .await?;
    assert_eq!(f.finished(&archive, JobStatus::Completed).await?.updated, 1);
    assert!(f.root.join("Elsewhere/Song.wav").exists());
    assert!(f.store.deferred_file(&tag.id, LOCKED).await?);
    eventually("the second cooperative-lock retry", || async {
        Ok(f.deferred(&tag, LOCKED)
            .await?
            .filter(|(reason, delay)| reason == "file_busy" && *delay >= 2_000))
    })
    .await?;
    eventually("the held file parks the remaining tag work", || async {
        Ok((f.status(&tag).await?.run_status.state == RunState::Waiting).then_some(()))
    })
    .await?;
    let still_waiting = f.stats(&tag).await?;
    assert_eq!(still_waiting.file_waiting.count, 1);
    assert_eq!(still_waiting.totals.failed, 0);
    assert_eq!(f.items(&tag).await?.len(), 1);

    // The local spelling identifies the same release but must survive fill mode.
    tags(NEW_TITLE, Some("ARTIST"), None).save_to(&mut lock, WriteOptions::default())?;
    drop(lock);

    let done = f.finished(&tag, JobStatus::Completed).await?;
    assert_eq!(
        (done.updated, done.unchanged, done.skipped, done.failed),
        (1, 1, 0, 0)
    );
    let rows = f.items(&tag).await?;
    assert_eq!(rows.len(), 2);
    let changed = rows
        .iter()
        .find(|item| item.result.path == LOCKED)
        .context("original waiting item")?;
    assert_eq!(changed.result.updated_fields, [TagField::Date]);
    assert!(changed.result.missing.is_empty());
    let media = changed
        .current
        .as_ref()
        .and_then(|file| file.media.as_ref())
        .context("updated media")?;
    assert_eq!(media.title.as_deref(), Some(NEW_TITLE));
    assert_eq!(media.album_artist.as_deref(), Some("ARTIST"));
    assert_eq!(media.date.as_deref(), Some(DATE));
    let final_stats = f.stats(&tag).await?;
    assert_eq!(final_stats.file_waiting.count, 0);
    assert_eq!(final_stats.timed_files, 2);
    assert_eq!(f.store.earliest_deferred(&tag.id).await?, None);
    assert!(f.intent(&tag, LOCKED).await?.is_none());
    assert_eq!(f.catalog.requests(), 2);
    Ok(())
}

#[tokio::test]
async fn cancel_running_before_saved_tag_write_preserves_checkpoint_and_finishes_wait() -> Result<()>
{
    let f = Fixture::new(Search::Reply).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    f.wav(SIBLING, TITLE, None, Some(DATE))?;
    let before = f.bytes(LOCKED)?;
    let directory = lock_directory(&f.root.join("Inbox"))?;
    let tag = f.submit(tag_request("Inbox", &["date"])).await?;
    f.wait_reason(&tag, LOCKED, "file_busy").await?;
    let checkpoint = f
        .intent(&tag, LOCKED)
        .await?
        .context("saved unpublished intent")?;
    assert_eq!(
        serde_json::from_str::<Value>(&checkpoint)?["phase"],
        "Planned"
    );
    let audio = lock_audio(&f.root.join(LOCKED))?;
    assert_eq!(f.cancel(&tag).await?.id, tag.id);

    let final_job = f.finished(&tag, JobStatus::Cancelled).await?;
    assert_eq!(
        (
            final_job.updated,
            final_job.unchanged,
            final_job.skipped,
            final_job.failed
        ),
        (0, 1, 0, 0)
    );
    assert_eq!(f.stats(&tag).await?.file_waiting.count, 0);
    assert!(f.stats(&tag).await?.finished_at.is_some());
    assert_eq!(f.store.earliest_deferred(&tag.id).await?, None);
    assert_eq!(
        f.intent(&tag, LOCKED).await?.as_deref(),
        Some(checkpoint.as_str())
    );
    drop(audio);
    drop(directory);

    let barrier = f.submit(json!({"kind":"scan","directory":"Inbox"})).await?;
    f.finished(&barrier, JobStatus::Completed).await?;
    // Cross the original one-second retry deadline after releasing the locks.
    tokio::time::sleep(Duration::from_millis(1_250)).await;
    assert_eq!(f.bytes(LOCKED)?, before);
    assert_eq!(f.items(&tag).await?.len(), 1);
    assert_eq!(
        f.intent(&tag, LOCKED).await?.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(f.catalog.requests(), 2);
    Ok(())
}

#[tokio::test]
async fn cancel_during_429_drops_provider_wait_without_retrying_or_mutating() -> Result<()> {
    let f = Fixture::new(Search::Cooldown(RETRY_AFTER)).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let before = f.bytes(LOCKED)?;
    let tag = f.submit(tag_request("Inbox", &["date"])).await?;
    let waiting = eventually("Discogs Retry-After to reach the API snapshot", || async {
        let stats = f.stats(&tag).await?;
        Ok(stats
            .provider_waiting
            .into_iter()
            .find(|entry| entry.provider == Provider::Discogs))
    })
    .await?;
    assert_eq!(waiting.count, 1);
    assert_eq!(waiting.paths, [LOCKED]);

    f.cancel(&tag).await?;
    let done = f.finished(&tag, JobStatus::Cancelled).await?;
    assert_eq!(
        (done.updated, done.unchanged, done.skipped, done.failed),
        (0, 0, 0, 0)
    );
    let stats = f.stats(&tag).await?;
    assert!(stats.provider_waiting.is_empty());
    assert_eq!(stats.file_waiting.count, 0);
    let provider = stats
        .providers
        .iter()
        .find(|row| row.provider == Provider::Discogs)
        .context("provider attempt retained after cancellation")?;
    assert_eq!(
        (provider.requests, provider.rate_limited, provider.failures),
        (1, 1, 0)
    );

    tokio::time::sleep(Duration::from_secs(RETRY_AFTER) + Duration::from_millis(150)).await;
    assert_eq!(
        f.catalog.requests(),
        1,
        "cancelled provider lookup must never retry"
    );
    assert_eq!(f.bytes(LOCKED)?, before);
    assert!(f.items(&tag).await?.is_empty());
    assert!(f.intent(&tag, LOCKED).await?.is_none());
    assert_eq!(f.store.earliest_deferred(&tag.id).await?, None);
    Ok(())
}

#[tokio::test]
async fn in_place_archive_waits_for_tag_lookup_then_rereads_the_new_value() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let before = f.bytes(LOCKED)?;
    let tag = f.submit(tag_request("Inbox", &["track"])).await?;
    wait_for_lookup(&f).await?;
    let archive = f
        .submit(in_place_archive_request("Inbox", "{track} - {title}"))
        .await?;
    let waiting = f.wait_blockers(&archive, &[&tag]).await?;
    assert_eq!(waiting.blockers[0].path, "Inbox");
    assert_eq!(waiting.blockers[0].blocking_path, "Inbox");
    assert!(!f.store.deferred_file(&archive.id, LOCKED).await?);
    assert_eq!(f.bytes(LOCKED)?, before);
    assert!(!f.root.join(format!("Inbox/03 - {TITLE}.wav")).exists());
    assert!(f.items(&archive).await?.is_empty());

    f.catalog.release();
    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.finished(&archive, JobStatus::Completed).await?.updated, 1);
    let target = format!("Inbox/03 - {TITLE}.wav");
    assert_eq!(f.items(&archive).await?[0].result.actual_path, target);
    assert!(!f.root.join(LOCKED).exists());
    assert_ne!(f.bytes(&target)?, before);
    assert_eq!(
        f.items(&archive).await?[0]
            .current
            .as_ref()
            .unwrap()
            .media
            .as_ref()
            .unwrap()
            .track,
        Some(3)
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_releases_a_running_job_for_recovery_without_starting_its_follower() -> Result<()>
{
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, Some("Artist"), None)?;
    f.wav(SIBLING, TITLE, Some("Artist"), Some(DATE))?;
    let before = f.bytes(LOCKED)?;
    let active = f.submit(tag_request("Inbox", &["date"])).await?;
    wait_for_lookup(&f).await?;
    eventually("independent file result", || async {
        Ok((f.items(&active).await?.len() == 1).then_some(()))
    })
    .await?;
    let follower = f.submit(json!({"kind":"scan","directory":"Inbox"})).await?;
    f.wait_blockers(&follower, &[&active]).await?;

    tokio::time::timeout(Duration::from_secs(5), f.app.shutdown()).await?;
    assert_eq!(f.bytes(LOCKED)?, before);
    assert_eq!(
        f.status(&active).await?.run_status.state,
        RunState::Recovering
    );
    assert_eq!(f.items(&active).await?.len(), 1);
    assert!(f.store.job_attempts(&follower.id).await?.is_empty());

    let reopened = Fixture::open(f._temp.clone(), Search::Reply).await?;
    let finished = reopened.finished(&active, JobStatus::Completed).await?;
    assert_eq!((finished.updated, finished.unchanged), (1, 1));
    assert_eq!(reopened.items(&active).await?.len(), 2);
    assert_ne!(reopened.bytes(LOCKED)?, before);
    reopened.finished(&follower, JobStatus::Completed).await?;
    assert_eq!(reopened.store.job_attempts(&follower.id).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn whole_album_archive_waits_for_contained_tag_write_then_moves_fresh_album() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    let album = "Inbox/Release folder";
    let member = "Inbox/Release folder/stalled.wav";
    let note = "Inbox/Release folder/booklet.txt";
    f.wav(member, TITLE, Some("Artist"), None)?;
    fs::write(f.root.join(note), b"keep the attachment")?;
    fs::create_dir(f.root.join("Library"))?;
    let before = f.bytes(member)?;
    let tag = f.submit(tag_request("Inbox", &["date"])).await?;
    wait_for_lookup(&f).await?;

    let archive = f
        .submit(json!({
            "kind":"archive_music","directory":"Inbox",
            "archive_music":{"albums":{"destination":"Library","directory_template":"{date}/{album}"}}
        }))
        .await?;
    f.wait_blockers(&archive, &[&tag]).await?;
    assert!(!f.store.deferred_file(&archive.id, album).await?);
    assert_eq!(f.bytes(member)?, before);
    assert_eq!(f.bytes(note)?, b"keep the attachment");
    assert!(f.items(&archive).await?.is_empty());
    assert!(!f.root.join("Library").join(DATE).exists());

    f.catalog.release();
    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.finished(&archive, JobStatus::Completed).await?.updated, 1);
    let target = format!("Library/{DATE}/Record");
    assert_eq!(
        f.items(&archive).await?[0].result.actual_path,
        format!("{target}/stalled.wav")
    );
    assert!(!f.root.join(album).exists());
    assert_ne!(f.bytes(&format!("{target}/stalled.wav"))?, before);
    assert_eq!(
        f.bytes(&format!("{target}/booklet.txt"))?,
        b"keep the attachment"
    );
    Ok(())
}

async fn wait_for_lookup(f: &Fixture) -> Result<()> {
    eventually("tag search to reach the held loopback response", || async {
        Ok((f.catalog.requests() == 1).then_some(()))
    })
    .await
}

async fn source<const N: usize>(f: &Fixture, plans: [Value; N]) -> Result<Source> {
    f.post(
        "/api/sources",
        source_config("Inbox", 0, plans),
        StatusCode::CREATED,
    )
    .await
}

async fn run(f: &Fixture, source: &Source, plan: &str) -> Result<Job> {
    f.post(
        &run_path(source, plan, "daily"),
        Value::Null,
        StatusCode::ACCEPTED,
    )
    .await
}

fn tag_step() -> Value {
    inline_step(
        "tag",
        json!({"kind":"tag","tagging":tagging(&["track"])}),
        "whole_directory",
    )
}

#[tokio::test]
async fn plan_runs_scan_tag_and_archive_in_order_and_reserves_the_later_write() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let scan = json!({"id":"scan","task":{"kind":"scan"},"mode":"whole_directory"});
    let archive = inline_step(
        "archive",
        json!({
            "kind":"archive_music",
            "archive_music":in_place_archive("{track} - {title}")
        }),
        "database",
    );
    let source = source(&f, [plan("organize", [scan, tag_step(), archive])]).await?;
    let workflow = run(&f, &source, "organize").await?;
    assert_eq!(workflow.kind, JobKind::Workflow);
    wait_for_lookup(&f).await?;

    let detail = format!("/api/jobs/{}/workflow", workflow.id);
    let progress: Value = f.get(&detail).await?;
    let steps = progress["steps"].as_array().context("workflow steps")?;
    assert_eq!(
        steps
            .iter()
            .map(|step| step["key"].as_str())
            .collect::<Vec<_>>(),
        [Some("scan"), Some("tag"), Some("archive")]
    );
    let scan: Job = serde_json::from_value(steps[0]["job"].clone())?;
    let tag: Job = serde_json::from_value(steps[1]["job"].clone())?;
    let archive: Job = serde_json::from_value(steps[2]["job"].clone())?;
    assert_eq!(scan.run_status.result, Some(RunResult::Succeeded));
    assert_eq!(tag.run_status.state, RunState::Running);
    assert_eq!(archive.run_status.state, RunState::Queued);
    assert!(f.items(&archive).await?.is_empty());
    assert!(!f.store.deferred_file(&archive.id, LOCKED).await?);
    let scanned = f.items(&scan).await?;
    let file_id = scanned[0].file_id.as_deref().context("scanned ID")?;
    let target = format!("Inbox/03 - {TITLE}.wav");
    assert!(f.root.join(LOCKED).exists());
    assert!(!f.root.join(&target).exists());

    let overlapping = f
        .submit(in_place_archive_request("Inbox", "{title}"))
        .await?;
    f.wait_blockers(&overlapping, &[&workflow]).await?;
    assert_eq!(
        f.cancel(&overlapping).await?.run_status.state,
        RunState::Cancelled
    );
    f.catalog.release();
    f.finished(&workflow, JobStatus::Completed).await?;
    assert_eq!(f.status(&tag).await?.updated, 1);
    let done = f.status(&archive).await?;
    assert_eq!((done.updated, done.skipped, done.failed), (1, 0, 0));
    let rows = f.items(&archive).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.status, ItemStatus::Updated);
    assert_eq!(rows[0].result.actual_path, target);
    assert_eq!(rows[0].file_id.as_deref(), Some(file_id));
    assert!(!f.root.join(LOCKED).exists());

    let completed: Value = f.get(&detail).await?;
    assert_eq!(completed["involved_files"], 1);
    let history: Vec<Job> = f.get("/api/jobs?limit=100").await?;
    assert_eq!(
        history.iter().filter(|job| job.id == workflow.id).count(),
        1
    );
    assert!(
        history
            .iter()
            .all(|job| ![&scan.id, &tag.id, &archive.id].contains(&&job.id))
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_a_queued_plan_run_prevents_dispatch_after_the_blocker_finishes() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let source = source(&f, [plan("tag", [tag_step()])]).await?;
    let prerequisite = run(&f, &source, "tag").await?;
    wait_for_lookup(&f).await?;

    // The running job has frozen its work. Only the queued run would tag the new file.
    let new = "Inbox/newly-arrived.wav";
    f.wav(new, TITLE, None, None)?;
    let queued = run(&f, &source, "tag").await?;
    f.wait_blockers(&queued, &[&prerequisite]).await?;
    assert_eq!(
        f.cancel(&queued).await?.run_status.state,
        RunState::Cancelled
    );
    assert_eq!(f.stats(&queued).await?.started_at, None);

    f.catalog.release();
    assert_eq!(
        f.finished(&prerequisite, JobStatus::Completed)
            .await?
            .updated,
        1
    );
    let barrier = f.submit(json!({"kind":"scan","directory":"Inbox"})).await?;
    f.finished(&barrier, JobStatus::Completed).await?;
    let cancelled = f.status(&queued).await?;
    assert_eq!(cancelled.run_status.state, RunState::Cancelled);
    assert_eq!(
        (
            cancelled.updated,
            cancelled.unchanged,
            cancelled.skipped,
            cancelled.failed
        ),
        (0, 0, 0, 0)
    );
    let attempts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_attempts WHERE job_id = ? AND started_at IS NOT NULL",
    )
    .bind(&queued.id)
    .fetch_one(&f.sql)
    .await?;
    assert_eq!(attempts, 0);
    assert!(f.items(&queued).await?.is_empty());
    assert!(f.intent(&queued, new).await?.is_none());
    assert_eq!(f.store.earliest_deferred(&queued.id).await?, None);
    assert_eq!(f.catalog.requests(), 2);
    let observed = f.items(&barrier).await?;
    let new = observed
        .iter()
        .find(|item| item.result.path == new)
        .context("newly arrived file")?;
    assert_eq!(
        new.current.as_ref().unwrap().media.as_ref().unwrap().track,
        None
    );
    Ok(())
}
