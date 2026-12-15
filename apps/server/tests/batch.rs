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
use musicdrawer::{
    application::Application,
    domain::{
        inventory::{JobFile, JobOutcome, JobOutcomeCount},
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, JobTrigger},
    },
    http::router,
    infrastructure::{audio, filesystem, providers::Providers, storage::Store},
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
            if job.status.is_terminal() {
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

async fn running_with_frozen_input(root: &Path, url: &str, job: &Job, path: &str) -> Result<Store> {
    let (key, ids) = tokio::task::spawn_blocking({
        let root = root.to_owned();
        let url = url.to_owned();
        let path = path.to_owned();
        move || {
            // Stop discovery's worker before inserting the job that simulates
            // an already-running task at the point of process loss.
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let store = Store::connect(&url).await?;
                    let app = router(
                        Application::start(root.clone(), store.clone(), Providers::new()?),
                        root.join("web"),
                    );
                    let scan = submit_job(&app, json!({"kind":"scan"})).await?;
                    let ids = library_ids(&app, json!({"q":path})).await?;
                    ensure!(ids.len() == 1, "expected a single frozen input for {path}");
                    let key = store
                        .root_key(&scan.id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("scan job missing a root scope"))?;
                    Ok::<_, anyhow::Error>((key, ids))
                })
        }
    })
    .await??;
    let store = Store::connect(url).await?;
    store.create_inventory_job(job, &key, &ids).await?;
    Ok(store)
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
    let body = json!({"kind":"archive_tracks", "directory":"Inbox", "archive":{"destination":"Inbox/Library"}});
    let job = submit_job(&app, body.clone()).await?;
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(
        (
            job.updated,
            job.unchanged,
            job.skipped,
            job.missing_tags,
            job.failed
        ),
        (1, 1, 3, 1, 0)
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
        row("Inbox/occupied.wav").reason.as_deref(),
        Some("destination_exists")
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
        json!({"album_track_excluded":1,"destination_exists":1,"missing_tags":1})
    );
    let rerun = submit_job(&app, body).await?;
    assert_eq!(
        (rerun.updated, rerun.unchanged, rerun.skipped, rerun.failed),
        (0, 2, 3, 0)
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
    let explicit = json!({"kind":"archive_tracks", "directory":"Inbox",
        "selection":{"mode":"files","ids":album_ids},
        "archive":{"destination":"Inbox/Library","directory_template":"{artist}/{album}",
            "filename_template":"{title}", "include_album_tracks":true}});
    let selected = submit_job(&app, explicit).await?;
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
        json!({"kind":"archive_tracks"}),
        json!({"kind":"archive_tracks","archive":{"destination":"not-present"}}),
        json!({"kind":"archive_tracks","archive":{"destination":"../"}}),
        json!({"kind":"archive_tracks","archive":{"destination":"","directory_template":"{bad}"}}),
        json!({"kind":"archive_tracks","archive":{"destination":""},"selection":missing}),
        json!({"kind":"tag","archive":{"destination":""}}),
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
            "kind":"archive_tracks","directory":"Inbox","archive":{"destination":""},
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
        json!({"kind":"rename","directory":".."}),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let rename = submit(&app, "rename").await?;
    assert_eq!(rename.status, JobStatus::Completed);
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
        (1, 2, 1, 1)
    );
    assert!(inbox.join("Artist - First.wav").is_file());
    assert_eq!(
        fs::read(inbox.join("Artist - First.lrc"))?,
        b"paired lyrics"
    );
    assert!(!inbox.join("01.wav").exists());
    let path = format!("/api/jobs/{}/items?reason=missing_tags", rename.id);
    let (_, value) = request(&app, "GET", &path, Value::Null).await?;
    let rows: Vec<JobFile> = serde_json::from_value(value)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.actual_path, "Inbox/02.wav");
    assert!(rows[0].result.missing.contains(&"title".into()));
    let scan = submit(&app, "scan").await?;
    assert_eq!(scan.status, JobStatus::Completed);
    assert_eq!((scan.unchanged, scan.failed), (3, 1));
    let retry = submit(&app, "rename").await?;
    assert_eq!(
        (retry.updated, retry.unchanged, retry.skipped, retry.failed),
        (0, 1, 2, 1)
    );
    Ok(())
}

#[tokio::test]
async fn worker_recovers_submitted_jobs_after_reopening_the_database() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let url = format!("sqlite://{}", root.join("test.db").display());
    write_wav(&root.join("track.wav"), Some("Recovered"))?;
    fs::write(root.join("track.lrc"), b"paired before interruption")?;
    let job = Job {
        id: "interrupted".into(),
        kind: JobKind::Rename,
        trigger: JobTrigger::Manual,
        watch_batch: None,
        trigger_count: 1,
        can_resume: false,
        revision: 0,
        directory: String::new(),
        options: Default::default(),
        tagging: Default::default(),
        archive: None,
        origin: None,
        duplicates: None,
        archive_albums: None,
        archive_music: None,
        group_albums: None,
        selection: None,
        selected_count: None,
        created_at: 1,
        status: JobStatus::Running,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
        reason: None,
        failure: None,
    };
    let store = running_with_frozen_input(&root, &url, &job, "track.wav").await?;
    let (tags, identity) = audio::read_with_identity(&root, "track.wav")?;
    let filesystem::Decision::Move(intent) =
        filesystem::prepare_checked(&root, "track.wav", &tags, &job.options, &identity)?
    else {
        anyhow::bail!("expected a rename");
    };
    store
        .save_intent(&job.id, "track.wav", &serde_json::to_string(&intent)?)
        .await?;
    // Simulate process loss after the audio move and before the paired LRC move.
    fs::rename(root.join("track.wav"), root.join("Artist - Recovered.wav"))?;
    let wrong_mount = Job {
        id: "different-mount".into(),
        kind: JobKind::Rename,
        ..job.clone()
    };
    store.create_scoped(&wrong_mount, "former-root").await?;
    drop(store);
    let store = Store::connect(&url).await?;
    let app = router(
        Application::start(root.clone(), store, Providers::new()?),
        root.join("web"),
    );
    let finished = finish(&app, &job.id).await?;
    assert_eq!(finished.status, JobStatus::Completed);
    assert_eq!(
        (finished.updated, finished.unchanged, finished.failed),
        (1, 0, 0)
    );
    assert_eq!(
        fs::read(root.join("Artist - Recovered.lrc"))?,
        b"paired before interruption"
    );
    assert!(!root.join("track.lrc").exists());
    let refused = finish(&app, &wrong_mount.id).await?;
    assert_eq!(refused.status, JobStatus::Failed);
    assert_eq!(refused.reason.as_deref(), Some("music_root_changed"));
    assert_eq!(refused.updated, 0);
    Ok(())
}

#[tokio::test]
async fn interrupted_archive_recovers_the_lyrics_and_counts_the_move_once() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let url = format!("sqlite://{}", root.join("jobs.db").display());
    fs::create_dir(root.join("Archive"))?;
    write_wav(&root.join("loose.wav"), Some("Loose"))?;
    fs::write(root.join("loose.LRC"), b"[00:01.00]Recovered")?;
    let archive = serde_json::from_value(json!({"destination":"Archive"}))?;
    let (media, identity) = audio::read_with_identity(&root, "loose.wav")?;
    let filesystem::Decision::Move(intent) =
        filesystem::archive::prepare(&root, "loose.wav", &media, &archive, &identity)?
    else {
        anyhow::bail!("expected an archive move");
    };
    let job = Job {
        id: "archive-recovery".into(),
        kind: JobKind::ArchiveTracks,
        trigger: JobTrigger::Manual,
        watch_batch: None,
        trigger_count: 1,
        can_resume: false,
        revision: 0,
        directory: String::new(),
        options: Default::default(),
        tagging: Default::default(),
        archive: Some(archive),
        origin: None,
        duplicates: None,
        archive_albums: None,
        archive_music: None,
        group_albums: None,
        selection: None,
        selected_count: None,
        created_at: 1,
        status: JobStatus::Running,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
        reason: None,
        failure: None,
    };
    let store = running_with_frozen_input(&root, &url, &job, "loose.wav").await?;
    store
        .save_intent(&job.id, "loose.wav", &serde_json::to_string(&intent)?)
        .await?;
    fs::create_dir(root.join("Archive/Artist"))?;
    fs::rename(
        root.join("loose.wav"),
        root.join("Archive/Artist/loose.wav"),
    )?;
    drop(store);
    let store = Store::connect(&url).await?;
    let app = router(
        Application::start(root.clone(), store.clone(), Providers::new()?),
        root.join("web"),
    );
    let completed = finish(&app, &job.id).await?;
    assert_eq!(completed.status, JobStatus::Completed);
    assert_eq!(
        (
            completed.updated,
            completed.unchanged,
            completed.skipped,
            completed.failed
        ),
        (1, 0, 0, 0)
    );
    assert_eq!(
        fs::read(root.join("Archive/Artist/loose.lrc"))?,
        b"[00:01.00]Recovered"
    );
    assert!(!root.join("loose.LRC").exists());
    assert_eq!(store.next_intent(&job.id, None).await?, None);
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
    let source = submit(&app, "rename").await?;
    assert_eq!((source.missing_tags, source.failed), (1, 1));
    submit_job(&app, json!({"kind":"scan"})).await?;
    let outside_ids = library_ids(&app, json!({"q":"outside.wav"})).await?;
    assert_eq!(outside_ids.len(), 1);
    let from_results = json!({"mode":"missing_tags", "job_id":source.id});
    for body in [
        json!({"kind":"scan", "selection":from_results}),
        json!({"kind":"tag", "selection":{"mode":"missing_tags", "job_id":"nonexistent"}}),
        json!({"kind":"tag", "selection":{"mode":"paths","paths":["outside.wav"]}}),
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
    assert_eq!(job.status, JobStatus::Completed);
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
    assert_eq!(job.status, JobStatus::Completed);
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
    let job = submit(&app, "rename").await?;
    assert_eq!(job.status, JobStatus::Completed);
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
    let app = router(
        Application::start(root.clone(), Store::connect(&url).await?, Providers::new()?),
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
        json!({"kind":"tag", "remember_sources":true,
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
            json!({"kind":"tag", "remember_sources":false,
                "selection":{"mode":"files", "ids":[uuid::Uuid::nil().to_string()]}}),
            StatusCode::CONFLICT,
        ),
    ] {
        assert_eq!(request(&app, "POST", "/api/jobs", body).await?.0, expected);
        assert_eq!(read_preferences(&app).await?, remembered);
    }
    submit_job(
        &app,
        json!({"kind":"tag", "tagging":{"catalogs":["musicbrainz"], "fields":["title"]}}),
    )
    .await?;
    let strict = (
        StatusCode::OK,
        json!({"catalogs":ordered,"match_mode":"strict"}),
    );
    assert_eq!(read_preferences(&app).await?, strict);

    let reopened = router(
        Application::start(root.clone(), Store::connect(&url).await?, Providers::new()?),
        root.join("web"),
    );
    assert_eq!(read_preferences(&reopened).await?, strict);

    submit_job(&reopened, json!({"kind":"scan"})).await?;
    assert_eq!(read_preferences(&reopened).await?, strict);
    let ids = library_ids(&reopened, json!({})).await?;
    assert_eq!(ids.len(), 1);
    let selected = submit_job(
        &reopened,
        json!({"kind":"tag", "remember_sources":false, "selection":{"mode":"files","ids":ids},
            "tagging":{"catalogs":ordered, "fields":["title"], "match_mode":"relaxed"}}),
    )
    .await?;
    assert_eq!(selected.unchanged, 1);
    assert_eq!(json!(selected.tagging.catalogs), ordered);
    assert_eq!(json!(selected.tagging.match_mode), "relaxed");
    assert_eq!(
        read_preferences(&app).await?,
        (
            StatusCode::OK,
            json!({"catalogs":null, "match_mode":"relaxed"})
        )
    );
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
