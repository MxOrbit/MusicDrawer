use std::{fs, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::{
    application::Application,
    domain::{
        cleanup::{CleanupCandidate, CleanupStatus},
        inventory::{FileAvailability, JobFile},
        jobs::Job,
        sources::Source,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    router: Router,
    store: Store,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("music");
        fs::create_dir_all(root.join("Inbox/Nested"))?;
        let store = Store::connect("sqlite::memory:").await?;
        let router = router(
            Application::start_with_file_busy_timeout(
                root.clone(),
                store.clone(),
                Providers::new()?,
                Duration::from_secs(2),
            ),
            root.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            router,
            store,
        })
    }

    fn write(&self, path: &str, contents: &[u8]) -> Result<()> {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().context("missing fixture parent")?)?;
        fs::write(path, contents)?;
        Ok(())
    }

    fn wav(&self, path: &str) -> Result<()> {
        let audio = [0; 160];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36_u32 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(8000_u32.to_le_bytes());
        wave.extend(16000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes());
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        self.write(path, &wave)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Result<T> {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{path}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, None, StatusCode::OK).await
    }

    async fn finished(&self, job: Job) -> Result<Job> {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let state = self.store.get(&job.id).await?.context("job disappeared")?;
                if state.run_status.state.is_terminal() {
                    ensure!(
                        state.run_status.result == Some(RunResult::Succeeded),
                        "{state:?}"
                    );
                    return Ok(state);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .context("timed out waiting for job")?
    }

    async fn manual(&self, config: Value) -> Result<Job> {
        let job = self
            .request(
                Method::POST,
                "/api/jobs",
                Some(config),
                StatusCode::ACCEPTED,
            )
            .await?;
        self.finished(job).await
    }

    async fn source(&self, config: Value) -> Result<Source> {
        self.request(
            Method::POST,
            "/api/sources",
            Some(config),
            StatusCode::CREATED,
        )
        .await
    }

    async fn run_plan(&self, patterns: &[&str], task: Value) -> Result<Job> {
        self.source(json!({"directory": "Inbox/Nested"})).await?;
        let minute = (jiff::Timestamp::now().as_second() / 60 + 24 * 60 - 2) % (24 * 60);
        let time = format!("{:02}:{:02}", minute / 60, minute % 60);
        let source = self
            .source(json!({
                "directory": "Inbox",
                "ignore": patterns,
                "plans": [{
                    "id": "plan", "name": "Plan",
                    "steps": [{"id": "step", "task": task, "mode": "whole_directory"}],
                    "triggers": [{
                        "id": "daily",
                        "schedule": {"kind": "daily", "time": time, "timezone": "UTC"}
                    }]
                }]
            }))
            .await?;
        let path = format!(
            "/api/sources/{}/plans/plan/triggers/daily/run?revision={}",
            source.id, source.revision
        );
        let run = self
            .request(Method::POST, &path, None, StatusCode::ACCEPTED)
            .await?;
        self.finished(run).await
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
}

#[tokio::test]
async fn plan_scan_preserves_ignored_inventory_and_skips_nested_sources() -> Result<()> {
    let fixture = Fixture::new().await?;
    let frozen = [
        "Inbox/Artist/Scans/Old.wav",
        "Inbox/Nested/Old.wav",
        "Inbox/Private-1.wav",
    ];
    let removed = "Inbox/Removed.wav";
    let promoted = "Inbox/Promoted.wav";
    for path in frozen.into_iter().chain([removed]) {
        fixture.wav(path)?;
    }
    let initial = fixture
        .manual(json!({"kind": "scan", "directory": "Inbox"}))
        .await?;
    let root = fixture
        .store
        .root_key(&initial.id)
        .await?
        .context("scan root")?;
    let mut before = Vec::new();
    for path in frozen.into_iter().chain([removed]) {
        let row = fixture
            .store
            .inventory_path(&root, path)
            .await?
            .context(path)?;
        before.push((path, row.id));
    }

    fs::remove_dir_all(fixture.path("Inbox/Artist/Scans"))?;
    fs::remove_file(fixture.path(frozen[1]))?;
    fs::rename(fixture.path(frozen[2]), fixture.path(promoted))?;
    fs::remove_file(fixture.path(removed))?;
    let excluded = ["Inbox/#RECYCLE/New.wav", "Inbox/Nested/New.wav"];
    let visible = "Inbox/Nested Backups/Visible.wav";
    for path in excluded.into_iter().chain([visible]) {
        fixture.wav(path)?;
    }

    let run = fixture
        .run_plan(
            &["#recycle/**", "**/Scans/**", "private-?.wav"],
            json!({"kind": "scan"}),
        )
        .await?;
    let origin = run.origin.as_ref().context("missing frozen origin")?;
    assert_eq!(origin.excluded_directories, ["Inbox/Nested"]);
    for (path, id) in before {
        let record = fixture
            .store
            .inventory_file(&root, &id)
            .await?
            .context(path)?;
        assert_eq!(record.path, path);
        assert_eq!(
            record.availability,
            if path == removed {
                FileAvailability::Removed
            } else {
                FileAvailability::Available
            },
            "{path}",
        );
    }
    let items: Vec<JobFile> = fixture
        .get(&format!(
            "/api/jobs/{}/items?include_unchanged=true",
            run.id
        ))
        .await?;
    let mut paths: Vec<_> = items.iter().map(|item| item.result.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, [visible, promoted, removed]);
    for path in excluded {
        assert!(
            fixture.store.inventory_path(&root, path).await?.is_none(),
            "{path}"
        );
    }

    fixture
        .manual(json!({"kind": "scan", "directory": "Inbox"}))
        .await?;
    for path in excluded {
        assert!(
            fixture.store.inventory_path(&root, path).await?.is_some(),
            "{path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn plan_cleanup_preserves_ignored_files_and_groups_with_incomplete_coverage() -> Result<()> {
    let fixture = Fixture::new().await?;
    let kept = [
        "Inbox/#RECYCLE/.DS_Store",
        "Inbox/Nested/.DS_Store",
        "Inbox/Album/Scans/Page.jpg",
        "Inbox/Album/cover.jpg",
        "Inbox/Album/.DS_Store",
        "Inbox/Private.LRC",
        "Inbox/Song.lrc",
    ];
    for path in kept {
        fixture.write(path, b"fixture data")?;
    }
    fixture.wav("Inbox/Song.WAV")?;
    fixture.write("Inbox/.DS_Store", b"clutter")?;
    fixture.write("Inbox/Clean.lrc", b"[00:00.00]fixture lyric")?;
    fs::create_dir_all(fixture.path("Inbox/Parent/Scans"))?;
    fs::create_dir(fixture.path("Inbox/OpenEmpty"))?;
    let categories = [
        "empty_directory",
        "system_clutter",
        "orphan_lyrics",
        "orphan_album_attachments",
    ];
    let run = fixture
        .run_plan(
            &["#recycle/**", "**/Scans/**", "private.lrc", "*.wav"],
            json!({"kind": "inline", "config": {
                "kind": "cleanup_scan",
                "cleanup_scan": {"categories": categories, "grace_hours": 0, "auto_clean": categories}
            }}),
        )
        .await?;
    let page: Value = fixture
        .get(&format!("/api/jobs/{}/cleanup/candidates", run.id))
        .await?;
    let candidates: Vec<CleanupCandidate> = serde_json::from_value(page["items"].clone())?;
    for path in kept {
        assert_eq!(fs::read(fixture.path(path))?, b"fixture data", "{path}");
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.entry.path == path),
            "{path}"
        );
    }
    assert!(fixture.path("Inbox/Song.WAV").is_file());
    assert!(fixture.path("Inbox/Parent/Scans").is_dir());
    let album = candidates
        .iter()
        .find(|row| row.entry.path == "Inbox/Album")
        .context("protected album")?;
    assert!(!album.entry.selectable);
    assert_eq!(album.status, CleanupStatus::ScanIssue);
    for path in ["Inbox/.DS_Store", "Inbox/Clean.lrc", "Inbox/OpenEmpty"] {
        assert!(!fixture.path(path).exists(), "{path}");
        assert!(
            candidates.iter().any(|row| {
                row.entry.path == path && row.status == CleanupStatus::CleanedAutomatically
            }),
            "{path}"
        );
    }
    assert!(fixture.path("Inbox/Album").is_dir());
    Ok(())
}
