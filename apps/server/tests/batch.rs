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
    domain::jobs::{Job, JobItem, JobKind, JobStatus},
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
    let (status, value) = request(
        app,
        "POST",
        "/api/jobs",
        json!({"kind":kind, "directory":"Inbox"}),
    )
    .await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "did not accept job: {value}"
    );
    let job: Job = serde_json::from_value(value)?;
    finish(app, &job.id).await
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
    let rows: Vec<JobItem> = serde_json::from_value(value)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actual_path, "Inbox/02.wav");
    assert!(rows[0].missing.contains(&"title".into()));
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
        directory: String::new(),
        options: Default::default(),
        tagging: Default::default(),
        selection: None,
        created_at: 1,
        status: JobStatus::Running,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
        reason: None,
    };
    let store = Store::connect(&url).await?;
    store.create(&job).await?;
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
    let from_results = json!({"mode":"missing_tags", "job_id":source.id});
    for body in [
        json!({"kind":"scan", "selection":from_results}),
        json!({"kind":"tag", "selection":{"mode":"missing_tags", "job_id":"nonexistent"}}),
        json!({"kind":"tag", "directory":"Inbox", "selection":{"mode":"paths", "paths":["outside.wav"]}}),
        json!({"kind":"tag", "selection":{"mode":"paths","paths":["Inbox/../outside.wav"]}}),
    ] {
        let (status, _) = request(&app, "POST", "/api/jobs", body).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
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
        json!({"match_mode":"strict","overwrite":false})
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
    assert_eq!(rows[0]["path"], "Inbox/unknown.wav");
    assert_eq!(rows[0]["reason"], "insufficient_evidence");

    let (status, accepted) = request(&app, "POST", "/api/jobs", json!({
        "kind":"tag", "directory":"Inbox", "selection":{"mode":"paths","paths":["Inbox/broken.mp3","Inbox/unknown.wav"]}
    })).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job = finish(&app, accepted["id"].as_str().unwrap()).await?;
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!((job.updated, job.skipped, job.failed), (0, 1, 1));
    Ok(())
}
