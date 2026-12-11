use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::Duration,
};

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
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::jobs::{Job, JobStatus},
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const SONG: &str = "Disc 1/A & B.WAV";

struct Library {
    _temp: tempfile::TempDir,
    root: PathBuf,
    router: Router,
}

impl Library {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("Music");
        fs::create_dir_all(root.join("Disc 1"))?;
        let app = Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        Ok(Self {
            _temp: temp,
            router: router(app, root.join("web")),
            root,
        })
    }

    async fn request(
        &self,
        endpoint: &str,
        file_id: &str,
        revision: Option<&str>,
        method: &str,
        headers: &[(header::HeaderName, &str)],
    ) -> Result<Response> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("file_id", file_id);
        if let Some(revision) = revision {
            query.append_pair("revision", revision);
        }
        let uri = format!("/api/viewer/{endpoint}?{}", query.finish());
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        Ok(self
            .router
            .clone()
            .oneshot(request.body(Body::empty())?)
            .await?)
    }

    async fn details(&self, file_id: &str) -> Result<Value> {
        let response = self.request("file", file_id, None, "GET", &[]).await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(serde_json::from_slice(
            &to_bytes(response.into_body(), 16 * 1024).await?,
        )?)
    }

    async fn scan(&self) -> Result<()> {
        let job: Job = self
            .json_request(
                "POST",
                "/api/jobs",
                json!({"kind":"scan"}),
                StatusCode::ACCEPTED,
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let observed: Job = self
                    .json_request(
                        "GET",
                        &format!("/api/jobs/{}", job.id),
                        Value::Null,
                        StatusCode::OK,
                    )
                    .await?;
                if observed.status.is_terminal() {
                    ensure!(observed.status == JobStatus::Completed, "{observed:?}");
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("waiting for viewer fixture scan")?
    }

    async fn ids(&self, path: &str) -> Result<Vec<String>> {
        let selection: Value = self
            .json_request(
                "POST",
                "/api/library/selection",
                json!({"q":path}),
                StatusCode::OK,
            )
            .await?;
        Ok(serde_json::from_value(selection["ids"].clone())?)
    }

    async fn file_id(&self, path: &str) -> Result<String> {
        let ids = self.ids(path).await?;
        ensure!(ids.len() == 1, "expected one ID for {path}, got {ids:?}");
        Ok(ids.into_iter().next().unwrap())
    }

    async fn json_request<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        uri: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 32 * 1024).await?;
        ensure!(
            status == expected,
            "{method} {uri} returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn wav(path: &Path, title: &str, cover: Option<&[u8]>) -> Result<()> {
    let size = 160_000u32;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(size + 36).to_le_bytes());
    wav.extend_from_slice(
        b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data",
    );
    wav.extend_from_slice(&size.to_le_bytes());
    wav.extend((0..size).map(|index| (index % 251) as u8));
    fs::write(path, wav)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist("Artist".into());
    tag.set_album("Album".into());
    tag.insert_text(ItemKey::AlbumArtist, "Album Artist".into());
    tag.insert_text(ItemKey::RecordingDate, "2025".into());
    tag.set_track(3);
    tag.set_disk(2);
    if let Some(mut bytes) = cover {
        let mut picture = Picture::from_reader(&mut bytes)?;
        picture.set_pic_type(PictureType::CoverFront);
        tag.push_picture(picture);
    }
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

#[tokio::test]
async fn reads_current_audio_tags_properties_and_embedded_cover() -> Result<()> {
    let library = Library::new().await?;
    let png = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0",
        "lEQVR42mP8/x8AAwMCAO+aDZQAAAAASUVORK5CYII=",
    ))?;
    let disk = library.root.join(SONG);
    let moved_path = "Disc 1/Archived.WAV";
    let moved_disk = library.root.join(moved_path);
    wav(&disk, "Old tag", None)?;
    library.scan().await?;
    let id = library.file_id(SONG).await?;
    let initial = library.details(&id).await?;
    wav(&disk, "Current title", Some(&png))?;
    fs::rename(&disk, &moved_disk)?;
    fs::write(moved_disk.with_extension("lrc"), b"[00:00.00]Lyrics")?;

    library.scan().await?;
    assert!(library.ids(SONG).await?.is_empty());
    let detail = library.details(&id).await?;
    assert_eq!(detail["file_id"], id);
    assert_eq!(detail["path"], moved_path);
    assert_ne!(detail["revision"], initial["revision"]);
    assert_eq!(detail["format"], "WAV");
    assert_eq!(detail["size"], fs::metadata(&moved_disk)?.len());
    assert_eq!(detail["duration_ms"], 10_000);
    assert_eq!(detail["sample_rate"], 8_000);
    assert_eq!(detail["bit_depth"], 16);
    assert_eq!(detail["channels"], 1);
    let media = &detail["media"];
    assert_eq!(media["title"], "Current title");
    assert_eq!(media["artist"], "Artist");
    assert_eq!(media["album"], "Album");
    assert_eq!(media["album_artist"], "Album Artist");
    assert_eq!(media["date"], "2025");
    assert_eq!(media["track"], 3);
    assert_eq!(media["disc"], 2);
    assert_eq!(media["has_cover"], true);
    assert_eq!(media["lyrics_bytes"], 16);

    let cover = library
        .request("cover", &id, detail["revision"].as_str(), "GET", &[])
        .await?;
    assert_eq!(cover.status(), StatusCode::OK);
    assert_eq!(cover.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(cover.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(to_bytes(cover.into_body(), 1024).await?, png);

    let stale = library
        .request("audio", &id, initial["revision"].as_str(), "GET", &[])
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test]
async fn serves_exact_full_and_single_range_audio_responses() -> Result<()> {
    let library = Library::new().await?;
    let disk = library.root.join(SONG);
    wav(&disk, "Preview", None)?;
    library.scan().await?;
    let id = library.file_id(SONG).await?;
    let detail = library.details(&id).await?;
    let revision = detail["revision"].as_str();
    let audio = fs::read(disk)?;
    let size = audio.len();

    for (range, start, end) in [
        ("bytes=0-1", 0, 2),
        ("bytes=510-71000", 510, 71_001),
        ("bytes=50000-", 50_000, size),
        ("bytes=-128", size - 128, size),
        ("bytes=0-999999999999999999999999", 0, size),
    ] {
        let response = library
            .request("audio", &id, revision, "GET", &[(header::RANGE, range)])
            .await?;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/wav");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            (end - start).to_string()
        );
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes {}-{}/{size}", start, end - 1)
        );
        assert_eq!(
            to_bytes(response.into_body(), size).await?,
            &audio[start..end]
        );
    }
    for range in [
        "bytes=0-1,3-4",
        "bytes=1-0",
        "bytes=999999-",
        "bytes=-0",
        "bytes=+-1",
    ] {
        let response = library
            .request("audio", &id, revision, "GET", &[(header::RANGE, range)])
            .await?;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes */{size}")
        );
        assert!(to_bytes(response.into_body(), 0).await?.is_empty());
    }

    let head = library
        .request(
            "audio",
            &id,
            revision,
            "HEAD",
            &[(header::RANGE, "bytes=0-1")],
        )
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()[header::CONTENT_LENGTH], size.to_string());
    assert!(to_bytes(head.into_body(), 0).await?.is_empty());

    let full = library.request("audio", &id, revision, "GET", &[]).await?;
    assert_eq!(full.status(), StatusCode::OK);
    assert!(full.headers().get(header::CONTENT_RANGE).is_none());
    assert_eq!(to_bytes(full.into_body(), size).await?, audio);
    Ok(())
}

#[tokio::test]
async fn rejects_escapes_symlinks_nonregular_files_and_stale_replacements() -> Result<()> {
    let library = Library::new().await?;
    let disk = library.root.join(SONG);
    wav(&disk, "Original", None)?;
    library.scan().await?;
    let id = library.file_id(SONG).await?;
    let detail = library.details(&id).await?;
    let revision = detail["revision"].as_str();

    let outside_dir = library.root.parent().unwrap().join("Outside");
    fs::create_dir(&outside_dir)?;
    let outside_music = outside_dir.join("outside.wav");
    wav(&outside_music, "Outside", None)?;

    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        library
            .request("file", &unknown, None, "GET", &[])
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let former_path_query = library
        .router
        .clone()
        .oneshot(
            Request::get("/api/viewer/file?path=..%2FOutside%2Foutside.wav").body(Body::empty())?,
        )
        .await?;
    assert_eq!(former_path_query.status(), StatusCode::BAD_REQUEST);

    let opened = library.request("audio", &id, revision, "GET", &[]).await?;
    assert_eq!(opened.status(), StatusCode::OK);
    let previous_size = fs::metadata(&disk)?.len();
    fs::OpenOptions::new()
        .write(true)
        .open(&disk)?
        .set_len(previous_size - 10)?;
    assert!(
        to_bytes(opened.into_body(), previous_size as usize)
            .await
            .is_err()
    );

    // Keep the original inode alive outside the library. A registered path must
    // never grant access to a new object, even before the next inventory scan.
    fs::rename(&disk, outside_dir.join("previous.wav"))?;
    symlink(&outside_music, &disk)?;
    for (endpoint, revision) in [("file", None), ("audio", revision), ("cover", revision)] {
        let response = library.request(endpoint, &id, revision, "GET", &[]).await?;
        assert!(
            matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::CONFLICT
            ),
            "{endpoint} exposed or misclassified a foreign symlink: {}",
            response.status()
        );
    }
    fs::remove_file(&disk)?;
    fs::create_dir(&disk)?;
    assert!(
        !library
            .request("file", &id, None, "GET", &[])
            .await?
            .status()
            .is_success()
    );
    fs::remove_dir(&disk)?;
    wav(&disk, "Replacement", None)?;
    assert!(
        !library
            .request("audio", &id, revision, "GET", &[])
            .await?
            .status()
            .is_success()
    );
    assert!(
        !library
            .request("file", &id, None, "GET", &[])
            .await?
            .status()
            .is_success()
    );

    library.scan().await?;
    let replacement = library.file_id(SONG).await?;
    assert_ne!(replacement, id);
    assert_eq!(
        library
            .request("file", &id, None, "GET", &[])
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        library.details(&replacement).await?["media"]["title"],
        "Replacement"
    );
    Ok(())
}
