use std::{
    collections::BTreeMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use lofty::{
    config::WriteOptions,
    id3::v2::{Frame, Id3v2Tag, UniqueFileIdentifierFrame},
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunStatus;
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::JobFileDetails,
        inventory::JobFile,
        jobs::{Job, JobStatus},
        refinement::Catalog,
        source_cache::SourceLink,
    },
    http::router,
    infrastructure::{
        audio::tagging::{inspect_edit, read_cover},
        providers::Providers,
        storage::Store,
    },
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::{net::TcpListener, runtime::Runtime, task::JoinHandle};
use tower::ServiceExt;

pub const ARTIST: &str = "Fixture Artist";
pub const ALBUM: &str = "Fixture Album";
pub const RELEASE: &str = "10000000-0000-4000-8000-000000000001";
pub const NETEASE_ALBUM: u32 = 91;

pub fn recording_id(track: u32) -> String {
    format!("2a000000-0000-4000-8000-{track:012}")
}

#[derive(Clone)]
pub struct Edition {
    pub id: u32,
    pub release_id: String,
    pub title: String,
    pub date: String,
    pub tracks: Vec<(u32, String)>,
}

impl Edition {
    pub fn standard(tracks: u32) -> Self {
        Self {
            id: NETEASE_ALBUM,
            release_id: RELEASE.into(),
            title: ALBUM.into(),
            date: "2004-01-02".into(),
            tracks: (1..=tracks).map(|n| (n, song(n))).collect(),
        }
    }

    fn recording(&self, (n, title): &(u32, String)) -> Value {
        json!({
            "id":recording_id(*n), "title":title, "length":1000,
            "artist-credit":[{"name":ARTIST}], "releases":[{"id":self.release_id,"title":self.title}],
        })
    }

    fn musicbrainz(&self) -> Value {
        let tracks: Vec<_> = self.tracks.iter().enumerate().map(|(index, track)| {
            json!({
                "id":format!("30000000-0000-4000-8000-{:012}", track.0),
                "position":index + 1,"title":track.1,"length":1000,"recording":self.recording(track),
            })
        }).collect();
        json!({
            "id":self.release_id, "title":self.title, "date":self.date,
            "artist-credit":[{"name":ARTIST}],
            "media":[{"position":1,"track-count":tracks.len(),"tracks":tracks}],
        })
    }

    fn netease(&self, origin: &str) -> Value {
        let tracks: Vec<_> = self.tracks.iter().enumerate().map(|(index, (id, title))| {
            json!({"id":id,"name":title,"no":index + 1,"disc":"01","duration":1000,"artists":[{"name":ARTIST}]})
        }).collect();
        let millis = match self.date.as_str() {
            "2004-01-02" => 1_073_001_600_000_i64,
            "2005-01-02" => 1_104_624_000_000,
            "2006-01-02" => 1_136_160_000_000,
            date => panic!("unexpected fixture date {date}"),
        };
        json!({
            "code":200, "album":{
                "id":self.id,"name":self.title,"size":tracks.len(),"publishTime":millis,
                "artist":{"name":ARTIST}, "picUrl":format!("{origin}/art/{}", self.id), "songs":tracks
            }
        })
    }
}

pub fn song(n: u32) -> String {
    format!("Fixture Song {n:02}")
}

pub fn lyric(generation: u8, track: u32) -> String {
    format!("Fixture lyrics generation {generation}, track {track}")
}

pub fn cover(generation: u8) -> Result<Vec<u8>> {
    let mut png = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(1, 1, image::Rgb([generation, 64, 128]))
        .write_to(&mut png, image::ImageFormat::Png)?;
    Ok(png.into_inner())
}

#[derive(Clone, Debug)]
pub struct Call {
    pub path: String,
    pub query: BTreeMap<String, String>,
}

pub struct CatalogFixture {
    origin: String,
    state: Arc<Mutex<State>>,
    server: JoinHandle<std::io::Result<()>>,
}

struct State {
    editions: Vec<Edition>,
    generation: u8,
    delay: Duration,
    detail_error: Option<StatusCode>,
    calls: Vec<Call>,
}

impl CatalogFixture {
    pub async fn new(editions: Vec<Edition>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(State {
            editions,
            generation: 1,
            delay: Duration::ZERO,
            detail_error: None,
            calls: Vec::new(),
        }));
        let router = Router::new().fallback({
            let state = state.clone();
            let origin = origin.clone();
            move |request: Request| {
                let state = state.clone();
                let origin = origin.clone();
                async move {
                    let call = Call {
                        path: request.uri().path().into(),
                        query: url::form_urlencoded::parse(
                            request.uri().query().unwrap_or_default().as_bytes(),
                        )
                        .into_owned()
                        .collect(),
                    };
                    let (response, delay) = {
                        let mut state = state.lock().unwrap();
                        let delay = if call.path == "/ws/2/recording" {
                            state.delay
                        } else {
                            Duration::ZERO
                        };
                        let response = state.response(&call, &origin);
                        state.calls.push(call);
                        (response, delay)
                    };
                    tokio::time::sleep(delay).await;
                    response
                }
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self {
            origin,
            state,
            server,
        })
    }

    pub fn providers(&self, ttl: u64) -> Result<Providers> {
        let base = &self.origin;
        Ok(Providers::with_endpoints(base, base, base)?
            .with_netease(base)?
            .with_qqmusic(base)?
            .with_kugou(base)?
            .with_migu(base)?
            .with_kuwo(base)?
            .with_cache_ttl_days(ttl))
    }

    pub fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    pub fn editions(&self, editions: Vec<Edition>) {
        self.state.lock().unwrap().editions = editions;
    }

    pub fn generation(&self, generation: u8) {
        self.state.lock().unwrap().generation = generation;
    }

    pub fn slow_search(&self, delay: Duration) {
        self.state.lock().unwrap().delay = delay;
    }

    pub fn detail_error(&self, error: Option<StatusCode>) {
        self.state.lock().unwrap().detail_error = error;
    }
}

impl Drop for CatalogFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl State {
    fn response(&self, call: &Call, origin: &str) -> Response {
        let path = call.path.as_str();
        let param = |name| call.query.get(name).map(String::as_str).unwrap_or_default();
        if path == "/ws/2/recording" {
            let query = param("query");
            let rows: Vec<_> = self
                .editions
                .iter()
                .flat_map(|release| {
                    release
                        .tracks
                        .iter()
                        .filter(|(id, title)| {
                            query.contains(&recording_id(*id))
                                || query.replace('–', "-").contains(&format!("\"{title}\""))
                        })
                        .map(|track| release.recording(track))
                })
                .collect();
            return Json(json!({"count":rows.len(),"offset":0,"recordings":rows})).into_response();
        }
        if path == "/ws/2/release" {
            let rows: Vec<_> = self
                .editions
                .iter()
                .filter(|release| {
                    release
                        .tracks
                        .iter()
                        .any(|(id, _)| param("recording") == recording_id(*id))
                        || param("query").contains(&release.title)
                })
                .map(|r| json!({"id":r.release_id,"title":r.title}))
                .collect();
            return Json(
                json!({"release-count":rows.len(),"release-offset":0,"releases":rows,
                "count":rows.len(),"offset":0}),
            )
            .into_response();
        }
        if let Some(id) = path.strip_prefix("/ws/2/release/") {
            return self.detail(
                self.editions
                    .iter()
                    .find(|r| r.release_id == id)
                    .map(Edition::musicbrainz),
            );
        }
        if let Some(id) = path.strip_prefix("/ws/2/recording/") {
            let recording = self.editions.iter().find_map(|r| {
                r.tracks
                    .iter()
                    .find(|(n, _)| recording_id(*n) == id)
                    .map(|track| r.recording(track))
            });
            return self.detail(recording);
        }
        if path == "/api/search/get" {
            let q = param("s").to_lowercase();
            if param("type") == "10" {
                let albums: Vec<_> = self
                    .editions
                    .iter()
                    .filter(|r| q.contains(&r.title.to_lowercase()))
                    .map(|r| json!({"id":r.id,"name":r.title,"artist":{"name":ARTIST}}))
                    .collect();
                return Json(json!({"code":200,"result":{"albumCount":albums.len(),"hasMore":false,"albums":albums}}))
                    .into_response();
            }
            let songs: Vec<_> = self.editions.iter().flat_map(|r| {
                r.tracks.iter().filter(|(_, title)| q.contains(&title.to_lowercase())).map(|(id, title)| {
                    json!({"id":id,"name":title,"artists":[{"name":ARTIST}],"album":{"id":r.id,"name":r.title}})
                })
            }).collect();
            return Json(json!({"code":200,"result":{"songCount":songs.len(),"hasMore":false,"songs":songs}}))
                .into_response();
        }
        if let Some(id) = path.strip_prefix("/api/album/") {
            return self.detail(
                self.editions
                    .iter()
                    .find(|r| r.id.to_string() == id)
                    .map(|r| r.netease(origin)),
            );
        }
        if path == "/api/get" {
            let n = self.editions.iter().find_map(|r| {
                r.tracks.iter().find_map(|(id, title)| {
                    (param("track_name").eq_ignore_ascii_case(title)
                        && param("album_name") == r.title)
                        .then_some(*id)
                })
            });
            return n.map_or_else(
                || StatusCode::NOT_FOUND.into_response(),
                |n| {
                    Json(json!({"plainLyrics":lyric(self.generation, n),"duration":1.0}))
                        .into_response()
                },
            );
        }
        if path == "/api/song/lyric" {
            let id = param("id").parse::<u32>().unwrap();
            return Json(json!({"code":200,"lrc":{"lyric":lyric(self.generation, id)}}))
                .into_response();
        }
        if path.starts_with("/art/")
            || (path.starts_with("/release/") && path.ends_with("/front-500"))
        {
            return (
                [("content-type", "image/png")],
                cover(self.generation).unwrap(),
            )
                .into_response();
        }
        // Never redirect or fall back to a live provider.
        (
            StatusCode::BAD_REQUEST,
            format!("unexpected fixture request {call:?}"),
        )
            .into_response()
    }

    fn detail(&self, response: Option<Value>) -> Response {
        if let Some(status) = self.detail_error {
            return status.into_response();
        }
        response.map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |body| Json(body).into_response(),
        )
    }
}

pub struct Library {
    _temp: tempfile::TempDir,
    pub root: PathBuf,
    database: String,
    runtime: Option<Runtime>,
    pub app: Router,
    pub store: Store,
}

impl Library {
    pub async fn new(providers: Providers) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("music");
        fs::create_dir_all(root.join("Inbox"))?;
        let database = format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("library.db").display()
        );
        let (runtime, store, app) = Self::start(&root, &database, providers).await?;
        Ok(Self {
            _temp: temp,
            root,
            database,
            runtime: Some(runtime),
            app,
            store,
        })
    }

    async fn start(
        root: &Path,
        database: &str,
        providers: Providers,
    ) -> Result<(Runtime, Store, Router)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let root = root.to_owned();
        let database = database.to_owned();
        let result = runtime
            .spawn(async move {
                let store = Store::connect(&database).await?;
                let app = router(
                    Application::start(root.clone(), store.clone(), providers),
                    root.join("web"),
                );
                Ok::<_, anyhow::Error>((store, app))
            })
            .await;
        match result {
            Ok(Ok((store, app))) => Ok((runtime, store, app)),
            Ok(Err(error)) => {
                runtime.shutdown_background();
                Err(error)
            }
            Err(error) => {
                runtime.shutdown_background();
                Err(error.into())
            }
        }
    }

    pub async fn restart(&mut self, providers: Providers) -> Result<()> {
        let old = self.runtime.take().context("missing app runtime")?;
        tokio::task::spawn_blocking(move || drop(old)).await?;
        let (runtime, store, app) = Self::start(&self.root, &self.database, providers).await?;
        self.runtime = Some(runtime);
        self.store = store;
        self.app = app;
        Ok(())
    }

    pub async fn request(
        &self,
        method: &str,
        uri: &str,
        expected: StatusCode,
        body: Value,
    ) -> Result<Value> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{method} {uri}: {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn run(&self, body: Value) -> Result<(Job, Vec<JobFile>)> {
        self.run_with_status(body, JobStatus::Completed).await
    }

    pub async fn run_with_status(
        &self,
        body: Value,
        status: JobStatus,
    ) -> Result<(Job, Vec<JobFile>)> {
        let accepted: Job = serde_json::from_value(
            self.request("POST", "/api/jobs", StatusCode::ACCEPTED, body)
                .await?,
        )?;
        self.results_with_status(&accepted.id, status).await
    }

    pub async fn results(&self, id: &str) -> Result<(Job, Vec<JobFile>)> {
        self.results_with_status(id, JobStatus::Completed).await
    }

    async fn results_with_status(
        &self,
        id: &str,
        status: JobStatus,
    ) -> Result<(Job, Vec<JobFile>)> {
        let job = tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let row = self
                    .request(
                        "GET",
                        &format!("/api/jobs/{id}"),
                        StatusCode::OK,
                        Value::Null,
                    )
                    .await?;
                let job: Job = serde_json::from_value(row)?;
                if job.run_status.state.is_terminal() {
                    let expected_run = RunStatus::from(status);
                    ensure!(
                        (job.run_status.state, job.run_status.result)
                            == (expected_run.state, expected_run.result),
                        "expected {status:?}: {job:?}"
                    );
                    return Ok::<_, anyhow::Error>(job);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for job {id}"))??;
        let items = self
            .request(
                "GET",
                &format!("/api/jobs/{id}/items?include_unchanged=true"),
                StatusCode::OK,
                Value::Null,
            )
            .await?;
        Ok((job, serde_json::from_value(items)?))
    }

    pub async fn scan(&self) -> Result<()> {
        let (job, _) = self.run(json!({"kind":"scan"})).await?;
        assert_eq!(job.failed, 0);
        Ok(())
    }

    pub async fn id(&self, path: &str) -> Result<String> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", path)
            .finish();
        let rows = self
            .request(
                "GET",
                &format!("/api/library/files?{query}"),
                StatusCode::OK,
                Value::Null,
            )
            .await?;
        let rows: Vec<musicdrawer::domain::inventory::FileRecord> = serde_json::from_value(rows)?;
        Ok(rows
            .into_iter()
            .find(|row| row.path == path)
            .with_context(|| format!("no inventory row for {path}"))?
            .id)
    }

    pub async fn edit(&self, path: &str, id: &str, set: Value) -> Result<()> {
        let before = inspect_edit(&self.root, path)?;
        let preview = self.request("POST", "/api/refinement/preview", StatusCode::OK,
            json!({"kind":"single_file","file_id":id,"revision":before.revision,"patch":{"set":set}})
        ).await?;
        assert!(preview["confirmation_id"].is_string(), "{preview}");
        let job: Job = serde_json::from_value(
            self.request(
                "POST",
                "/api/refinement/jobs",
                StatusCode::ACCEPTED,
                json!({"confirmation_id":preview["confirmation_id"]}),
            )
            .await?,
        )?;
        let (_, rows) = self.results(&job.id).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].result.status,
            musicdrawer::domain::jobs::ItemStatus::Updated
        );
        assert_eq!(self.id(path).await?, id);
        Ok(())
    }

    pub async fn links(&self, job: &Job, id: &str, catalog: Catalog) -> Result<Vec<SourceLink>> {
        let root = self
            .store
            .root_key(&job.id)
            .await?
            .context("job has no root scope")?;
        self.store.source_links(&root, id, catalog).await
    }

    pub async fn details(&self, job: &Job, row: &JobFile) -> Result<JobFileDetails> {
        let path = format!("/api/jobs/{}/items/{}/details", job.id, row.id);
        Ok(serde_json::from_value(
            self.request("GET", &path, StatusCode::OK, Value::Null)
                .await?,
        )?)
    }

    pub async fn cache_rows(&self, kind: &str) -> Result<Vec<(String, String, String, i64)>> {
        let mut conn = SqliteConnection::connect(&self.database).await?;
        Ok(sqlx::query_as(
            "SELECT cache_key,payload,revision,expires_at FROM source_cache WHERE kind = ? ORDER BY cache_key",
        ).bind(kind).fetch_all(&mut conn).await?)
    }

    pub async fn expire_metadata(&self) -> Result<()> {
        let mut conn = SqliteConnection::connect(&self.database).await?;
        let result = sqlx::query("UPDATE source_cache SET expires_at = 0 WHERE kind = 'metadata'")
            .execute(&mut conn)
            .await?;
        assert!(result.rows_affected() > 0);
        Ok(())
    }

    pub fn assets(&self, path: &str, generation: u8, track: u32) -> Result<()> {
        let read = inspect_edit(&self.root, path)?;
        assert_eq!(
            read.tags.lyrics.as_deref(),
            Some(lyric(generation, track).as_str()),
            "{path}"
        );
        let image = read_cover(&self.root, path, &read.revision)?
            .with_context(|| format!("missing embedded artwork at {path}"))?;
        assert_eq!(image.data, cover(generation)?, "{path}");
        Ok(())
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

pub fn tagging(catalog: &str, fields: &[&str], prefer: Option<bool>, overwrite: bool) -> Value {
    let mut options = json!({"catalogs":[catalog],"fields":fields,"overwrite":overwrite});
    if let Some(prefer) = prefer {
        options["prefer_cache"] = json!(prefer);
    }
    json!({"kind":"tag","directory":"Inbox","tagging":options})
}

pub fn select(mut job: Value, ids: &[&str]) -> Value {
    job["directory"] = json!("");
    job["selection"] = json!({"mode":"files","ids":ids});
    job
}

pub fn wav(
    root: &Path,
    path: &str,
    title: &str,
    album: Option<&str>,
    track: u32,
    mbids: bool,
) -> Result<()> {
    let path = root.join(path);
    fs::create_dir_all(path.parent().context("fixture file has no parent")?)?;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&16036u32.to_le_bytes());
    bytes.extend_from_slice(
        b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x80\x3e\0\0",
    );
    bytes.resize(16044, 0); // 1s mono, s16 PCM at 8 kHz.
    fs::write(&path, bytes)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist(ARTIST.into());
    tag.set_track(track);
    tag.set_disk(1);
    if let Some(album) = album {
        tag.set_album(album.into());
        tag.insert_text(ItemKey::AlbumArtist, ARTIST.into());
    }
    if mbids {
        let mut tag = Id3v2Tag::from(tag);
        tag.insert_user_text("MusicBrainz Album Id".into(), RELEASE.into());
        tag.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
            "http://musicbrainz.org",
            recording_id(track).into_bytes(),
        )));
        tag.save_to_path(path, WriteOptions::default())?;
    } else {
        tag.save_to_path(path, WriteOptions::default())?;
    }
    Ok(())
}
