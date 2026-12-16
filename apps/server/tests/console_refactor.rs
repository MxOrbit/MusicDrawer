use std::{collections::HashSet, fs, os::unix::fs::MetadataExt, time::Duration};

use anyhow::{Result, ensure};
use axum::{
    body::BodyDataStream,
    http::{Method, StatusCode, header},
};
use futures_util::StreamExt;
use musicdrawer::domain::{
    diagnostics::FileErrorStage,
    inventory::{FileAvailability, InventoryChange},
    jobs::{Job, JobKind, JobStatus, JobTrigger},
    sources::Source,
    stats::{JobStatistics, WorkWaitReason},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::{
    runtime::Builder,
    time::{Instant, sleep, timeout},
};

#[path = "console_refactor/fixture.rs"]
mod fixture;
use fixture::{Library, until, write_wav};

fn in_place_archive(directory: &str, selection: Option<Value>) -> Value {
    let mut request = json!({
        "kind":"archive_music",
        "directory":directory,
        "archive_music":{"mode":"full","tracks":{"filename_template":"{artist} - {title}"}}
    });
    if let Some(selection) = selection {
        request["selection"] = selection;
    }
    request
}

#[tokio::test]
async fn selection_follows_a_verified_move_and_history_keeps_its_original_result() -> Result<()> {
    let library = Library::new()?;
    let original = "Inbox/First.wav";
    let moved = "Moved/Moved externally.wav";
    let replaced = "Inbox/Replace me.wav";
    let disk = library.wav(original, None)?;
    let foreign_disk = library.wav(replaced, Some("Old object"))?;
    let console = library.start().await?;
    assert!(console.files(&[]).await?.is_empty());
    let initial_scan = console.scan("").await?;
    let first = console.file(original).await?;
    let old_foreign = console.file(replaced).await?;
    let selected = console
        .select("/api/library/selection", json!({"q":original}))
        .await?;
    assert_eq!(selected.as_slice(), std::slice::from_ref(&first.id));

    let history = console
        .submit(in_place_archive(
            "Inbox",
            Some(json!({"mode":"files","ids":selected})),
        ))
        .await?;
    console.finished(&history, JobStatus::Completed).await?;
    let row = console.items(&history, &[]).await?.remove(0);
    assert_eq!(row.result.reason.as_deref(), Some("missing_tags"));
    assert!(row.result.missing.iter().any(|field| field == "title"));

    // The original inode is still the selected track after both edits.
    let original_inode = disk.metadata()?.ino();
    write_wav(&disk, Some("Current title"), None)?;
    assert_eq!(original_inode, disk.metadata()?.ino());
    fs::create_dir(library.root.join("Moved"))?;
    fs::rename(&disk, library.root.join(moved))?;
    fs::rename(&foreign_disk, library.root.join("../old.wav"))?;
    library.wav(replaced, Some("Replacement title"))?;
    let replacement_bytes = fs::read(&foreign_disk)?;

    // Exercise the stale ID before the scan can retire the old library record.
    let response = console
        .request(
            Method::POST,
            "/api/jobs",
            in_place_archive("", Some(json!({"mode":"files","ids":[old_foreign.id]}))),
        )
        .await?;
    if response.status() == StatusCode::ACCEPTED {
        let stale: Job =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 64 * 1024).await?)?;
        let stale = until("stale selection to terminate", || async {
            let snapshot = console.job(&stale.id).await?;
            Ok(snapshot.status.is_terminal().then_some(snapshot))
        })
        .await?;
        assert_eq!(stale.updated, 0);
    } else {
        assert!(response.status().is_client_error(), "{}", response.status());
    }
    assert_eq!(fs::read(&foreign_disk)?, replacement_bytes);
    assert!(
        !library
            .root
            .join("Inbox/Track Artist - Replacement title.wav")
            .exists()
    );

    let scan = console.scan("").await?;
    let changes = console.items(&scan, &[]).await?;
    let replacements = changes
        .iter()
        .filter(|row| row.result.observation == Some(InventoryChange::Replaced))
        .collect::<Vec<_>>();
    assert_eq!(replacements.len(), 1, "{changes:?}");
    let replacement = console.file(replaced).await?;
    assert_ne!(old_foreign.id, replacement.id);
    assert_eq!(
        replacements[0].file_id.as_deref(),
        Some(replacement.id.as_str())
    );
    assert_eq!(
        replacements[0].result.replaced_file_id.as_deref(),
        Some(old_foreign.id.as_str())
    );
    let historic_replacement = console
        .items(&initial_scan, &[])
        .await?
        .into_iter()
        .find(|row| row.result.path == replaced)
        .unwrap();
    assert_eq!(
        historic_replacement.file_id.as_deref(),
        Some(old_foreign.id.as_str())
    );
    assert_eq!(
        historic_replacement.current.unwrap().availability,
        FileAvailability::Replaced
    );
    let review: Value = console
        .post(
            "/api/library/selection",
            json!({"title":"Replacement title","selected_ids":[first.id,old_foreign.id]}),
            StatusCode::OK,
        )
        .await?;
    assert_eq!(
        review["review"],
        json!({
            "total":2,"hidden":1,"unavailable":1,"matching":1,
            "unavailable_ids":[old_foreign.id]
        })
    );

    assert_eq!(console.file(moved).await?.id, first.id);
    let archive = console
        .submit(in_place_archive(
            "",
            Some(json!({"mode":"files","ids":selected})),
        ))
        .await?;
    assert_eq!(
        console
            .finished(&archive, JobStatus::Completed)
            .await?
            .updated,
        1
    );
    let final_path = "Moved/Track Artist - Current title.wav";
    assert_eq!(console.file(final_path).await?.id, first.id);
    assert!(!library.root.join(moved).exists());
    assert_eq!(
        library.root.join(final_path).metadata()?.ino(),
        original_inode
    );
    let filtered = console
        .items(
            &history,
            &[
                ("title", "Current title"),
                ("artist", "Track Artist"),
                ("reason", "missing_tags"),
            ],
        )
        .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, row.id);
    assert_eq!(filtered[0].result, row.result);
    assert_eq!(filtered[0].current.as_ref().unwrap().path, final_path);
    assert!(
        console
            .items(&history, &[("title", "Replacement title")])
            .await?
            .is_empty()
    );
    let ids = console
        .select(
            &format!("/api/jobs/{}/selection", history.id),
            json!({
                "title":"Current title", "reason":"missing_tags"
            }),
        )
        .await?;
    assert_eq!(ids, [first.id]);
    let derived = console
        .submit(json!({
            "kind":"tag",
            "selection":{"mode":"missing_tags","job_id":history.id},
            "tagging":{"catalogs":["musicbrainz"],"fields":["title"]}
        }))
        .await?;
    assert_eq!(
        console
            .finished(&derived, JobStatus::Completed)
            .await?
            .unchanged,
        1
    );
    Ok(())
}

#[tokio::test]
async fn keeps_live_scan_results_after_cancel_and_freezes_all_6686_matching_ids() -> Result<()> {
    const COUNT: usize = 6686;
    const PAGE_SIZE: usize = 200;
    let library = Library::new()?;
    let seed = library.wav("Outside/Existing.wav", Some("Existing"))?;
    let console = library.start().await?;
    console.scan("").await?;
    let existing = console.file("Outside/Existing.wav").await?;

    let prospective = library.root.join("Bulk/Fixture.wav");
    write_wav(&prospective, Some("Mix"), Some("Collection"))?;
    let wav = fs::read(&prospective)?;
    fs::remove_file(&prospective)?;
    fs::write(seed.with_file_name("Mix outside.wav"), &wav)?;
    write_wav(
        &library.root.join("Bulk/Unrelated.wav"),
        Some("Unrelated"),
        Some("Collection"),
    )?;
    for index in 0..COUNT {
        let folder = library.root.join(format!("Bulk/{:03}", index / 64));
        if index % 64 == 0 {
            fs::create_dir(&folder)?;
        }
        fs::write(folder.join(format!("Mix {index:04}.wav")), &wav)?;
    }
    write_wav(
        &library.root.join("Bulk/Mix decoy.wav"),
        Some("Mix"),
        Some("Other collection"),
    )?;
    let stream = console
        .request(Method::GET, "/api/library/events", Value::Null)
        .await?;
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(stream.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut stream = stream.into_body().into_data_stream();
    let initial_revision = library_revision(&mut stream, None).await?;

    let scan = console.submit(json!({"kind":"scan"})).await?;
    let live = until(
        "a scan result to publish while the scan is still active",
        || async {
            let results = console
                .items(&scan, &[("q", "Bulk/"), ("limit", "1")])
                .await?;
            if let Some(result) = results.into_iter().next() {
                let status = console.job(&scan.id).await?.status;
                ensure!(
                    !status.is_terminal(),
                    "scan reached {status:?} before a live result was observed"
                );
                return Ok(Some(result));
            }
            Ok(None)
        },
    )
    .await?;
    let live_file = console.file(&live.result.actual_path).await?;
    assert_eq!(Some(&live_file.id), live.file_id.as_ref());
    assert_eq!(console.file("Outside/Existing.wav").await?.id, existing.id);
    let preview = console
        .request(
            Method::GET,
            &format!("/api/jobs/{}/cancel-preview", scan.id),
            Value::Null,
        )
        .await?;
    assert_eq!(preview.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(preview.into_body(), 8 * 1024).await?;
    let preview: Value = serde_json::from_slice(&bytes)?;
    let _: Job = console
        .post(
            &format!("/api/jobs/{}/cancel", scan.id),
            json!({"scope":"run", "confirmation":preview}),
            StatusCode::ACCEPTED,
        )
        .await?;
    let cancelled = console.finished(&scan, JobStatus::Cancelled).await?;
    assert!(cancelled.can_resume);
    assert_eq!(
        cancelled.recovery,
        Some(musicdrawer::domain::jobs::JobRecovery::Restart)
    );
    assert!((1..COUNT as i64).contains(&cancelled.updated));
    assert_eq!(console.file(&live_file.path).await?.id, live_file.id);
    let history = console.items(&scan, &[("q", &live_file.path)]).await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, live.id);
    assert_eq!(history[0].result, live.result);
    assert!(library_revision(&mut stream, Some(initial_revision)).await? > initial_revision);

    let completed = console.scan("").await?;
    assert_eq!(completed.failed, 0);
    assert!(
        console
            .items(&completed, &[("q", "Outside/Existing.wav")])
            .await?
            .is_empty()
    );
    let normal = console
        .items(
            &completed,
            &[("q", "Outside/Existing.wav"), ("include_unchanged", "true")],
        )
        .await?;
    assert_eq!(normal.len(), 1);
    assert_eq!(
        normal[0].result.observation,
        Some(InventoryChange::Unchanged)
    );
    let all = console
        .select(
            "/api/library/selection",
            json!({
                "directory":"Bulk", "q":"Mix", "album":"Collection", "album_artist":"Album Artist"
            }),
        )
        .await?;
    assert_eq!(all.len(), COUNT);
    let mut paged = HashSet::new();
    for offset in (0..COUNT).step_by(PAGE_SIZE) {
        let files = console
            .files(&[
                ("directory", "Bulk"),
                ("q", "Mix"),
                ("album", "Collection"),
                ("album_artist", "Album Artist"),
                ("limit", "200"),
                ("offset", &offset.to_string()),
            ])
            .await?;
        assert_eq!(files.len(), PAGE_SIZE.min(COUNT - offset));
        for file in files {
            assert!(
                paged.insert(file.id),
                "duplicate ID on page at offset {offset}"
            );
        }
    }
    assert_eq!(all.iter().cloned().collect::<HashSet<_>>(), paged);

    let late = "Bulk/Late/Mix late.wav";
    let late_disk = library.root.join(late);
    fs::create_dir(late_disk.parent().unwrap())?;
    fs::write(late_disk, &wav)?;
    console.scan("Bulk/Late").await?;
    assert!(!paged.contains(&console.file(late).await?.id));
    let tag = console
        .submit(json!({
            "kind":"tag",
            "selection":{"mode":"files","ids":all},
            "tagging":{"catalogs":["musicbrainz"],"fields":["title","album"]}
        }))
        .await?;
    let tag = console.finished(&tag, JobStatus::Completed).await?;
    assert_eq!(
        (tag.unchanged, tag.failed, tag.updated),
        (COUNT as i64, 0, 0)
    );
    assert!(
        console
            .items(&tag, &[("q", late), ("include_unchanged", "true")])
            .await?
            .is_empty()
    );
    Ok(())
}

async fn library_revision(stream: &mut BodyDataStream, newer_than: Option<i64>) -> Result<i64> {
    // SSE can split a frame between transport chunks. Retain incomplete lines.
    let mut pending = Vec::new();
    let mut library_event = false;
    timeout(Duration::from_secs(15), async {
        while let Some(chunk) = stream.next().await {
            pending.extend_from_slice(&chunk?);
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line = pending.drain(..=end).collect::<Vec<_>>();
                let line = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
                if let Some(event) = line.strip_prefix("event: ") {
                    library_event = event == "library";
                }
                if library_event && let Some(data) = line.strip_prefix("data: ") {
                    let data: Value = serde_json::from_str(data)?;
                    let revision = data["revision"].as_i64().expect("library revision");
                    if newer_than.is_none_or(|minimum| revision > minimum) {
                        return Ok(revision);
                    }
                }
            }
        }
        anyhow::bail!("library event stream closed without the expected revision")
    })
    .await?
}

#[tokio::test]
async fn cancel_and_resume_keeps_completed_results_and_the_existing_input_set() -> Result<()> {
    let library = Library::new()?;
    library.wav("Inbox/first.wav", Some("First"))?;
    let held = library.wav("Inbox/held.wav", Some("Held"))?;
    let console = library.start().await?;
    console.scan("").await?;
    let held_id = console.file("Inbox/held.wav").await?.id;
    let lock = fs::OpenOptions::new().read(true).write(true).open(&held)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = console.submit(in_place_archive("Inbox", None)).await?;
    let finished_path = "Inbox/Track Artist - First.wav";
    let first = until("first rename result with the sibling locked", || async {
        let rows = console.items(&job, &[("q", "Inbox/first.wav")]).await?;
        Ok(rows
            .into_iter()
            .find(|row| row.result.actual_path == finished_path))
    })
    .await?;
    let _: Job = console
        .post(
            &format!("/api/jobs/{}/cancel", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let cancelled = console.finished(&job, JobStatus::Cancelled).await?;
    assert!(cancelled.can_resume);
    assert_eq!(cancelled.updated, 1);
    assert!(held.is_file());
    flock(&lock, FlockOperation::Unlock)?;
    drop(lock);
    let before = held.metadata()?;
    let current_title = "Held title edited while cancelled";
    write_wav(&held, Some(current_title), None)?;
    let after = held.metadata()?;
    assert_eq!(before.ino(), after.ino());
    assert_ne!(before.len(), after.len());
    library.wav("Inbox/late.wav", Some("Late"))?;
    let resumed: Job = console
        .post(
            &format!("/api/jobs/{}/resume", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    assert_eq!(resumed.id, job.id);
    let resumed = console.finished(&job, JobStatus::Completed).await?;
    assert_eq!((resumed.updated, resumed.failed), (2, 0));
    let current_path = format!("Inbox/Track Artist - {current_title}.wav");
    let current = console.file(&current_path).await?;
    assert_eq!(current.id, held_id);
    assert_eq!(
        current
            .media
            .as_ref()
            .and_then(|media| media.title.as_deref()),
        Some(current_title)
    );
    assert!(library.root.join(&current_path).is_file());
    assert!(!held.exists());
    assert!(!library.root.join("Inbox/Track Artist - Held.wav").exists());
    assert!(library.root.join("Inbox/late.wav").is_file());
    assert!(!library.root.join("Inbox/Track Artist - Late.wav").exists());
    let rows = console
        .items(&job, &[("include_unchanged", "true")])
        .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().find(|row| row.id == first.id).unwrap(), &first);
    let held_row = rows
        .iter()
        .find(|row| row.file_id.as_deref() == Some(held_id.as_str()))
        .expect("resumed result for the held file");
    assert_eq!(held_row.result.path, "Inbox/held.wav");
    assert_eq!(held_row.result.actual_path, current_path);
    Ok(())
}

#[tokio::test]
async fn watch_waits_for_the_whole_quiet_window_and_rechecks_removal() -> Result<()> {
    let library = Library::new()?;
    let former = library.wav("Inbox/Former.wav", Some("Old"))?;
    let console = library.start().await?;
    console.scan("").await?;
    let removed_id = console.file("Inbox/Former.wav").await?.id;
    let source: Source = console
        .post(
            "/api/sources",
            json!({
                "directory":"Inbox","watch":true,"watch_quiet_seconds":4,"grace_seconds":0
            }),
            StatusCode::CREATED,
        )
        .await?;

    library.wav("Inbox/Added.wav", Some("Added"))?;
    let batch = until("first visible waiting watch batch", || async {
        let jobs: Vec<Job> = console.get("/api/jobs").await?;
        Ok(jobs.into_iter().find(|job| {
            job.status == JobStatus::WaitingForWrites
                && job
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.source_id == source.id)
        }))
    })
    .await?;
    let first = batch.watch_batch.unwrap();
    assert_eq!(batch.kind, JobKind::Scan);
    assert_eq!(batch.trigger, JobTrigger::Watch);
    assert_eq!(first.file_count, 1);
    sleep(Duration::from_millis(1500)).await;
    fs::remove_file(former)?;
    let final_change = until("same watch batch to record the removal", || async {
        let job = console.job(&batch.id).await?;
        ensure!(
            job.status == JobStatus::WaitingForWrites,
            "batch started before the second write: {job:?}"
        );
        Ok(job.watch_batch.filter(|updated| updated.file_count == 2))
    })
    .await?;
    assert_eq!(final_change.first_event_at, first.first_event_at);
    assert!(final_change.last_event_at > first.last_event_at);
    assert!(console.items(&batch, &[]).await?.is_empty());
    assert!(console.files(&[("q", "Inbox/Added.wav")]).await?.is_empty());
    assert_eq!(console.file("Inbox/Former.wav").await?.id, removed_id);

    // The first event was observed over 1.5 s ago, so this interval extends
    // beyond a fixed 4 s window without approaching the restarted deadline.
    let earliest = Instant::now() + Duration::from_millis(2800);
    while Instant::now() < earliest {
        let state = console.job(&batch.id).await?;
        assert_eq!(state.status, JobStatus::WaitingForWrites, "{state:?}");
        sleep(Duration::from_millis(100)).await;
    }
    let finished = console.finished(&batch, JobStatus::Completed).await?;
    assert_eq!(finished.watch_batch, Some(final_change));
    let rows = console.items(&batch, &[]).await?;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row.file_id.as_deref() == Some(&removed_id)
                && row.result.observation == Some(InventoryChange::Removed))
    );
    assert!(
        console
            .files(&[("q", "Inbox/Former.wav")])
            .await?
            .is_empty()
    );
    assert_eq!(
        console.file("Inbox/Added.wav").await?.availability,
        FileAvailability::Available
    );
    let jobs: Vec<Job> = console.get("/api/jobs").await?;
    assert_eq!(
        jobs.iter()
            .filter(|job| job.trigger == JobTrigger::Watch)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn restarts_after_a_filesystem_move_with_a_rejected_sql_result() -> Result<()> {
    let library = Library::new()?;
    let input_path = "Inbox/Original.wav";
    let output_path = "Inbox/Track Artist - Renamed.wav";
    let source = library.wav(input_path, Some("Renamed"))?;
    let bytes = fs::read(&source)?;
    let log = tempfile::NamedTempFile::new()?;
    let _trace = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen()?)
            .finish(),
    );
    let before = Builder::new_current_thread().enable_all().build()?;
    let (job, original) = before.block_on(async {
        let console = library.start().await?;
        console.scan("").await?;
        let original = console.file(input_path).await?;
        let mut sql = SqliteConnection::connect(&library.database).await?;
        sqlx::query(
            "CREATE TRIGGER fail_move BEFORE INSERT ON job_items
             WHEN NEW.actual_path = 'Inbox/Track Artist - Renamed.wav'
             BEGIN SELECT RAISE(ABORT, 'injected move result failure'); END",
        )
        .execute(&mut sql)
        .await?;
        let job = console
            .submit(in_place_archive(
                "",
                Some(json!({"mode":"files","ids":[original.id]})),
            ))
            .await?;
        until(
            "worker to hit the injected result write failure",
            || async {
                let stats: JobStatistics =
                    console.get(&format!("/api/jobs/{}/stats", job.id)).await?;
                let explained = stats.work_waiting.iter().any(|wait| {
                    wait.reason == WorkWaitReason::Reconciling
                        && wait.paths.iter().any(|sample| {
                            sample.path == input_path
                                && sample.diagnostic.as_ref().is_some_and(|cause| {
                                    cause.stage == FileErrorStage::Verify
                                        && cause.message.contains("injected move result failure")
                                })
                        })
                });
                let logged =
                    fs::read_to_string(log.path())?.contains("injected move result failure");
                Ok((explained && logged).then_some(()))
            },
        )
        .await?;
        assert!(!source.exists());
        assert_eq!(fs::read(library.root.join(output_path))?, bytes);
        assert_eq!(console.file(input_path).await?.id, original.id);
        assert!(console.files(&[("q", output_path)]).await?.is_empty());
        assert!(console.items(&job, &[]).await?.is_empty());
        assert_eq!(console.job(&job.id).await?.updated, 0);
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_intents WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(&mut sql)
            .await?;
        assert_eq!(intents, 1);
        Ok::<_, anyhow::Error>((job, original))
    })?;
    drop(before);

    let after = Builder::new_current_thread().enable_all().build()?;
    after.block_on(async {
        let mut sql = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DROP TRIGGER fail_move")
            .execute(&mut sql)
            .await?;
        let console = library.start().await?;
        let repaired = console.finished(&job, JobStatus::Completed).await?;
        assert_eq!((repaired.updated, repaired.failed), (1, 0));
        assert!(repaired.failure.is_none());
        let stats: JobStatistics = console.get(&format!("/api/jobs/{}/stats", job.id)).await?;
        assert!(stats.work_waiting.is_empty());
        let rows = console.items(&job, &[]).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_id.as_deref(), Some(original.id.as_str()));
        assert_eq!(rows[0].result.path, input_path);
        assert_eq!(rows[0].result.actual_path, output_path);
        assert!(!source.exists());
        assert_eq!(console.file(output_path).await?.id, original.id);
        assert_eq!(fs::read(library.root.join(output_path))?, bytes);
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_intents WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(&mut sql)
            .await?;
        assert_eq!(intents, 0);
        Ok(())
    })
}
