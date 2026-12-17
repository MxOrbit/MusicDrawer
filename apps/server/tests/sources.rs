use std::{
    fs,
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
use musicdrawer::domain::jobs::{RunResult, RunStatus};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{InventoryChange, JobFile},
        jobs::{Job, JobKind, JobStatus},
        organization::ArchiveMode,
        sources::{Source, Trigger},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "sources/busy_files.rs"]
mod busy_files;
#[path = "sources/imported.rs"]
mod imported;
#[path = "sources/listener.rs"]
mod listener;
#[path = "sources/plan_runs.rs"]
mod plan_runs;
#[path = "sources/plans.rs"]
mod plans;
use plans::{inline_step, plan, run_path, source_config};

const OFFLINE: &str = "http://127.0.0.1:0";

fn app(root: &Path, store: Store) -> Result<Router> {
    Ok(router(
        Application::start(
            root.to_owned(),
            store,
            Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
        ),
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

async fn create_source(app: &Router, config: Value) -> Result<Source> {
    let (status, source) = request(app, "POST", "/api/sources", config).await?;
    ensure!(
        status == StatusCode::CREATED,
        "create source: {status} {source}"
    );
    Ok(serde_json::from_value(source)?)
}

async fn update_source(
    app: &Router,
    source: &Source,
    config: Value,
) -> Result<(Source, Vec<String>)> {
    let (status, body) = request(
        app,
        "PUT",
        &format!("/api/sources/{}", source.id),
        json!({"revision":source.revision,"config":config}),
    )
    .await?;
    ensure!(status == StatusCode::OK, "update source: {status} {body}");
    let affected = serde_json::from_value(body["affected_runs"].clone())?;
    Ok((serde_json::from_value(body)?, affected))
}

async fn list_sources(app: &Router) -> Result<Vec<Source>> {
    let (status, body) = request(app, "GET", "/api/sources", Value::Null).await?;
    ensure!(status == StatusCode::OK, "list sources: {status} {body}");
    Ok(serde_json::from_value(body)?)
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

fn item_paths(rows: &[JobFile]) -> Vec<&str> {
    rows.iter().map(|row| row.result.path.as_str()).collect()
}

async fn finish(app: &Router, id: &str) -> Result<Job> {
    finish_with_status(app, id, JobStatus::Completed).await
}

async fn finish_with_status(app: &Router, id: &str, expected: JobStatus) -> Result<Job> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, body) =
                request(app, "GET", &format!("/api/jobs/{id}"), Value::Null).await?;
            ensure!(status == StatusCode::OK, "get job: {status} {body}");
            let job: Job = serde_json::from_value(body)?;
            if job.run_status.state.is_terminal() {
                let expected_run = RunStatus::from(expected);
                assert_eq!(
                    (job.run_status.state, job.run_status.result),
                    (expected_run.state, expected_run.result),
                    "{job:?}"
                );
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?
}

fn scan_step() -> Value {
    json!({"id":"scan","task":{"kind":"scan"},"mode":"whole_directory"})
}

fn scan_plan() -> Value {
    plan("scan", [scan_step()])
}

fn tag_step(id: &str, fields: &[&str], mode: &str) -> Value {
    inline_step(
        id,
        json!({"kind":"tag","tagging":{"catalogs":["musicbrainz"],"fields":fields}}),
        mode,
    )
}

fn archive_step(id: &str, options: Value, mode: &str) -> Value {
    inline_step(
        id,
        json!({"kind":"archive_music","archive_music":options}),
        mode,
    )
}

async fn submit(app: &Router, path: &str, config: Value) -> Result<Job> {
    let (status, body) = request(app, "POST", path, config).await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "submit {path}: {status} {body}"
    );
    Ok(serde_json::from_value(body)?)
}

async fn run(app: &Router, source: &Source, plan: &str, trigger: &str) -> Result<Job> {
    let job = submit(app, &run_path(source, plan, trigger), Value::Null).await?;
    let origin = job.origin.as_ref().context("plan run origin")?;
    assert_eq!(origin.source_id, source.id);
    assert_eq!(origin.plan_id, plan);
    assert_eq!(origin.trigger_id, trigger);
    assert_eq!(origin.trigger, Trigger::Manual);
    Ok(job)
}

async fn scan(app: &Router, source: &Source) -> Result<Job> {
    let job = run(app, source, "scan", "daily").await?;
    assert_eq!(job.kind, JobKind::Scan);
    finish(app, &job.id).await
}

async fn wait_for_deferred(store: &Store, job: &Job, paths: &[&str]) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for path in paths {
            while !store.deferred_file(&job.id, path).await? {
                let state = store.snapshot(&job.id).await?.context("job disappeared")?;
                ensure!(
                    !state.run_status.state.is_terminal(),
                    "{state:?} finished before {path} waited"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .with_context(|| format!("job {} to wait for {paths:?}", job.id))?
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
async fn sources_default_to_no_plans_and_a_scan_plan_refreshes_nested_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Disc"))?;
    let path = "Inbox/Disc/first.wav";
    write_wav(&root.join(path), Some("Imported"))?;
    write_wav(&root.join("outside.wav"), None)?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    assert_eq!(
        request(&app, "GET", "/api/sources", Value::Null).await?,
        (StatusCode::OK, json!([]))
    );

    let source = create_source(&app, json!({"directory":"Inbox"})).await?;
    assert_eq!(source.revision, 1);
    let mut defaults = source_config("Inbox", 300, []);
    defaults["quiet"] = json!({"mode":"source","seconds":10,"include_ignored":false});
    assert_eq!(serde_json::to_value(&source.config)?, defaults);
    assert!(jobs(&app).await?.is_empty());

    let (source, affected) =
        update_source(&app, &source, source_config("Inbox", 300, [scan_plan()])).await?;
    assert_eq!(source.revision, 2);
    assert!(affected.is_empty());
    assert_eq!(list_sources(&app).await?, std::slice::from_ref(&source));

    let first = scan(&app, &source).await?;
    let rows = items(&app, &first).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, path);
    assert_eq!(
        rows[0].result.observation,
        Some(InventoryChange::Discovered)
    );
    let file = root.join(path);
    write_wav(&file, Some("Revised externally"))?;
    let updated = scan(&app, &source).await?;
    let rows_after_edit = items(&app, &updated).await?;
    assert_eq!(rows_after_edit.len(), 1);
    assert_eq!(rows_after_edit[0].file_id, rows[0].file_id);
    assert_eq!(
        rows_after_edit[0].result.observation,
        Some(InventoryChange::Updated)
    );
    let media = rows_after_edit[0]
        .current
        .as_ref()
        .unwrap()
        .media
        .as_ref()
        .unwrap();
    assert_eq!(media.title.as_deref(), Some("Revised externally"));

    let repeat = scan(&app, &source).await?;
    assert_eq!(
        items(&app, &repeat).await?[0].result.observation,
        Some(InventoryChange::Unchanged)
    );
    assert_eq!(jobs(&app).await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn source_routes_validate_configuration_and_root_affinity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    fs::create_dir(root.join("Destination"))?;
    symlink("Destination", root.join("Link"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let primary = app(&root, store.clone())?;
    for directory in ["../", "Link"] {
        let (status, body) = request(
            &primary,
            "POST",
            "/api/sources",
            source_config(directory, 0, []),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    for (time, timezone) in [("25:00", "UTC"), ("09:30", "Mars/Olympus_Mons")] {
        let mut invalid = scan_plan();
        invalid["triggers"][0]["schedule"] =
            json!({"kind":"daily","time":time,"timezone":timezone});
        let (status, body) = request(
            &primary,
            "POST",
            "/api/sources",
            source_config("Inbox", 0, [invalid]),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    for options in [
        in_place_archive("{bogus}"),
        json!({"tracks":{"destination":"Link"}}),
    ] {
        let invalid = plan("archive", [archive_step("archive", options, "full")]);
        let (status, body) = request(
            &primary,
            "POST",
            "/api/sources",
            source_config("Inbox", 0, [invalid]),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let mut invalid = scan_plan();
    invalid["steps"][0]["mode"] = json!("imported");
    let (status, body) = request(
        &primary,
        "POST",
        "/api/sources",
        source_config("Inbox", 0, [invalid]),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let source = create_source(&primary, source_config("Inbox", 0, [scan_plan()])).await?;
    let path = format!("/api/sources/{}", source.id);
    let mut config = serde_json::to_value(&source.config)?;
    config["directory"] = json!("Destination");
    assert_eq!(
        request(
            &primary,
            "PUT",
            &path,
            json!({"revision": source.revision, "config": config})
        )
        .await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"source_directory_locked"})
        )
    );
    config["directory"] = json!("Inbox");
    config["grace_seconds"] = json!(10);
    let (updated, affected) = update_source(&primary, &source, config.clone()).await?;
    assert_eq!(updated.revision, 2);
    assert_eq!(serde_json::to_value(&updated.config)?, config);
    assert!(affected.is_empty());
    assert_eq!(
        list_sources(&primary).await?,
        std::slice::from_ref(&updated)
    );
    let stale = json!({"revision":source.revision,"config":config});
    assert_eq!(
        request(&primary, "PUT", &path, stale).await?.0,
        StatusCode::CONFLICT
    );
    let delete_path = |revision| format!("{path}?revision={revision}");
    assert_eq!(
        request(
            &primary,
            "DELETE",
            &delete_path(source.revision),
            Value::Null
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );

    let other = root.join("Different");
    fs::create_dir_all(other.join("Inbox"))?;
    let different_root = app(&other, store)?;
    let current = json!({"revision":updated.revision,"config":config});
    assert_eq!(
        request(&different_root, "PUT", &path, current.clone()).await?,
        (StatusCode::CONFLICT, json!({"code":"music_root_changed"}))
    );
    let scan_path = run_path(&updated, "scan", "daily");
    assert_eq!(
        request(&different_root, "POST", &scan_path, Value::Null).await?,
        (StatusCode::CONFLICT, json!({"code":"music_root_changed"}))
    );
    assert_eq!(
        request(
            &primary,
            "DELETE",
            &delete_path(updated.revision),
            Value::Null
        )
        .await?,
        (StatusCode::OK, json!({"affected_runs":[]}))
    );
    for (method, path, body) in [
        ("PUT", path.as_str(), current),
        ("DELETE", &delete_path(updated.revision), Value::Null),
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
        let mut scheduled = scan_plan();
        scheduled["triggers"][0]["schedule"]["time"] = json!(time);
        create_source(&app, source_config("Inbox", 0, [scheduled])).await
    })?;

    // The first application runtime has stopped. Add a track while the application is down.
    write_wav(&root.join("Inbox/offline.wav"), None)?;
    runtime()?.block_on(async {
        let app = app(&root, Store::connect(&url).await?)?;
        assert_eq!(list_sources(&app).await?, std::slice::from_ref(&source));
        assert_job_count_stays(&app, 0).await?;
        let job = scan(&app, &source).await?;
        let rows = items(&app, &job).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result.path, "Inbox/offline.wav");
        Ok(())
    })
}

#[tokio::test]
async fn imported_plan_uses_the_nearest_folder_and_accepts_explicit_library_imports() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Child"))?;
    write_wav(&root.join("Inbox/old.wav"), Some("Old"))?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    let initial = submit(&app, "/api/jobs", json!({"kind":"scan"})).await?;
    finish(&app, &initial.id).await?;

    let config = source_config(
        "Inbox",
        0,
        [
            scan_plan(),
            plan("imported", [tag_step("tag", &["title"], "imported")]),
        ],
    );
    let source = create_source(&app, config.clone()).await?;
    let child = create_source(&app, source_config("Inbox/Child", 0, [scan_plan()])).await?;
    assert_eq!(jobs(&app).await?.len(), 1);
    assert_eq!(
        request(&app, "POST", "/api/sources", config).await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"source_directory_in_use"})
        ),
    );

    write_wav(&root.join("Inbox/new.wav"), Some("New"))?;
    write_wav(&root.join("Inbox/Child/child.wav"), Some("Child"))?;
    let imported = run(&app, &source, "imported", "daily").await?;
    let imported = finish(&app, &imported.id).await?;
    assert_eq!(imported.kind, JobKind::Tag);
    assert_eq!(imported.unchanged, 1);
    assert_eq!(
        item_paths(&items(&app, &imported).await?),
        ["Inbox/old.wav"]
    );

    let parent_scan = scan(&app, &source).await?;
    assert_eq!(
        item_paths(&items(&app, &parent_scan).await?),
        ["Inbox/new.wav", "Inbox/old.wav"]
    );
    let child_scan = scan(&app, &child).await?;
    assert_eq!(
        item_paths(&items(&app, &child_scan).await?),
        ["Inbox/Child/child.wav"]
    );

    let manual_path = "Inbox/manual.wav";
    write_wav(&root.join(manual_path), Some("Manual"))?;
    let manual = submit(&app, "/api/jobs", json!({"kind":"scan"})).await?;
    finish(&app, &manual.id).await?;
    let imported = run(&app, &source, "imported", "daily").await?;
    let imported = finish(&app, &imported.id).await?;
    assert_eq!(
        item_paths(&items(&app, &imported).await?),
        [manual_path, "Inbox/new.wav", "Inbox/old.wav"],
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
        let app = app(&root, Store::connect("sqlite::memory:").await?)?;
        create_source(&app, source_config("Inbox/Child", 0, [])).await?;
        create_source(&app, source_config("Library/Child", 0, [])).await?;
        let mut archive = archive_step(
            "archive",
            json!({
                "tracks":{"destination":"Library","directory_template":"","filename_template":"{title}"}
            }),
            mode,
        );
        if mode == "scan" {
            archive["include_target_extras"] = json!(true);
        }
        let source = create_source(
            &app,
            source_config("Inbox", 0, [scan_plan(), plan("archive", [archive])]),
        )
        .await?;
        scan(&app, &source).await?;
        let queued = run(&app, &source, "archive", "daily").await?;
        let done = finish(&app, &queued.id).await?;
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
    let archive = archive_step(
        "archive",
        json!({
            "tracks":{"destination":"Library","directory_template":"","filename_template":"{title}"}
        }),
        "full",
    );
    let source = create_source(
        &app,
        source_config("Parent", 0, [scan_plan(), plan("archive", [archive])]),
    )
    .await?;
    let mut protected_files = Vec::new();
    let mut parent_child = None;
    for base in ["Parent", "Library"] {
        let saved = format!("{base}/Child");
        let changed = format!("{base}/child");
        let configured = if insensitive {
            format!("{base}/cHiLd")
        } else {
            saved.clone()
        };
        let child = create_source(&app, source_config(&configured, 0, [scan_plan()])).await?;
        assert_eq!(child.config.directory, saved);
        if base == "Parent" {
            parent_child = Some(child);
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
                request(&app, "POST", "/api/sources", source_config(&changed, 0, [])).await?,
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

    let parent_scan = scan(&app, &source).await?;
    let rows = items(&app, &parent_scan).await?;
    assert!(
        rows.iter()
            .all(|row| !row.result.path.ends_with("/keep.wav")),
        "{rows:?}"
    );
    let child_scan = scan(&app, &parent_child.context("missing child source")?).await?;
    let child_rows = items(&app, &child_scan).await?;
    assert_eq!(child_rows.len(), 1, "{child_rows:?}");
    assert_eq!(child_rows[0].result.path, protected_files[0].0);
    let queued = run(&app, &source, "archive", "daily").await?;
    let done = finish(&app, &queued.id).await?;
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
        create_source(&app, source_config("Parent/child", 0, [])).await?;
    }
    Ok(())
}

#[tokio::test]
async fn plan_scans_after_tag_failure_and_makes_the_same_id_available_for_import() -> Result<()> {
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
                    StatusCode::FORBIDDEN.into_response()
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
        source_config(
            "Inbox",
            0,
            [
                plan(
                    "organize",
                    [
                        tag_step("tag", &["album"], "whole_directory"),
                        tag_step("prior_import", &["album"], "imported"),
                        scan_step(),
                    ],
                ),
                plan("imported", [tag_step("tag", &["album"], "imported")]),
            ],
        ),
    )
    .await?;
    let queued = run(&app, &source, "organize", "daily").await?;
    let done = finish_with_status(&app, &queued.id, JobStatus::PartiallyFailed).await?;
    let details = plan_runs::workflow(&app, &done).await?;
    let [tag, prior_import, scan] = details.steps.as_slice() else {
        anyhow::bail!("expected whole-directory tag, imported tag and scan steps");
    };
    let prior = &tag.job;
    assert_eq!(prior.run_status.result, Some(RunResult::Failed));
    assert_eq!(prior.failed, 1);
    let failed = items(&app, prior).await?;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].result.path, path);
    assert_eq!(failed[0].result.reason.as_deref(), Some("provider_failed"));
    let file_id = failed[0].file_id.as_deref().context("registered file ID")?;

    assert_eq!(
        prior_import.job.run_status.result,
        Some(RunResult::Succeeded)
    );
    assert!(items(&app, &prior_import.job).await?.is_empty());
    assert_eq!(scan.job.run_status.result, Some(RunResult::Succeeded));
    let scanned_rows = items(&app, &scan.job).await?;
    assert_eq!(scanned_rows.len(), 1);
    assert_eq!(scanned_rows[0].result.path, path);
    assert_eq!(scanned_rows[0].file_id.as_deref(), Some(file_id));

    failing.store(false, Ordering::Relaxed);
    let queued = run(&app, &source, "imported", "daily").await?;
    let tagged = finish(&app, &queued.id).await?;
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

    server.abort();
    Ok(())
}

#[tokio::test]
async fn manual_duplicate_scan_compares_all_files_in_its_directory() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Inbox/Child"))?;
    write_wav(&root.join("Inbox/one.wav"), None)?;
    write_wav(&root.join("outside.wav"), None)?;
    let app = app(&root, Store::connect("sqlite::memory:").await?)?;
    create_source(&app, source_config("Inbox/Child", 0, [])).await?;
    let config = json!({"kind":"find_duplicates","directory":"Inbox","duplicates":{}});
    let first = submit(&app, "/api/jobs", config.clone()).await?;
    let first = finish(&app, &first.id).await?;
    assert_eq!(item_paths(&items(&app, &first).await?), ["Inbox/one.wav"]);

    write_wav(&root.join("Inbox/Child/two.wav"), None)?;
    let queued = submit(&app, "/api/jobs", config).await?;
    let job = finish(&app, &queued.id).await?;
    assert_eq!(
        item_paths(&items(&app, &job).await?),
        ["Inbox/Child/two.wav", "Inbox/one.wav"]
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
async fn earlier_archive_reports_missing_fields_while_a_tag_plan_waits() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let path = "Inbox/Missing.wav";
    write_wav(&root.join(path), Some("Song"))?;
    let file = fs::File::open(root.join(path))?;
    flock(&file, FlockOperation::LockExclusive)?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let archive_step = archive_step(
        "archive",
        json!({
            "tracks": {"filename_template":"{track} - {title}","include_album_tracks":true,
                "custom_filename":true,"skip_missing_filename":true}
        }),
        "full",
    );
    let source = create_source(
        &app,
        source_config(
            "Inbox",
            0,
            [
                plan("archive", [archive_step]),
                plan("tag", [tag_step("tag", &["title"], "whole_directory")]),
            ],
        ),
    )
    .await?;
    let archive = run(&app, &source, "archive", "daily").await?;
    wait_for_deferred(&store, &archive, &[path]).await?;
    let tag = run(&app, &source, "tag", "daily").await?;
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/stats", tag.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["started_at"], Value::Null);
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
            source_config(
                "Inbox",
                0,
                [plan(
                    "tag",
                    [tag_step("tag", &["album"], "whole_directory")],
                )],
            ),
        )
        .await?;
        let queued = run(&app, &source, "tag", "daily").await?;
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

        let job = finish(&app, &queued.id).await?;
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
    let archive = archive_step("archive", in_place_archive("{title}"), "full");
    let source = create_source(
        &app,
        source_config("Inbox", 0, [plan("archive", [archive])]),
    )
    .await?;
    let queued = run(&app, &source, "archive", "daily").await?;
    let id = &queued.id;
    wait_for_deferred(&store, &queued, &paths).await?;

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
    assert_eq!(fs::read(root.join(replaced))?, foreign);
    assert!(items(&app, &done).await?.iter().any(|row| {
        row.result.path == replaced && row.result.reason.as_deref() == Some("source_file_changed")
    }));
    Ok(())
}

#[tokio::test]
async fn manual_and_automated_archive_report_discovery_errors_with_their_operations() -> Result<()>
{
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
    let archive = archive_step("archive", in_place_archive("{title}"), "full");
    let source = create_source(
        &app,
        source_config("Inbox", 0, [plan("archive", [archive])]),
    )
    .await?;
    let mode = fs::metadata(&album)?.permissions();
    fs::set_permissions(&denied_file, fs::Permissions::from_mode(0o000))?;
    fs::set_permissions(&album, fs::Permissions::from_mode(0o000))?;
    let run = async {
        if fs::read_dir(&album).is_ok() || fs::File::open(&denied_file).is_ok() {
            return Ok(());
        }
        let source_archive = run_path(&source, "archive", "daily");
        let archive = json!({
            "kind": "archive_music",
            "directory": "Inbox",
            "archive_music":{"albums":{"destination":"Library", "directory_template":"{album}"}}
        });
        for (url, payload) in [(&*source_archive, Value::Null), ("/api/jobs", archive)] {
            let (status, body) = request(&app, "POST", url, payload).await?;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let id = body["id"].as_str().context("missing job ID")?;
            let job = finish_with_status(&app, id, JobStatus::Failed).await?;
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
