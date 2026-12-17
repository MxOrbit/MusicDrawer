use std::{fs, path::Path, time::Duration};

use anyhow::{Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{Tag, TagType},
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::{
    application::Application,
    domain::{
        inventory::{JobFile, JobOutcome, JobOutcomeCount},
        jobs::{ItemStatus, Job, JobItem, JobStatus},
        stats::{JobStatistics, WorkWaitReason},
    },
    http::router,
    infrastructure::{
        filesystem,
        providers::Providers,
        storage::{JobPreferences, Store},
    },
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn write_wav(path: &Path, title: Option<&str>) -> Result<()> {
    // Mono PCM, eight silent samples. A real RIFF file keeps this test independent of ffmpeg.
    let mut data = b"RIFF".to_vec();
    data.extend_from_slice(&52u32.to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    for value in [1u16, 1] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for value in [8000u32, 16000] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for value in [2u16, 16] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(b"data");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&[0; 16]);
    fs::write(path, data)?;
    if let Some(title) = title {
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title(title.into());
        tag.set_artist("Artist".into());
        tag.save_to_path(path, WriteOptions::default())?;
    }
    Ok(())
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> Result<(StatusCode, Value)> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn finish(app: &Router, id: &str) -> Result<Job> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, value) =
                request(app, "GET", &format!("/api/jobs/{id}"), Value::Null).await?;
            ensure!(status == StatusCode::OK, "job unavailable: {value}");
            let job: Job = serde_json::from_value(value)?;
            if job.run_status.state.is_terminal() {
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await?
}

async fn submit(app: &Router, kind: &str) -> Result<Job> {
    submit_job(app, json!({"kind":kind, "directory":"Inbox"})).await
}

async fn submit_job(app: &Router, body: Value) -> Result<Job> {
    let (status, value) = request(app, "POST", "/api/jobs", body).await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "did not accept job: {value}"
    );
    let job: Job = serde_json::from_value(value)?;
    finish(app, &job.id).await
}

async fn library_ids(app: &Router, filter: Value) -> Result<Vec<String>> {
    let (status, value) = request(app, "POST", "/api/library/selection", filter).await?;
    ensure!(status == StatusCode::OK, "library selection: {value}");
    Ok(serde_json::from_value(value["ids"].clone())?)
}

async fn in_place_archive(app: &Router) -> Result<Job> {
    submit_job(
        app,
        json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"tracks":{"destination":null,"filename_template":"{artist} - {title}"}}
        }),
    )
    .await
}

#[tokio::test]
async fn archive_moves_loose_tracks_and_can_tag_only_its_missing_results() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let inbox = root.join("Inbox");
    // Archive inside the source tree to exercise rediscovery on reruns.
    let destination = inbox.join("Library");
    fs::create_dir_all(destination.join("Artist"))?;
    write_wav(&inbox.join("loose.wav"), Some("Loose"))?;
    fs::write(inbox.join("loose.lrc"), b"[00:01.00]Loose")?;
    write_wav(&inbox.join("unknown.wav"), None)?;
    write_wav(&inbox.join("occupied.wav"), Some("Occupied"))?;
    write_wav(&destination.join("Artist/occupied.wav"), Some("Original"))?;
    let occupied = fs::read(destination.join("Artist/occupied.wav"))?;
    write_wav(&inbox.join("album.wav"), None)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_album("An Album".into());
    tag.set_artist("Album Artist".into());
    tag.set_title("Track One".into());
    tag.save_to_path(inbox.join("album.wav"), WriteOptions::default())?;
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        ),
        root.join("web"),
    );
    let body = json!({"kind":"archive_music", "directory":"Inbox",
        "archive_music":{"mode":"full","tracks":{"destination":"Inbox/Library"}}});
    let job = submit_job(&app, body.clone()).await?;
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    assert_eq!(
        (
            job.updated,
            job.unchanged,
            job.skipped,
            job.missing_tags,
            job.failed
        ),
        (2, 1, 2, 1, 0)
    );
    assert!(!inbox.join("loose.wav").exists());
    assert!(!inbox.join("loose.lrc").exists());
    assert!(destination.join("Artist/loose.wav").is_file());
    assert_eq!(
        fs::read(destination.join("Artist/loose.lrc"))?,
        b"[00:01.00]Loose"
    );
    assert_eq!(fs::read(destination.join("Artist/occupied.wav"))?, occupied);
    let (_, items) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/items", job.id),
        Value::Null,
    )
    .await?;
    let items: Vec<JobFile> = serde_json::from_value(items)?;
    let row = |path| {
        &items
            .iter()
            .find(|item| item.result.path == path)
            .unwrap()
            .result
    };
    assert_eq!(
        row("Inbox/loose.wav").actual_path,
        "Inbox/Library/Artist/loose.wav"
    );
    assert_eq!(
        row("Inbox/album.wav").reason.as_deref(),
        Some("album_track_excluded")
    );
    assert_eq!(
        row("Inbox/occupied.wav").actual_path,
        "Inbox/Library/Artist/occupied (2).wav"
    );
    assert!(
        row("Inbox/occupied.wav")
            .other_reasons
            .contains(&"album_collision_kept".into())
    );
    assert_eq!(row("Inbox/unknown.wav").missing, ["artist"]);
    let (status, counts) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/reason-counts", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        counts,
        json!({"album_track_excluded":1,"album_collision_kept":1,"missing_tags":1})
    );
    let rerun = submit_job(&app, body).await?;
    assert_eq!(
        (rerun.updated, rerun.unchanged, rerun.skipped, rerun.failed),
        (0, 3, 2, 0)
    );

    let missing = json!({"mode":"missing_tags","job_id":job.id});
    let follow_up = submit_job(&app, json!({"kind":"tag", "selection":missing})).await?;
    assert_eq!((follow_up.skipped, follow_up.failed), (1, 0));
    let (_, rows) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/items", follow_up.id),
        Value::Null,
    )
    .await?;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["result"]["path"], "Inbox/unknown.wav");

    write_wav(&root.join("outside.wav"), Some("Outside"))?;
    submit_job(&app, json!({"kind":"scan"})).await?;
    let album_ids = library_ids(&app, json!({"q":"Inbox/album.wav"})).await?;
    assert_eq!(album_ids.len(), 1);
    let outside_ids = library_ids(&app, json!({"q":"outside.wav"})).await?;
    assert_eq!(outside_ids.len(), 1);
    // A shared lyric stays with its unselected owner and travels as an independent copy.
    fs::write(inbox.join("album.mp3"), b"unselected sibling")?;
    fs::write(inbox.join("album.lrc"), b"shared lyrics")?;
    let explicit = json!({"kind":"archive_music", "directory":"Inbox",
        "selection":{"mode":"files","ids":album_ids},
        "archive_music":{"mode":"full", "include_target_extras":true,
            "tracks":{"destination":"Inbox/Library","directory_template":"{artist}/{album}",
                "filename_template":"{title}", "include_album_tracks":true}}});
    let selected = submit_job(&app, explicit).await?;
    let options = selected.archive_music.as_ref().unwrap();
    assert_eq!(
        options.mode,
        musicdrawer::domain::organization::ArchiveMode::Scan
    );
    assert!(!options.include_target_extras);
    assert_eq!(
        (
            selected.updated,
            selected.unchanged,
            selected.skipped,
            selected.failed
        ),
        (1, 0, 0, 0)
    );
    assert!(
        destination
            .join("Album Artist/An Album/Track One.wav")
            .is_file()
    );
    assert_eq!(fs::read(inbox.join("album.lrc"))?, b"shared lyrics");
    assert_eq!(
        fs::read(destination.join("Album Artist/An Album/Track One.lrc"))?,
        b"shared lyrics"
    );
    let (_, rows) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/items", selected.id),
        Value::Null,
    )
    .await?;
    assert_eq!(rows[0]["current"]["media"]["title"], "Track One");
    assert_eq!(
        rows[0]["current"]["media"]["lyrics_bytes"],
        b"shared lyrics".len()
    );
    for body in [
        json!({"kind":"archive_music","archive_music":{"tracks":{"destination":"not-present"}}}),
        json!({"kind":"archive_music","archive_music":{"tracks":{"destination":"../"}}}),
        json!({"kind":"archive_music","archive_music":{"tracks":{"destination":"","directory_template":"{bad}"}}}),
        json!({"kind":"archive_music","archive_music":{"tracks":{"destination":""}},"selection":missing}),
        json!({"kind":"archive_music","archive_music":{"tracks":{}},"unexpected_option":{}}),
    ] {
        assert_eq!(
            request(&app, "POST", "/api/jobs", body).await?.0,
            StatusCode::BAD_REQUEST
        );
    }
    let (status, error) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({
            "kind":"archive_music","directory":"Inbox","archive_music":{"tracks":{"destination":""}},
            "selection":{"mode":"files","ids":outside_ids}
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "selection_changed");
    Ok(())
}

#[tokio::test]
async fn rename_from_existing_tags_and_scan_without_manual_intervention() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let inbox = root.join("Inbox");
    fs::create_dir(&inbox)?;
    write_wav(&inbox.join("01.wav"), Some("First"))?;
    fs::write(inbox.join("01.lrc"), b"paired lyrics")?;
    fs::write(
        inbox.join("sheet.cue"),
        b"FILE \"01.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
    )?;
    let original_identity = filesystem::identity(&root, "Inbox/01.wav")?;
    write_wav(&inbox.join("02.wav"), None)?;
    fs::write(inbox.join("03.mp3"), b"broken")?;
    write_wav(&inbox.join("04.wav"), Some("First"))?;
    write_wav(&root.join("Other.wav"), None)?;
    std::os::unix::fs::symlink("01.wav", inbox.join("linked.wav"))?;

    let store = Store::connect("sqlite::memory:").await?;
    let app = router(
        Application::start(root.clone(), store, Providers::new()?),
        root.join("web"),
    );
    let (status, _) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"archive_music","directory":"..","archive_music":{"tracks":{}}}),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let rename = in_place_archive(&app).await?;
    assert_eq!(rename.run_status.result, Some(RunResult::PartiallyFailed));
    let event = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/jobs/{}/events", rename.id))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(event.headers()["content-type"], "text/event-stream");
    let stream = to_bytes(event.into_body(), 64 * 1024).await?;
    let frame = std::str::from_utf8(&stream)?;
    assert!(frame.lines().any(|line| line == "event: job"));
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("job snapshot");
    assert_eq!(serde_json::from_str::<Job>(data)?, rename);
    assert_eq!(
        (
            rename.updated,
            rename.skipped,
            rename.failed,
            rename.missing_tags
        ),
        (2, 1, 1, 1)
    );
    let items = format!("/api/jobs/{}/items", rename.id);
    let (_, value) = request(&app, "GET", &items, Value::Null).await?;
    let rows: Vec<JobFile> = serde_json::from_value(value)?;
    let path_for = |original| {
        rows.iter()
            .find(|row| row.result.path == original)
            .unwrap()
            .result
            .actual_path
            .as_str()
    };
    let paired = path_for("Inbox/01.wav");
    let other = path_for("Inbox/04.wav");
    let mut paths = [paired, other];
    paths.sort_unstable();
    assert_eq!(
        paths,
        ["Inbox/Artist - First (2).wav", "Inbox/Artist - First.wav"]
    );
    assert_eq!(filesystem::identity(&root, paired)?, original_identity);
    assert_eq!(
        fs::read(root.join(paired).with_extension("lrc"))?,
        b"paired lyrics"
    );
    let right_name = Path::new(paired).file_name().unwrap().to_str().unwrap();
    assert!(
        fs::read_to_string(inbox.join("sheet.cue"))?
            .contains(&format!("FILE \"{right_name}\" WAVE"))
    );
    assert!(!inbox.join("01.wav").exists());
    assert!(!inbox.join("04.wav").exists());
    let path = format!("/api/jobs/{}/items?reason=missing_tags", rename.id);
    let (_, value) = request(&app, "GET", &path, Value::Null).await?;
    let rows: Vec<JobFile> = serde_json::from_value(value)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.actual_path, "Inbox/02.wav");
    assert!(rows[0].result.missing.contains(&"title".into()));
    let scan = submit(&app, "scan").await?;
    assert_eq!(scan.run_status.result, Some(RunResult::PartiallyFailed));
    assert_eq!((scan.unchanged, scan.failed), (3, 1));
    let retry = in_place_archive(&app).await?;
    assert_eq!(
        (retry.updated, retry.unchanged, retry.skipped, retry.failed),
        (0, 2, 1, 1)
    );
    Ok(())
}

#[tokio::test]
async fn archive_replays_a_published_audio_and_lyric_pair_after_result_rollback() -> Result<()> {
    for in_place in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let url = format!("sqlite://{}", root.join("jobs.db").display());
        fs::create_dir(root.join("Inbox"))?;
        fs::create_dir(root.join("Archive"))?;
        let original = "Inbox/loose.wav";
        write_wav(&root.join(original), Some("Loose"))?;
        let original_id = filesystem::identity(&root, original)?;
        fs::write(root.join("Inbox/loose.LRC"), b"[00:01.00]Recovered")?;
        let (target, lyric, rule) = if in_place {
            (
                "Inbox/Artist - Loose.wav",
                "Inbox/Artist - Loose.lrc",
                json!({"destination":null,"filename_template":"{artist} - {title}"}),
            )
        } else {
            (
                "Archive/Artist/loose.wav",
                "Archive/Artist/loose.lrc",
                json!({"destination":"Archive"}),
            )
        };
        let job = tokio::task::spawn_blocking({
            let root = root.clone();
            let url = url.clone();
            move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        let store = Store::connect(&url).await?;
                        let database = sqlx::SqlitePool::connect(&url).await?;
                        sqlx::query(
                            "CREATE TRIGGER fail_batch_ack BEFORE INSERT ON job_items
                             WHEN NEW.path = 'Inbox/loose.wav'
                             BEGIN SELECT RAISE(ABORT, 'injected batch result failure'); END",
                        )
                        .execute(&database)
                        .await?;
                        let app = router(
                            Application::start(root.clone(), store.clone(), Providers::new()?),
                            root.join("web"),
                        );
                        let (status, accepted) = request(
                            &app,
                            "POST",
                            "/api/jobs",
                            json!({
                                "kind":"archive_music", "directory":"Inbox",
                                "archive_music":{"tracks":rule}
                            }),
                        )
                        .await?;
                        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
                        let job: Job = serde_json::from_value(accepted)?;
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                let (status, stats) = request(
                                    &app,
                                    "GET",
                                    &format!("/api/jobs/{}/stats", job.id),
                                    Value::Null,
                                )
                                .await?;
                                assert_eq!(status, StatusCode::OK, "{stats}");
                                let stats: JobStatistics = serde_json::from_value(stats)?;
                                if stats.work_waiting.iter().any(|wait| {
                                    wait.reason == WorkWaitReason::Reconciling
                                        && wait.paths.iter().any(|path| {
                                            path.path == original
                                                && path.diagnostic.as_ref().is_some_and(|error| {
                                                    error
                                                        .message
                                                        .contains("injected batch result failure")
                                                })
                                        })
                                }) {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            anyhow::Ok(())
                        })
                        .await??;
                        assert!(root.join(target).is_file());
                        assert!(root.join(lyric).is_file());
                        assert!(store.file_intent(&job.id, original).await?.is_some());
                        assert!(!root.join(original).exists());
                        assert_eq!(store.snapshot(&job.id).await?.unwrap().updated, 0);
                        anyhow::Ok(job)
                    })
            }
        })
        .await??;
        let store = Store::connect(&url).await?;
        let database = sqlx::SqlitePool::connect(&url).await?;
        sqlx::query("DROP TRIGGER fail_batch_ack")
            .execute(&database)
            .await?;
        let wrong_mount = Job {
            id: "different-mount".into(),
            status: JobStatus::Running,
            ..job.clone()
        };
        store
            .create_scoped_with_preferences(&wrong_mount, "former-root", JobPreferences::default())
            .await?;
        let app = router(
            Application::start(root.clone(), store.clone(), Providers::new()?),
            root.join("web"),
        );
        let completed = finish(&app, &job.id).await?;
        assert_eq!(completed.run_status.result, Some(RunResult::Succeeded));
        assert_eq!(
            (
                completed.updated,
                completed.unchanged,
                completed.skipped,
                completed.failed
            ),
            (1, 0, 0, 0)
        );
        assert_eq!(filesystem::identity(&root, target)?, original_id);
        assert_eq!(fs::read(root.join(lyric))?, b"[00:01.00]Recovered");
        assert!(!root.join("Inbox/loose.LRC").exists());
        assert_eq!(store.next_intent(&job.id, None).await?, None);
        let refused = finish(&app, &wrong_mount.id).await?;
        assert_eq!(refused.run_status.result, Some(RunResult::Failed));
        assert_eq!(refused.reason.as_deref(), Some("music_root_changed"));
        assert_eq!(refused.updated, 0);
    }
    Ok(())
}

#[tokio::test]
async fn metadata_jobs_use_exact_result_scopes_without_walking_other_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let inbox = root.join("Inbox");
    fs::create_dir(&inbox)?;
    write_wav(&inbox.join("unknown.wav"), None)?;
    fs::write(inbox.join("broken.mp3"), b"corrupt media")?;
    write_wav(&root.join("outside.wav"), None)?;
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        ),
        root.join("web"),
    );
    let source = in_place_archive(&app).await?;
    assert_eq!((source.missing_tags, source.failed), (1, 1));
    submit_job(&app, json!({"kind":"scan"})).await?;
    let outside_ids = library_ids(&app, json!({"q":"outside.wav"})).await?;
    assert_eq!(outside_ids.len(), 1);
    let from_results = json!({"mode":"missing_tags", "job_id":source.id});
    for body in [
        json!({"kind":"scan", "selection":from_results}),
        json!({"kind":"tag", "selection":{"mode":"missing_tags", "job_id":"nonexistent"}}),
    ] {
        let (status, _) = request(&app, "POST", "/api/jobs", body).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, error) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag", "directory":"Inbox/.."}),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "directory_unavailable");
    let (status, error) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({
            "kind":"tag", "directory":"Inbox", "selection":{"mode":"files", "ids":outside_ids}
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "selection_changed");
    let (status, accepted) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag", "selection":from_results}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        accepted["tagging"],
        serde_json::to_value(musicdrawer::domain::tagging::TaggingOptions::default())?
    );
    let job = finish(&app, accepted["id"].as_str().unwrap()).await?;
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    assert_eq!((job.updated, job.skipped, job.failed), (0, 1, 0));
    let (_, rows) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/items", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["result"]["path"], "Inbox/unknown.wav");
    assert_eq!(rows[0]["result"]["reason"], "insufficient_evidence");

    let input = library_ids(&app, json!({"directory":"Inbox","q":"unknown.wav"})).await?;
    assert_eq!(input.len(), 1);
    let (status, accepted) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({
            "kind":"tag", "directory":"Inbox", "selection":{"mode":"files","ids":input}
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job = finish(&app, accepted["id"].as_str().unwrap()).await?;
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    assert_eq!((job.updated, job.skipped, job.failed), (0, 1, 0));
    Ok(())
}

#[tokio::test]
async fn job_item_search_applies_before_paging_and_combines_with_outcome() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = router(
        Application::start(root.clone(), store.clone(), Providers::new()?),
        root.join("web"),
    );
    let job = in_place_archive(&app).await?;
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    for (path, status, reason) in [
        ("Inbox/a.wav", ItemStatus::Skipped, Some("missing_tags")),
        ("Inbox/b Narrow 50%_ Night.wav", ItemStatus::Unchanged, None),
        (
            "Inbox/c Narrow 50%_ Day.wav",
            ItemStatus::Skipped,
            Some("missing_tags"),
        ),
        ("Inbox/d.wav", ItemStatus::Failed, Some("read_failed")),
    ] {
        store
            .put_item(
                &job.id,
                &JobItem {
                    path: path.into(),
                    actual_path: path.into(),
                    status,
                    reason: reason.map(str::to_owned),
                    missing: Vec::new(),
                    updated_fields: Vec::new(),
                    links: Vec::new(),
                    media: None,
                    details: None,
                },
            )
            .await?;
    }
    let items_path = format!("/api/jobs/{}/items", job.id);

    let (status, value) = request(
        &app,
        "GET",
        &format!("{items_path}?q=%20NARROW%2050%25_%20&include_unchanged=true&limit=1&offset=1"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let items: Vec<JobFile> = serde_json::from_value(value)?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].result.path, "Inbox/c Narrow 50%_ Day.wav");

    let (status, value) = request(
        &app,
        "GET",
        &format!("{items_path}?q=Narrow&reason=missing_tags"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let items: Vec<JobFile> = serde_json::from_value(value)?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].result.path, "Inbox/c Narrow 50%_ Day.wav");

    let (status, value) = request(
        &app,
        "GET",
        &format!("{items_path}?q=Narrow&outcomes=missing_tags,unchanged"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let items: Vec<JobFile> = serde_json::from_value(value)?;
    assert_eq!(
        items
            .iter()
            .map(|row| row.result.outcome)
            .collect::<Vec<_>>(),
        [JobOutcome::Unchanged, JobOutcome::MissingTags]
    );
    assert_eq!(
        request(&app, "GET", &format!("{items_path}?outcomes="), Value::Null).await?,
        (StatusCode::OK, json!([])),
    );
    let (status, counts) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/outcomes", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let counts: Vec<JobOutcomeCount> = serde_json::from_value(counts)?;
    assert!(counts.contains(&JobOutcomeCount {
        outcome: JobOutcome::MissingTags,
        count: 2
    }));
    assert!(counts.contains(&JobOutcomeCount {
        outcome: JobOutcome::Failed,
        count: 1
    }));
    Ok(())
}

#[tokio::test]
async fn remembers_tagging_preferences_only_on_accepted_job_submission() -> Result<()> {
    const PREFERENCES: &str = "/api/tagging/preferences";
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("music");
    fs::create_dir(&root)?;
    let root = root.canonicalize()?;
    write_wav(&root.join("track.wav"), Some("Track"))?;
    let url = format!("sqlite://{}", temp.path().join("jobs.db").display());
    let endpoint = "http://127.0.0.1:1";
    let providers =
        Providers::with_endpoints(endpoint, endpoint, endpoint)?.with_netease(endpoint)?;
    let app = router(
        Application::start(root.clone(), Store::connect(&url).await?, providers.clone()),
        root.join("web"),
    );
    let read_preferences = |app: &Router| {
        let app = app.clone();
        async move { request(&app, "GET", PREFERENCES, Value::Null).await }
    };
    let defaults = (StatusCode::OK, json!({"catalogs":null}));
    assert_eq!(read_preferences(&app).await?, defaults);

    let ordered = json!(["netease", "musicbrainz"]);
    let (status, job) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag", "remember_sources":true, "remember_match_mode":true,
            "tagging":{"catalogs":ordered,"fields":["title"],"match_mode":"relaxed"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let remembered = (
        StatusCode::OK,
        json!({"catalogs":ordered,"match_mode":"relaxed"}),
    );
    assert_eq!(job["tagging"]["match_mode"], "relaxed");
    assert_eq!(read_preferences(&app).await?, remembered);
    let job: Job = serde_json::from_value(job)?;
    assert_eq!(finish(&app, &job.id).await?.unchanged, 1);

    for (body, expected) in [
        (
            json!({"kind":"scan", "remember_sources":false}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"kind":"tag", "remember_sources":false, "remember_match_mode":false,
                "selection":{"mode":"files", "ids":[uuid::Uuid::nil().to_string()]}}),
            StatusCode::CONFLICT,
        ),
    ] {
        assert_eq!(request(&app, "POST", "/api/jobs", body).await?.0, expected);
        assert_eq!(read_preferences(&app).await?, remembered);
    }
    let temporary = submit_job(
        &app,
        json!({"kind":"tag", "tagging":{"catalogs":["musicbrainz"], "fields":["title"]}}),
    )
    .await?;
    assert_eq!(json!(temporary.tagging.match_mode), "strict");
    assert_eq!(read_preferences(&app).await?, remembered);

    let reopened = router(
        Application::start(root.clone(), Store::connect(&url).await?, providers),
        root.join("web"),
    );
    assert_eq!(read_preferences(&reopened).await?, remembered);

    submit_job(&reopened, json!({"kind":"scan"})).await?;
    assert_eq!(read_preferences(&reopened).await?, remembered);
    let ids = library_ids(&reopened, json!({})).await?;
    assert_eq!(ids.len(), 1);
    let selected = submit_job(
        &reopened,
        json!({"kind":"tag", "remember_sources":false, "remember_match_mode":null,
            "selection":{"mode":"files","ids":ids},
            "tagging":{"catalogs":ordered, "fields":["title"], "match_mode":"strict"}}),
    )
    .await?;
    assert_eq!(selected.unchanged, 1);
    assert_eq!(json!(selected.tagging.catalogs), ordered);
    assert_eq!(json!(selected.tagging.match_mode), "strict");
    assert_eq!(
        read_preferences(&app).await?,
        (
            StatusCode::OK,
            json!({"catalogs":null, "match_mode":"relaxed"})
        )
    );
    submit_job(
        &reopened,
        json!({"kind":"tag", "remember_match_mode":false,
            "tagging":{"catalogs":["musicbrainz"], "fields":["title"]}}),
    )
    .await?;
    assert_eq!(read_preferences(&app).await?, defaults);
    Ok(())
}

#[path = "batch/archive_preferences.rs"]
mod archive_preferences;

#[path = "batch/cooldown.rs"]
mod cooldown;

#[path = "batch/id3v1_year.rs"]
mod id3v1_year;

#[path = "batch/tag_lookup.rs"]
mod tag_lookup;
