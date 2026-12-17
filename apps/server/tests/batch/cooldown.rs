use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, http::header, response::IntoResponse, routing::get};
use base64::{Engine, engine::general_purpose::STANDARD};
use musicdrawer::domain::jobs::{RunResult, RunState};
use musicdrawer::{
    domain::stats::{JobStatistics, Provider},
    infrastructure::audio,
};
use tokio::{
    net::TcpListener,
    time::{Instant, sleep, timeout},
};

use super::*;

async fn paused_stats(
    app: &Router,
    id: &str,
    ready: impl Fn(&JobStatistics) -> bool,
) -> Result<JobStatistics> {
    timeout(Duration::from_secs(10), async {
        loop {
            let (code, value) =
                request(app, "GET", &format!("/api/jobs/{id}/stats"), Value::Null).await?;
            ensure!(code == StatusCode::OK, "could not read job stats: {value}");
            let stats = serde_json::from_value(value)?;
            if ready(&stats) {
                return Ok(stats);
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

async fn start_job(app: &Router, body: Value) -> Result<Job> {
    let (code, payload) = request(app, "POST", "/api/jobs", body).await?;
    ensure!(
        code == StatusCode::ACCEPTED,
        "could not create job: {payload}"
    );
    Ok(serde_json::from_value(payload)?)
}

#[tokio::test]
async fn cooldown_does_not_block_discovery_or_selection_pages() -> Result<()> {
    for explicit in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let fallback = Arc::new(AtomicUsize::new(0));
        let api = Router::new()
            .route(
                "/ws/2/recording",
                get({
                    let attempts = attempts.clone();
                    move || async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(header::RETRY_AFTER, "600")],
                        )
                    }
                }),
            )
            .fallback({
                let fallback = fallback.clone();
                move || async move {
                    fallback.fetch_add(1, Ordering::SeqCst);
                    StatusCode::BAD_GATEWAY
                }
            });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, api).await });
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let inbox = root.join("Inbox");
        fs::create_dir(&inbox)?;
        let mut inputs = Vec::new();
        for index in 0..141 {
            let path = format!("Inbox/{index:03} - Song.wav");
            let disk = root.join(&path);
            write_wav(&disk, Some("Song"))?;
            if index >= 12 {
                let mut tags = Tag::new(TagType::Id3v2);
                tags.set_title("Song".into());
                tags.set_artist("Artist".into());
                tags.set_album("Already complete".into());
                tags.save_to_path(&disk, WriteOptions::default())?;
            }
            inputs.push(path);
        }
        let original = fs::read(root.join(&inputs[0]))?;
        let providers = Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?;
        let app = router(
            Application::start(
                root.clone(),
                Store::connect("sqlite::memory:").await?,
                providers,
            ),
            root.join("web"),
        );
        let mut body = json!({
            "kind":"tag", "directory":"Inbox",
            "tagging":{"catalogs":["musicbrainz","netease"], "fields":["album"]}
        });
        if explicit {
            let seed = submit(&app, "scan").await?;
            assert_eq!(seed.run_status.result, Some(RunResult::Succeeded));
            let ids = library_ids(&app, json!({"directory":"Inbox"})).await?;
            assert_eq!(ids.len(), inputs.len());
            body["selection"] = json!({"mode":"files","ids":ids});
        }
        let job = start_job(&app, body).await?;
        let stats = paused_stats(&app, &job.id, |stats| {
            stats.totals.unchanged == 129
                && stats
                    .provider_waiting
                    .first()
                    .is_some_and(|row| row.count == 12)
        })
        .await?;
        assert_eq!(stats.provider_waiting[0].provider, Provider::Musicbrainz);
        assert!(
            stats.provider_waiting[0]
                .resume_at
                .saturating_sub(stats.started_at.unwrap())
                >= 599_000
        );
        assert_eq!(stats.finished_at, None);
        assert_eq!(stats.providers[0].requests, 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(fallback.load(Ordering::SeqCst), 0);
        // Terminal rows include a path beyond the old 64- and 128-file pages.
        let (_, tail) = request(
            &app,
            "GET",
            &format!(
                "/api/jobs/{}/items?include_unchanged=true&limit=1&offset=128",
                job.id
            ),
            Value::Null,
        )
        .await?;
        assert_eq!(tail[0]["result"]["path"], inputs[140]);

        let (code, _) = request(
            &app,
            "POST",
            &format!("/api/jobs/{}/cancel", job.id),
            Value::Null,
        )
        .await?;
        assert_eq!(code, StatusCode::ACCEPTED);
        let after = timeout(Duration::from_secs(5), finish(&app, &job.id)).await??;
        assert_eq!(after.run_status.state, RunState::Cancelled);
        assert_eq!(fs::read(root.join(&inputs[0]))?, original);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(fallback.load(Ordering::SeqCst), 0);
        let stats = paused_stats(&app, &job.id, |stats| {
            stats.finished_at.is_some() && stats.provider_waiting.is_empty()
        })
        .await?;
        assert_eq!(stats.totals.unchanged, 129);
        assert_eq!(stats.totals.failed, 0);
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn resumes_exact_provider_request_and_keeps_earlier_catalog_fields() -> Result<()> {
    const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
    const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
    const LYRICS: &str = "Keep the words from the first catalog";
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hits = calls.clone();
    let cover = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0",
        "lEQVR42mP8/x8AAwMCAO+aDZQAAAAASUVORK5CYII=",
    ))?;
    let image = cover.clone();
    let api = Router::new().fallback(move |request: axum::extract::Request| {
        let hits = hits.clone();
        let image = image.clone();
        async move {
            let path = request.uri().path();
            let previous_attempts = {
                let mut hits = hits.lock().unwrap();
                let previous = hits.iter().filter(|(old, _): &&(String, Instant)| old == path).count();
                hits.push((path.to_owned(), Instant::now()));
                previous
            };
            let recording = json!({
                "id": RECORDING, "title": "Song", "length": 1,
                "artist-credit": [{"name": "Artist"}],
                "releases": [{"id": RELEASE, "title": "Record"}]
            });
            match path {
                "/api/search/get" => Json(json!({"code":200,"result":{
                    "songCount":1,"hasMore":false,"songs":[{"id":91,"name":"Song",
                        "artists":[{"name":"Artist"}],"album":{"id":12,"name":"Record"}}]
                }})).into_response(),
                "/api/album/12" => Json(json!({"code":200,"album":{
                    "id":12,"name":"Record","size":1,"songs":[{"id":91,"name":"Song",
                    "no":1,"disc":"01","artists":[{"name":"Artist"}]}]
                }})).into_response(),
                "/api/song/lyric" => Json(json!({"code":200,"lrc":{"lyric":LYRICS}})).into_response(),
                "/ws/2/recording" => Json(json!({"count":1,"recordings":[recording]})).into_response(),
                "/ws/2/release" => Json(json!({
                    "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Record"}]
                })).into_response(),
                path if path == format!("/ws/2/release/{RELEASE}") =>
                    Json(json!({"id":RELEASE,"title":"Record","media":[{"position":1,"tracks":[{
                        "title":"Song","position":1,"length":1,"recording":recording
                    }]}]})).into_response(),
                path if path.ends_with("/front-500") && previous_attempts == 0 =>
                    (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "2")]).into_response(),
                path if path.ends_with("/front-500") =>
                    image.into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, api).await });
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    write_wav(&root.join("Song.wav"), Some("Song"))?;
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?,
        ),
        root.join("web"),
    );
    let job = start_job(
        &app,
        json!({
            "kind":"tag","tagging":{
                "catalogs":["netease","musicbrainz"],"fields":["lyrics","artwork"]
            }
        }),
    )
    .await?;
    let paused = paused_stats(&app, &job.id, |stats| !stats.provider_waiting.is_empty()).await?;
    assert_eq!(paused.provider_waiting[0].provider, Provider::CoverArt);
    assert_eq!(paused.timed_files, 0);
    let completed = finish(&app, &job.id).await?;
    assert_eq!(completed.updated, 1);
    let read = audio::tagging::inspect_edit(&root, "Song.wav")?;
    assert_eq!(read.tags.lyrics.as_deref(), Some(LYRICS));
    assert!(read.has_cover);
    let saved = audio::tagging::read_cover(&root, "Song.wav", &read.revision)?.unwrap();
    assert_eq!(saved.data, cover);
    let withheld = calls.lock().unwrap();
    assert_eq!(
        withheld
            .iter()
            .filter(|(p, _)| p == "/api/song/lyric")
            .count(),
        1
    );
    assert_eq!(
        withheld
            .iter()
            .filter(|(p, _)| p == "/ws/2/recording")
            .count(),
        1
    );
    let artwork: Vec<_> = withheld
        .iter()
        .filter(|(p, _)| p.ends_with("/front-500"))
        .collect();
    assert_eq!(artwork.len(), 2);
    assert!(artwork[1].1.duration_since(artwork[0].1) >= Duration::from_secs(2));
    server.abort();
    Ok(())
}

#[test]
fn restart_honors_cooldown_and_rechecks_unfinished_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("music");
    fs::create_dir(&root)?;
    let root = root.canonicalize()?;
    let disk = root.join("Song.wav");
    write_wav(&disk, Some("Original"))?;
    let url = format!("sqlite://{}", temp.path().join("jobs.sqlite").display());

    let fixture = tokio::runtime::Runtime::new()?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let base = fixture.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/ws/2/recording",
            get({
                let attempts = attempts.clone();
                move || async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "600")],
                    )
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        anyhow::Ok(base)
    })?;

    let first = tokio::runtime::Runtime::new()?;
    let job = first.block_on(async {
        let router = router(
            Application::start(
                root.clone(),
                Store::connect(&url).await?,
                Providers::with_endpoints(&base, &base, &base)?,
            ),
            root.join("web"),
        );
        let job = start_job(
            &router,
            json!({
                "kind":"tag", "tagging":{"fields":["album"],"catalogs":["musicbrainz"]}
            }),
        )
        .await?;
        // Live waits and durable request counters are sampled separately.
        // Observe both before simulating a process restart.
        let live = paused_stats(&router, &job.id, |stats| {
            !stats.provider_waiting.is_empty()
                && stats.providers.iter().any(|p| {
                    p.provider == Provider::Musicbrainz && p.requests == 1 && p.rate_limited == 1
                })
        })
        .await?;
        assert_eq!(live.provider_waiting[0].paths, ["Song.wav"]);
        anyhow::Ok(job)
    })?;
    drop(first);

    // Replace the input while the process is down, keeping the former inode
    // alive so the replacement cannot reuse its identity.
    fs::rename(&disk, temp.path().join("original.wav"))?;
    write_wav(&disk, Some("Replacement"))?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Replacement".into());
    tag.set_artist("Artist".into());
    tag.set_album("Filled while offline".into());
    tag.save_to_path(&disk, WriteOptions::default())?;
    let expected = fs::read(&disk)?;

    let second = tokio::runtime::Runtime::new()?;
    second.block_on(async {
        let router = router(
            Application::start(
                root.clone(),
                Store::connect(&url).await?,
                Providers::with_endpoints(&base, &base, &base)?,
            ),
            root.join("web"),
        );
        let (status, value) = request(
            &router,
            "GET",
            "/api/refinement/releases?source=musicbrainz&kind=track&q=Song",
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{value}");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let completed = finish(&router, &job.id).await?;
        assert_eq!(completed.skipped, 1);
        assert_eq!(completed.updated, 0);
        let (_, items) = request(
            &router,
            "GET",
            &format!("/api/jobs/{}/items", job.id),
            Value::Null,
        )
        .await?;
        assert_eq!(items[0]["result"]["reason"], "source_file_changed");
        let snapshot = paused_stats(&router, &job.id, |stats| stats.finished_at.is_some()).await?;
        assert_eq!(snapshot.providers[0].rate_limited, 1);
        assert!(snapshot.provider_waiting.is_empty());
        anyhow::Ok(())
    })?;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(disk)?, expected);
    Ok(())
}
