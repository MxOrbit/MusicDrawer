use std::{fs, os::unix::fs::symlink, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use lofty::{
    config::WriteOptions,
    picture::{Picture, PictureType},
    prelude::{Accessor, TagExt, TaggedFileExt},
    probe::Probe,
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus},
        refinement::RefinementFile,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "refinement/catalogs.rs"]
mod catalogs;

const JOBS: &str = "/api/refinement/jobs";
const FIRST: &str = "Inbox/A & B.wav";
const SECOND: &str = "Inbox/Z.wav";

struct Fixture {
    root: tempfile::TempDir,
    router: Router,
}

impl Fixture {
    async fn new(providers: Providers) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        fs::create_dir(path.join("Inbox"))?;
        let app = Application::start(
            path.clone(),
            Store::connect("sqlite::memory:").await?,
            providers,
        );
        Ok(Self {
            root,
            router: router(app, path.join("web")),
        })
    }

    async fn request(&self, method: &str, uri: &str, body: Value) -> Result<Response> {
        Ok(self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?)
    }

    async fn json(&self, method: &str, uri: &str, body: Value) -> Result<(StatusCode, Value)> {
        let response = self.request(method, uri, body).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn file(&self, path: &str) -> Result<RefinementFile> {
        let (status, body) = self.json("GET", &file_uri(path), Value::Null).await?;
        ensure!(status == StatusCode::OK, "inspect: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    async fn submit(&self, edits: Value) -> Result<(Job, Vec<JobItem>)> {
        self.submit_job(JOBS, json!({"files":edits}), JobKind::Refine)
            .await
    }

    async fn submit_job(
        &self,
        endpoint: &str,
        request: Value,
        kind: JobKind,
    ) -> Result<(Job, Vec<JobItem>)> {
        let (status, body) = self.json("POST", endpoint, request).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {body}");
        let accepted: Job = serde_json::from_value(body)?;
        assert_eq!(accepted.kind, kind);
        assert!(accepted.origin.is_none());

        let uri = format!("/api/jobs/{}", accepted.id);
        let job = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = self.json("GET", &uri, Value::Null).await?;
                ensure!(status == StatusCode::OK, "job: {status} {body}");
                let job: Job = serde_json::from_value(body)?;
                if job.status.is_terminal() {
                    ensure!(job.status == JobStatus::Completed, "job failed: {job:?}");
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        let (status, body) = self
            .json("GET", &format!("{uri}/items"), Value::Null)
            .await?;
        ensure!(status == StatusCode::OK, "items: {status} {body}");
        Ok((job, serde_json::from_value(body)?))
    }
}

fn file_uri(path: &str) -> String {
    format!("/api/refinement/files?{}", query(&[("path", path)]))
}

fn cover_uri(path: &str, revision: &str) -> String {
    format!(
        "/api/refinement/cover?{}",
        query(&[("path", path), ("revision", revision)])
    )
}

fn query(params: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish()
}

fn write_wav(path: &Path, title: &str, cover: Option<&[u8]>) -> Result<()> {
    // Mono 8 kHz PCM with eight silent samples.
    fs::write(
        path,
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    )?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.to_owned());
    tag.set_artist("Original artist".into());
    tag.set_comment("Keep the comment".into());
    tag.insert_text(ItemKey::UnsyncLyrics, "Embedded lyrics".into());
    if let Some(mut data) = cover {
        let mut picture = Picture::from_reader(&mut data)?;
        picture.set_pic_type(PictureType::CoverFront);
        tag.push_picture(picture);
    }
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

#[tokio::test]
async fn opens_without_a_scan_and_saves_explicit_tag_changes() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let png = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0",
        "lEQVR42mP8/x8AAwMCAO+aDZQAAAAASUVORK5CYII=",
    ))?;
    let disk = fixture.root.path().join(FIRST);
    write_wav(&disk, "Original title", Some(&png))?;
    let lrc = disk.with_extension("lrc");
    fs::write(&lrc, "[00:00.00]Sidecar lyrics")?;

    let initial = fixture.file(FIRST).await?;
    assert_eq!(initial.path, FIRST);
    assert_eq!(initial.revision.len(), 64);
    assert!(initial.has_cover);
    assert_eq!(initial.tags.title.as_deref(), Some("Original title"));
    assert_eq!(initial.tags.lyrics.as_deref(), Some("Embedded lyrics"));

    let cover = fixture
        .request("GET", &cover_uri(FIRST, &initial.revision), Value::Null)
        .await?;
    assert_eq!(cover.status(), StatusCode::OK);
    assert_eq!(cover.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(cover.headers()[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(cover.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(to_bytes(cover.into_body(), 1024 * 1024).await?, png);

    let (job, rows) = fixture
        .submit(json!([{
            "path":FIRST,"revision":initial.revision,
            "set":{"title":"Edited title","track":3},"clear":["artist","lyrics"]
        }]))
        .await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actual_path, FIRST);
    assert_eq!(rows[0].status, ItemStatus::Updated);

    let edited = fixture.file(FIRST).await?;
    assert_ne!(edited.revision, initial.revision);
    assert_eq!(edited.tags.title.as_deref(), Some("Edited title"));
    assert_eq!(edited.tags.track, Some(3));
    assert_eq!(edited.tags.artist, None);
    assert_eq!(edited.tags.lyrics, None);
    assert!(edited.has_cover);
    assert_eq!(fs::read_to_string(lrc)?, "[00:00.00]Sidecar lyrics");
    let audio = Probe::open(&disk)?.read()?;
    let tag = audio.primary_tag().context("primary WAV tag")?;
    assert_eq!(tag.comment().as_deref(), Some("Keep the comment"));
    let cover = tag
        .get_picture_type(PictureType::CoverFront)
        .context("cover")?;
    assert_eq!(cover.data(), png);

    assert_eq!(
        fixture
            .json("GET", &cover_uri(FIRST, &initial.revision), Value::Null)
            .await?,
        (StatusCode::CONFLICT, json!({"code":"refinement_changed"})),
    );
    fs::remove_file(disk)?;
    assert_eq!(
        fixture
            .json("GET", &file_uri(&rows[0].actual_path), Value::Null)
            .await?,
        (
            StatusCode::NOT_FOUND,
            json!({"code":"refinement_file_unavailable"})
        ),
    );
    Ok(())
}

#[tokio::test]
async fn saves_an_album_and_skips_stale_revisions_per_file() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let first_path = fixture.root.path().join(FIRST);
    let second_path = fixture.root.path().join(SECOND);
    write_wav(&first_path, "First", None)?;
    write_wav(&second_path, "Second", None)?;
    let first = fixture.file(FIRST).await?;
    let second = fixture.file(SECOND).await?;
    assert_eq!(
        fixture
            .json("GET", &cover_uri(FIRST, &first.revision), Value::Null)
            .await?,
        (StatusCode::NOT_FOUND, json!({"code":"cover_not_found"})),
    );
    let album = |first_revision: &str, second_revision: &str, title: &str| {
        json!([
            {"path":FIRST,"revision":first_revision,"set":{"album":title,"track":1}},
            {"path":SECOND,"revision":second_revision,"set":{"album":title,"track":2}}
        ])
    };
    let (job, rows) = fixture
        .submit(album(&first.revision, &second.revision, "An album"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    let first = fixture.file(FIRST).await?;
    let second = fixture.file(SECOND).await?;
    for file in [&first, &second] {
        assert_eq!(file.tags.album.as_deref(), Some("An album"));
    }
    assert_eq!((first.tags.track, second.tags.track), (Some(1), Some(2)));

    write_wav(&first_path, "Externally replaced", None)?;
    let new_first = fs::read(&first_path)?;
    let (job, rows) = fixture
        .submit(album(&first.revision, &second.revision, "New album title"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{rows:?}"
    );
    let stale = rows
        .iter()
        .find(|row| row.path == FIRST)
        .context("stale row")?;
    assert_eq!(stale.status, ItemStatus::Skipped);
    assert_eq!(stale.reason.as_deref(), Some("refinement_changed"));
    assert_eq!(fs::read(&first_path)?, new_first);
    assert_eq!(
        fixture.file(SECOND).await?.tags.album.as_deref(),
        Some("New album title"),
    );
    Ok(())
}

#[tokio::test]
async fn folder_lists_sorted_immediate_audio_files_and_real_directories() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let root = fixture.root.path();
    fs::create_dir(root.join("Inbox/Z"))?;
    fs::create_dir(root.join("Inbox/A"))?;
    write_wav(&root.join(SECOND), "Second", None)?;
    write_wav(&root.join(FIRST), "First", None)?;
    write_wav(&root.join("Inbox/A/Nested.wav"), "Nested", None)?;
    fs::write(root.join("Inbox/A & B.lrc"), b"lyrics")?;
    symlink("A", root.join("Inbox/Linked folder"))?;
    symlink("Z.wav", root.join("Inbox/Linked track.wav"))?;

    for (path, expected) in [
        ("", json!({"files":[],"directories":["Inbox"]})),
        (
            "Inbox",
            json!({"files":[FIRST,SECOND],"directories":["Inbox/A","Inbox/Z"]}),
        ),
    ] {
        let uri = format!("/api/refinement/folder?{}", query(&[("path", path)]));
        assert_eq!(
            fixture.json("GET", &uri, Value::Null).await?,
            (StatusCode::OK, expected),
        );
    }
    assert_eq!(
        fixture
            .json("GET", &file_uri("Inbox/Linked track.wav"), Value::Null)
            .await?,
        (
            StatusCode::NOT_FOUND,
            json!({"code":"refinement_file_unavailable"})
        ),
    );
    Ok(())
}

#[tokio::test]
async fn rejects_invalid_requests_and_other_refinement_entry_points() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    write_wav(&fixture.root.path().join(FIRST), "Title", None)?;
    let revision = fixture.file(FIRST).await?.revision;
    let valid = json!({"path":FIRST,"revision":revision,"set":{"track":1}});
    for invalid in [
        json!([]),
        json!([valid, valid]),
        json!([{"path":"../bad.wav","revision":revision,"set":{"title":"New"}}]),
        json!([{"path":FIRST,"revision":"not-a-hash","set":{"title":"New"}}]),
        json!([{"path":FIRST,"revision":revision,"set":{}}]),
        json!([{"path":FIRST,"revision":revision,"set":{"track":"2"}}]),
        json!([{"path":FIRST,"revision":revision,"set":{"track":1},"clear":["track"]}]),
        json!([{"path":FIRST,"revision":revision,"clear":["unknown"]}]),
    ] {
        assert_eq!(
            fixture.json("POST", JOBS, json!({"files":invalid})).await?,
            (
                StatusCode::BAD_REQUEST,
                json!({"code":"invalid_refinement"})
            ),
            "{invalid}",
        );
    }
    for (uri, payload, code) in [
        ("/api/jobs", json!({"kind":"refine"}), "invalid_job"),
        (
            "/api/sources",
            json!({"directory":"Inbox","actions":[{"action":{"kind":"refine"}}]}),
            "invalid_source",
        ),
    ] {
        assert_eq!(
            fixture.json("POST", uri, payload).await?,
            (StatusCode::BAD_REQUEST, json!({"code":code})),
        );
    }
    for uri in [
        "/api/refinement/files",
        "/api/refinement/cover?path=Inbox/Z.wav",
        "/api/refinement/releases?source=invalid&q=Title&kind=album",
        "/api/refinement/releases?source=musicbrainz&q=Title&kind=invalid",
        "/api/refinement/releases/invalid/release-id",
    ] {
        assert_eq!(
            fixture.json("GET", uri, Value::Null).await?,
            (
                StatusCode::BAD_REQUEST,
                json!({"code":"invalid_refinement"})
            ),
            "{uri}",
        );
    }
    assert_eq!(
        fixture.json("GET", "/api/jobs", Value::Null).await?,
        (StatusCode::OK, json!([])),
    );
    Ok(())
}

#[tokio::test]
async fn catalogs_list_configured_services_and_report_unavailable_catalogs() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    assert_eq!(
        fixture
            .json("GET", "/api/refinement/catalogs", Value::Null)
            .await?,
        (
            StatusCode::OK,
            json!(["musicbrainz", "qqmusic", "netease", "kugou", "migu", "kuwo"])
        ),
    );
    for uri in [
        "/api/refinement/releases?source=discogs&q=An+album&kind=album",
        "/api/refinement/releases/discogs/123",
    ] {
        assert_eq!(
            fixture.json("GET", uri, Value::Null).await?,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"catalog_unavailable"})
            ),
        );
    }
    for (uri, body) in [
        (
            "/api/jobs",
            json!({"kind":"tag","tagging":{"catalogs":["discogs"]}}),
        ),
        (
            "/api/sources",
            json!({"directory":"Inbox","actions":[{"enabled":true,
                "action":{"kind":"tag","tagging":{"catalogs":["discogs"]}}}]}),
        ),
    ] {
        assert_eq!(
            fixture.json("POST", uri, body).await?,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"catalog_unavailable"})
            )
        );
    }
    Ok(())
}

#[tokio::test]
async fn ordered_tagging_fetches_only_pending_fields_and_reports_partial_updates() -> Result<()> {
    use axum::{Json, extract::Request, response::IntoResponse};
    use musicdrawer::domain::tagging::TagField;
    use std::sync::{Arc, Mutex};

    const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
    const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
    const LYRICS: &str = "Words from the first catalog";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let calls = requests.clone();
    let service = Router::new().fallback(move |request: Request| {
        let calls = calls.clone();
        async move {
            let path = request.uri().path();
            calls.lock().unwrap().push(path.to_owned());
            let recording = json!({
                "id":RECORDING,"title":"Song","length":1,
                "artist-credit":[{"name":"Original artist"}],
                "releases":[{"id":RELEASE,"title":"Record"}]
            });
            match path {
                "/api/search/get" => Json(json!({"code":200,"result":{
                    "songCount":1,"hasMore":false,"songs":[{"id":91,"name":"Song",
                        "artists":[{"name":"Original artist"}],"album":{"id":12,"name":"Record"}}]
                }})).into_response(),
                "/api/album/12" => Json(json!({"code":200,"album":{
                    "id":12,"name":"Record","size":1,"songs":[{
                        "id":91,"name":"Song","no":4,"disc":"01","artists":[{"name":"Original artist"}]
                    }]
                }})).into_response(),
                "/api/song/lyric" => Json(json!({"code":200,"lrc":{"lyric":LYRICS}})).into_response(),
                "/ws/2/recording" => Json(json!({"count":1,"recordings":[recording]})).into_response(),
                "/ws/2/release" => Json(json!({
                    "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Record"}]
                })).into_response(),
                path if path == format!("/ws/2/release/{RELEASE}") =>
                    Json(json!({"id":RELEASE,"title":"Record","media":[{"position":1,"tracks":[{
                        "title":"Song","position":4,"length":1,"recording":recording
                    }]}]})).into_response(),
                path if path == format!("/release/{RELEASE}/front-500") =>
                    (&b"\x89PNG\r\n\x1a\nfixture"[..]).into_response(),
                "/api/get" => Json(json!({"plainLyrics":"Words from the second catalog"})).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let providers = Providers::with_endpoints(&base, &base, &base)?
        .with_netease(&base)?
        .with_qqmusic(&base)?;
    let fixture = Fixture::new(providers).await?;
    let path = fixture.root.path().join(FIRST);
    write_wav(&path, "Song", None)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Song".into());
    tag.set_artist("Original artist".into());
    tag.set_comment("Keep this text".into());
    tag.save_to_path(&path, WriteOptions::default())?;

    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease","musicbrainz","qqmusic"],"fields":["lyrics","artwork"]
                }
            }),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Updated);
    assert!(items[0].updated_fields.contains(&TagField::Lyrics));
    assert!(items[0].updated_fields.contains(&TagField::Artwork));
    assert!(items[0].missing.is_empty());
    let file = fixture.file(FIRST).await?;
    assert_eq!(file.tags.lyrics.as_deref(), Some(LYRICS));
    assert_eq!(file.tags.album, None);
    assert_eq!(file.tags.track, None);
    let calls = std::mem::take(&mut *requests.lock().unwrap());
    let lyric_index = calls
        .iter()
        .position(|call| call == "/api/song/lyric")
        .context("no first-source lyrics")?;
    let cover_index = calls
        .iter()
        .position(|call| call.ends_with("/front-500"))
        .context("no second-source cover")?;
    assert!(lyric_index < cover_index);
    assert!(
        !calls
            .iter()
            .any(|call| call == "/api/get" || call.contains("client_search_cp"))
    );

    let bytes = fs::read(&path)?;
    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease","musicbrainz"],"fields":["lyrics","artwork"]
                }
            }),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Unchanged);
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(fs::read(&path)?, bytes);

    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease"],"fields":["track","date"]
                }
            }),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Updated);
    assert_eq!(items[0].updated_fields, [TagField::Track]);
    assert_eq!(items[0].missing, ["date"]);
    assert_eq!(
        fixture.file(FIRST).await?.tags.lyrics.as_deref(),
        Some(LYRICS)
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn unattended_tagging_uses_a_unique_catalog_edition_and_skips_incomplete_searches()
-> Result<()> {
    use axum::{Json, extract::Query, routing::get};
    use std::collections::HashMap;
    let service = Router::new()
        .route("/database/search", get(|Query(query): Query<HashMap<String,String>>| async move {
            let album = &query["release_title"];
            let truncated = album == "Many editions";
            Json(json!({
                "pagination":{"page":1,"pages":if truncated {2} else {1},"items":if truncated {30} else {1},"per_page":25},
                "results":[{"id":17,"type":"release","title":format!("Artist - {album}")}]
            }))
        }))
        .route("/releases/17", get(|| async {
            Json(json!({
                "id":17, "title":"Studio album", "artists":[{"name":"Artist"}],
                "released":"2004-04-01","tracklist":[{"position":"1-03","type_":"track","title":"Song"}]
            }))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let providers =
        Providers::with_endpoints(&base, &base, &base)?.with_discogs(&base, "test-token".into())?;
    let fixture = Fixture::new(providers).await?;
    for (file, album) in [(FIRST, "Studio album"), (SECOND, "Many editions")] {
        let path = fixture.root.path().join(file);
        write_wav(&path, "Song", None)?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Song".to_owned());
        tag.set_album(album.to_owned());
        tag.set_artist("Artist".to_owned());
        tag.save_to_path(path, WriteOptions::default())?;
    }
    let unchanged = fs::read(fixture.root.path().join(SECOND))?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox","tagging":{"catalogs":["discogs"]}}),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i.path == SECOND && i.reason.as_deref() == Some("ambiguous_match"))
    );
    let tags = fixture.file(FIRST).await?.tags;
    assert_eq!(tags.date.as_deref(), Some("2004-04-01"));
    assert_eq!((tags.track, tags.disc), (Some(3), Some(1)));
    assert_eq!(tags.release_id, None);
    assert_eq!(fs::read(fixture.root.path().join(SECOND))?, unchanged);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn loose_track_search_can_fill_album_and_provider_lyrics() -> Result<()> {
    use axum::{Json, extract::Query, routing::get};
    use std::collections::HashMap;
    let service = Router::new()
        .route("/api/search/get", get(|Query(query): Query<HashMap<String,String>>| async move {
            assert_eq!(query["type"], "1");
            assert!(query["s"].contains("Original artist") && query["s"].contains("Loose song"));
            Json(json!({"code":200,"result":{"songCount":1,"hasMore":false,"songs":[{
                "id":91,"name":"Loose song","artists":[{"name":"Original artist"}],
                "album":{"id":12,"name":"Record"}
            }]}}))
        }))
        .route("/api/album/12", get(|| async {
            Json(json!({"code":200,"album":{"id":12,"name":"Record","size":1,
                "artist":{"name":"Various Artists"},"songs":[{
                    "id":91,"name":"Loose song","no":4,"disc":"01","artists":[{"name":"Original artist"}]
                }]}}))
        }))
        .route("/api/song/lyric", get(|Query(query): Query<HashMap<String,String>>| async move {
            assert_eq!(query["id"], "91");
            Json(json!({"code":200,"lrc":{"lyric":"Words for the selected recording"}}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture =
        Fixture::new(Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?).await?;
    write_wav(&fixture.root.path().join(FIRST), "Loose song", None)?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
        "tagging":{"catalogs":["netease"],"overwrite":true}}),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(
        (job.updated, job.failed, job.skipped),
        (1, 0, 0),
        "{items:?}"
    );
    let tags = fixture.file(FIRST).await?.tags;
    assert_eq!(tags.album.as_deref(), Some("Record"));
    assert_eq!(tags.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(tags.track, Some(4));
    assert_eq!(
        tags.lyrics.as_deref(),
        Some("Words for the selected recording")
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn provider_access_errors_reach_manual_and_batch_users() -> Result<()> {
    use axum::{Json, routing::get};
    let service = Router::new()
        .route(
            "/api/search/get",
            get(|| async { Json(json!({"code":-462})) }),
        )
        .route(
            "/api/album/12",
            get(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture =
        Fixture::new(Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?).await?;
    let disk = fixture.root.path().join(FIRST);
    write_wav(&disk, "Loose song", None)?;
    let original = fs::read(&disk)?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
        "tagging":{"catalogs":["netease"]}}),
            JobKind::Tag,
        )
        .await?;
    assert_eq!(job.failed, 1);
    assert_eq!(
        items[0].reason.as_deref(),
        Some("catalog_verification_required")
    );
    assert_eq!(fs::read(disk)?, original);
    for (route, status, code) in [
        (
            "/api/refinement/releases?source=netease&q=Song&kind=track",
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_verification_required",
        ),
        (
            "/api/refinement/releases/netease/12",
            StatusCode::TOO_MANY_REQUESTS,
            "catalog_rate_limited",
        ),
    ] {
        assert_eq!(
            fixture.json("GET", route, Value::Null).await?,
            (status, json!({"code":code}))
        );
    }
    server.abort();
    Ok(())
}
