use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunStatus;
use musicdrawer::{
    application::Application,
    domain::{
        inventory::{FileRecord, JobFile},
        jobs::{Job, JobKind, JobStatus},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt;

pub struct Library {
    directory: tempfile::TempDir,
    pub root: PathBuf,
    pub database: String,
}

impl Library {
    pub fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("music");
        fs::create_dir(&root)?;
        let database = format!("sqlite://{}", base.join("catalogue.db").display());
        Ok(Self {
            directory,
            root,
            database,
        })
    }

    pub async fn start(&self) -> Result<Console> {
        // Fail closed if a local-only fixture unexpectedly tries a provider.
        const OFFLINE: &str = "http://127.0.0.1:0";
        let store = Store::connect(&self.database).await?;
        Ok(Console::from_app(
            Application::start(
                self.root.clone(),
                store,
                Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
            ),
            self.directory.path().join("web"),
        ))
    }

    pub fn wav(&self, relative: &str, title: Option<&str>) -> Result<PathBuf> {
        let path = self.root.join(relative);
        write_wav(&path, title, None)?;
        Ok(path)
    }
}

pub fn write_wav(path: &Path, title: Option<&str>, album: Option<&str>) -> Result<()> {
    // RIFF PCM, mono at 8 kHz with eight silent samples.
    const WAV: &[u8; 60] =
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    fs::create_dir_all(path.parent().context("WAV parent")?)?;
    fs::write(path, WAV)?;
    let mut tags = Tag::new(TagType::Id3v2);
    tags.set_artist("Track Artist".into());
    if let Some(title) = title {
        tags.set_title(title.into());
    }
    if let Some(album) = album {
        tags.set_album(album.into());
        tags.insert_text(ItemKey::AlbumArtist, "Album Artist".into());
    }
    tags.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

pub struct Console(Router);

impl Console {
    pub fn from_app(app: Application, assets: PathBuf) -> Self {
        Self(router(app, assets))
    }

    pub async fn request(&self, method: Method, uri: &str, body: Value) -> Result<Response> {
        Ok(self
            .0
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

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        uri: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        let response = self.request(method.clone(), uri, body).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{method} {uri} returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).with_context(|| format!("decoding {method} {uri}"))
    }

    pub async fn get<T: DeserializeOwned>(&self, uri: &str) -> Result<T> {
        self.json(Method::GET, uri, Value::Null, StatusCode::OK)
            .await
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        uri: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        self.json(Method::POST, uri, body, expected).await
    }

    pub async fn files(&self, filter: &[(&str, &str)]) -> Result<Vec<FileRecord>> {
        self.get(&query("/api/library/files", filter)).await
    }

    pub async fn file(&self, path: &str) -> Result<FileRecord> {
        let files = self.files(&[("q", path)]).await?;
        files
            .into_iter()
            .find(|file| file.path == path)
            .with_context(|| format!("current library record missing for {path}"))
    }

    pub async fn select(&self, uri: &str, filter: Value) -> Result<Vec<String>> {
        let response: Value = self.post(uri, filter, StatusCode::OK).await?;
        serde_json::from_value(response["ids"].clone()).context("decoding selected file IDs")
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        self.get(&format!("/api/jobs/{id}")).await
    }

    pub async fn items(&self, job: &Job, filter: &[(&str, &str)]) -> Result<Vec<JobFile>> {
        self.get(&query(&format!("/api/jobs/{}/items", job.id), filter))
            .await
    }

    pub async fn submit(&self, body: Value) -> Result<Job> {
        self.post("/api/jobs", body, StatusCode::ACCEPTED).await
    }

    pub async fn scan(&self, directory: &str) -> Result<Job> {
        let job = self
            .submit(json!({"kind": JobKind::Scan, "directory": directory}))
            .await?;
        self.finished(&job, JobStatus::Completed).await
    }

    #[allow(dead_code)] // Shared by the workflow and archive cancellation fixtures.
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

    pub async fn finished(&self, job: &Job, status: JobStatus) -> Result<Job> {
        let job = wait_for(
            Duration::from_secs(90),
            &format!("job {} to finish as {status:?}", job.id),
            || async {
                let snapshot = self.job(&job.id).await?;
                Ok(snapshot.run_status.state.is_terminal().then_some(snapshot))
            },
        )
        .await?;
        let expected_run = RunStatus::from(status);
        ensure!(
            job.run_status.state == expected_run.state
                && (status == JobStatus::Cancelled || job.run_status.result == expected_run.result),
            "expected {status:?}, got {job:?}"
        );
        Ok(job)
    }
}

fn query(path: &str, filter: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(filter);
    format!("{path}?{}", query.finish())
}

pub async fn until<T, F: Future<Output = Result<Option<T>>>>(
    description: &str,
    check: impl FnMut() -> F,
) -> Result<T> {
    wait_for(Duration::from_secs(30), description, check).await
}

async fn wait_for<T, F: Future<Output = Result<Option<T>>>>(
    time: Duration,
    description: &str,
    mut check: impl FnMut() -> F,
) -> Result<T> {
    tokio::time::timeout(time, async {
        loop {
            if let Some(value) = check().await? {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {description}"))?
}
