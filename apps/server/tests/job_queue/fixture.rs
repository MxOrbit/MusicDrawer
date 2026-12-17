use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::IntoResponse,
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::{RunState, RunStatus};
use musicdrawer::{
    application::Application,
    domain::{
        jobs::{Job, JobStatus},
        stats::JobStatistics,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinHandle};
use tower::ServiceExt;

pub const ALBUM: &str = "Record";
pub const ARTIST: &str = "Artist";
pub const DATE: &str = "2004-04-01";
pub const TITLE: &str = "Song";
pub const NEW_TITLE: &str = "Replacement song";
pub const RETRY_AFTER: u64 = 3;

#[derive(Clone, Copy)]
pub enum Search {
    Reply,
    Pause,
    Cooldown(u64),
    PauseThenCooldown(u64),
}

pub struct Catalog {
    count: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    server: JoinHandle<()>,
}

impl Catalog {
    async fn start(mode: Search) -> Result<(Self, Providers)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let providers = Providers::with_endpoints(&base, &base, &base)?
            .with_discogs(&base, "queue-fixture".into())?;
        let count = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let service = {
            let count = count.clone();
            let gate = gate.clone();
            Router::new().fallback(move |request: axum::extract::Request| {
                let count = count.clone();
                let gate = gate.clone();
                async move {
                    let ordinal = count.fetch_add(1, Ordering::SeqCst);
                    match request.uri().path() {
                        "/database/search" => {
                            let cooldown = match mode {
                                Search::Pause if ordinal == 0 => {
                                    gate.acquire().await.unwrap().forget();
                                    None
                                }
                                Search::Cooldown(seconds) if ordinal == 0 => Some(seconds),
                                Search::PauseThenCooldown(seconds) => {
                                    gate.acquire().await.unwrap().forget();
                                    Some(seconds)
                                }
                                _ => None,
                            };
                            if let Some(seconds) = cooldown {
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    [(header::RETRY_AFTER, seconds.to_string())],
                                ).into_response();
                            }
                            Json(json!({
                                "pagination":{"page":1,"pages":1,"items":1,"per_page":25},
                                "results":[{"id":1,"type":"release","title":format!("{ARTIST} - {ALBUM}")}]
                            })).into_response()
                        }
                        "/releases/1" => Json(json!({
                            "id":1, "title":ALBUM, "artists":[{"name":ARTIST}], "released":DATE,
                            "tracklist":[
                                {"type_":"track", "position":"1-03","title":TITLE},
                                {"type_":"track", "position":"1-04","title":NEW_TITLE}
                            ]
                        })).into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            })
        };
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        Ok((
            Self {
                count,
                gate,
                server,
            },
            providers,
        ))
    }

    pub fn requests(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    pub fn release(&self) {
        self.gate.add_permits(1);
    }
}

impl Drop for Catalog {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub struct Fixture {
    pub _temp: Arc<tempfile::TempDir>,
    pub root: PathBuf,
    pub store: Store,
    pub sql: SqlitePool,
    pub catalog: Catalog,
    #[allow(dead_code)] // The workflow tests exercise internal submission.
    pub app: Application,
    router: Router,
}

#[derive(Debug, Deserialize)]
pub struct QueueNode {
    pub id: String,
    pub job_id: String,
    #[serde(flatten)]
    pub run_status: RunStatus,
    pub blockers: Vec<QueueBlocker>,
    pub file_waiting: i64,
}

#[derive(Debug, Deserialize)]
pub struct QueueBlocker {
    pub id: String,
    pub path: String,
    pub blocking_path: String,
}

impl Fixture {
    pub async fn new(mode: Search) -> Result<Self> {
        Self::open(Arc::new(tempfile::tempdir()?), mode).await
    }

    pub async fn open(temp: Arc<tempfile::TempDir>, mode: Search) -> Result<Self> {
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        fs::create_dir_all(&root)?;
        let db = format!("sqlite://{}", base.join("queue.db").display());
        let store = Store::connect(&db).await?;
        let sql = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&db)
            .await?;
        let (catalog, providers) = Catalog::start(mode).await?;
        let app = Application::start(root.clone(), store.clone(), providers);
        Ok(Self {
            _temp: temp,
            root,
            store,
            sql,
            catalog,
            router: router(app.clone(), base.join("web")),
            app,
        })
    }

    pub fn wav(
        &self,
        relative: &str,
        title: &str,
        album_artist: Option<&str>,
        date: Option<&str>,
    ) -> Result<()> {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().context("WAV directory")?)?;
        fs::write(&path, b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0")?;
        tags(title, album_artist, date).save_to_path(path, WriteOptions::default())?;
        Ok(())
    }

    pub fn bytes(&self, relative: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.root.join(relative))?)
    }

    pub async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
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
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{uri} returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).with_context(|| format!("decoding {uri}"))
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        self.request(Method::POST, path, body, expected).await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, Value::Null, StatusCode::OK)
            .await
    }

    pub async fn submit(&self, body: Value) -> Result<Job> {
        self.post("/api/jobs", body, StatusCode::ACCEPTED).await
    }

    pub async fn cancel(&self, job: &Job) -> Result<Job> {
        let preview: Value = self
            .get(&format!("/api/jobs/{}/cancel-preview", job.id))
            .await?;
        self.post(
            &format!("/api/jobs/{}/cancel", job.id),
            json!({"scope":"run", "confirmation":preview}),
            StatusCode::ACCEPTED,
        )
        .await
    }

    pub async fn status(&self, job: &Job) -> Result<Job> {
        self.get(&format!("/api/jobs/{}", job.id)).await
    }

    pub async fn items(&self, job: &Job) -> Result<Vec<musicdrawer::domain::inventory::JobFile>> {
        self.get(&format!(
            "/api/jobs/{}/items?include_unchanged=true",
            job.id
        ))
        .await
    }

    pub async fn stats(&self, job: &Job) -> Result<JobStatistics> {
        self.get(&format!("/api/jobs/{}/stats", job.id)).await
    }

    pub async fn wait_blockers(&self, job: &Job, expected: &[&Job]) -> Result<QueueNode> {
        let node = self.wait_queue_node(job, expected).await?;
        assert_eq!(self.stats(job).await?.started_at, None);
        assert!(self.items(job).await?.is_empty());
        Ok(node)
    }

    pub async fn wait_queue_node(&self, job: &Job, expected: &[&Job]) -> Result<QueueNode> {
        let node = eventually(
            &format!(
                "{} to be blocked by {:?}",
                job.id,
                expected.iter().map(|job| &job.id).collect::<Vec<_>>()
            ),
            || async {
                let nodes: Vec<QueueNode> = self.get("/api/queue").await?;
                let Some(index) = nodes.iter().position(|node| node.job_id == job.id) else {
                    let status = self.status(job).await?.run_status.state;
                    ensure!(!status.is_terminal(), "{} finished as {status:?}", job.id);
                    return Ok(None);
                };
                ensure!(
                    matches!(
                        nodes[index].run_status.state,
                        RunState::Queued | RunState::Recovering
                    ),
                    "{} started before the expected blocker cleared: {:?}",
                    job.id,
                    nodes[index]
                );
                let actual = &nodes[index].blockers;
                if actual.len() != expected.len()
                    || !expected.iter().all(|job| {
                        nodes[..index].iter().any(|node| {
                            node.job_id == job.id
                                && actual.iter().any(|blocker| blocker.id == node.id)
                        })
                    })
                {
                    return Ok(None);
                }
                Ok(nodes.into_iter().nth(index))
            },
        )
        .await?;
        assert!(matches!(
            self.status(job).await?.run_status.state,
            RunState::Queued | RunState::Recovering
        ));
        Ok(node)
    }

    pub async fn finished(&self, job: &Job, status: JobStatus) -> Result<Job> {
        let job = eventually(
            &format!("job {} to finish as {status:?}", job.id),
            || async {
                let observed = self.status(job).await?;
                Ok(observed.run_status.state.is_terminal().then_some(observed))
            },
        )
        .await?;
        let expected_run = RunStatus::from(status);
        ensure!(
            job.run_status.state == expected_run.state,
            "expected {status:?}, got {job:?}"
        );
        match status {
            JobStatus::Interrupted => ensure!(
                job.run_status.reminders.needs_review > 0,
                "expected an interruption: {job:?}"
            ),
            JobStatus::Cancelled => {}
            _ => ensure!(
                job.run_status.result == expected_run.result,
                "expected {status:?}, got {job:?}"
            ),
        }
        Ok(job)
    }

    pub async fn wait_reason(&self, job: &Job, path: &str, reason: &str) -> Result<()> {
        let outcome = eventually(
            &format!("{} to wait for {path}: {reason}", job.id),
            || async {
                if self
                    .deferred(job, path)
                    .await?
                    .is_some_and(|(stored, _)| stored == reason)
                {
                    return Ok(Some(()));
                }
                let current = self.status(job).await?;
                ensure!(
                    !current.run_status.state.is_terminal(),
                    "{reason}: job already terminal {current:?}, items {:?}",
                    self.items(job).await?
                );
                Ok(None)
            },
        )
        .await;
        match outcome {
            Ok(()) => Ok(()),
            Err(error) => {
                let observed = self.deferred(job, path).await?;
                Err(error).with_context(|| format!("last persisted deferral: {observed:?}"))
            }
        }
    }

    pub async fn deferred(&self, job: &Job, path: &str) -> Result<Option<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT reason, delay_ms FROM task_file_work WHERE job_id = ? AND path = ?",
        )
        .bind(&job.id)
        .bind(path)
        .fetch_optional(&self.sql)
        .await?)
    }

    pub async fn intent(&self, job: &Job, path: &str) -> Result<Option<String>> {
        self.store.file_intent(&job.id, path).await
    }
}

pub async fn eventually<T, F: Future<Output = Result<Option<T>>>>(
    what: &str,
    mut check: impl FnMut() -> F,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Some(value) = check().await? {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {what}"))?
}

pub fn tags(title: &str, album_artist: Option<&str>, date: Option<&str>) -> Tag {
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist(ARTIST.into());
    tag.set_album(ALBUM.into());
    if let Some(artist) = album_artist {
        tag.insert_text(ItemKey::AlbumArtist, artist.into());
    }
    if let Some(date) = date {
        tag.insert_text(ItemKey::RecordingDate, date.into());
    }
    tag
}

pub fn lock_audio(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

pub fn lock_directory(path: &Path) -> Result<File> {
    let file = File::open(path)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

pub fn tagging(fields: &[&str]) -> Value {
    json!({"catalogs":["discogs"],"fields":fields})
}

pub fn tag_request(directory: &str, fields: &[&str]) -> Value {
    json!({"kind":"tag","directory":directory,"tagging":tagging(fields)})
}

pub fn in_place_archive(template: &str) -> Value {
    json!({"tracks":{"filename_template":template,"include_album_tracks":true}})
}

pub fn in_place_archive_request(directory: &str, template: &str) -> Value {
    json!({"kind":"archive_music","directory":directory,"archive_music":in_place_archive(template)})
}
