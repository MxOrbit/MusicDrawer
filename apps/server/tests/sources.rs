use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, Uri},
    response::IntoResponse,
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{InventoryChange, JobFile},
        jobs::{Job, JobKind, JobStatus, JobTrigger},
        organization::ArchiveMode,
        sources::{JobOrigin, Trigger},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "sources/hot_lyrics.rs"]
mod hot_lyrics;

fn app(root: &Path, store: Store) -> Result<Router> {
    Ok(router(
        Application::start(root.to_owned(), store, Providers::new()?),
        root.join("web"),
    ))
}

fn write_wav(path: &Path, title: Option<&str>) -> Result<()> {
    // RIFF PCM, mono at 8 kHz with eight silent samples.
    let data = b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
                 data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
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
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

fn in_place_archive(template: &str) -> Value {
    json!({"tracks":{"filename_template":template,"include_album_tracks":true}})
}

async fn create_source(app: &Router, config: Value) -> Result<Value> {
    let (status, source) = request(app, "POST", "/api/sources", config).await?;
    ensure!(
        status == StatusCode::CREATED,
        "create source: {status} {source}"
    );
    Ok(source)
}

async fn jobs(app: &Router) -> Result<Vec<Job>> {
    let (status, body) = request(app, "GET", "/api/jobs", Value::Null).await?;
    ensure!(status == StatusCode::OK, "list jobs: {status} {body}");
    Ok(serde_json::from_value(body)?)
}

async fn items(app: &Router, job: &Job) -> Result<Vec<JobFile>> {
    let path = format!("/api/jobs/{}/items?include_unchanged=true", job.id);
    let (status, body) = request(app, "GET", &path, Value::Null).await?;
    ensure!(status == StatusCode::OK, "list items: {status} {body}");
    Ok(serde_json::from_value(body)?)
}

async fn finish(app: &Router, id: &str) -> Result<Job> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, body) =
                request(app, "GET", &format!("/api/jobs/{id}"), Value::Null).await?;
            ensure!(status == StatusCode::OK, "get job: {status} {body}");
            let job: Job = serde_json::from_value(body)?;
            if job.status.is_terminal() {
                assert_eq!(job.status, JobStatus::Completed, "{job:?}");
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?
}

async fn scan(app: &Router, id: &str) -> Result<Job> {
    let (status, body) =
        request(app, "POST", &format!("/api/sources/{id}/scan"), Value::Null).await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "scan source: {status} {body}"
    );
    let job: Job = serde_json::from_value(body)?;
    assert_eq!(
        job.origin,
        Some(JobOrigin {
            source_id: id.into(),
            trigger: Trigger::Manual,
            batch_id: None,
        })
    );
    assert_eq!(job.trigger, JobTrigger::Manual);
    finish(app, &job.id).await
}

async fn watch_job(app: &Router, id: &str, previous: Option<&Job>) -> Result<Job> {
    let job = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(job) = jobs(app).await?.into_iter().find(|job| {
                job.kind == JobKind::Scan
                    && job.trigger == JobTrigger::Watch
                    && job.origin.as_ref().is_some_and(|origin| {
                        origin.source_id == id
                            && origin.trigger == Trigger::Watch
                            && origin.batch_id.as_deref() == Some(&job.id)
                    })
                    && previous.is_none_or(|old| job.id != old.id)
            }) {
                return Ok::<_, anyhow::Error>(job);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    finish(app, &job.id).await
}

async fn assert_job_count_stays(app: &Router, expected: usize) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let current = jobs(app).await?;
        assert_eq!(current.len(), expected, "{current:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn tag_metadata(uri: Uri) -> impl IntoResponse {
    const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
    let recording = json!({
        "id":"12345678-1234-4abc-8abc-123456789012",
        "title":"Revised externally",
        "length":1,
        "artist-credit":[{"name":"Artist"}]
    });
    let data = match uri.path() {
        "/ws/2/recording" => json!({"count":1,"recordings":[recording]}),
        "/ws/2/release" => json!({
            "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Fixture Album"}]
        }),
        path if path.strip_prefix("/ws/2/release/") == Some(RELEASE) => json!({
            "id":RELEASE,"title":"Fixture Album","date":"2026-01-01",
            "artist-credit":[{"name":"Artist"}],
            "media":[{"position":1,"tracks":[
                {"position":1,"title":"Revised externally","length":1,"recording":recording}
            ]}]
        }),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(data).into_response()
}

#[tokio::test]
async fn sources_are_manual_by_default_and_scan_their_nested_directory() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Disc"))?;
    write_wav(&root.join("Inbox/Disc/first.wav"), None)?;
    write_wav(&root.join("outside.wav"), None)?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    assert_eq!(
        request(&app, "GET", "/api/sources", Value::Null).await?,
        (StatusCode::OK, json!([]))
    );

    let source = create_source(&app, json!({"directory":"Inbox"})).await?;
    let id = source["id"].as_str().unwrap();
    assert_eq!(
        source,
        json!({
            "id": id,
            "revision": 1,
            "config": {"directory":"Inbox","watch":false,"watch_quiet_seconds":10,"grace_seconds":300,"actions":[]}
        })
    );
    assert_eq!(
        request(&app, "GET", "/api/sources", Value::Null).await?,
        (StatusCode::OK, json!([source]))
    );
    assert_job_count_stays(&app, 0).await?;
    let job = scan(&app, id).await?;
    let rows = items(&app, &job).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, "Inbox/Disc/first.wav");
    assert_eq!(
        rows[0].result.observation,
        Some(InventoryChange::Discovered)
    );
    Ok(())
}

#[tokio::test]
async fn source_routes_validate_configuration_and_root_affinity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    fs::create_dir(root.join("Destination"))?;
    std::os::unix::fs::symlink("Destination", root.join("Link"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let primary = app(&root, store.clone())?;
    for (config, code) in [
        (
            json!({"directory":"Inbox","watch":true,"watch_quiet_seconds":0}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","root_key":"foreign"}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan","archive":{}}}]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan","options":{}}}]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan","archive_music":{}}}]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","disabled_unconfigured_actions":["unknown"]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","disabled_unconfigured_actions":["refine"]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","disabled_unconfigured_actions":["scan","scan"]}),
            "invalid_source",
        ),
        (
            json!({"directory":"Inbox","disabled_unconfigured_actions":["scan"],
                "actions":[{"action":{"kind":"scan"},"enabled":false}]}),
            "invalid_source",
        ),
        (json!({"directory":"../"}), "directory_unavailable"),
        (json!({"directory":"Link"}), "directory_unavailable"),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan"},"schedules":[{"time":"25:00"}]}]}),
            "invalid_schedule",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan"},"schedules":[{"time":"09:30","timezone":"Mars/Olympus_Mons"}]}]}),
            "invalid_schedule",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"archive_music",
                "archive_music":in_place_archive("{bogus}")}}]}),
            "invalid_template",
        ),
        (
            json!({"directory":"Inbox","actions":[{"action":{"kind":"archive_music",
                "archive_music":{"tracks":{"destination":"Link"}}}}]}),
            "directory_unavailable",
        ),
    ] {
        assert_eq!(
            request(&primary, "POST", "/api/sources", config).await?,
            (StatusCode::BAD_REQUEST, json!({"code":code}))
        );
    }

    let source = create_source(&primary, json!({"directory":"Inbox"})).await?;
    let id = source["id"].as_str().unwrap();
    let path = format!("/api/sources/{id}");
    for action in [
        json!({
            "kind":"rename",
            "options":{"album_template":"{title}","loose_template":"{title}"}
        }),
        json!({"kind":"archive_tracks","archive":{"destination":"Destination"}}),
    ] {
        let kind = action["kind"].as_str().unwrap();
        assert_eq!(
            request(
                &primary,
                "PUT",
                &path,
                json!({"directory":"Inbox","actions":[{"action":action}]}),
            )
            .await?,
            (StatusCode::BAD_REQUEST, json!({"code":"invalid_source"}))
        );
        assert_eq!(
            request(&primary, "POST", &format!("{path}/run/{kind}"), Value::Null).await?,
            (
                StatusCode::BAD_REQUEST,
                json!({"code":"source_action_unavailable"})
            )
        );
        let mut input = action.clone();
        input["directory"] = json!("Inbox");
        assert_eq!(
            request(&primary, "POST", "/api/jobs", input).await?,
            (StatusCode::BAD_REQUEST, json!({"code":"invalid_job"}))
        );
    }
    assert_eq!(
        request(&primary, "PUT", &path, json!({"directory":"Destination"})).await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"source_directory_locked"})
        )
    );
    let config = json!({
        "directory":"Inbox",
        "watch":false,
        "watch_quiet_seconds":15,
        "grace_seconds":0,
        "disabled_unconfigured_actions":["scan","archive_music"],
        "actions":[{"action":{"kind":"tag","tagging":{
            "catalogs":["musicbrainz"],"fields":["lyrics","artwork"],"match_mode":"relaxed","overwrite":true
        }},"enabled":false,"schedules":[{"time":"09:30","timezone":"UTC"}],"on_discovery":false,
            "scope":"incremental"}]
    });
    let (status, updated) = request(&primary, "PUT", &path, config.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let mut saved_config = config.clone();
    saved_config["actions"][0]["action"]["tagging"]["prefer_cache"] = json!(true);
    assert_eq!(updated, json!({"id":id,"config":saved_config,"revision":2}));
    assert_eq!(
        request(&primary, "GET", "/api/sources", Value::Null).await?,
        (StatusCode::OK, json!([updated]))
    );

    let other = root.join("Different");
    fs::create_dir_all(other.join("Inbox"))?;
    let different_root = app(&other, store)?;
    assert_eq!(
        request(&different_root, "PUT", &path, config).await?,
        (StatusCode::CONFLICT, json!({"code":"music_root_changed"}))
    );
    let scan_path = format!("{path}/scan");
    assert_eq!(
        request(&different_root, "POST", &scan_path, Value::Null).await?,
        (StatusCode::CONFLICT, json!({"code":"music_root_changed"}))
    );
    assert_eq!(
        request(&primary, "DELETE", &path, Value::Null).await?,
        (StatusCode::NO_CONTENT, Value::Null)
    );
    for (method, path, body) in [
        ("PUT", path.as_str(), json!({"directory":"Inbox"})),
        ("DELETE", path.as_str(), Value::Null),
        ("POST", scan_path.as_str(), Value::Null),
    ] {
        assert_eq!(
            request(&primary, method, path, body).await?,
            (StatusCode::NOT_FOUND, json!({"code":"source_not_found"}))
        );
    }
    assert_eq!(
        request(&primary, "GET", "/api/sources", Value::Null).await?,
        (StatusCode::OK, json!([]))
    );
    Ok(())
}

#[tokio::test]
async fn watch_imports_nested_files_and_external_edits_without_mutation_feedback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let providers = Providers::with_endpoints(&endpoint, &endpoint, &endpoint)?;
    let server =
        tokio::spawn(async { axum::serve(listener, Router::new().fallback(tag_metadata)).await });
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            providers,
        ),
        root.join("web"),
    );
    let source = create_source(
        &app,
        json!({"directory":"Inbox","watch":true,"watch_quiet_seconds":2,"grace_seconds":0}),
    )
    .await?;
    let id = source["id"].as_str().unwrap();

    let relative = "Inbox/Concert/Disc/track.wav";
    let file = root.join(relative);
    fs::create_dir_all(file.parent().unwrap())?;
    let incoming = root.join("incoming.wav");
    write_wav(&incoming, Some("Imported"))?;
    fs::rename(&incoming, &file)?;
    let imported = watch_job(&app, id, None)
        .await
        .context("waiting for nested import")?;
    let rows = items(&app, &imported).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, relative);
    assert_eq!(
        rows[0]
            .current
            .as_ref()
            .unwrap()
            .media
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("Imported")
    );
    assert_job_count_stays(&app, 1).await?;

    write_wav(&file, Some("Revised externally"))?;
    let changed = watch_job(&app, id, Some(&imported))
        .await
        .context("waiting for external edit")?;
    let rows = items(&app, &changed).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, relative);
    assert_eq!(
        rows[0]
            .current
            .as_ref()
            .unwrap()
            .media
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("Revised externally")
    );

    let manual_scan = scan(&app, id).await?;
    let manual = items(&app, &manual_scan).await?;
    assert_eq!(manual.len(), 1);
    assert_eq!(
        manual[0].result.observation,
        Some(InventoryChange::Unchanged)
    );
    let (status, body) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"archive_music","directory":"Inbox","archive_music":in_place_archive("{artist} - {title}")}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let archive = finish(&app, body["id"].as_str().unwrap()).await?;
    assert_eq!(archive.updated, 1);
    assert!(!file.exists());
    let renamed = "Inbox/Concert/Disc/Artist - Revised externally.wav";
    assert!(root.join(renamed).is_file());
    assert_job_count_stays(&app, 4).await?;

    let before_tag = fs::read(root.join(renamed))?;
    let (status, body) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag","directory":"Inbox"}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let tag = finish(&app, body["id"].as_str().unwrap()).await?;
    let rows = items(&app, &tag).await?;
    assert_eq!(tag.updated, 1, "{rows:?}");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, renamed);
    assert_eq!(
        rows[0]
            .current
            .as_ref()
            .unwrap()
            .media
            .as_ref()
            .unwrap()
            .album
            .as_deref(),
        Some("Fixture Album")
    );
    assert_ne!(fs::read(root.join(renamed))?, before_tag);
    assert_job_count_stays(&app, 5).await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn scan_master_switch_detaches_and_reattaches_the_native_watch() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let source = create_source(
        &app,
        json!({"directory":"Inbox","watch":true,"watch_quiet_seconds":2,"grace_seconds":0}),
    )
    .await?;
    let id = source["id"].as_str().unwrap();
    let path = format!("/api/sources/{id}");

    write_wav(&root.join("Inbox/watched.wav"), None)?;
    let initial = watch_job(&app, id, None).await?;
    assert_eq!(
        items(&app, &initial).await?[0].result.path,
        "Inbox/watched.wav"
    );

    let mut config = source["config"].clone();
    config["disabled_unconfigured_actions"] = json!(["scan"]);
    let (status, disabled) = request(&app, "PUT", &path, config.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["config"], config);

    write_wav(&root.join("Inbox/manual.wav"), None)?;
    assert_job_count_stays(&app, 1).await?;
    let manual = scan(&app, id).await?;
    let rows = items(&app, &manual).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].result.path, "Inbox/manual.wav");
    assert_eq!(
        rows[0].result.observation,
        Some(InventoryChange::Discovered)
    );
    assert_eq!(rows[1].result.observation, Some(InventoryChange::Unchanged));

    config["disabled_unconfigured_actions"] = json!([]);
    config["actions"] = json!([{"action":{"kind":"scan"}}]);
    let (status, enabled) = request(&app, "PUT", &path, config).await?;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    assert!(
        enabled["config"]
            .get("disabled_unconfigured_actions")
            .is_none()
    );
    assert_eq!(
        enabled["config"]["actions"][0],
        json!({"action":{"kind":"scan"},"enabled":true,"schedules":[],"on_discovery":false,
            "scope":"incremental"})
    );

    write_wav(&root.join("Inbox/watched again.wav"), None)?;
    let reattached = watch_job(&app, id, Some(&initial)).await?;
    let rows = items(&app, &reattached).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, "Inbox/watched again.wav");
    assert_eq!(jobs(&app).await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn watch_waits_for_all_writes_and_freezes_one_batch() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    write_wav(&root.join("Inbox/preexisting.wav"), None)?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let source = create_source(
        &app,
        json!({"directory":"Inbox","watch":true,"watch_quiet_seconds":2,"grace_seconds":0,
            "actions":[{"on_discovery":true,"action":{"kind":"tag","tagging":{"fields":["title"]}}}]}),
    )
    .await?;
    let id = source["id"].as_str().unwrap();

    write_wav(&root.join("Inbox/growing.wav"), Some("Growing"))?;
    let waiting = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(job) = jobs(&app).await?.into_iter().next() {
                return Ok::<_, anyhow::Error>(job);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(waiting.status, JobStatus::WaitingForWrites);
    assert_eq!(waiting.trigger, JobTrigger::Watch);
    assert_eq!(
        waiting.origin.as_ref().unwrap().batch_id.as_deref(),
        Some(waiting.id.as_str())
    );
    let first = waiting.watch_batch.context("waiting metadata")?;
    assert_eq!(
        store.watch_batch_paths(&waiting.id).await?,
        ["Inbox/growing.wav"]
    );
    assert_eq!(first.file_count, 1);
    assert!(items(&app, &waiting).await?.is_empty());

    write_wav(&root.join("Inbox/stable.wav"), Some("Stable"))?;
    // An unrelated attachment still contributes to the folder's quiet time.
    // The extension is unsupported so it must never become a scan file row.
    let mut hint = fs::File::create(root.join("Inbox/import.log"))?;
    for tick in 0..5 {
        tokio::time::sleep(Duration::from_millis(550)).await;
        hint.write_all(&[tick])?;
        hint.flush()?;
        let current = jobs(&app).await?;
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, waiting.id);
        assert_eq!(current[0].status, JobStatus::WaitingForWrites);
        assert!(items(&app, &waiting).await?.is_empty());
    }
    let last_write = tokio::time::Instant::now();
    drop(hint);
    let finished = finish(&app, &waiting.id).await?;
    assert!(last_write.elapsed() >= Duration::from_millis(1850));
    let batch = finished.watch_batch.context("completed watch metadata")?;
    assert_eq!(batch.first_event_at, first.first_event_at);
    assert!(batch.last_event_at > first.last_event_at + 2_000);
    assert_eq!(batch.file_count, 2);
    assert!(finished.trigger_count > 1);
    let rows = items(&app, &finished).await?;
    assert_eq!(
        rows.iter()
            .map(|row| row.result.path.as_str())
            .collect::<Vec<_>>(),
        ["Inbox/growing.wav", "Inbox/stable.wav"]
    );
    assert!(
        rows.iter()
            .all(|row| row.result.observation == Some(InventoryChange::Discovered))
    );
    let jobs_after_scan = jobs(&app).await?;
    assert_eq!(jobs_after_scan.len(), 2);
    let child = jobs_after_scan
        .iter()
        .find(|job| job.kind == JobKind::Tag)
        .context("watch child")?;
    assert_eq!(child.trigger, JobTrigger::Watch);
    let origin = child.origin.as_ref().context("watch child origin")?;
    assert_eq!(origin.trigger, Trigger::Discovery);
    assert_eq!(origin.batch_id.as_deref(), Some(finished.id.as_str()));
    let child = finish(&app, &child.id).await?;
    let tagged = items(&app, &child).await?;
    assert_eq!(tagged.len(), 2);
    assert!(
        tagged
            .iter()
            .zip(&rows)
            .all(|(observed, scanned)| observed.file_id == scanned.file_id)
    );

    fs::remove_file(root.join("Inbox/growing.wav"))?;
    let removed = watch_job(&app, id, Some(&finished)).await?;
    assert_ne!(removed.id, finished.id);
    let rows = items(&app, &removed).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.observation, Some(InventoryChange::Removed));
    assert_eq!(jobs(&app).await?.len(), 3);
    Ok(())
}

#[test]
fn reopening_an_enabled_schedule_does_not_run_elapsed_occurrences() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let url = format!("sqlite://{}", root.join("sources.db").display());
    fs::create_dir(root.join("Inbox"))?;
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    };
    let past_minute =
        (SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 60 - 2) % (24 * 60);
    let time = format!("{:02}:{:02}", past_minute / 60, past_minute % 60);
    let source = runtime()?.block_on(async {
        let app = app(&root, Store::connect(&url).await?)?;
        create_source(
            &app,
            json!({"directory":"Inbox","actions":[{"action":{"kind":"scan"},"enabled":true,
                "schedules":[{"time":time,"timezone":"UTC"}]}]}),
        )
        .await
    })?;

    // The first application runtime has stopped. Add a track while the application is down.
    write_wav(&root.join("Inbox/offline.wav"), None)?;
    runtime()?.block_on(async {
        let app = app(&root, Store::connect(&url).await?)?;
        assert_eq!(
            request(&app, "GET", "/api/sources", Value::Null).await?,
            (StatusCode::OK, json!([source]))
        );
        assert_job_count_stays(&app, 0).await?;
        let job = scan(&app, source["id"].as_str().unwrap()).await?;
        let rows = items(&app, &job).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result.path, "Inbox/offline.wav");
        Ok(())
    })
}

#[tokio::test]
async fn library_scans_preserve_imports_and_use_the_nearest_folder_rules() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Child"))?;
    write_wav(&root.join("Inbox/old.wav"), Some("Old"))?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let (status, initial) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{initial}");
    finish(&app, initial["id"].as_str().unwrap()).await?;

    let source = create_source(
        &app,
        json!({
            "directory":"Inbox",
            "grace_seconds":0,
            "disabled_unconfigured_actions":["scan"],
            "actions":[
                {"action":{"kind":"tag","tagging":{"fields":["title"]}}, "on_discovery":true},
                {"action":{"kind":"archive_music","archive_music":in_place_archive("{title}")},
                    "enabled":false, "on_discovery":true}
            ]
        }),
    )
    .await?;
    let id = source["id"].as_str().unwrap();
    let child = create_source(&app, json!({"directory":"Inbox/Child"})).await?;
    assert_eq!(jobs(&app).await?.len(), 1);
    assert_eq!(
        request(&app, "POST", "/api/sources", json!({"directory":"Inbox"})).await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"source_directory_in_use"})
        ),
    );

    let (_, queued) = request(
        &app,
        "POST",
        &format!("/api/sources/{id}/backfill"),
        Value::Null,
    )
    .await?;
    let backfill = finish(&app, queued["id"].as_str().unwrap()).await?;
    assert_eq!(backfill.kind, JobKind::Tag);
    assert_eq!(backfill.unchanged, 1);
    assert_eq!(
        items(&app, &backfill).await?[0].result.path,
        "Inbox/old.wav"
    );

    write_wav(&root.join("Inbox/new.wav"), Some("New"))?;
    write_wav(&root.join("Inbox/Child/child.wav"), Some("Child"))?;
    let scan_job = scan(&app, id).await?;
    let scan_rows = items(&app, &scan_job).await?;
    assert_eq!(
        scan_rows
            .iter()
            .map(|item| item.result.path.as_str())
            .collect::<Vec<_>>(),
        ["Inbox/new.wav", "Inbox/old.wav"]
    );

    let discovered = jobs(&app)
        .await?
        .into_iter()
        .filter(|job| {
            job.origin
                .as_ref()
                .is_some_and(|origin| origin.trigger == Trigger::Discovery)
        })
        .collect::<Vec<_>>();
    assert_eq!(discovered.len(), 1, "{discovered:?}");
    assert_eq!(discovered[0].origin.as_ref().unwrap().source_id, id);
    let tag = finish(&app, &discovered[0].id).await?;
    assert_eq!(items(&app, &tag).await?[0].result.path, "Inbox/new.wav");

    let child_scan = scan(&app, child["id"].as_str().unwrap()).await?;
    assert_eq!(
        items(&app, &child_scan).await?[0].result.path,
        "Inbox/Child/child.wav"
    );
    write_wav(&root.join("Inbox/manually discovered.wav"), Some("Manual"))?;
    let (_, manual) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
    finish(&app, manual["id"].as_str().unwrap()).await?;
    let discovered = jobs(&app)
        .await?
        .into_iter()
        .filter(|job| {
            job.origin
                .as_ref()
                .is_some_and(|origin| origin.trigger == Trigger::Discovery)
        })
        .collect::<Vec<_>>();
    assert_eq!(discovered.len(), 2, "{discovered:?}");
    let manual_tag = discovered.into_iter().find(|job| job.id != tag.id).unwrap();
    let manual_tag = finish(&app, &manual_tag.id).await?;
    assert_eq!(
        items(&app, &manual_tag).await?[0].result.path,
        "Inbox/manually discovered.wav"
    );
    Ok(())
}

#[tokio::test]
async fn explicit_source_archive_runs_keep_the_saved_mode_and_protect_nested_sources() -> Result<()>
{
    for (mode, expected) in [
        ("full", ArchiveMode::Full),
        ("database", ArchiveMode::Database),
        ("scan", ArchiveMode::Scan),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir_all(root.join("Inbox/Child"))?;
        fs::create_dir_all(root.join("Library/Child"))?;
        let source_file = "Inbox/original.wav";
        let protected = ["Inbox/Child/foreign.wav", "Library/Child/foreign.wav"];
        write_wav(&root.join(source_file), Some("Published"))?;
        for path in protected {
            write_wav(&root.join(path), Some("Protected"))?;
        }
        let store = Store::connect("sqlite::memory:").await?;
        let app = app(&root, store.clone())?;
        create_source(&app, json!({"directory":"Inbox/Child"})).await?;
        create_source(&app, json!({"directory":"Library/Child"})).await?;
        let source = create_source(
            &app,
            json!({
                "directory":"Inbox","grace_seconds":0,"actions":[
                    {"action":{"kind":"archive_music","archive_music":{
                        "mode":mode, "include_target_extras":true,
                        "tracks":{"destination":"Library","directory_template":"",
                            "filename_template":"{title}"}
                    }}}
                ]
            }),
        )
        .await?;
        let id = source["id"].as_str().unwrap();
        scan(&app, id).await?;
        let (status, queued) = request(
            &app,
            "POST",
            &format!("/api/sources/{id}/run/archive_music"),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        let done = finish(&app, queued["id"].as_str().unwrap()).await?;
        let options = done.archive_music.as_ref().unwrap();
        assert_eq!(options.mode, expected);
        assert_eq!(options.include_target_extras, expected == ArchiveMode::Scan);
        assert_eq!(
            (done.updated, done.skipped, done.failed),
            (1, 0, 0),
            "{done:?}"
        );
        let rows = items(&app, &done).await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].result.path, source_file);
        assert_eq!(rows[0].result.actual_path, "Library/Published.wav");
        assert!(root.join("Library/Published.wav").is_file());
        assert!(!root.join(source_file).exists());
        assert!(store.source_version(&done.id, source_file).await?.is_none());
        for path in protected {
            assert!(root.join(path).is_file(), "{mode} changed {path}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn source_archive_ownership_follows_physical_directory_spelling() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Parent/Child"))?;
    fs::create_dir_all(root.join("Library/Child"))?;
    write_wav(&root.join("Parent/regular.wav"), Some("Published"))?;
    let insensitive = root.join("Parent/child").is_dir();
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let source = create_source(
        &app,
        json!({"directory":"Parent","grace_seconds":0,"actions":[
            {"action":{"kind":"archive_music","archive_music":{
                "mode":"full","tracks":{"destination":"Library",
                    "directory_template":"","filename_template":"{title}"}
            }}}
        ]}),
    )
    .await?;
    let mut protected_files = Vec::new();
    let mut child_id = None;
    for base in ["Parent", "Library"] {
        let saved = format!("{base}/Child");
        let changed = format!("{base}/child");
        let configured = if insensitive {
            format!("{base}/cHiLd")
        } else {
            saved.clone()
        };
        let child = create_source(&app, json!({"directory":configured})).await?;
        assert_eq!(child["config"]["directory"], saved);
        if base == "Parent" {
            child_id = child["id"].as_str().map(str::to_owned);
        }
        let original = format!("{saved}/keep.wav");
        write_wav(&root.join(&original), Some("Protected"))?;
        let bytes = fs::read(root.join(&original))?;
        if insensitive {
            let staging = root.join(base).join("temporary-name");
            fs::rename(root.join(&saved), &staging)?;
            fs::rename(&staging, root.join(&changed))?;
            protected_files.push((format!("{changed}/keep.wav"), bytes));
            assert_eq!(
                request(&app, "POST", "/api/sources", json!({"directory":changed})).await?,
                (
                    StatusCode::CONFLICT,
                    json!({"code":"source_directory_in_use"})
                )
            );
        } else {
            protected_files.push((original, bytes));
            fs::create_dir(root.join(&changed))?;
            let title = format!("{base} Distinct");
            write_wav(&root.join(format!("{changed}/free.wav")), Some(&title))?;
        }
    }

    let id = source["id"].as_str().unwrap();
    let parent_scan = scan(&app, id).await?;
    let rows = items(&app, &parent_scan).await?;
    assert!(
        rows.iter()
            .all(|row| !row.result.path.ends_with("/keep.wav")),
        "{rows:?}"
    );
    let child_scan = scan(&app, &child_id.context("missing child source ID")?).await?;
    let child_rows = items(&app, &child_scan).await?;
    assert_eq!(child_rows.len(), 1, "{child_rows:?}");
    assert_eq!(child_rows[0].result.path, protected_files[0].0);
    let (status, queued) = request(
        &app,
        "POST",
        &format!("/api/sources/{id}/run/archive_music"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let done = finish(&app, queued["id"].as_str().unwrap()).await?;
    let rows = items(&app, &done).await?;
    let expected = if insensitive { 1 } else { 3 };
    assert_eq!(
        (done.updated, rows.len()),
        (expected, expected as usize),
        "{rows:?}"
    );
    for (path, bytes) in protected_files {
        assert_eq!(fs::read(root.join(path))?, bytes);
    }
    assert!(root.join("Library/Published.wav").is_file());
    if !insensitive {
        assert!(root.join("Library/Parent Distinct.wav").is_file());
        assert!(root.join("Library/Library Distinct.wav").is_file());
        create_source(&app, json!({"directory":"Parent/child"})).await?;
    }
    Ok(())
}

#[tokio::test]
async fn first_library_scan_discovers_files_after_an_independent_tag_failure() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let path = "Inbox/song.wav";
    write_wav(&root.join(path), Some("Revised externally"))?;
    let failing = Arc::new(AtomicBool::new(true));
    let fixtures = Router::new().fallback({
        let failing = failing.clone();
        move |uri: Uri| {
            let failing = failing.load(Ordering::Relaxed);
            async move {
                if failing {
                    StatusCode::BAD_GATEWAY.into_response()
                } else {
                    tag_metadata(uri).await.into_response()
                }
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let providers = Providers::with_endpoints(&endpoint, &endpoint, &endpoint)?;
    let server = tokio::spawn(async { axum::serve(listener, fixtures).await });
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            providers,
        ),
        root.join("web"),
    );
    let source = create_source(
        &app,
        json!({"directory":"Inbox","actions":[{
            "enabled":true,"on_discovery":true,
            "action":{"kind":"tag","tagging":{"catalogs":["musicbrainz"],"fields":["album"]}}
        }]}),
    )
    .await?;
    let id = source["id"].as_str().unwrap();
    let (status, queued) = request(
        &app,
        "POST",
        &format!("/api/sources/{id}/run/tag"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let prior = finish(&app, queued["id"].as_str().unwrap()).await?;
    assert_eq!(prior.failed, 1);
    let failed = items(&app, &prior).await?;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].result.path, path);
    assert_eq!(failed[0].result.reason.as_deref(), Some("provider_failed"));
    let file_id = failed[0].file_id.as_deref().context("registered file ID")?;

    failing.store(false, Ordering::Relaxed);
    scan(&app, id).await?;
    let is_discovery_tag = |job: &Job| {
        job.kind == JobKind::Tag
            && job.origin.as_ref().is_some_and(|origin| {
                origin.source_id == id && origin.trigger == Trigger::Discovery
            })
    };
    let discovered = jobs(&app)
        .await?
        .into_iter()
        .filter(is_discovery_tag)
        .collect::<Vec<_>>();
    assert_eq!(discovered.len(), 1, "{discovered:?}");
    let tagged = finish(&app, &discovered[0].id).await?;
    let rows = items(&app, &tagged).await?;
    assert_eq!(tagged.updated, 1, "{rows:?}");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file_id.as_deref(), Some(file_id));
    assert_eq!(
        musicdrawer::infrastructure::audio::read(&root, path)?
            .album
            .as_deref(),
        Some("Fixture Album")
    );

    scan(&app, id).await?;
    assert_eq!(
        jobs(&app)
            .await?
            .into_iter()
            .filter(is_discovery_tag)
            .count(),
        1
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn imported_backfill_freezes_file_identity_across_path_replacements() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let edited = "Inbox/edited.wav";
    let replaced = "Inbox/replaced.wav";
    let waiting = "Inbox/waiting.wav";
    for path in [edited, replaced, waiting] {
        write_wav(&root.join(path), Some("Imported"))?;
    }
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let (status, initial) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{initial}");
    let initial = finish(&app, initial["id"].as_str().unwrap()).await?;
    let original = items(&app, &initial).await?;
    let file_id = |path: &str| {
        original
            .iter()
            .find(|row| row.result.path == path)
            .and_then(|row| row.file_id.as_deref())
            .unwrap()
    };

    let source = create_source(
        &app,
        json!({"directory":"Inbox","grace_seconds":0,"actions":[
            {"action":{"kind":"tag","tagging":{"fields":["title"]}}}
        ]}),
    )
    .await?;
    let replacement = root.join("replacement.wav");
    write_wav(&replacement, Some("External replacement"))?;
    let external = fs::read(&replacement)?;
    fs::write(root.join(edited), &external)?;
    fs::rename(&replacement, root.join(replaced))?;
    let locked = fs::File::open(root.join(waiting))?;
    flock(&locked, FlockOperation::LockExclusive)?;

    let (status, queued) = request(
        &app,
        "POST",
        &format!("/api/sources/{}/backfill", source["id"].as_str().unwrap()),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let id = queued["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !store.deferred_file(id, waiting).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let frozen = store.job_inventory_inputs(id, None, 10).await?;
    assert_eq!(
        frozen
            .iter()
            .map(|input| (input.path.as_str(), input.file.id.as_str()))
            .collect::<Vec<_>>(),
        [(edited, file_id(edited)), (waiting, file_id(waiting))]
    );
    assert_eq!(
        store.source_version(id, edited).await?.as_deref(),
        Some(frozen[0].file.version.as_str()),
    );
    assert!(store.source_version(id, replaced).await?.is_none());

    fs::write(&replacement, &external)?;
    fs::rename(&replacement, root.join(waiting))?;
    flock(&locked, FlockOperation::Unlock)?;

    let backfill = finish(&app, id).await?;
    assert_eq!(backfill.status, JobStatus::Completed);
    assert_eq!((backfill.unchanged, backfill.skipped), (1, 1));
    let rows = items(&app, &backfill).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].result.path, edited);
    assert_eq!(rows[0].file_id.as_deref(), Some(file_id(edited)));
    assert_eq!(rows[1].result.path, waiting);
    assert_eq!(
        rows[1].result.reason.as_deref(),
        Some("source_file_changed")
    );
    for path in [replaced, waiting] {
        ensure!(
            fs::read(root.join(path))? == external,
            "backfill changed the replacement at {path}"
        );
    }

    let job_count = jobs(&app).await?.len();
    let (status, scanned) = request(
        &app,
        "POST",
        "/api/library/scan-file",
        json!({"path":replaced}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{scanned}");
    assert_eq!(scanned["change"], "replaced");
    assert_eq!(scanned["replaced_file_id"], file_id(replaced));
    let confirmed = scanned["file"]["id"].as_str().context("replacement ID")?;
    assert_ne!(confirmed, file_id(replaced));
    assert_eq!(jobs(&app).await?.len(), job_count);

    let (status, queued) = request(
        &app,
        "POST",
        &format!("/api/sources/{}/backfill", source["id"].as_str().unwrap()),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let backfill = finish(&app, queued["id"].as_str().unwrap()).await?;
    let rows = items(&app, &backfill).await?;
    assert_eq!(
        rows.iter()
            .map(|row| (row.result.path.as_str(), row.file_id.as_deref()))
            .collect::<Vec<_>>(),
        [(edited, Some(file_id(edited))), (replaced, Some(confirmed))],
    );
    Ok(())
}

#[test]
fn imported_backfill_restart_rejects_legacy_path_only_claims() -> Result<()> {
    use musicdrawer::{
        domain::{sources::SourceRunMode, tagging::TagValues},
        infrastructure::{audio::tagging, monitor},
    };
    use sqlx::{Connection, SqliteConnection};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let url = format!("sqlite://{}", root.join("sources.db").display());
    fs::create_dir(root.join("Inbox"))?;
    let paths = ["Inbox/claim.wav", "Inbox/checkpoint.wav"];
    for path in paths {
        write_wav(&root.join(path), Some("Original"))?;
    }
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    };
    let (source, mut job) = runtime()?.block_on(async {
        let app = app(&root, Store::connect(&url).await?)?;
        let (status, scan) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{scan}");
        finish(&app, scan["id"].as_str().unwrap()).await?;
        let source = create_source(
            &app,
            json!({"directory":"Inbox","grace_seconds":0,"actions":[
                {"action":{"kind":"tag","tagging":{"fields":["title"]}}}
            ]}),
        )
        .await?;
        let (status, queued) = request(
            &app,
            "POST",
            &format!("/api/sources/{}/backfill", source["id"].as_str().unwrap()),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        let job: Job = serde_json::from_value(queued)?;
        finish(&app, &job.id).await?;
        Ok::<_, anyhow::Error>((source, job))
    })?;
    job.id = "legacy-imported".into();
    job.status = JobStatus::Queued;

    let replacement = root.join("replacement.wav");
    write_wav(&replacement, Some("External replacement"))?;
    let before = fs::read(&replacement)?;
    for path in paths {
        fs::write(&replacement, &before)?;
        fs::rename(&replacement, root.join(path))?;
    }
    runtime()?.block_on(async {
        let store = Store::connect(&url).await?;
        let source = store.source(source["id"].as_str().unwrap()).await?.unwrap();
        assert!(
            store
                .start_automation(&source, &job, SourceRunMode::Imported)
                .await?
        );
        let mut sqlite = SqliteConnection::connect(&url).await?;
        for path in paths {
            sqlx::query("INSERT INTO source_claims (job_id, path, version) VALUES ($1, $2, $3)")
                .bind(&job.id)
                .bind(path)
                .bind(monitor::version(&root, path)?)
                .execute(&mut sqlite)
                .await?;
        }
        store.seal_automation(&job.id).await?;

        // Reproduce the final pre-publication checkpoint of an older worker.
        let (_, identity) = monitor::fingerprint(&root, paths[1])?;
        let tagging::Plan::Write(mut intent) = tagging::plan(
            &root,
            paths[1],
            &identity,
            &TagValues {
                title: Some("Must not be published".into()),
                ..TagValues::default()
            },
            true,
        )?
        else {
            anyhow::bail!("expected legacy write");
        };
        for _ in 0..2 {
            let tagging::Step::Checkpoint(next) = tagging::advance(&root, &intent)? else {
                anyhow::bail!("expected legacy write checkpoint");
            };
            intent = next;
        }
        store
            .save_intent(&job.id, paths[1], &serde_json::to_string(&intent)?)
            .await?;

        let app = app(&root, store.clone())?;
        let done = finish(&app, &job.id).await?;
        assert_eq!(done.status, JobStatus::Completed);
        assert_eq!(done.updated, 0);
        let rows = items(&app, &done).await?;
        assert_eq!(rows.len(), paths.len(), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.result.path == paths[0]
                && row.result.reason.as_deref() == Some("source_file_changed")),
            "{rows:?}"
        );
        assert!(
            store
                .job_inventory_inputs(&job.id, None, 10)
                .await?
                .is_empty()
        );
        for path in paths {
            ensure!(
                fs::read(root.join(path))? == before,
                "legacy replay changed the replacement at {path}"
            );
        }
        Ok(())
    })
}

#[tokio::test]
async fn saved_duplicate_rule_always_compares_the_whole_effective_folder() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Child"))?;
    write_wav(&root.join("Inbox/one.wav"), None)?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let scheduled = json!({
        "directory":"Inbox",
        "actions":[{"action":{"kind":"find_duplicates","duplicates":{}}, "schedules":[{"time":"13:30"}]}]
    });
    let (status, _) = request(&app, "POST", "/api/sources", scheduled.clone()).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let source = create_source(
        &app,
        json!({
            "directory":"Inbox",
            "actions":[{"action":{"kind":"find_duplicates","duplicates":{}}, "scope":"incremental"}]
        }),
    )
    .await?;
    let endpoint = format!("/api/sources/{}", source["id"].as_str().unwrap());
    let (status, _) = request(&app, "PUT", &endpoint, scheduled).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    create_source(&app, json!({"directory":"Inbox/Child"})).await?;
    let path = format!(
        "/api/sources/{}/run/find_duplicates",
        source["id"].as_str().unwrap()
    );
    let (status, queued) = request(&app, "POST", &path, Value::Null).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    finish(&app, queued["id"].as_str().unwrap()).await?;

    write_wav(&root.join("Inbox/two.wav"), None)?;
    write_wav(&root.join("Inbox/Child/excluded.wav"), None)?;
    let (status, queued) = request(&app, "POST", &path, Value::Null).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let job = finish(&app, queued["id"].as_str().unwrap()).await?;
    let rows = items(&app, &job).await?;
    assert_eq!(
        rows.iter()
            .map(|item| item.result.path.as_str())
            .collect::<Vec<_>>(),
        ["Inbox/one.wav", "Inbox/two.wav"]
    );
    let (status, groups) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/duplicates", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{groups}");
    assert_eq!(groups.as_array().unwrap().len(), 1);
    assert_eq!(groups[0]["files"].as_array().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn discovery_archives_only_new_files_after_tagging_replaces_their_inode() -> Result<()> {
    use std::sync::Arc;

    use sqlx::{Connection, SqliteConnection};
    use tokio::sync::Notify;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let old = "Inbox/already-imported.wav";
    write_wav(&root.join(old), Some("Already imported"))?;
    let old_bytes = fs::read(root.join(old))?;
    let url = format!("sqlite://{}", root.join("sources.db").display());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let providers = Providers::with_endpoints(&endpoint, &endpoint, &endpoint)?;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixtures = Router::new().fallback({
        let started = started.clone();
        let release = release.clone();
        move |uri: Uri| {
            let started = started.clone();
            let release = release.clone();
            async move {
                if uri.path() == "/ws/2/recording" {
                    started.notify_one();
                    release.notified().await;
                }
                tag_metadata(uri).await
            }
        }
    });
    let server = tokio::spawn(async { axum::serve(listener, fixtures).await });
    let app = router(
        Application::start(root.clone(), Store::connect(&url).await?, providers),
        root.join("web"),
    );
    let (status, initial) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{initial}");
    finish(&app, initial["id"].as_str().unwrap()).await?;
    let source = create_source(&app, json!({
        "directory":"Inbox",
        "grace_seconds":0,
        "actions":[
            {"enabled":true, "on_discovery":true, "action":{"kind":"archive_music","archive_music":{
                "mode":"full",
                "tracks":{"filename_template":"{album} - {title}","include_album_tracks":true}
            }}},
            {"enabled":true, "on_discovery":true, "action":{"kind":"tag","tagging":{"fields":["album"]}}}
        ]
    })).await?;
    let before = "Inbox/song.wav";
    let after = "Inbox/Fixture Album - Revised externally.wav";
    write_wav(&root.join(before), Some("Revised externally"))?;
    let imported = scan(&app, source["id"].as_str().unwrap()).await?;
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;
    let runs = jobs(&app).await?;
    let tag = runs.iter().find(|job| job.kind == JobKind::Tag).unwrap();
    let archive = runs
        .iter()
        .find(|job| job.kind == JobKind::ArchiveMusic)
        .unwrap();
    assert_eq!(tag.status, JobStatus::Running);
    assert_eq!(archive.status, JobStatus::Queued);
    let options = archive.archive_music.as_ref().unwrap();
    assert_eq!(options.mode, ArchiveMode::Database);
    assert!(!options.include_target_extras);
    assert_eq!(
        source["config"]["actions"][0]["action"]["archive_music"]["mode"],
        "full"
    );
    release.notify_one();
    let tagged = finish(&app, &tag.id).await?;
    let archived = finish(&app, &archive.id).await?;
    assert_eq!(tagged.updated, 1, "{:?}", items(&app, &tagged).await?);
    assert_eq!(archived.updated, 1, "{:?}", items(&app, &archived).await?);
    let results = items(&app, &archived).await?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result.path, before);
    assert_eq!(results[0].result.actual_path, after);
    let discovered_file = items(&app, &imported)
        .await?
        .into_iter()
        .find(|row| row.result.path == before)
        .and_then(|row| row.file_id)
        .context("new file's stable ID")?;
    assert_eq!(
        results[0].file_id.as_deref(),
        Some(discovered_file.as_str())
    );
    assert!(!root.join(before).exists());
    assert!(root.join(after).is_file());
    assert_eq!(fs::read(root.join(old))?, old_bytes);
    let mut db = SqliteConnection::connect(&url).await?;
    let archive_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM source_action_seen WHERE action = 'archive_music'",
    )
    .fetch_one(&mut db)
    .await?;
    assert_eq!(archive_rows, 0);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn earlier_archive_reports_missing_fields_even_with_a_later_tag_claim() -> Result<()> {
    use musicdrawer::infrastructure::monitor;
    use rustix::fs::{FlockOperation, flock};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let path = "Inbox/Missing.wav";
    write_wav(&root.join(path), Some("Song"))?;
    let version = monitor::version(&root, path)?;
    let file = fs::File::open(root.join(path))?;
    flock(&file, FlockOperation::LockExclusive)?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let source = create_source(
        &app,
        json!({
            "directory":"Inbox","grace_seconds":0,"actions":[
                {"action":{"kind":"archive_music","archive_music":{
                    "tracks":{"filename_template":"{track} - {title}","include_album_tracks":true,
                        "custom_filename":true,"skip_missing_filename":true}
                }}},
                {"action":{"kind":"tag","tagging":{"fields":["title"]}}}
            ]
        }),
    )
    .await?;
    let id = source["id"].as_str().unwrap();
    let run = |kind: &str| format!("/api/sources/{id}/run/{kind}");
    let (status, archive) = request(&app, "POST", &run("archive_music"), Value::Null).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{archive}");
    let archive: Job = serde_json::from_value(archive)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !store.deferred_file(&archive.id, path).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let (status, tag) = request(&app, "POST", &run("tag"), Value::Null).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{tag}");
    let tag: Job = serde_json::from_value(tag)?;
    let key = store.root_key(&tag.id).await?.unwrap();
    assert_eq!(
        store
            .claim_source_page(&tag, &key, &[(path.to_owned(), version)])
            .await?,
        [path]
    );
    store.seal_automation(&tag.id).await?;
    assert_eq!(
        store.snapshot(&tag.id).await?.unwrap().status,
        JobStatus::Queued
    );
    flock(&file, FlockOperation::Unlock)?;
    let archived = finish(&app, &archive.id).await?;
    assert_eq!(archived.missing_tags, 1);
    assert_eq!(items(&app, &archived).await?[0].result.missing, ["track"]);
    assert_eq!(finish(&app, &tag.id).await?.unchanged, 1);
    assert!(root.join(path).is_file());
    Ok(())
}

#[tokio::test]
async fn source_tag_retry_reinspects_in_place_edits_and_leaves_replacements_alone() -> Result<()> {
    use lofty::prelude::TaggedFileExt;
    use musicdrawer::domain::jobs::ItemStatus;
    use std::os::unix::fs::MetadataExt;
    use tokio::sync::Notify;

    for in_place in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("Inbox"))?;
        let path = root.join("Inbox/song.wav");
        write_wav(&path, Some("Revised externally"))?;
        let original_inode = fs::metadata(&path)?.ino();

        let started = std::sync::Arc::new(Notify::new());
        let resume = std::sync::Arc::new(Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let providers = Providers::with_endpoints(&endpoint, &endpoint, &endpoint)?;
        let fixtures = Router::new().fallback({
            let started = started.clone();
            let resume = resume.clone();
            move |uri: Uri| {
                let started = started.clone();
                let resume = resume.clone();
                async move {
                    if uri.path() == "/ws/2/recording" {
                        started.notify_one();
                        resume.notified().await;
                    }
                    tag_metadata(uri).await
                }
            }
        });
        let server = tokio::spawn(async { axum::serve(listener, fixtures).await });
        let app = router(
            Application::start(
                root.clone(),
                Store::connect("sqlite::memory:").await?,
                providers,
            ),
            root.join("web"),
        );
        let source = create_source(
            &app,
            json!({"directory":"Inbox", "actions":[
                {"action":{"kind":"tag","tagging":{"fields":["album"]}}}
            ]}),
        )
        .await?;
        let (status, queued) = request(
            &app,
            "POST",
            &format!("/api/sources/{}/run/tag", source["id"].as_str().unwrap()),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;

        let changed = root.join("external.wav");
        write_wav(&changed, Some("Externally edited title"))?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Externally edited title".into());
        tag.set_artist("Artist".into());
        tag.set_album("External album".into());
        tag.save_to_path(&changed, WriteOptions::default())?;
        let external_bytes = fs::read(&changed)?;
        if in_place {
            fs::write(&path, &external_bytes)?;
            assert_eq!(fs::metadata(&path)?.ino(), original_inode);
        } else {
            fs::rename(&changed, &path)?;
            assert_ne!(fs::metadata(&path)?.ino(), original_inode);
        }
        resume.notify_one();

        let job = finish(&app, queued["id"].as_str().unwrap()).await?;
        let rows = items(&app, &job).await?;
        assert_eq!(rows.len(), 1);
        if in_place {
            assert_eq!(rows[0].result.status, ItemStatus::Unchanged, "{rows:?}");
            assert_eq!(
                rows[0]
                    .current
                    .as_ref()
                    .unwrap()
                    .media
                    .as_ref()
                    .unwrap()
                    .album
                    .as_deref(),
                Some("External album")
            );
        } else {
            assert_eq!(
                rows[0].result.reason.as_deref(),
                Some("source_file_changed"),
                "{rows:?}"
            );
        }
        assert_eq!(fs::read(&path)?, external_bytes, "in_place={in_place}");
        let tagged = lofty::read_from_path(&path)?;
        assert_eq!(
            tagged.primary_tag().unwrap().album().as_deref(),
            Some("External album")
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn source_archive_rereads_frozen_audio_and_lyrics_and_rejects_replacement() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let edited = "Inbox/Edited.wav";
    let lyrics = "Inbox/Lyrics.wav";
    let replaced = "Inbox/Replaced.wav";
    let paths = [edited, lyrics, replaced];
    for (path, title) in paths
        .into_iter()
        .zip(["Before", "Lyrics Title", "Old File"])
    {
        write_wav(&root.join(path), Some(title))?;
    }
    fs::write(root.join("Inbox/Lyrics.lrc"), "[00:00.00]old\n")?;
    let locked = paths
        .map(|path| fs::File::open(root.join(path)))
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;
    for file in &locked {
        flock(file, FlockOperation::LockExclusive)?;
    }

    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let source = create_source(
        &app,
        json!({"directory":"Inbox","grace_seconds":0,"actions":[
            {"action":{"kind":"archive_music","archive_music":in_place_archive("{title}")}}
        ]}),
    )
    .await?;
    let (status, queued) = request(
        &app,
        "POST",
        &format!(
            "/api/sources/{}/run/archive_music",
            source["id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let id = queued["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for path in paths {
            while !store.deferred_file(id, path).await? {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(store.job_inventory_inputs(id, None, 10).await?.is_empty());
    for path in paths {
        assert!(store.source_version(id, path).await?.is_none());
    }

    let scratch = root.join("scratch.wav");
    write_wav(&scratch, Some("After Edit"))?;
    fs::write(root.join(edited), fs::read(&scratch)?)?;
    let latest_lyrics = "[00:01.25]now with new lyrics\n";
    fs::write(root.join("Inbox/Lyrics.lrc"), latest_lyrics)?;
    write_wav(&scratch, Some("Foreign Replacement"))?;
    let foreign = fs::read(&scratch)?;
    fs::rename(&scratch, root.join(replaced))?;
    for file in &locked {
        flock(file, FlockOperation::Unlock)?;
    }

    let done = finish(&app, id).await?;
    assert_eq!((done.updated, done.skipped), (2, 1), "{done:?}");
    assert!(root.join("Inbox/After Edit.wav").is_file());
    assert!(root.join("Inbox/Lyrics Title.wav").is_file());
    assert_eq!(
        fs::read_to_string(root.join("Inbox/Lyrics Title.lrc"))?,
        latest_lyrics
    );
    assert!(store.source_version(id, lyrics).await?.is_none());
    assert_eq!(fs::read(root.join(replaced))?, foreign);
    assert!(items(&app, &done).await?.iter().any(|row| {
        row.result.path == replaced && row.result.reason.as_deref() == Some("source_file_changed")
    }));
    Ok(())
}

#[tokio::test]
async fn source_and_album_capture_report_discovery_errors_with_their_operations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = root.join("Inbox/Denied");
    let denied_file = root.join("Inbox/Unreadable.wav");
    fs::create_dir_all(&album)?;
    fs::create_dir(root.join("Library"))?;
    write_wav(&album.join("track.wav"), None)?;
    write_wav(&denied_file, None)?;
    symlink(&denied_file, root.join("Inbox/Alias.wav"))?;

    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let source = create_source(
        &app,
        json!({
            "directory": "Inbox",
            "actions": [{"action":{"kind":"archive_music","archive_music":in_place_archive("{title}")}}]
        }),
    )
    .await?;
    let mode = fs::metadata(&album)?.permissions();
    fs::set_permissions(&denied_file, fs::Permissions::from_mode(0o000))?;
    fs::set_permissions(&album, fs::Permissions::from_mode(0o000))?;
    let run = async {
        if fs::read_dir(&album).is_ok() || fs::File::open(&denied_file).is_ok() {
            return Ok(());
        }
        let source_id = source["id"].as_str().context("missing source ID")?;
        let source_archive = format!("/api/sources/{source_id}/run/archive_music");
        let archive = json!({
            "kind": "archive_albums",
            "directory": "Inbox",
            "archive_albums": {"destination":"Library", "directory_template":"{album}"}
        });
        for (url, payload) in [(&*source_archive, Value::Null), ("/api/jobs", archive)] {
            let (status, body) = request(&app, "POST", url, payload).await?;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let id = body["id"].as_str().context("missing job ID")?;
            let job = finish(&app, id).await?;
            let rows = items(&app, &job).await?;
            assert_eq!(rows.len(), 2, "{rows:?}");
            for row in rows {
                assert_eq!(row.result.reason.as_deref(), Some("discovery_failed"));
                let (status, body) = request(
                    &app,
                    "GET",
                    &format!("/api/jobs/{id}/items/{}/details", row.id),
                    Value::Null,
                )
                .await?;
                assert_eq!(status, StatusCode::OK, "{body}");
                let details: JobFileDetails = serde_json::from_value(body)?;
                let [error] = details.file_errors.as_slice() else {
                    anyhow::bail!("expected one discovery error: {details:?}");
                };
                assert_eq!(error.stage, FileErrorStage::Discover);
                let operation = match row.result.path.as_str() {
                    "Inbox/Denied" => "directory",
                    "Inbox/Unreadable.wav" => "open audio during discovery",
                    path => anyhow::bail!("unexpected discovery path: {path}"),
                };
                assert!(error.message.contains(operation), "{error:?}");
                assert!(error.message.contains("Permission denied"), "{error:?}");
                assert!(!error.message.contains(root.to_str().unwrap()), "{error:?}");
            }
        }
        Ok(())
    }
    .await;
    fs::set_permissions(&album, mode)?;
    run
}
