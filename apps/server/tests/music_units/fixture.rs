use std::{
    fs::{self, FileTimes, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::IntoResponse,
};
use lofty::{
    TextEncoding,
    config::WriteOptions,
    id3::v2::{Frame, Id3v2Tag, UnsynchronizedTextFrame},
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::{
    application::Application,
    domain::{inventory::FileRecord, jobs::Job},
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use tower::ServiceExt;

pub const TITLE: &str = "简单爱";
pub const ARTIST: &str = "Performer";
pub const ALBUM: &str = "Studio";
pub const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";

pub struct Library {
    app: Router,
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Library {
    pub async fn offline() -> Result<Self> {
        Self::start(providers("http://127.0.0.1:0")?).await
    }

    pub async fn start(providers: Providers) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("music");
        fs::create_dir(&root)?;
        let url = format!("sqlite://{}", base.join("test.db").display());
        let store = Store::connect(&url).await?;
        let app = router(
            Application::start(root.clone(), store, providers),
            base.join("web"),
        );
        Ok(Self {
            app,
            _temp: temp,
            root,
        })
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        uri: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).with_context(|| format!("decoding {method} {uri}"))
    }

    pub async fn get<T: DeserializeOwned>(&self, uri: &str) -> Result<T> {
        self.request(Method::GET, uri, Value::Null, StatusCode::OK)
            .await
    }

    pub async fn file(&self, path: &str) -> Result<FileRecord> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", path)
            .finish();
        let files: Vec<FileRecord> = self.get(&format!("/api/library/files?{query}")).await?;
        files
            .into_iter()
            .find(|file| file.path == path)
            .with_context(|| format!("no inventory file at {path}"))
    }

    pub async fn job(&self, request: Value) -> Result<Job> {
        let job: Job = self
            .request(Method::POST, "/api/jobs", request, StatusCode::ACCEPTED)
            .await?;
        let url = format!("/api/jobs/{}", job.id);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let job: Job = self.get(&url).await?;
                if job.run_status.state.is_terminal() {
                    ensure!(
                        job.run_status.result == Some(RunResult::Succeeded),
                        "{url}: {job:?}"
                    );
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for {url}"))?
    }

    pub async fn scan(&self, directory: &str) -> Result<Job> {
        let job = self
            .job(json!({"kind":"scan","directory":directory}))
            .await?;
        assert_eq!(job.failed, 0, "{job:?}");
        Ok(job)
    }
}

pub fn track(
    path: &Path,
    album: &str,
    release: Option<&str>,
    period: u16,
    lyrics: &[([u8; 3], &str)],
) -> Result<()> {
    // One second of non-silent mono, 8 kHz 16-bit PCM with deterministic audio.
    const RATE: u32 = 8_000;
    const SIZE: u32 = RATE * 2;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + SIZE).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&SIZE.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&SIZE.to_le_bytes());
    for frame in 0..RATE as u16 {
        let sample = ((frame % period) as i16 - (period / 2) as i16) * 120;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    fs::create_dir_all(path.parent().context("WAV parent")?)?;
    fs::write(path, wav)?;

    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(TITLE.into());
    tag.set_artist(ARTIST.into());
    tag.set_album(album.into());
    tag.insert_text(ItemKey::AlbumArtist, ARTIST.into());
    tag.set_disk(1);
    tag.set_track(1);
    let mut id3 = Id3v2Tag::from(tag);
    if let Some(release) = release {
        id3.insert_user_text("MusicBrainz Album Id".into(), release.into());
    }
    for &(language, text) in lyrics {
        id3.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            language,
            "",
            text.to_owned(),
        )));
    }
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

pub fn fix_mtime(path: &Path) -> Result<()> {
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(path)?.set_times(FileTimes::new().set_modified(modified))?;
    Ok(())
}

pub fn replace_same_size(path: &Path, old: &str, new: &str) -> Result<()> {
    assert_eq!(old.len(), new.len());
    assert_eq!(fs::read(path)?, old.as_bytes());
    let file = OpenOptions::new().write(true).open(path)?;
    let before = file.metadata()?;
    let modified = before.modified()?;
    file.write_all_at(new.as_bytes(), 0)?;
    file.set_times(FileTimes::new().set_modified(modified))?;
    let after = file.metadata()?;
    assert_eq!(
        (after.dev(), after.ino(), after.len(), after.modified()?),
        (before.dev(), before.ino(), before.len(), modified)
    );
    Ok(())
}

fn providers(origin: &str) -> Result<Providers> {
    Providers::with_endpoints(origin, origin, origin)?
        .with_qqmusic(origin)?
        .with_kugou(origin)?
        .with_kuwo(origin)?
        .with_migu(origin)?
        .with_netease(origin)
}

pub struct LyricSource {
    songs: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<std::io::Result<()>>,
}

impl LyricSource {
    pub async fn start() -> Result<(Self, Providers)> {
        let songs = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback({
            let songs = songs.clone();
            move |request: Request| {
                let songs = songs.clone();
                async move {
                    let parameters = url::form_urlencoded::parse(
                        request.uri().query().unwrap_or_default().as_bytes()
                    ).collect::<std::collections::HashMap<_, _>>();
                    let reply = match request.uri().path() {
                        "/api/search/get" if parameters.get("type").is_some_and(|kind| kind == "1") => {
                            json!({"code":200,"result":{"songCount":1,"hasMore":false,"songs":[{
                                "id":91,"name":TITLE,"artists":[{"name":ARTIST}],"album":{"id":12,"name":ALBUM}
                            }]}})
                        }
                        "/api/search/get" => json!({"code":200,"result":{"albumCount":1,"hasMore":false,"albums":[{
                            "id":12,"name":ALBUM,"artist":{"name":ARTIST}
                        }]}}),
                        "/api/album/12" => json!({"code":200,"album":{
                            "id":12,"name":ALBUM,"artist":{"name":ARTIST},"size":1,"songs":[{
                                "id":91,"name":TITLE,"duration":1000,"no":1,"disc":"01","artists":[{"name":ARTIST}]
                            }]
                        }}),
                        "/api/song/lyric" => {
                            let id = parameters.get("id").map_or("", |id| id.as_ref());
                            songs.lock().unwrap().push(id.to_owned());
                            json!({"code":200,"lrc":{"lyric":"[00:00.25]补全歌词\n"}})
                        }
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    Json(reply).into_response()
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind local lyric fixture")?;
        let origin = format!("http://{}", listener.local_addr()?);
        let providers = providers(&origin)?;
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok((Self { songs, task }, providers))
    }

    pub fn requested_songs(&self) -> Vec<String> {
        self.songs.lock().unwrap().clone()
    }
}

impl Drop for LyricSource {
    fn drop(&mut self) {
        self.task.abort();
    }
}
