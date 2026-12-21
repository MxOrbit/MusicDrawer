use super::*;
use axum::{Json, extract::Query, routing::get};
use musicdrawer::domain::tagging::TagField;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Notify;

const DOWNLOAD: &str = "/api/refinement/lyrics/jobs";
const LRC: &str = "[00:00.00]夜空中闪烁的星星\n[00:01.00]照亮了回家的路";

async fn serve(service: Router) -> Result<Providers> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async { axum::serve(listener, service).await });
    Providers::with_endpoints(&base, &base, &base)
}

fn row() -> Value {
    json!({"id":123, "trackName":"Song", "artistName":"Artist", "albumName":"Album",
        "duration":0.1, "syncedLyrics":LRC})
}

#[tokio::test]
async fn independent_search_filters_real_bodies_and_prefers_timed_duplicates() -> Result<()> {
    let service = Router::new().route("/api/search", get(|Query(q): Query<HashMap<String,String>>| async move {
        assert_eq!(q["track_name"], "A & B");
        assert_eq!(q.get("artist_name").map(String::as_str), Some("Artist"));
        assert_eq!(q.len(), 2);
        Json(json!([
            {"trackName":"First","plainLyrics":"夜空中闪烁的星星\n照亮了回家的路"},
            row(), row(),
            {"trackName":"Another","plainLyrics":"[ti:夜空中闪烁的星星]\nこの道を歩いていこう\n君と一緒に"},
            {"trackName":"Another","plainLyrics":"너와 함께 걷는 이 길이 아름다워"},
            {"trackName":"Another","plainLyrics":"I remember all the places we used to go when we were young and all the things we used to do together"},
            {"trackName":"Another","plainLyrics":"[la:fr]\nJe chante"},
            {"trackName":"Another","plainLyrics":"[ar:君と一緒に]\nOh"},
            {"trackName":"Another","plainLyrics":"[la:eng]\n君と一緒に歩こう"},
            {"trackName":"Another","plainLyrics":"[00:00.00]"},
            {"trackName":"Another","plainLyrics":"[la:en]\n[la:zh]\nConflicting"},
            {"trackName":"Another","plainLyrics":"Not a song","instrumental":true}
        ]))
    }));
    let fixture = Fixture::new(serve(service).await?).await?;
    let uri = "/api/refinement/lyrics?title=A%20%26%20B&artist=Artist";
    let (status, results) = fixture.json("GET", uri, Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    let rows = results.as_array().unwrap();
    assert_eq!(rows.len(), 6, "{results}");
    assert_eq!(
        rows[0],
        json!({"source":"lrclib","source_url":"https://lrclib.net/tracks/123","title":"Song","artist":"Artist",
        "album":"Album","timed":true,"language":"zho","duration_ms":100,"text":LRC})
    );
    assert!(rows.iter().any(|row| row["language"].is_null()));
    for code in ["zho", "jpn", "kor", "eng", "fra", "spa"] {
        let (status, results) = fixture
            .json("GET", &format!("{uri}&language={code}"), Value::Null)
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            results.as_array().unwrap().len(),
            usize::from(code != "spa"),
            "{code}: {rows:?}"
        );
        if code != "spa" {
            assert_eq!(results[0]["language"], code);
        }
    }
    for params in [
        "title=%20",
        "title=A&language=zh",
        "title=A&language=xyz",
        "artist=A",
    ] {
        let (status, _) = fixture
            .json(
                "GET",
                &format!("/api/refinement/lyrics?{params}"),
                Value::Null,
            )
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    Ok(())
}

async fn target(fixture: &Fixture) -> Result<Value> {
    write_wav(&fixture.root.path().join(FIRST), "Song", None)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let file = fixture.file_by_id(&id).await?;
    Ok(
        json!({"file_id":id, "revision":file.revision, "title":"Song", "artist":"Artist", "language":"zho"}),
    )
}

async fn enqueue(fixture: &Fixture, request: &Value) -> Result<Job> {
    let (status, response) = fixture.json("POST", DOWNLOAD, request.clone()).await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "enqueue: {status} {response}"
    );
    let job: Job = serde_json::from_value(response)?;
    assert_eq!(job.kind, JobKind::Refine);
    assert_eq!(job.selected_count, Some(1));
    Ok(job)
}

#[tokio::test]
async fn automatic_download_checks_identity_before_dedup_and_appends_once() -> Result<()> {
    let service = Router::new().route(
        "/api/search",
        get(|| async {
            let mut wrong_artist = row();
            wrong_artist["artistName"] = json!("Different");
            let mut wrong_title = row();
            wrong_title["trackName"] = json!("Song (Live)");
            let mut long = row();
            long["duration"] = json!(200);
            let mut late = row();
            late["syncedLyrics"] = json!("[00:50.00]时间轴超出了歌曲长度");
            Json(json!([wrong_artist, wrong_title, long, late, row(), row()]))
        }),
    );
    let fixture = Fixture::new(serve(service).await?).await?;
    let sidecar = fixture.root.path().join(FIRST).with_extension("ja.lrc");
    fs::write(&sidecar, "君と一緒に歩こう")?;
    let mut request = target(&fixture).await?;
    let id = request["file_id"].as_str().unwrap().to_owned();
    let job = enqueue(&fixture, &request).await?;
    let (job, items) = fixture.job_results(&job.id, JobStatus::Completed).await?;
    assert_eq!(job.updated, 1, "{items:?}");
    assert_eq!(items[0].result.updated_fields, [TagField::Lyrics]);
    let after = fixture.file_by_id(&id).await?;
    assert_eq!(after.lyric_versions.len(), 3);
    assert!(
        after
            .lyric_versions
            .iter()
            .any(|v| v.language.as_deref() == Some("zho") && v.text.as_deref() == Some(LRC))
    );
    assert!(
        after
            .lyric_versions
            .iter()
            .any(|v| v.text.as_deref() == Some("Embedded lyrics"))
    );
    assert_eq!(fs::read_to_string(sidecar)?, "君と一緒に歩こう");
    assert_eq!(
        fixture.json("POST", DOWNLOAD, request.clone()).await?.0,
        StatusCode::CONFLICT
    );
    request["revision"] = json!(after.revision);
    let repeat = enqueue(&fixture, &request).await?;
    let job = fixture
        .wait_job_status(&repeat.id, JobStatus::Completed)
        .await?;
    assert_eq!(job.unchanged, 1);
    assert_eq!(fixture.file_by_id(&id).await?.revision, after.revision);
    Ok(())
}

async fn paused_provider(start: Arc<Notify>, release: Arc<Notify>) -> Result<Providers> {
    serve(Router::new().route(
        "/api/search",
        get(move || {
            let (start, release) = (start.clone(), release.clone());
            async move {
                start.notify_one();
                release.notified().await;
                Json(json!([row()]))
            }
        }),
    ))
    .await
}

#[tokio::test]
async fn persisted_lookup_restarts_with_its_original_revision_and_language() -> Result<()> {
    for changed in [false, true] {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        fs::create_dir(path.join("Inbox"))?;
        let db = format!("sqlite://{}", path.join("jobs.db").display());
        let store = Store::connect(&db).await?;
        let started = Arc::new(Notify::new());
        let providers = paused_provider(started.clone(), Arc::new(Notify::new())).await?;
        let app = Application::start(path.clone(), store.clone(), providers);
        let mut fixture = Fixture {
            root,
            router: router(app.clone(), path.join("web")),
            store,
        };
        let request = target(&fixture).await?;
        let job = enqueue(&fixture, &request).await?;
        tokio::time::timeout(Duration::from_secs(3), started.notified()).await?;
        tokio::time::timeout(Duration::from_secs(5), app.shutdown()).await?;
        if changed {
            change_tags(&path.join(FIRST), |tag| tag.set_comment("New edit".into()))?;
        }
        let service = Router::new().route(
            "/api/search",
            get(|| async {
                let mut japanese = row();
                japanese["syncedLyrics"] = json!("[00:00.00]君と一緒に歩こう");
                let mut chinese = row();
                chinese["syncedLyrics"] = Value::Null;
                chinese["plainLyrics"] = json!("夜空中闪烁的星星");
                Json(json!([japanese, chinese]))
            }),
        );
        fixture.store = Store::connect(&db).await?;
        let reopened =
            Application::start(path.clone(), fixture.store.clone(), serve(service).await?);
        fixture.router = router(reopened, path.join("web"));
        if changed {
            let (_, items) = fixture.job_results(&job.id, JobStatus::Failed).await?;
            assert_eq!(
                items[0].result.reason.as_deref(),
                Some("refinement_changed")
            );
            assert_eq!(fixture.file(FIRST).await?.lyric_versions.len(), 1);
        } else {
            let (job, _) = fixture.job_results(&job.id, JobStatus::Completed).await?;
            assert_eq!(job.updated, 1);
            let file = fixture.file(FIRST).await?;
            assert_eq!(file.lyric_versions.len(), 2);
            assert!(
                file.lyric_versions
                    .iter()
                    .any(|v| !v.timed && v.language.as_deref() == Some("zho"))
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn lookup_runs_off_request_and_rechecks_locks_and_revision_after_network() -> Result<()> {
    for lock in [true, false] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fixture =
            Fixture::new(paused_provider(started.clone(), release.clone()).await?).await?;
        let request = target(&fixture).await?;
        let job =
            tokio::time::timeout(Duration::from_secs(3), enqueue(&fixture, &request)).await??;
        tokio::time::timeout(Duration::from_secs(3), started.notified()).await?;
        let path = fixture.root.path().join(FIRST);
        if lock {
            let update = json!({"file_id":request["file_id"],"revision":request["revision"],
                "expected":[],"locked_fields":["lyrics"]});
            let (status, body) = fixture
                .json("POST", "/api/refinement/locks", update)
                .await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                fixture.json("POST", DOWNLOAD, request).await?,
                (StatusCode::CONFLICT, json!({"code":"lyrics_locked"}))
            );
        } else {
            change_tags(&path, |tag| tag.set_title("Changed concurrently".into()))?;
        }
        let current = fs::read(&path)?;
        release.notify_one();
        let (_, items) = fixture.job_results(&job.id, JobStatus::Failed).await?;
        assert_eq!(
            items[0].result.reason.as_deref(),
            Some("refinement_changed")
        );
        assert_eq!(fs::read(path)?, current);
    }
    Ok(())
}

#[tokio::test]
async fn duplicate_jobs_for_one_revision_cannot_append_twice() -> Result<()> {
    let ready = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = ready.clone();
    let service = Router::new().route(
        "/api/search",
        get(move || {
            let gate = gate.clone();
            async move {
                let _permit = gate.acquire().await.unwrap();
                Json(json!([row()]))
            }
        }),
    );
    let fixture = Fixture::new(serve(service).await?).await?;
    let request = target(&fixture).await?;
    let first = enqueue(&fixture, &request).await?;
    let second = enqueue(&fixture, &request).await?;
    ready.add_permits(1);
    let mut outcomes = Vec::new();
    for id in [first.id, second.id] {
        let job = fixture.wait_terminal(&id).await?;
        outcomes.push((job.updated, job.failed));
    }
    outcomes.sort();
    assert_eq!(outcomes, [(0, 1), (1, 0)]);
    assert_eq!(fixture.file(FIRST).await?.lyric_versions.len(), 2);
    Ok(())
}

#[tokio::test]
async fn no_match_and_provider_failure_are_distinct_and_preserve_audio() -> Result<()> {
    let service = Router::new().route(
        "/api/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            if q["track_name"] == "Error" {
                return Json(json!({"error":"invalid upstream response"}));
            }
            let mut other = row();
            other["syncedLyrics"] = json!("[00:00.00]另一首歌曲的歌词");
            Json(json!([row(), other]))
        }),
    );
    let fixture = Fixture::new(serve(service).await?).await?;
    let mut request = target(&fixture).await?;
    for (title, status, reason) in [
        ("Song", JobStatus::Completed, "lyrics_no_match"),
        ("Unrelated", JobStatus::Completed, "lyrics_no_match"),
        ("Error", JobStatus::Failed, "lyrics_lookup_failed"),
    ] {
        request["title"] = json!(title);
        let job = enqueue(&fixture, &request).await?;
        let (_, items) = fixture.job_results(&job.id, status).await?;
        assert_eq!(items[0].result.reason.as_deref(), Some(reason));
        assert_eq!(fixture.file(FIRST).await?.revision, request["revision"]);
    }
    Ok(())
}
