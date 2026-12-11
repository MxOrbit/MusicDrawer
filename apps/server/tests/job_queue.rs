#[path = "job_queue/fixture.rs"]
mod fixture;

use std::{fs, time::Duration};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{
    DATE, Fixture, NEW_TITLE, RETRY_AFTER, Search, TITLE, eventually, lock_audio, lock_directory,
    rename_options, rename_request, tag_request, tagging, tags,
};
use lofty::{config::WriteOptions, prelude::TagExt};
use musicdrawer::domain::{
    jobs::{ItemStatus, Job, JobKind, JobStatus},
    sources::{JobOrigin, Source, Trigger},
    stats::{Provider, WorkWaitReason},
    tagging::TagField,
};
use serde_json::{Value, json};

const LOCKED: &str = "Inbox/stalled.wav";
const SIBLING: &str = "Inbox/ready.wav";
const OTHER: &str = "Elsewhere/independent.wav";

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

    let rename = f.submit(rename_request("Elsewhere", "{title}")).await?;
    assert_eq!(f.finished(&rename, JobStatus::Completed).await?.updated, 1);
    assert!(f.root.join("Elsewhere/Song.wav").exists());
    assert_eq!(f.status(&tag).await?.status, JobStatus::Running);
    assert!(f.store.deferred_file(&tag.id, LOCKED).await?);
    eventually("the second cooperative-lock retry", || async {
        Ok(f.deferred(&tag, LOCKED)
            .await?
            .filter(|(reason, delay)| reason == "file_busy" && *delay >= 2_000))
    })
    .await?;
    let still_waiting = f.stats(&tag).await?;
    assert_eq!(still_waiting.file_waiting.count, 1);
    assert_eq!(still_waiting.totals.failed, 0);
    assert_eq!(f.items(&tag).await?.len(), 1);

    // Same locked inode, new match evidence and a local value that must win in fill mode.
    tags(NEW_TITLE, Some("Local edit"), None).save_to(&mut lock, WriteOptions::default())?;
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
    assert_eq!(media.album_artist.as_deref(), Some("Local edit"));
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
    let f = Fixture::new(Search::Cooldown).await?;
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
async fn same_file_rename_waits_for_tag_lookup_then_rereads_the_new_value() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let before = f.bytes(LOCKED)?;
    let tag = f.submit(tag_request("Inbox", &["track"])).await?;
    wait_for_lookup(&f).await?;
    let rename = f
        .submit(rename_request("Inbox", "{track} - {title}"))
        .await?;
    f.wait_reason(&rename, LOCKED, "waiting_for_task").await?;
    let stats = f.stats(&rename).await?;
    let wait = stats
        .work_waiting
        .iter()
        .find(|wait| wait.reason == WorkWaitReason::WaitingForTask)
        .context("tagging holds a live reservation on the rename input")?;
    assert_eq!(wait.count, 1);
    assert_eq!(wait.paths[0].path, LOCKED);
    assert_eq!(f.bytes(LOCKED)?, before);
    assert!(!f.root.join(format!("Inbox/03 - {TITLE}.wav")).exists());
    assert!(f.items(&rename).await?.is_empty());

    f.catalog.release();
    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.finished(&rename, JobStatus::Completed).await?.updated, 1);
    let target = format!("Inbox/03 - {TITLE}.wav");
    assert_eq!(f.items(&rename).await?[0].result.actual_path, target);
    assert!(!f.root.join(LOCKED).exists());
    assert_ne!(f.bytes(&target)?, before);
    assert_eq!(
        f.items(&rename).await?[0]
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
            "kind":"archive_albums","directory":"Inbox",
            "archive_albums":{"destination":"Library","directory_template":"{date}/{album}"}
        }))
        .await?;
    f.wait_reason(&archive, album, "waiting_for_task").await?;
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

async fn source(f: &Fixture, on_discovery: bool) -> Result<Source> {
    f.post(
        "/api/sources",
        json!({
            "directory":"Inbox","watch":false,"grace_seconds":0,
            "actions":[
                {"enabled":true,"on_discovery":false,
                    "action":{"kind":"tag","tagging":tagging(&["track"])}},
                {"enabled":true,"on_discovery":on_discovery,
                    "action":{"kind":"rename","options":rename_options("{track} - {title}")}}
            ]
        }),
        StatusCode::CREATED,
    )
    .await
}

#[tokio::test]
async fn discovery_rename_with_missing_tags_waits_for_the_pending_source_tag_write() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let src = source(&f, true).await?;
    let lock = lock_directory(&f.root.join("Inbox"))?;
    let tag: Job = f
        .post(
            &format!("/api/sources/{}/run/tag", src.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    // Release the filesystem lock while the original tag write is still in
    // durable backoff, so rename can observe missing tags without hitting the lock itself.
    eventually(
        "tag write to be delayed through a discovery scan",
        || async {
            Ok(f.deferred(&tag, LOCKED)
                .await?
                .filter(|(reason, delay)| reason == "file_busy" && *delay >= 4_000))
        },
    )
    .await?;
    assert!(f.intent(&tag, LOCKED).await?.is_some());
    drop(lock);

    let scan: Job = f
        .post(
            &format!("/api/sources/{}/scan", src.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    f.finished(&scan, JobStatus::Completed).await?;

    let rename = eventually("discovery to queue the rename rule", || async {
        let jobs: Vec<Job> = f.get("/api/jobs").await?;
        let matching = |kind| {
            jobs.iter()
                .find(|j| {
                    j.kind == kind && j.origin.as_ref().is_some_and(|o| o.source_id == src.id)
                })
                .cloned()
        };
        Ok(matching(JobKind::Rename))
    })
    .await?;
    f.wait_reason(&rename, LOCKED, "waiting_for_tags").await?;
    let preparing = f.stats(&rename).await?;
    let waiting = preparing
        .work_waiting
        .iter()
        .find(|wait| wait.reason == WorkWaitReason::WaitingForTags)
        .context("rename waiting for tags should be visible in the API snapshot")?;
    assert_eq!(waiting.count, 1);
    assert_eq!(waiting.paths.len(), 1);
    assert_eq!(waiting.paths[0].path, LOCKED);
    assert_eq!(waiting.paths[0].missing_fields, ["track"]);
    assert!(f.items(&rename).await?.is_empty());
    assert!(f.root.join(LOCKED).exists());
    assert!(!f.root.join(format!("Inbox/03 - {TITLE}.wav")).exists());

    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    let done = f.finished(&rename, JobStatus::Completed).await?;
    assert_eq!(
        (done.updated, done.skipped, done.failed),
        (1, 0, 0),
        "rename items: {:?}",
        f.items(&rename).await?
    );
    let row = &f.items(&rename).await?[0];
    assert_eq!(row.result.status, ItemStatus::Updated);
    assert_eq!(row.result.actual_path, format!("Inbox/03 - {TITLE}.wav"));
    assert!(!f.root.join(LOCKED).exists());
    Ok(())
}

#[tokio::test]
async fn cancel_queued_source_followup_prevents_dispatch_after_its_prerequisite_finishes()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav(LOCKED, TITLE, None, None)?;
    let src = source(&f, false).await?;
    let prerequisite: Job = f
        .post(
            &format!("/api/sources/{}/run/tag", src.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    wait_for_lookup(&f).await?;
    // The prerequisite has sealed its selection. A catch-up would tag this
    // new input if the cancelled job were allowed to start.
    let new = "Inbox/newly-arrived.wav";
    f.wav(new, TITLE, None, None)?;

    // Seed the same durable dependency shape as a scheduled catch-up. This
    // makes the queued state deterministic without waiting for a wall-clock tick.
    let id = uuid::Uuid::new_v4().to_string();
    let origin = serde_json::to_string(&JobOrigin {
        source_id: src.id,
        trigger: Trigger::Schedule,
        batch_id: None,
    })?;
    let mut tx = f.sql.begin().await?;
    sqlx::query(
        "INSERT INTO jobs (id, kind, directory, options, created_at, status, root_key, tagging, origin)
         SELECT ?, kind, directory, options, created_at + 1, 'queued', root_key, tagging, ?
         FROM jobs WHERE id = ?",
    )
    .bind(&id).bind(origin).bind(&prerequisite.id)
    .execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO source_runs (job_id, source_id, action, mode, grace_seconds, wait_for, catch_up)
         SELECT ?, source_id, action, 'incremental', grace_seconds, job_id, TRUE
         FROM source_runs WHERE job_id = ?",
    )
    .bind(&id).bind(&prerequisite.id).execute(&mut *tx).await?;
    tx.commit().await?;
    let queued: Job = f.get(&format!("/api/jobs/{id}")).await?;
    assert_eq!(queued.status, JobStatus::Queued);
    assert_eq!(f.cancel(&queued).await?.status, JobStatus::Cancelled);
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
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert_eq!(
        (
            cancelled.updated,
            cancelled.unchanged,
            cancelled.skipped,
            cancelled.failed
        ),
        (0, 0, 0, 0)
    );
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
