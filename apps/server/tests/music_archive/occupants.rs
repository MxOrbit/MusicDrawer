use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt,
};

use anyhow::Result;
use axum::{
    body::to_bytes,
    http::{Method, StatusCode},
};
use musicdrawer::domain::{
    jobs::{ItemStatus, Job, JobStatus},
    sources::{Source, Trigger},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};

use super::{
    archive,
    fixture::{Console, until},
    library,
    media::Song,
    moved, result,
};

fn database(destination: Option<&str>) -> Value {
    archive(
        "Inbox",
        json!({"mode":"database","tracks":{
            "destination":destination,"directory_template":"","filename_template":"{title}"
        }}),
    )
}

pub(super) fn archive_step(id: &str, mode: &str, options: Value) -> Value {
    json!({"id":id,"mode":mode,"task":{
        "kind":"inline","config":{"kind":"archive_music","archive_music":options}
    }})
}

pub(super) fn archive_plan(id: &str, steps: Vec<Value>) -> Value {
    json!({"id":id,"name":id,"steps":steps,"triggers":[{
        "id":"timer","schedule":{
            "kind":"interval","timezone":"UTC","minutes":60,"anchor_ms":4102444800000_i64
        }
    }]})
}

pub(super) async fn run_archive_plan(app: &Console, source: &Source, plan: &str) -> Result<Job> {
    app.post(
        &format!(
            "/api/sources/{}/plans/{plan}/triggers/timer/run?revision={}",
            source.id, source.revision
        ),
        Value::Null,
        StatusCode::ACCEPTED,
    )
    .await
}

#[tokio::test]
async fn a_verified_publication_can_number_the_next_move_in_the_same_job() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let ready = Song::loose("Song").write(&lib, "Inbox/a.wav")?;
    let waiting = Song {
        artist: Some("Another Singer"),
        ..Song::loose("Song")
    }
    .write(&lib, "Inbox/b.wav")?;
    fs::write(lib.root.join("Inbox/a.lrc"), "[00:01.00]First")?;
    fs::write(lib.root.join("Inbox/b.lrc"), "[00:01.00]Second")?;
    app.scan("Inbox").await?;
    let lock = File::open(lib.root.join("Inbox/b.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app.submit(database(Some("Singles"))).await?;
    until("first move published and second input waiting", || async {
        let stats = app.stats(&job).await?;
        Ok((stats.totals.updated == 1 && stats.file_waiting.count == 1).then_some(()))
    })
    .await?;
    flock(&lock, FlockOperation::Unlock)?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(moved(&rows, "Inbox/a.wav")?, "Singles/Song.wav");
    assert_eq!(moved(&rows, "Inbox/b.wav")?, "Singles/Song (2).wav");
    ready.check(&lib, "Singles/Song.wav")?;
    waiting.check(&lib, "Singles/Song (2).wav")?;
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/Song.lrc"))?,
        "[00:01.00]First"
    );
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/Song (2).lrc"))?,
        "[00:01.00]Second"
    );
    Ok(())
}

#[test]
fn resume_after_restart_recognizes_a_frozen_in_place_occupant() -> Result<()> {
    let lib = library()?;
    let known = Song::loose("Song").write(&lib, "Inbox/Song.wav")?;
    let waiting = Song {
        artist: Some("Another Singer"),
        ..Song::loose("Song")
    }
    .write(&lib, "Inbox/b.wav")?;
    let lock = File::open(lib.root.join("Inbox/b.wav"))?;
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let job = runtime()?.block_on(async {
        let app = lib.start().await?;
        app.scan("Inbox").await?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let job = app.submit(database(None)).await?;
        until(
            "in-place input completed and second input waiting",
            || async {
                let stats = app.stats(&job).await?;
                Ok((stats.totals.unchanged == 1 && stats.file_waiting.count == 1).then_some(()))
            },
        )
        .await?;
        app.cancel(&job).await?;
        app.finished(&job, JobStatus::Cancelled).await?;
        Ok::<_, anyhow::Error>(job)
    })?;
    flock(&lock, FlockOperation::Unlock)?;
    runtime()?.block_on(async {
        let app = lib.start().await?;
        let _: Job = app
            .post(
                &format!("/api/jobs/{}/resume", job.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let job = app.finished(&job, JobStatus::Completed).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(
            result(&rows, "Inbox/Song.wav")?.result.status,
            ItemStatus::Unchanged
        );
        assert_eq!(moved(&rows, "Inbox/b.wav")?, "Inbox/Song (2).wav");
        known.check(&lib, "Inbox/Song.wav")?;
        waiting.check(&lib, "Inbox/Song (2).wav")?;
        Ok(())
    })
}

#[tokio::test]
async fn database_move_rejects_foreign_stem_occupants_and_orphan_lyrics() -> Result<()> {
    for occupied in ["sOnG.flac", "SONG.lrc", "Song.zh.srt"] {
        let lib = library()?;
        let app = lib.start().await?;
        let input = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
        fs::write(lib.root.join("Inbox/raw.lrc"), "[00:01.00]Source")?;
        let target = lib.root.join("Singles").join(occupied);
        fs::write(&target, b"foreign entry")?;
        app.scan("Inbox").await?;
        let done = app
            .run_with_status(database(Some("Singles")), JobStatus::Failed)
            .await?;
        let rows = app.by_reason(&done, "archive_unknown_target").await?;
        assert_eq!(rows.len(), 1, "{occupied}: {:?}", app.rows(&done).await?);
        input.check(&lib, "Inbox/raw.wav")?;
        assert_eq!(fs::read(&target)?, b"foreign entry");
        assert!(!lib.root.join("Singles/Song (2).wav").exists());
    }
    Ok(())
}

#[tokio::test]
async fn a_foreign_numbered_stem_that_arrives_while_waiting_stays_unverified() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let ready = Song::loose("Song").write(&lib, "Inbox/a.wav")?;
    let waiting = Song::loose("Song").write(&lib, "Inbox/b.wav")?;
    app.scan("Inbox").await?;
    let lock = File::open(lib.root.join("Inbox/b.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app.submit(database(Some("Singles"))).await?;
    until("known base published and second input waiting", || async {
        let stats = app.stats(&job).await?;
        Ok((stats.totals.updated == 1 && stats.file_waiting.count == 1).then_some(()))
    })
    .await?;
    let foreign = lib.root.join("Singles/Song (2).lrc");
    fs::write(&foreign, b"foreign lyric")?;
    flock(&lock, FlockOperation::Unlock)?;
    let job = app.finished(&job, JobStatus::PartiallyFailed).await?;
    ready.check(&lib, "Singles/Song.wav")?;
    waiting.check(&lib, "Inbox/b.wav")?;
    assert_eq!(fs::read(&foreign)?, b"foreign lyric");
    assert!(!lib.root.join("Singles/Song (3).wav").exists());
    let rows = app.by_reason(&job, "archive_unknown_target").await?;
    assert_eq!(rows.len(), 1, "{:?}", app.rows(&job).await?);
    assert_eq!(rows[0].result.path, "Inbox/b.wav");
    Ok(())
}

#[tokio::test]
async fn only_rejected_names_count_and_case_only_in_place_is_allowed() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let in_place = Song::loose("Song").write(&lib, "Inbox/song.wav")?;
    fs::write(lib.root.join("Inbox/song.lrc"), "[00:01.00]Source")?;
    fs::write(lib.root.join("Inbox/Song (2).lrc"), b"unrelated")?;
    app.scan("Inbox").await?;
    let job = app.run(database(None)).await?;
    assert_eq!(job.unchanged, 1, "{:?}", app.rows(&job).await?);
    in_place.check(&lib, "Inbox/song.wav")?;

    let lib = library()?;
    let app = lib.start().await?;
    let input = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    fs::write(lib.root.join("Singles/Song (2).lrc"), b"unrelated")?;
    app.scan("Inbox").await?;
    let job = app.run(database(Some("Singles"))).await?;
    assert_eq!(job.updated, 1, "{:?}", app.rows(&job).await?);
    input.check(&lib, "Singles/Song.wav")?;
    assert_eq!(
        fs::read(lib.root.join("Singles/Song (2).lrc"))?,
        b"unrelated"
    );
    Ok(())
}

#[tokio::test]
async fn full_archive_resolves_the_source_and_target_spelling_before_freezing() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let source = lib.root.join("Inbox");
    let alias = lib.root.join("inbox");
    let same_directory = alias.is_dir();
    if !same_directory {
        fs::create_dir(&alias)?;
    }
    let original_dir = fs::metadata(&source)?.ino();
    let output_dir = fs::metadata(&alias)?.ino();
    assert_eq!(original_dir == output_dir, same_directory);
    let input = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    let lyric = source.join("raw.lrc");
    fs::write(&lyric, "[00:01.00]Same physical track")?;
    let lyric_inode = fs::metadata(&lyric)?.ino();
    let options = json!({"mode":"full","tracks":{
        "destination":"inbox","directory_template":"","filename_template":"{title}"
    }});
    let job = app.run(archive("Inbox", options)).await?;
    let expected = if same_directory { "Inbox" } else { "inbox" };
    assert_eq!(job.directory, "Inbox");
    let tracks = job.archive_music.as_ref().unwrap().tracks.as_ref().unwrap();
    assert_eq!(tracks.destination.as_deref(), Some(expected));
    let rows = app.rows(&job).await?;
    assert_eq!((job.updated, job.failed, rows.len()), (1, 0, 1), "{rows:?}");
    let output = format!("{expected}/Song.wav");
    assert_eq!(moved(&rows, "Inbox/raw.wav")?, output);
    input.check(&lib, &output)?;
    assert_eq!(fs::metadata(lib.root.join(expected))?.ino(), output_dir);
    assert_eq!(
        fs::metadata(lib.root.join(expected).join("Song.lrc"))?.ino(),
        lyric_inode
    );
    assert!(!source.join("raw.wav").exists());
    assert!(!lyric.exists());
    assert_eq!(fs::read_dir(&alias)?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn source_save_resolves_archive_directories_before_deciding_same_root_scope() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let same_directory = lib.root.join("inbox").is_dir();
    for (directory, alias) in [
        ("Inbox", "inbox"),
        ("Albums", "albums"),
        ("Singles", "singles"),
    ] {
        if !lib.root.join(alias).exists() {
            fs::create_dir(lib.root.join(alias))?;
        }
        assert_eq!(
            fs::metadata(lib.root.join(directory))?.ino()
                == fs::metadata(lib.root.join(alias))?.ino(),
            same_directory
        );
    }
    let actual = |alias, literal| if same_directory { literal } else { alias };
    let mut step = archive_step(
        "archive",
        "scan",
        json!({
            "albums":{"destination":"inbox","additional_directory":"albums","release_mode":"link"},
            "tracks":{"destination":"inbox"}
        }),
    );
    step["include_target_extras"] = json!(true);
    let config = json!({"directory":"Inbox","grace_seconds":0,
        "plans":[archive_plan("library", vec![step])]
    });
    let saved: Source = app
        .post("/api/sources", config.clone(), StatusCode::CREATED)
        .await?;
    let check = |job: &Job| {
        let origin = job.origin.as_ref().unwrap();
        assert_eq!(origin.trigger, Trigger::Manual);
        assert_eq!(origin.plan_id, "library");
        assert_eq!(origin.step_id.as_deref(), Some("archive"));
        let music = job.archive_music.as_ref().unwrap();
        let albums = music.albums.as_ref().unwrap();
        assert_eq!(
            albums.destination.as_deref(),
            Some(actual("inbox", "Inbox"))
        );
        assert_eq!(
            music.tracks.as_ref().unwrap().destination.as_deref(),
            Some(actual("inbox", "Inbox"))
        );
        assert_eq!(
            albums.additional_directory.as_deref(),
            Some(actual("albums", "Albums"))
        );
        assert_eq!(music.include_target_extras, !same_directory);
    };
    let first = run_archive_plan(&app, &saved, "library").await?;
    check(&first);
    app.finished(&first, JobStatus::Completed).await?;
    let mut edited = config;
    edited["grace_seconds"] = json!(1);
    let response = app
        .request(
            Method::PUT,
            &format!("/api/sources/{}", saved.id),
            json!({"revision":saved.revision,"config":edited}),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Source = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
    assert_eq!(updated.config.directory, "Inbox");
    let second = run_archive_plan(&app, &updated, "library").await?;
    check(&second);
    app.finished(&second, JobStatus::Completed).await?;
    Ok(())
}
