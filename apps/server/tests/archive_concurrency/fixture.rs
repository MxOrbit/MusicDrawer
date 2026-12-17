use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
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
        stats::JobStatistics,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tower::ServiceExt;

pub const ALBUM_ARTIST: &str = "Album Artist";
pub const TRACK_ARTIST: &str = "Track Artist";
pub const DATE: &str = "2004-03-15";
const NETEASE_ID: u64 = 101;
pub const NETEASE_SEARCH: &str = "/api/search/get";
pub const NETEASE_DETAIL: &str = "/api/album/101";

pub struct Fixture {
    _temp: tempfile::TempDir,
    pub root: PathBuf,
    app: Router,
    #[allow(dead_code)]
    application: Application,
}

impl Fixture {
    pub async fn new(fixture: &CatalogServer) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("Music");
        for directory in ["Inbox", "Library"] {
            fs::create_dir_all(root.join(directory))?;
        }
        let (application, app) = Self::open(&root, fixture).await?;
        Ok(Self {
            _temp: temp,
            root,
            app,
            application,
        })
    }

    #[allow(dead_code)]
    pub(super) fn database_url(&self) -> String {
        format!(
            "sqlite://{}",
            self.root.with_file_name("jobs.sqlite").display()
        )
    }

    async fn open(root: &Path, fixture: &CatalogServer) -> Result<(Application, Router)> {
        let store = Store::connect(&format!(
            "sqlite://{}",
            root.with_file_name("jobs.sqlite").display()
        ))
        .await?;
        let base = &fixture.base;
        let providers = Providers::with_endpoints(base, base, base)?
            .with_netease(base)?
            .with_qqmusic(base)?
            .with_migu(base)?
            .with_kugou(base)?
            .with_kuwo(base)?
            .with_cache_ttl_days(30);
        let application = Application::start(root.to_owned(), store, providers);
        let app = router(application.clone(), root.with_file_name("web"));
        Ok((application, app))
    }

    #[allow(dead_code)]
    pub(super) async fn restart(&mut self, provider: &CatalogServer) -> Result<()> {
        timeout(Duration::from_secs(5), self.application.shutdown()).await?;
        (self.application, self.app) = Self::open(&self.root, provider).await?;
        Ok(())
    }

    pub(super) async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Result<T> {
        let request = Request::builder().method(method).uri(path);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))?,
            None => request.body(Body::empty())?,
        };
        let response = self.app.clone().oneshot(request).await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{path}: expected {expected}, got {status}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).with_context(|| format!("decode {path}"))
    }

    pub async fn enqueue(
        &self,
        directory: &str,
        destination: &str,
        template: &str,
        catalogs: &[&str],
    ) -> Result<Job> {
        self.request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music",
                "directory": directory,
                "archive_music":{"albums":{
                    "destination": destination,
                    "directory_template": template,
                    "lookup_release_date": true,
                    "catalogs": catalogs,
                }}
            })),
            StatusCode::ACCEPTED,
        )
        .await
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        self.request(
            Method::GET,
            &format!("/api/jobs/{id}"),
            None,
            StatusCode::OK,
        )
        .await
    }

    pub async fn stats(&self, id: &str) -> Result<JobStatistics> {
        self.request(
            Method::GET,
            &format!("/api/jobs/{id}/stats"),
            None,
            StatusCode::OK,
        )
        .await
    }

    pub async fn items(&self, id: &str) -> Result<Vec<JobFile>> {
        let path = format!("/api/jobs/{id}/items?include_unchanged=true");
        self.request(Method::GET, &path, None, StatusCode::OK).await
    }

    pub async fn details(&self, job: &str, row: &JobFile) -> Result<JobFileDetails> {
        let path = format!("/api/jobs/{job}/items/{}/details", row.id);
        self.request(Method::GET, &path, None, StatusCode::OK).await
    }

    pub async fn finish(&self, id: &str, expected: JobStatus) -> Result<Job> {
        let job = eventually("terminal job status", || async {
            let job = self.job(id).await?;
            Ok(job.run_status.state.is_terminal().then_some(job))
        })
        .await?;
        let expected_run = RunStatus::from(expected);
        ensure!(
            (job.run_status.state, job.run_status.result)
                == (expected_run.state, expected_run.result),
            "expected {expected:?}: {job:?}"
        );
        Ok(job)
    }
}

pub async fn eventually<T, Fut>(condition: &str, mut observe: impl FnMut() -> Fut) -> Result<T>
where
    Fut: Future<Output = Result<Option<T>>>,
{
    timeout(Duration::from_secs(30), async {
        loop {
            if let Some(value) = observe().await? {
                return Ok(value);
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {condition}"))?
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audio {
    inode: u64,
    bytes: Vec<u8>,
}

impl Audio {
    pub fn read(path: &Path) -> Result<Self> {
        Ok(Self {
            inode: fs::metadata(path)?.ino(),
            bytes: fs::read(path)?,
        })
    }
}

pub fn track(
    path: &Path,
    album: &str,
    artist: Option<&str>,
    date: Option<&str>,
    release: Option<&str>,
) -> Result<Audio> {
    fs::create_dir_all(path.parent().context("WAV parent")?)?;
    // A standalone PCM WAV with native ID3v2 tags and no external fixture data.
    fs::write(
        path,
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    )?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Song".into());
    tag.set_artist(TRACK_ARTIST.into());
    tag.set_album(album.into());
    tag.set_disk(1);
    tag.set_track(1);
    if let Some(artist) = artist {
        tag.insert_text(ItemKey::AlbumArtist, artist.into());
    }
    if let Some(date) = date {
        tag.insert_text(ItemKey::ReleaseDate, date.into());
    }
    let mut id3 = Id3v2Tag::from(tag);
    if let Some(release) = release {
        id3.insert_user_text("MusicBrainz Album Id".into(), release.into());
    }
    id3.save_to_path(path, WriteOptions::default())?;
    Audio::read(path)
}

pub struct CatalogServer {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl CatalogServer {
    pub async fn bind<F, Fut>(handler: F) -> Result<Self>
    where
        F: Fn(String, usize) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind catalog fixture")?;
        let base = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let logged = requests.clone();
        let app = Router::new().fallback(move |request: Request| {
            let handler = handler.clone();
            let logged = logged.clone();
            async move {
                let uri = request.uri().to_string();
                let attempt = {
                    let mut requests = logged.lock().unwrap();
                    let attempt = requests.iter().filter(|seen| *seen == &uri).count() + 1;
                    requests.push(uri.clone());
                    attempt
                };
                if request.method() != Method::GET {
                    return StatusCode::METHOD_NOT_ALLOWED.into_response();
                }
                handler(uri, attempt).await
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self {
            base,
            requests,
            task,
        })
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for CatalogServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn mb_path(id: &str) -> String {
    format!("/ws/2/release/{id}")
}

pub fn mb_release(id: &str, title: &str, artist: &str, date: Option<&str>) -> Response {
    Json(json!({
        "id": id, "title": title, "date": date, "artist-credit": [{"name": artist}],
        "media": [{"position": 1, "track-count": 1, "tracks": [{
            "position": 1, "title": "Song",
            "recording": {"id": "10000000-0000-4000-8000-000000000001", "title": "Song",
                          "artist-credit": [{"name": TRACK_ARTIST}]}
        }]}]
    }))
    .into_response()
}

pub fn netease(uri: &str, title: &str) -> Response {
    let Some(rest) = uri.strip_prefix(NETEASE_SEARCH) else {
        if uri == NETEASE_DETAIL {
            return Json(json!({
                "code": 200, "album": {
                    "id": NETEASE_ID, "name": title, "size": 1,
                    "artists": [{"name": ALBUM_ARTIST}],
                    "publishTime": 1_310_428_800_000_i64,
                    "songs": [{"id": 501, "name": "Song", "artists": [{"name": TRACK_ARTIST}],
                               "disc": "01", "no": 1}]
                }
            }))
            .into_response();
        }
        return StatusCode::NOT_FOUND.into_response();
    };
    let query = format!("http://127.0.0.1{NETEASE_SEARCH}{rest}");
    let url = url::Url::parse(&query).unwrap();
    if !url
        .query_pairs()
        .any(|(name, value)| name == "s" && value == title)
        || !url
            .query_pairs()
            .any(|(name, value)| name == "type" && value == "10")
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    Json(json!({
        "code": 200, "result": {"albumCount": 1, "albums": [{
            "id": NETEASE_ID, "name": title, "artists": [{"name": ALBUM_ARTIST}]
        }]}
    }))
    .into_response()
}

pub fn cooldown(seconds: &'static str) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds)],
    )
        .into_response()
}

pub fn request_path(uri: &str) -> &str {
    uri.split_once('?').map_or(uri, |(path, _)| path)
}
