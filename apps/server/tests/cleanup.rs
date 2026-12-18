use std::{
    collections::BTreeSet,
    fs::{self, Permissions},
    io::Cursor,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use lofty::{
    TextEncoding,
    config::WriteOptions,
    id3::v2::{Frame, Id3v2Tag, UnsynchronizedTextFrame},
    tag::TagExt,
};
use musicdrawer::domain::jobs::{RunResult, RunState};
use musicdrawer::{
    application::Application,
    domain::{
        cleanup::{
            CleanupCandidate, CleanupCategory, CleanupEntry, CleanupFindingKind, CleanupLink,
            CleanupOutcome, CleanupPreviewKind, CleanupReason, CleanupStatus, CleanupTrigger,
        },
        jobs::{Job, JobKind, JobStatus},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt;
use uuid::Uuid;

const ALL_CATEGORIES: [CleanupCategory; 8] = [
    CleanupCategory::EmptyDirectory,
    CleanupCategory::InvalidSymlink,
    CleanupCategory::TemporaryArtifact,
    CleanupCategory::OrphanLyrics,
    CleanupCategory::OrphanAlbumAttachments,
    CleanupCategory::SystemClutter,
    CleanupCategory::EmptySidecarLyrics,
    CleanupCategory::EmptyEmbeddedLyrics,
];
const ACTUAL_LYRIC: &str = "[00:01.00]实际歌词\n";
const EMPTY_LYRIC: &str = "[ti:Lonely]\n[00:12.00]\n";
const CUE: &[u8] =
    b"FILE \"disc.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Gone\"\n    INDEX 01 00:00:00\n";

#[tokio::test]
async fn exhausted_cleanup_finalization_can_continue_from_its_confirmed_targets() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    let orphan = "Inbox/orphan.lrc";
    fixture.write(orphan, ACTUAL_LYRIC.as_bytes())?;
    let database = fixture
        .root
        .parent()
        .context("test database directory")?
        .join("jobs.db");
    let sql = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display())).await?;
    sqlx::query(
        "CREATE TRIGGER reject_cleanup_finalization BEFORE UPDATE ON cleanup_operations
         WHEN NEW.id = OLD.job_id AND OLD.status = 'running' AND NEW.status = 'completed'
         BEGIN SELECT RAISE(ABORT, 'injected cleanup finalization rollback'); END",
    )
    .execute(&sql)
    .await?;
    let (status, body) = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "cleanup_scan",
                "directory": "Inbox",
                "cleanup_scan": {"categories": ["orphan_lyrics"], "auto_clean": ["orphan_lyrics"]}
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Job = serde_json::from_value(body)?;
    let path = format!("/api/jobs/{}", job.id);
    let failed: Job = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let (status, body) = fixture.get(&path).await?;
            assert_eq!(status, StatusCode::OK);
            let observed: Job = serde_json::from_value(body)?;
            if observed.run_status.state.is_terminal() {
                return anyhow::Ok(observed);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(failed.run_status.result, Some(RunResult::PartiallyFailed));
    assert_eq!(failed.reason.as_deref(), Some("retry_exhausted"));
    assert!(failed.can_resume);
    assert!(!fixture.root.join(orphan).exists());
    let before = fixture
        .page(&job.id, "")
        .await?
        .summary
        .automatic
        .context("automatic operation")?;
    assert_eq!((before.processed, before.total, before.cleaned), (1, 1, 1));
    assert!(before.error.is_none());
    sqlx::query("DROP TRIGGER reject_cleanup_finalization")
        .execute(&sql)
        .await?;

    // Reuse the prior receipt without applying the cleanup to a replacement.
    let replacement = b"[00:01.00]New lyrics";
    fixture.write(orphan, replacement)?;
    let (status, _) = fixture
        .request(Method::POST, &format!("{path}/resume"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    fixture.finish(&job.id).await?;
    let after = fixture
        .page(&job.id, "")
        .await?
        .summary
        .automatic
        .context("resumed operation")?;
    assert_eq!((after.processed, after.total, after.cleaned), (1, 1, 1));
    assert_eq!(fs::read(fixture.root.join(orphan))?, replacement);
    Ok(())
}

#[tokio::test]
async fn cleanup_removes_proven_empty_embedded_lyrics_with_an_unreadable_sibling() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    let path = "Inbox/Mixed.wav";
    fixture.wav(path)?;
    let audio = fixture.root.join(path);
    let pcm = fs::read(&audio)?[36..].to_vec();
    let valid = "Words to retain";
    let unreadable = "\u{fffd}";
    let mut tagged = Id3v2Tag::new();
    for (language, text) in [
        (*b"eng", valid),
        (*b"jpn", EMPTY_LYRIC),
        (*b"und", unreadable),
    ] {
        tagged.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            language,
            "",
            text,
        )));
    }
    tagged.save_to_path(&audio, WriteOptions::default())?;

    let job = fixture
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["empty_embedded_lyrics"],
                "auto_clean": ["empty_embedded_lyrics"]
            })),
        )
        .await?;
    let page = fixture.page(&job.id, "").await?;
    let row = candidate(&page, path);
    assert_eq!(row.status, CleanupStatus::CleanedAutomatically);
    assert!(has_finding(row, CleanupFindingKind::LyricUnreadable));
    assert_eq!(page.summary.cleaned_automatically, 1);

    let cleaned = fs::read(&audio)?;
    assert!(cleaned.windows(pcm.len()).any(|bytes| bytes == pcm));
    for retained in [valid, unreadable] {
        assert!(
            cleaned
                .windows(retained.len())
                .any(|bytes| bytes == retained.as_bytes())
        );
    }
    assert!(
        !cleaned
            .windows(EMPTY_LYRIC.len())
            .any(|bytes| bytes == EMPTY_LYRIC.as_bytes())
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_refreshes_group_members_and_filters_their_results() -> Result<()> {
    let fixture = Fixture::new().await?;
    let album = "Inbox/Album";
    let first = "Inbox/Album/One.txt";
    let second = "Inbox/Album/Scans/Two.txt";
    fixture.write(&format!("{album}/cover.png"), &png_bytes()?)?;
    fixture.write(first, b"first selected member")?;
    fixture.write(second, b"second selected member")?;
    let job = fixture
        .cleanup(
            "Inbox",
            Some(json!({ "categories": ["orphan_album_attachments"] })),
        )
        .await?;
    let page = fixture.page(&job.id, "status=needs_confirmation").await?;
    let group = candidate(&page, album);
    let group_id = group.entry.id.as_str();
    let initial = fixture.members(&job.id, group_id, "").await?;
    let first_id = member(&initial, first).id.as_str();
    let second_id = member(&initial, second).id.as_str();
    let operation = fixture
        .start_operation(
            &job.id,
            &[(group_id, Some(first_id)), (group_id, Some(second_id))],
        )
        .await?;
    assert_eq!((operation.cleaned, operation.invalidated), (2, 0));
    assert!(!fixture.root.join(first).exists() && !fixture.root.join(second).exists());
    assert!(fixture.root.join(format!("{album}/cover.png")).is_file());
    let filtered = fixture.page(&job.id, "status=cleaned_manually").await?;
    assert_eq!(filtered.total, 1);
    assert_eq!(candidate(&filtered, album).entry.id, group_id);
    let items = fixture
        .members(&job.id, group_id, "status=cleaned_manually")
        .await?;
    assert_eq!(items.total, 2);
    assert!(items.items.iter().all(|entry| {
        entry.result.as_ref().is_some_and(|outcome| {
            outcome.trigger == CleanupTrigger::Manual && outcome.outcome == CleanupOutcome::Cleaned
        })
    }));
    Ok(())
}

#[tokio::test]
async fn cleanup_queues_disjoint_confirmations_on_the_same_scan() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(3), 0).await?;
    let first = "Inbox/One.lrc";
    let second = "Inbox/Two.lrc";
    for path in [first, second] {
        fixture.write(path, ACTUAL_LYRIC.as_bytes())?;
    }
    let job = fixture
        .cleanup("Inbox", Some(json!({ "categories": ["orphan_lyrics"] })))
        .await?;
    let page = fixture.page(&job.id, "").await?;
    let first_id = candidate(&page, first).entry.id.as_str();
    let second_id = candidate(&page, second).entry.id.as_str();
    let locked = fs::File::open(fixture.root.join(first))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let first_request = Uuid::new_v4().to_string();
    let first_run = fixture
        .begin_operation(&job.id, &first_request, &[(first_id, None)])
        .await?;
    fixture
        .wait_operation_waiting(&job.id, &first_run.id)
        .await?;
    let second_run = fixture
        .begin_operation(&job.id, &Uuid::new_v4().to_string(), &[(second_id, None)])
        .await?;
    assert_eq!(second_run.status, JobStatus::Queued);
    let (overlap, _) = fixture
        .operation_request(&job.id, &Uuid::new_v4().to_string(), &[(first_id, None)])
        .await?;
    assert_eq!(overlap, StatusCode::CONFLICT);
    drop(locked);
    assert_eq!(
        fixture
            .wait_operation(&job.id, &first_run.id)
            .await?
            .cleaned,
        1
    );
    assert_eq!(
        fixture
            .wait_operation(&job.id, &second_run.id)
            .await?
            .cleaned,
        1
    );
    assert_eq!(fixture.operations(&job.id).await?.total, 2);
    assert!(!fixture.root.join(first).exists() && !fixture.root.join(second).exists());
    Ok(())
}

#[derive(Deserialize)]
struct Page {
    items: Vec<CleanupCandidate>,
    total: i64,
    summary: Summary,
}

#[derive(Deserialize)]
struct Summary {
    pending: i64,
    needs_confirmation: i64,
    scan_issues: i64,
    bytes: i64,
    unknown_bytes: i64,
    found: i64,
    cleaned_automatically: i64,
    cleaned_manually: i64,
    invalidated: i64,
    failed: i64,
    freed_bytes: i64,
    unknown_freed_bytes: i64,
    automatic: Option<Operation>,
}

#[derive(Clone, Debug, Deserialize)]
struct Operation {
    id: String,
    status: JobStatus,
    cancel_requested: bool,
    total: i64,
    processed: i64,
    cleaned: i64,
    failed: i64,
    invalidated: i64,
    deferred: i64,
    freed_bytes: i64,
    created_at: i64,
    finished_at: Option<i64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct OperationPage {
    items: Vec<Operation>,
    total: i64,
}

#[derive(Deserialize)]
struct MemberPage {
    items: Vec<CleanupEntry>,
    total: i64,
}

#[derive(Deserialize)]
struct Selection {
    ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Preview {
    Lyrics {
        text: String,
    },
    Cover {
        mime: String,
        data: String,
    },
    Symlink {
        link: CleanupLink,
        finding: Option<CleanupFindingKind>,
    },
    EmbeddedLyrics,
}

struct Fixture {
    _temp: Option<tempfile::TempDir>,
    root: PathBuf,
    app: Router,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_timeouts(Duration::from_secs(2), 86_400_000).await
    }

    async fn with_timeouts(busy_timeout: Duration, cleanup_grace_ms: i64) -> Result<Self> {
        Self::with_database_url(busy_timeout, cleanup_grace_ms, None).await
    }

    async fn with_database_url(
        busy_timeout: Duration,
        cleanup_grace_ms: i64,
        database_url: Option<&str>,
    ) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        let sqlite_url = format!("sqlite://{}", base.join("jobs.db").display());
        let url = database_url.unwrap_or(&sqlite_url);
        let mut fixture = Self::open_url(root, &base, url, busy_timeout, cleanup_grace_ms).await?;
        fixture._temp = Some(temp);
        Ok(fixture)
    }

    async fn open(
        root: PathBuf,
        database: PathBuf,
        busy_timeout: Duration,
        cleanup_grace_ms: i64,
    ) -> Result<Self> {
        let base = database
            .parent()
            .context("missing fixture database directory")?;
        let url = format!("sqlite://{}", database.display());
        Self::open_url(root, base, &url, busy_timeout, cleanup_grace_ms).await
    }

    async fn open_url(
        root: PathBuf,
        base: &Path,
        url: &str,
        busy_timeout: Duration,
        cleanup_grace_ms: i64,
    ) -> Result<Self> {
        fs::create_dir_all(root.join("Inbox"))?;
        let store = Store::connect(url).await?;
        let loopback = "http://127.0.0.1:0";
        let providers = Providers::with_endpoints(loopback, loopback, loopback)?
            .with_qqmusic(loopback)?
            .with_netease(loopback)?
            .with_kugou(loopback)?
            .with_migu(loopback)?
            .with_kuwo(loopback)?;
        let app = router(
            Application::start_with_timeouts(
                root.clone(),
                store,
                providers,
                busy_timeout,
                cleanup_grace_ms,
            ),
            base.join("web"),
        );
        Ok(Self {
            _temp: None,
            root,
            app,
        })
    }

    fn dir(&self, path: &str) -> Result<()> {
        fs::create_dir_all(self.root.join(path))?;
        Ok(())
    }

    fn write(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().context("missing fixture parent")?)?;
        fs::write(path, bytes)?;
        Ok(())
    }

    fn wav(&self, path: &str) -> Result<()> {
        let audio = [0_u8; 160];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36_u32 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(8_000_u32.to_le_bytes());
        wave.extend(16_000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes());
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        self.write(path, &wave)
    }

    fn symlink(&self, target: &str, link: &str) -> Result<()> {
        let link = self.root.join(link);
        fs::create_dir_all(link.parent().context("missing link parent")?)?;
        symlink(target, link)?;
        Ok(())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder().method(method).uri(path);
        let body = if let Some(body) = body {
            request = request.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&body)?)
        } else {
            Body::empty()
        };
        let response = self.app.clone().oneshot(request.body(body)?).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, value))
    }

    async fn get(&self, path: &str) -> Result<(StatusCode, Value)> {
        self.request(Method::GET, path, None).await
    }

    async fn submit(&self, body: Value) -> Result<Job> {
        let (status, value) = self.request(Method::POST, "/api/jobs", Some(body)).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {value}");
        let queued: Job = serde_json::from_value(value)?;
        self.finish(&queued.id).await
    }

    async fn finish(&self, id: &str) -> Result<Job> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (status, value) = self.get(&format!("/api/jobs/{id}")).await?;
                ensure!(status == StatusCode::OK, "get job: {status} {value}");
                let job: Job = serde_json::from_value(value)?;
                if job.run_status.state.is_terminal() {
                    ensure!(
                        job.run_status.result == Some(RunResult::Succeeded),
                        "job failed: {job:?}"
                    );
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .context("timed out waiting for cleanup job")?
    }

    async fn cleanup(&self, directory: &str, options: Option<Value>) -> Result<Job> {
        let mut body = json!({"kind":"cleanup_scan", "directory":directory});
        if let Some(options) = options {
            body["cleanup_scan"] = options;
        }
        self.submit(body).await
    }

    async fn operation_request(
        &self,
        job: &str,
        request_id: &str,
        items: &[(&str, Option<&str>)],
    ) -> Result<(StatusCode, Value)> {
        let items: Vec<_> = items
            .iter()
            .map(|(candidate_id, member_id)| {
                json!({"candidate_id": candidate_id, "member_id": member_id})
            })
            .collect();
        self.request(
            Method::POST,
            &format!("/api/jobs/{job}/cleanup/operations"),
            Some(json!({"request_id": request_id, "items": items})),
        )
        .await
    }

    async fn begin_operation(
        &self,
        job: &str,
        request_id: &str,
        items: &[(&str, Option<&str>)],
    ) -> Result<Operation> {
        let (status, value) = self.operation_request(job, request_id, items).await?;
        ensure!(
            status == StatusCode::ACCEPTED,
            "start cleanup operation: {status} {value}"
        );
        Ok(serde_json::from_value(value)?)
    }

    async fn start_operation(
        &self,
        job: &str,
        items: &[(&str, Option<&str>)],
    ) -> Result<Operation> {
        let request_id = Uuid::new_v4().to_string();
        let operation = self.begin_operation(job, &request_id, items).await?;
        self.wait_operation(job, &operation.id).await
    }

    async fn operations(&self, job: &str) -> Result<OperationPage> {
        let (status, value) = self
            .get(&format!(
                "/api/jobs/{job}/cleanup/operations?offset=0&limit=500"
            ))
            .await?;
        ensure!(
            status == StatusCode::OK,
            "cleanup operations: {status} {value}"
        );
        Ok(serde_json::from_value(value)?)
    }

    async fn operation(&self, job: &str, id: &str) -> Result<Option<Operation>> {
        Ok(self
            .operations(job)
            .await?
            .items
            .into_iter()
            .find(|operation| operation.id == id))
    }

    async fn wait_operation(&self, job: &str, id: &str) -> Result<Operation> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(operation) = self.operation(job, id).await?
                    && operation.status.is_terminal()
                {
                    return Ok(operation);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .context("timed out waiting for cleanup operation")?
    }

    async fn wait_operation_waiting(&self, job: &str, id: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, queue) = self.get("/api/queue").await?;
                ensure!(status == StatusCode::OK, "queue: {status} {queue}");
                let waiting = queue.as_array().context("queue list")?.iter().any(|node| {
                    node["id"] == id
                        && node["job_id"] == job
                        && node["cleanup_operation"].as_bool() == Some(true)
                        && node["file_waiting"].as_i64().unwrap_or_default() > 0
                });
                if waiting
                    && self
                        .operation(job, id)
                        .await?
                        .is_some_and(|operation| operation.status == JobStatus::Running)
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("timed out waiting for a busy cleanup operation")?
    }

    async fn page(&self, job: &str, query: &str) -> Result<Page> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/candidates")
        } else {
            format!("/api/jobs/{job}/cleanup/candidates?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup candidates: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn selection(&self, job: &str, query: &str) -> Result<Selection> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/selection")
        } else {
            format!("/api/jobs/{job}/cleanup/selection?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup selection: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn members(&self, job: &str, candidate: &str, query: &str) -> Result<MemberPage> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/candidates/{candidate}/members")
        } else {
            format!("/api/jobs/{job}/cleanup/candidates/{candidate}/members?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup members: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn preview(
        &self,
        job: &str,
        candidate: &str,
        member: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let path = match member {
            Some(member) => {
                format!("/api/jobs/{job}/cleanup/candidates/{candidate}/preview?member_id={member}")
            }
            None => format!("/api/jobs/{job}/cleanup/candidates/{candidate}/preview"),
        };
        self.get(&path).await
    }
}

struct RestoreMode {
    path: PathBuf,
    mode: u32,
}

impl RestoreMode {
    fn lock(path: PathBuf) -> Result<Self> {
        let mode = fs::symlink_metadata(&path)?.permissions().mode();
        fs::set_permissions(&path, Permissions::from_mode(0o000))?;
        Ok(Self { path, mode })
    }
}

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, Permissions::from_mode(self.mode));
    }
}

fn png_bytes() -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(2, 2, image::Rgb([12, 34, 56]))
        .write_to(&mut output, image::ImageFormat::Png)?;
    Ok(output.into_inner())
}

fn candidate<'a>(page: &'a Page, path: &str) -> &'a CleanupCandidate {
    page.items
        .iter()
        .find(|candidate| candidate.entry.path == path)
        .unwrap_or_else(|| {
            panic!(
                "missing candidate {path:?} in {:?}",
                page.items
                    .iter()
                    .map(|candidate| candidate.entry.path.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn member<'a>(page: &'a MemberPage, path: &str) -> &'a CleanupEntry {
    page.items
        .iter()
        .find(|member| member.path == path)
        .unwrap_or_else(|| panic!("missing member {path:?}"))
}

fn has_finding(candidate: &CleanupCandidate, kind: CleanupFindingKind) -> bool {
    candidate
        .findings
        .iter()
        .any(|finding| finding.kind == kind)
}

fn allocated(path: &Path) -> Result<i64> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() || metadata.nlink() > 1 {
        return Ok(0);
    }
    i64::try_from(metadata.blocks())?
        .checked_mul(512)
        .context("allocated byte count overflow")
}

#[derive(Debug, Eq, PartialEq)]
struct TreeEntry {
    path: String,
    kind: &'static str,
    dev: u64,
    inode: u64,
    mode: u32,
    links: u64,
    owner: (u32, u32),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    target: Option<String>,
    content: Option<Vec<u8>>,
}

fn tree_snapshot(root: &Path) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((path, relative)) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        let kind = if metadata.is_dir() {
            "dir"
        } else if metadata.is_file() {
            "file"
        } else if metadata.is_symlink() {
            "symlink"
        } else {
            "other"
        };
        let target = if metadata.is_symlink() {
            Some(fs::read_link(&path)?.to_string_lossy().into_owned())
        } else {
            None
        };
        let content = if metadata.is_file() {
            Some(fs::read(&path)?)
        } else {
            None
        };
        entries.push(TreeEntry {
            path: relative.to_string_lossy().into_owned(),
            kind,
            dev: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode(),
            links: metadata.nlink(),
            owner: (metadata.uid(), metadata.gid()),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            target,
            content,
        });
        if metadata.is_dir() {
            let mut children = fs::read_dir(&path)?.collect::<std::io::Result<Vec<_>>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                pending.push((child.path(), relative.join(child.file_name())));
            }
        }
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

#[tokio::test]
async fn cleanup_scan_is_read_only_and_reports_albums_lyrics_and_links() -> Result<()> {
    let f = Fixture::new().await?;
    f.dir("Outside")?;
    f.wav("Outside/Target.wav")?;
    let cover = png_bytes()?;
    let front = png_bytes()?;
    let booklet = b"%PDF-1.4\nbooklet\n";

    f.write("Inbox/SafeAlbum/cover.png", &cover)?;
    f.write("Inbox/SafeAlbum/booklet.pdf", booklet)?;
    f.write("Inbox/SafeAlbum/disc.cue", CUE)?;
    f.write("Inbox/SafeAlbum/Scans/front.png", &front)?;

    f.write("Inbox/LinkedAlbum/cover.png", &cover)?;
    f.symlink("../../Outside/Target.wav", "Inbox/LinkedAlbum/track.wav")?;

    f.write("Inbox/WeakAlbum/cover.png", &cover)?;
    f.write("Inbox/WeakAlbum/.DS_Store", b"weak clutter")?;
    f.dir("Inbox/WeakAlbum/Empty")?;
    f.write("Inbox/WeakAlbum/ghost.lrc", b"[00:12.00]\n")?;

    f.write("Inbox/UnknownAlbum/cover.png", &cover)?;
    f.write("Inbox/UnknownAlbum/booklet.pdf", booklet)?;
    f.write("Inbox/UnknownAlbum/disc.cue", CUE)?;
    f.write("Inbox/UnknownAlbum/说明.txt", "购买凭证\n".as_bytes())?;

    f.wav("Inbox/Shared/简单爱.wav")?;
    for (suffix, body) in [
        ("", "[00:01.00]主歌词\n"),
        (".zh", "[00:01.00]中文歌词\n"),
        (".en", "[00:01.00]English words\n"),
        (".繁体", "[00:01.00]繁體歌詞\n"),
    ] {
        f.write(&format!("Inbox/Shared/简单爱{suffix}.lrc"), body.as_bytes())?;
    }
    f.write(
        "Inbox/Shared/简单爱 (Live).lrc",
        "[00:01.00]只有现场版\n".as_bytes(),
    )?;

    f.write("Inbox/MultiHit/Lonely.lrc", EMPTY_LYRIC.as_bytes())?;
    f.write("Inbox/Orphans/Actual.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.symlink("../Orphans/NoSuch.lrc", "Inbox/Links/Missing.lrc")?;
    f.symlink("../../Gone/song.wav", "Inbox/Links/ParentGone.wav")?;
    f.symlink("Loop.lrc", "Inbox/Links/Loop.lrc")?;
    f.symlink("../Orphans/Actual.lrc", "Inbox/Links/Valid.lrc")?;
    f.dir("Inbox/Empty")?;
    f.write("Inbox/Clutter/Thumbs.db", b"fixture clutter")?;

    let before = tree_snapshot(&f.root)?;
    let job = f.cleanup("Inbox", None).await?;
    assert_eq!(job.kind, JobKind::CleanupScan);
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    assert_eq!(
        job.cleanup_scan
            .as_ref()
            .context("missing cleanup options")?
            .categories,
        ALL_CATEGORIES
    );

    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 11);
    assert_eq!(page.items.len() as i64, page.total);
    assert_eq!(
        (
            page.summary.pending,
            page.summary.needs_confirmation,
            page.summary.scan_issues,
        ),
        (8, 3, 0)
    );

    let safe = candidate(&page, "Inbox/SafeAlbum");
    assert_eq!(safe.status, CleanupStatus::Pending);
    assert_eq!(safe.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(safe.findings.is_empty());
    assert_eq!(safe.member_count, 5);
    assert_eq!(
        safe.entry.bytes,
        Some((cover.len() + front.len() + booklet.len() + CUE.len()) as i64)
    );
    let members = f
        .members(&job.id, &safe.entry.id, "offset=0&limit=1")
        .await?;
    assert_eq!(members.total, 5);
    assert_eq!(members.items.len(), 1);
    let next = f
        .members(&job.id, &safe.entry.id, "offset=1&limit=1")
        .await?;
    assert_eq!(next.items.len(), 1);
    assert_ne!(members.items[0].id, next.items[0].id);
    let all_members = f.members(&job.id, &safe.entry.id, "limit=500").await?;
    let member_paths: BTreeSet<_> = all_members
        .items
        .iter()
        .map(|member| member.path.as_str())
        .collect();
    assert_eq!(
        member_paths,
        BTreeSet::from([
            "Inbox/SafeAlbum/Scans",
            "Inbox/SafeAlbum/Scans/front.png",
            "Inbox/SafeAlbum/booklet.pdf",
            "Inbox/SafeAlbum/cover.png",
            "Inbox/SafeAlbum/disc.cue",
        ])
    );
    let cover_member = member(&all_members, "Inbox/SafeAlbum/cover.png");
    assert_eq!(cover_member.preview, Some(CleanupPreviewKind::Cover));
    let (status, body) = f
        .preview(&job.id, &safe.entry.id, Some(&cover_member.id))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Cover { mime, data } = serde_json::from_value(body)? else {
        bail!("expected cover preview");
    };
    assert_eq!(mime, "image/png");
    assert_eq!(STANDARD.decode(data)?, cover);

    assert!(
        !page
            .items
            .iter()
            .any(|candidate| candidate.entry.path.starts_with("Inbox/LinkedAlbum"))
    );

    let weak = candidate(&page, "Inbox/WeakAlbum");
    assert_eq!(weak.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(weak.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(has_finding(weak, CleanupFindingKind::WeakAlbumEvidence));
    assert_eq!(weak.member_count, 4);
    let weak_members = f.members(&job.id, &weak.entry.id, "limit=500").await?;
    let weak_paths: BTreeSet<_> = weak_members
        .items
        .iter()
        .map(|member| member.path.as_str())
        .collect();
    assert_eq!(
        weak_paths,
        BTreeSet::from([
            "Inbox/WeakAlbum/.DS_Store",
            "Inbox/WeakAlbum/Empty",
            "Inbox/WeakAlbum/cover.png",
            "Inbox/WeakAlbum/ghost.lrc",
        ])
    );

    let unknown = candidate(&page, "Inbox/UnknownAlbum");
    assert_eq!(unknown.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(
        unknown.categories,
        [CleanupCategory::OrphanAlbumAttachments]
    );
    assert!(unknown.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::UnknownAlbumContents
            && finding.path == "Inbox/UnknownAlbum/说明.txt"
    }));
    for category in [
        "system_clutter",
        "empty_directory",
        "orphan_lyrics",
        "empty_sidecar_lyrics",
    ] {
        for search in ["WeakAlbum", "UnknownAlbum"] {
            let filtered = f
                .page(&job.id, &format!("search={search}&category={category}"))
                .await?;
            assert_eq!(filtered.total, 0, "{search} {category}");
        }
    }

    let shared = candidate(&page, "Inbox/Shared/简单爱 (Live).lrc");
    assert_eq!(shared.status, CleanupStatus::Pending);
    assert_eq!(shared.categories, [CleanupCategory::OrphanLyrics]);
    assert_eq!(
        page.items
            .iter()
            .filter(|candidate| candidate.entry.path.starts_with("Inbox/Shared/"))
            .count(),
        1
    );

    let multi = candidate(&page, "Inbox/MultiHit/Lonely.lrc");
    assert_eq!(multi.status, CleanupStatus::Pending);
    assert_eq!(
        multi.categories,
        [
            CleanupCategory::OrphanLyrics,
            CleanupCategory::EmptySidecarLyrics
        ]
    );
    for category in ["orphan_lyrics", "empty_sidecar_lyrics"] {
        let filtered = f
            .page(
                &job.id,
                &format!("search=Lonely.lrc&category={category}&status=pending&offset=0&limit=10"),
            )
            .await?;
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items.len(), 1);
        assert_eq!(filtered.items[0].entry.id, multi.entry.id);
        assert_eq!(filtered.summary.pending, page.summary.pending);
        assert_eq!(
            f.selection(&job.id, &format!("search=Lonely.lrc&category={category}"))
                .await?
                .ids,
            std::slice::from_ref(&multi.entry.id)
        );
    }
    let (status, body) = f.preview(&job.id, &multi.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, EMPTY_LYRIC);

    let actual = candidate(&page, "Inbox/Orphans/Actual.lrc");
    let (status, body) = f.preview(&job.id, &actual.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, ACTUAL_LYRIC);

    let missing = candidate(&page, "Inbox/Links/Missing.lrc");
    assert_eq!(missing.status, CleanupStatus::Pending);
    assert_eq!(missing.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(missing, CleanupFindingKind::TargetMissing));
    let missing_link = missing.entry.link.as_ref().context("missing link")?;
    assert_eq!(missing_link.raw_target, "../Orphans/NoSuch.lrc");
    assert_eq!(
        missing_link.resolved_target,
        f.root.join("Inbox/Orphans/NoSuch.lrc").to_string_lossy()
    );
    assert!(!missing_link.managed);
    let (status, body) = f.preview(&job.id, &missing.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Symlink {
        link,
        finding: Some(CleanupFindingKind::TargetMissing),
    } = serde_json::from_value(body)?
    else {
        bail!("expected broken symlink preview");
    };
    assert_eq!(link.raw_target, missing_link.raw_target);
    assert_eq!(link.resolved_target, missing_link.resolved_target);
    assert!(!link.managed);

    let parent_missing = candidate(&page, "Inbox/Links/ParentGone.wav");
    assert_eq!(parent_missing.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(parent_missing.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(
        parent_missing,
        CleanupFindingKind::TargetParentMissing
    ));
    assert_eq!(
        parent_missing
            .entry
            .link
            .as_ref()
            .context("missing link")?
            .resolved_target,
        f.root.join("Gone/song.wav").to_string_lossy()
    );

    let looped = candidate(&page, "Inbox/Links/Loop.lrc");
    assert_eq!(looped.status, CleanupStatus::Pending);
    assert_eq!(looped.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(looped, CleanupFindingKind::LinkLoop));
    let (status, body) = f.preview(&job.id, &looped.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Symlink {
        finding: Some(CleanupFindingKind::LinkLoop),
        ..
    } = serde_json::from_value(body)?
    else {
        bail!("expected loop preview");
    };
    assert!(
        !page
            .items
            .iter()
            .any(|candidate| candidate.entry.path == "Inbox/Links/Valid.lrc")
    );

    let empty = candidate(&page, "Inbox/Empty");
    assert_eq!(empty.status, CleanupStatus::Pending);
    assert_eq!(empty.categories, [CleanupCategory::EmptyDirectory]);
    let clutter = candidate(&page, "Inbox/Clutter/Thumbs.db");
    assert_eq!(clutter.categories, [CleanupCategory::SystemClutter]);

    assert_eq!(
        tree_snapshot(&f.root)?,
        before,
        "read-only cleanup scan and previews must not mutate the tree"
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_rejects_invalid_categories_and_query_ranges() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/Only/Lyric.lrc", ACTUAL_LYRIC.as_bytes())?;

    for body in [
        json!({
            "kind":"cleanup_scan", "directory":"Inbox",
            "cleanup_scan":{"categories":[]}
        }),
        json!({
            "kind":"cleanup_scan", "directory":"Inbox",
            "cleanup_scan":{"categories":["not_a_category"]}
        }),
        json!({
            "kind":"scan", "directory":"Inbox",
            "cleanup_scan":{"categories":["orphan_lyrics"]}
        }),
    ] {
        let (status, error) = f.request(Method::POST, "/api/jobs", Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["code"], "invalid_job");
    }
    let (status, jobs) = f.get("/api/jobs").await?;
    assert_eq!(status, StatusCode::OK, "{jobs}");
    assert!(jobs.as_array().context("jobs list")?.is_empty());

    let job = f
        .cleanup("Inbox", Some(json!({"categories":["orphan_lyrics"]})))
        .await?;
    assert_eq!(
        job.cleanup_scan
            .as_ref()
            .context("missing cleanup options")?
            .categories,
        [CleanupCategory::OrphanLyrics]
    );
    let page = f.page(&job.id, "").await?;
    let candidate_id = &page.items[0].entry.id;

    for query in [
        "limit=0",
        "limit=501",
        "offset=4294967296",
        "category=not_a_category",
        "status=not_a_status",
    ] {
        let (status, error) = f
            .get(&format!("/api/jobs/{}/cleanup/candidates?{query}", job.id))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {error}");
        assert_eq!(error["code"], "invalid_cleanup_query");
    }
    for query in ["limit=0", "limit=501", "offset=4294967296"] {
        let (status, error) = f
            .get(&format!(
                "/api/jobs/{}/cleanup/candidates/{}/members?{query}",
                job.id, page.items[0].entry.id
            ))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {error}");
        assert_eq!(error["code"], "invalid_cleanup_query");
    }
    let (status, error) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/not-a-candidate/members",
            job.id
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["code"], "invalid_cleanup_query");
    let (status, error) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{candidate_id}/preview?member_id=not-a-member",
            job.id
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["code"], "invalid_cleanup_query");
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_protects_weak_and_unknown_albums_and_reports_unreadable_scope() -> Result<()>
{
    let f = Fixture::new().await?;
    let cover = png_bytes()?;

    f.write("Inbox/WeakAlbum/cover.png", &cover)?;
    f.write("Inbox/WeakAlbum/.DS_Store", b"weak clutter")?;
    f.dir("Inbox/WeakAlbum/Empty")?;
    f.write("Inbox/WeakAlbum/ghost.lrc", b"[00:12.00]\n")?;

    f.write("Inbox/UnknownAlbum/cover.png", &cover)?;
    f.write("Inbox/UnknownAlbum/booklet.pdf", b"%PDF-1.4\n")?;
    f.write("Inbox/UnknownAlbum/disc.cue", CUE)?;
    f.write("Inbox/UnknownAlbum/说明.txt", "购买凭证\n".as_bytes())?;
    f.write("Inbox/UnknownAlbum/ordinary/.DS_Store", b"clutter")?;
    f.write(
        "Inbox/UnknownAlbum/ordinary/Lost.lrc",
        EMPTY_LYRIC.as_bytes(),
    )?;
    f.dir("Inbox/UnknownAlbum/ordinary/Empty")?;

    f.write("Inbox/Ordinary/Lone.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.dir("Inbox/Unreadable")?;
    let _restore = RestoreMode::lock(f.root.join("Inbox/Unreadable"))?;

    let job = f.cleanup("Inbox", None).await?;
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 4);
    assert_eq!(
        (
            page.summary.pending,
            page.summary.needs_confirmation,
            page.summary.scan_issues,
        ),
        (1, 2, 1)
    );

    let weak = candidate(&page, "Inbox/WeakAlbum");
    assert_eq!(weak.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(weak.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(has_finding(weak, CleanupFindingKind::WeakAlbumEvidence));

    let unknown = candidate(&page, "Inbox/UnknownAlbum");
    assert_eq!(unknown.status, CleanupStatus::NeedsConfirmation);
    assert!(unknown.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::UnknownAlbumContents
            && finding.path == "Inbox/UnknownAlbum/说明.txt"
    }));

    let issue = candidate(&page, "Inbox/Unreadable");
    assert_eq!(issue.status, CleanupStatus::ScanIssue);
    assert!(issue.categories.is_empty());
    assert!(issue.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::IncompleteCoverage && finding.path == "Inbox/Unreadable"
    }));

    let ordinary = candidate(&page, "Inbox/Ordinary/Lone.lrc");
    assert_eq!(ordinary.status, CleanupStatus::Pending);

    let selected = f.selection(&job.id, "").await?;
    assert_eq!(selected.ids, std::slice::from_ref(&ordinary.entry.id));
    let confirmation: BTreeSet<_> = f
        .selection(&job.id, "status=needs_confirmation")
        .await?
        .ids
        .into_iter()
        .collect();
    assert_eq!(
        confirmation,
        BTreeSet::from([weak.entry.id.clone(), unknown.entry.id.clone()])
    );
    assert!(
        f.selection(&job.id, "status=scan_issue")
            .await?
            .ids
            .is_empty()
    );
    let issues = f.page(&job.id, "status=scan_issue&limit=500").await?;
    assert_eq!(issues.total, 1);
    assert_eq!(issues.items[0].entry.path, "Inbox/Unreadable");

    for search in ["WeakAlbum", "UnknownAlbum"] {
        for category in [
            "system_clutter",
            "empty_directory",
            "orphan_lyrics",
            "empty_sidecar_lyrics",
        ] {
            let filtered = f
                .page(&job.id, &format!("search={search}&category={category}"))
                .await?;
            assert_eq!(filtered.total, 0, "{search} {category}");
        }
    }

    for scope in ["Inbox/UnknownAlbum", "Inbox/UnknownAlbum/ordinary"] {
        let scoped = f
            .cleanup(
                scope,
                Some(json!({"categories":["system_clutter","orphan_lyrics","empty_directory"]})),
            )
            .await?;
        let result = f.page(&scoped.id, "").await?;
        assert_eq!(result.total, 1, "{scope}");
        let group = candidate(&result, scope);
        assert_eq!(group.status, CleanupStatus::NeedsConfirmation);
        assert!(!group.entry.selectable);
        assert!(has_finding(group, CleanupFindingKind::ProtectedDirectory));
        assert!(
            f.selection(&scoped.id, "status=needs_confirmation")
                .await?
                .ids
                .is_empty()
        );
        let members = f.members(&scoped.id, &group.entry.id, "").await?;
        assert!(member(&members, "Inbox/UnknownAlbum/ordinary/Lost.lrc").selectable);
        let prefix = format!("{scope}/");
        assert!(
            members
                .items
                .iter()
                .all(|entry| entry.path.starts_with(&prefix))
        );
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_protects_unsafe_cue_sheets_and_checks_audio_link_targets() -> Result<()> {
    let f = Fixture::new().await?;
    f.write(
        "Album/Mixed/disc.cue",
        b"FILE \"song.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\nFILE \"/outside.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n",
    )?;
    f.write("Album/Mixed/.DS_Store", b"protected")?;
    f.write("Album/DirectoryAlias/disc.cue", CUE)?;
    f.dir("Target/folder")?;
    f.symlink("../../Target/folder", "Album/DirectoryAlias/LooksLike.wav")?;
    f.write(
        "Album/DataDisc/disc.cue",
        b"FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
    )?;

    f.wav("Target/Real.wav")?;
    f.symlink("Absent.wav", "Lyrics/Gone.wav")?;
    f.symlink("../Target/Real.wav", "Lyrics/Owned.wav")?;
    for path in ["Lyrics/Gone.lrc", "Lyrics/Owned.lrc"] {
        f.write(path, ACTUAL_LYRIC.as_bytes())?;
    }
    let before = tree_snapshot(&f.root)?;
    let job = f.cleanup("", None).await?;
    let results = f.page(&job.id, "").await?;
    let mixed = candidate(&results, "Album/Mixed");
    assert_eq!(mixed.status, CleanupStatus::NeedsConfirmation);
    assert!(
        mixed
            .categories
            .contains(&CleanupCategory::OrphanAlbumAttachments)
    );
    assert_eq!(mixed.member_count, 2);
    candidate(&results, "Album/DirectoryAlias");
    candidate(&results, "Lyrics/Gone.lrc");
    assert!(!results.items.iter().any(|item| {
        matches!(
            item.entry.path.as_str(),
            "Album/Mixed/.DS_Store" | "Album/DataDisc" | "Lyrics/Owned.lrc"
        )
    }));
    assert_eq!(tree_snapshot(&f.root)?, before);
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_reports_the_lock_while_returning_independent_candidates() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/locked/hold.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.write("Inbox/free/lone.lrc", ACTUAL_LYRIC.as_bytes())?;
    let locked = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.root.join("Inbox/locked/hold.lrc"))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;

    let (status, submitted) = f.request(Method::POST, "/api/jobs", Some(
        json!({"kind":"cleanup_scan","directory":"Inbox","cleanup_scan":{"categories":["orphan_lyrics"]}}),
    )).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    let job: Job = serde_json::from_value(submitted)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, queue) = f.get("/api/queue").await?;
            let waiting = queue
                .as_array()
                .context("queue list")?
                .iter()
                .any(|item| item["job_id"] == job.id && item["file_waiting"] == 1);
            if waiting && f.page(&job.id, "search=lone.lrc").await?.total == 1 {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("expected an active lock wait and a separate candidate")??;
    rustix::fs::flock(&locked, rustix::fs::FlockOperation::Unlock)?;
    f.finish(&job.id).await?;
    assert_eq!(f.page(&job.id, "").await?.summary.pending, 2);
    Ok(())
}

#[tokio::test]
async fn cleanup_discovery_unlock_completes_automatic_directory_dependencies() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(20), 0).await?;
    let deferred = "Inbox/A/Nested/.DS_Store";
    let free = "Inbox/Z/.DS_Store";
    f.write(deferred, b"locked clutter")?;
    f.write(free, b"independent clutter")?;
    let locked = fs::File::open(f.root.join(deferred))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let job = submit_clutter_cleanup(&f).await?;

    wait_for_cleanup_read(&f, &job, free).await?;
    let during = f.page(&job.id, "").await?;
    assert!(during.summary.automatic.is_none());
    assert!(!during.items.iter().any(|item| item.entry.path == "Inbox/A"));
    assert!(f.root.join(free).exists());
    drop(locked);

    f.finish(&job.id).await?;
    let after = f.page(&job.id, "").await?;
    let automatic = after.summary.automatic.context("automatic cleanup")?;
    assert_eq!(automatic.total, 5);
    assert_eq!(automatic.cleaned, automatic.total);
    assert!(!f.root.join("Inbox/A").exists());
    assert!(!f.root.join("Inbox/Z").exists());
    assert!(f.root.join("Inbox").is_dir());
    Ok(())
}

#[tokio::test]
async fn cleanup_discovery_cancellation_preserves_results_and_stops_automatic_cleanup() -> Result<()>
{
    let f = Fixture::with_timeouts(Duration::from_secs(30), 0).await?;
    let deferred = "Inbox/A/.DS_Store";
    let free = "Inbox/Z/.DS_Store";
    f.write(deferred, b"locked clutter")?;
    f.write(free, b"independent clutter")?;
    let locked = fs::File::open(f.root.join(deferred))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let job = submit_clutter_cleanup(&f).await?;
    wait_for_cleanup_read(&f, &job, "Inbox/Z").await?;

    let (status, preview) = f
        .get(&format!("/api/jobs/{}/cancel-preview", job.id))
        .await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let (status, body) = f
        .request(
            Method::POST,
            &format!("/api/jobs/{}/cancel", job.id),
            Some(json!({"scope": "run", "confirmation": preview})),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = f.get(&format!("/api/jobs/{}", job.id)).await?;
            assert_eq!(status, StatusCode::OK);
            if serde_json::from_value::<Job>(body)?.run_status.state == RunState::Cancelled {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .context("cleanup cancellation while lock is still held")??;

    let after = f.page(&job.id, "").await?;
    assert_eq!(candidate(&after, free).status, CleanupStatus::Pending);
    assert!(after.summary.automatic.is_none());
    assert!(f.root.join(free).exists());
    assert!(f.root.join(deferred).exists());
    drop(locked);
    Ok(())
}

#[tokio::test]
async fn cleanup_discovery_wait_revalidates_file_and_preserves_affected_directory() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(20), 0).await?;
    let changed = "Inbox/A/.DS_Store";
    let free = "Inbox/Z/.DS_Store";
    f.write(changed, b"locked clutter")?;
    f.write(free, b"independent clutter")?;
    let locked = fs::File::open(f.root.join(changed))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let job = submit_clutter_cleanup(&f).await?;
    wait_for_cleanup_read(&f, &job, free).await?;

    let updated = b"the content was modified while cleanup was waiting";
    f.write(changed, updated)?;
    drop(locked);
    f.finish(&job.id).await?;

    let after = f.page(&job.id, "").await?;
    let issue = candidate(&after, changed);
    assert_eq!(issue.status, CleanupStatus::ScanIssue);
    assert!(!issue.entry.selectable);
    assert!(has_finding(issue, CleanupFindingKind::ReadError));
    assert!(!after.items.iter().any(|item| item.entry.path == "Inbox/A"));
    assert_eq!(fs::read(f.root.join(changed))?, updated);
    assert!(!f.root.join("Inbox/Z").exists());
    Ok(())
}

#[test]
fn cleanup_discovery_reopen_rechecks_lyric_ownership_with_a_saved_wait() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("Music");
    let database = base.join("jobs.db");
    let busy_timeout = Duration::from_secs(30);
    let pending = "Inbox/A/Owned.lrc";
    let free = "Inbox/Z/Free.lrc";

    let first = Builder::new_multi_thread().enable_all().build()?;
    let (id, locked) = first.block_on(async {
        let f = Fixture::open(root.clone(), database.clone(), busy_timeout, 0).await?;
        f.write(pending, ACTUAL_LYRIC.as_bytes())?;
        f.write(free, ACTUAL_LYRIC.as_bytes())?;
        f.wav("Incoming.wav")?;
        let locked = fs::File::open(f.root.join(pending))?;
        rustix::fs::flock(
            &locked,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )?;
        let (status, body) = f
            .request(
                Method::POST,
                "/api/jobs",
                Some(json!({
                    "kind": "cleanup_scan",
                    "directory": "Inbox",
                    "cleanup_scan": {
                        "categories": ["orphan_lyrics"],
                        "auto_clean": ["orphan_lyrics"]
                    }
                })),
            )
            .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let job: Job = serde_json::from_value(body)?;
        wait_for_cleanup_read(&f, &job, free).await?;
        wait_for_saved_cleanup_read(&database, &job, pending).await?;
        Ok::<_, anyhow::Error>((job.id, locked))
    })?;
    drop(first);

    fs::rename(root.join("Incoming.wav"), root.join("Inbox/A/Owned.wav"))?;
    let reopened = Builder::new_multi_thread().enable_all().build()?;
    reopened.block_on(async {
        let f = Fixture::open(root.clone(), database, busy_timeout, 0).await?;
        tokio::time::timeout(Duration::from_secs(5), f.finish(&id)).await??;
        let page = f.page(&id, "").await?;
        let issue = candidate(&page, pending);
        assert_eq!(issue.status, CleanupStatus::ScanIssue);
        assert!(!issue.entry.selectable);
        let automatic = page.summary.automatic.context("automatic cleanup")?;
        assert_eq!((automatic.total, automatic.cleaned), (1, 1));
        assert!(!root.join(free).exists());
        assert_eq!(fs::read(root.join(pending))?, ACTUAL_LYRIC.as_bytes());
        assert!(root.join("Inbox/A/Owned.wav").is_file());
        Ok::<_, anyhow::Error>(())
    })?;
    drop(locked);
    Ok(())
}

#[test]
fn cleanup_discovery_reopen_preserves_replaced_clutter_and_its_parent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("Music");
    let database = base.join("jobs.db");
    let busy_timeout = Duration::from_secs(30);
    let deferred = "Inbox/A/.DS_Store";
    let bytes = b"same contents, different file";

    let first = Builder::new_multi_thread().enable_all().build()?;
    let (id, locked) = first.block_on(async {
        let f = Fixture::open(root.clone(), database.clone(), busy_timeout, 0).await?;
        f.write(deferred, bytes)?;
        f.write("Inbox/Z/.DS_Store", b"independent clutter")?;
        let locked = fs::File::open(root.join(deferred))?;
        rustix::fs::flock(
            &locked,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )?;
        let job = submit_clutter_cleanup(&f).await?;
        wait_for_saved_cleanup_read(&database, &job, deferred).await?;
        Ok::<_, anyhow::Error>((job.id, locked))
    })?;
    drop(first);

    let original = root.join("displaced-clutter");
    fs::rename(root.join(deferred), &original)?;
    fs::write(root.join(deferred), bytes)?;

    let reopened = Builder::new_multi_thread().enable_all().build()?;
    reopened.block_on(async {
        let f = Fixture::open(root.clone(), database.clone(), busy_timeout, 0).await?;
        tokio::time::timeout(Duration::from_secs(5), f.finish(&id)).await??;
        let page = f.page(&id, "").await?;
        let issue = candidate(&page, deferred);
        assert_eq!(issue.status, CleanupStatus::ScanIssue);
        assert!(!issue.entry.selectable);
        assert!(has_finding(issue, CleanupFindingKind::ReadError));
        assert!(!page.items.iter().any(|item| item.entry.path == "Inbox/A"));
        let automatic = page.summary.automatic.context("automatic cleanup")?;
        assert_eq!((automatic.total, automatic.cleaned), (2, 2));
        assert_eq!(fs::read(root.join(deferred))?, bytes);
        assert_eq!(fs::read(original)?, bytes);
        assert!(!root.join("Inbox/Z").exists());
        let sql = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display())).await?;
        let waits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_file_work WHERE job_id = $1 AND stage = 'cleanup_discovery'",
        )
        .bind(&id)
        .fetch_one(&sql)
        .await?;
        assert_eq!(waits, 0);
        Ok::<_, anyhow::Error>(())
    })?;
    drop(locked);
    Ok(())
}

async fn wait_for_saved_cleanup_read(database: &Path, job: &Job, path: &str) -> Result<()> {
    let sql = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display())).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let saved: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_file_work
                    WHERE job_id = $1 AND stage = 'cleanup_discovery'
                    AND path = $2 AND wait_started_at IS NOT NULL)",
            )
            .bind(&job.id)
            .bind(path)
            .fetch_one(&sql)
            .await?;
            if saved {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .context("persisted cleanup lock wait")?
}

async fn submit_clutter_cleanup(f: &Fixture) -> Result<Job> {
    let (status, body) = f
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "cleanup_scan",
                "directory": "Inbox",
                "cleanup_scan": {
                    "categories": ["system_clutter", "empty_directory"],
                    "auto_clean": ["system_clutter", "empty_directory"]
                }
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    serde_json::from_value(body).context("submitted cleanup scan")
}

async fn wait_for_cleanup_read(f: &Fixture, job: &Job, independent: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, queue) = f.get("/api/queue").await?;
            let waiting = queue
                .as_array()
                .context("queue list")?
                .iter()
                .any(|item| item["job_id"] == job.id && item["file_waiting"] == 1);
            if waiting
                && f.page(&job.id, "").await?.items.iter().any(|item| {
                    item.entry.path == independent && item.status == CleanupStatus::Pending
                })
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .context("independent cleanup candidate during a file wait")?
}

#[tokio::test]
async fn cleanup_preview_rejects_changed_data_and_symlinked_parent() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/Data/Change.lrc", b"[00:01.00]before\n")?;
    f.write("Inbox/Parent/Keep.lrc", b"[00:01.00]visible\n")?;

    let job = f.cleanup("Inbox", None).await?;
    let page = f.page(&job.id, "limit=500").await?;
    let data = candidate(&page, "Inbox/Data/Change.lrc");
    let parent = candidate(&page, "Inbox/Parent/Keep.lrc");

    let (status, body) = f.preview(&job.id, &data.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, "[00:01.00]before\n");

    fs::write(
        f.root.join("Inbox/Data/Change.lrc"),
        b"[00:01.00]changed and longer\n",
    )?;
    let (status, body) = f.preview(&job.id, &data.entry.id, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({"code":"cleanup_candidate_changed"}));

    let (status, body) = f.preview(&job.id, &parent.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, "[00:01.00]visible\n");

    fs::rename(f.root.join("Inbox/Parent"), f.root.join("Inbox/RealParent"))?;
    f.symlink("RealParent", "Inbox/Parent")?;
    let (status, body) = f.preview(&job.id, &parent.entry.id, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({"code":"cleanup_candidate_changed"}));
    assert!(!body.to_string().contains("visible"));
    Ok(())
}

#[tokio::test]
async fn cleanup_selection_spans_over_500_and_enforces_member_and_job_scope() -> Result<()> {
    let f = Fixture::new().await?;
    let cover = png_bytes()?;
    let mut expected_bytes = cover.len() as i64;
    for index in 0..505 {
        let body = format!("[00:01.00]Lyric {index:03}\n");
        expected_bytes += body.len() as i64;
        f.write(
            &format!("Inbox/Bulk/Orphan-{index:03}.lrc"),
            body.as_bytes(),
        )?;
    }
    f.write("Inbox/Protected/cover.png", &cover)?;
    f.write("Outside/Leak.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.write("Second/Clutter/.DS_Store", b"second")?;

    let job = f.cleanup("Inbox", None).await?;
    let first = f.page(&job.id, "limit=500&offset=0").await?;
    assert_eq!(first.items.len(), 500);
    assert_eq!(first.total, 506);
    assert_eq!(
        (
            first.summary.pending,
            first.summary.needs_confirmation,
            first.summary.scan_issues,
        ),
        (505, 1, 0)
    );
    assert_eq!(first.summary.bytes, expected_bytes);
    assert_eq!(first.summary.unknown_bytes, 0);

    let tail = f.page(&job.id, "limit=500&offset=500").await?;
    assert_eq!(tail.items.len(), 6);
    assert_eq!(tail.total, 506);
    let all_ids: BTreeSet<_> = first
        .items
        .iter()
        .chain(&tail.items)
        .map(|candidate| candidate.entry.id.clone())
        .collect();
    assert_eq!(all_ids.len(), 506);
    assert!(all_ids.iter().all(|id| !id.is_empty()));
    assert!(
        !first
            .items
            .iter()
            .chain(&tail.items)
            .any(|candidate| candidate.entry.path == "Outside/Leak.lrc")
    );

    let pending = f.page(&job.id, "status=pending&limit=500&offset=0").await?;
    assert_eq!(pending.items.len(), 500);
    assert_eq!(pending.total, 505);
    let pending_tail = f
        .page(&job.id, "status=pending&limit=500&offset=500")
        .await?;
    assert_eq!(pending_tail.items.len(), 5);
    assert_eq!(pending_tail.total, 505);

    let protected_page = f
        .page(&job.id, "status=needs_confirmation&limit=500")
        .await?;
    assert_eq!(protected_page.total, 1);
    let protected = candidate(&protected_page, "Inbox/Protected");
    assert_eq!(protected.status, CleanupStatus::NeedsConfirmation);

    let searched = f
        .page(
            &job.id,
            "search=Orphan-504&category=orphan_lyrics&status=pending&offset=0&limit=1",
        )
        .await?;
    assert_eq!(searched.total, 1);
    assert_eq!(searched.items.len(), 1);
    assert_eq!(searched.items[0].entry.path, "Inbox/Bulk/Orphan-504.lrc");
    assert_eq!(searched.summary.pending, first.summary.pending);
    let orphan_id = &searched.items[0].entry.id;

    let selected = f.selection(&job.id, "").await?;
    assert_eq!(selected.ids.len(), 505);
    assert_eq!(selected.ids.iter().collect::<BTreeSet<_>>().len(), 505);
    assert!(!selected.ids.contains(&protected.entry.id));
    assert!(selected.ids.iter().all(|id| all_ids.contains(id)));
    assert_eq!(
        f.selection(&job.id, "status=needs_confirmation").await?.ids,
        std::slice::from_ref(&protected.entry.id)
    );

    let members = f
        .members(&job.id, &protected.entry.id, "offset=0&limit=10")
        .await?;
    assert_eq!(members.total, 1);
    assert_eq!(members.items[0].path, "Inbox/Protected/cover.png");
    let member_id = members.items[0].id.clone();

    let second_job = f
        .cleanup("Second", Some(json!({"categories":["system_clutter"]})))
        .await?;
    let second_page = f.page(&second_job.id, "limit=10").await?;
    assert_eq!(second_page.total, 1);
    let second_candidate = &second_page.items[0];
    assert_eq!(second_candidate.entry.path, "Second/Clutter/.DS_Store");
    assert_eq!(
        f.selection(&second_job.id, "").await?.ids,
        std::slice::from_ref(&second_candidate.entry.id)
    );

    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/members",
            second_job.id, protected.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_candidate_not_found");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/preview",
            second_job.id, protected.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_preview_unavailable");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/preview?member_id={member_id}",
            job.id, orphan_id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_preview_unavailable");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/members",
            job.id, second_candidate.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_candidate_not_found");

    let ordinary = f
        .submit(json!({"kind":"scan", "directory":"Second"}))
        .await?;
    let (status, body) = f
        .get(&format!("/api/jobs/{}/cleanup/candidates", ordinary.id))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "job_not_found");
    Ok(())
}

#[tokio::test]
async fn cleanup_automatic_and_two_manual_operations_share_one_scan_and_exact_totals() -> Result<()>
{
    let postgres = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL").ok();
    let f = Fixture::with_database_url(Duration::from_secs(2), 0, postgres.as_deref()).await?;
    let history_path = "/api/jobs?limit=500";
    let (status, value) = f.get(history_path).await?;
    assert_eq!(status, StatusCode::OK, "{value}");
    let previous: Vec<Job> = serde_json::from_value(value)?;
    assert!(previous.len() < 500, "test history must fit on one page");
    let previous_ids: BTreeSet<_> = previous.iter().map(|job| job.id.as_str()).collect();
    let cover = png_bytes()?;
    let receipt = b"purchase receipt\n";
    let album_clutter = b"protected album clutter";
    f.write("Inbox/.DS_Store", b"fixture clutter")?;
    f.write("Inbox/Lonely.lrc", EMPTY_LYRIC.as_bytes())?;
    f.write("Inbox/Album/cover.png", &cover)?;
    f.write("Inbox/Album/disc.cue", CUE)?;
    f.write("Inbox/Album/Receipt.txt", receipt)?;
    f.write("Inbox/Album/.DS_Store", album_clutter)?;
    f.write("Inbox/Album/Ghost.lrc", EMPTY_LYRIC.as_bytes())?;
    f.dir("Inbox/Album/Empty")?;
    f.dir("Inbox/Empty")?;
    for name in ["One", "Two", "Three", "Change"] {
        f.write(
            &format!("Inbox/Orphans/{name}.lrc"),
            ACTUAL_LYRIC.as_bytes(),
        )?;
    }

    let clutter_freed = allocated(&f.root.join("Inbox/.DS_Store"))?;
    let lonely_freed = allocated(&f.root.join("Inbox/Lonely.lrc"))?;
    let receipt_freed = allocated(&f.root.join("Inbox/Album/Receipt.txt"))?;
    let one_freed = allocated(&f.root.join("Inbox/Orphans/One.lrc"))?;
    let automatic_freed = clutter_freed + lonely_freed;
    let album_bytes =
        cover.len() + CUE.len() + receipt.len() + album_clutter.len() + EMPTY_LYRIC.len();
    let expected_bytes =
        (b"fixture clutter".len() + EMPTY_LYRIC.len() + ACTUAL_LYRIC.len() * 4 + album_bytes)
            as i64;

    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": [
                    "empty_directory",
                    "system_clutter",
                    "orphan_lyrics",
                    "empty_sidecar_lyrics",
                    "orphan_album_attachments"
                ],
                "auto_clean": [
                    "empty_directory",
                    "system_clutter",
                    "empty_sidecar_lyrics",
                    "orphan_album_attachments"
                ]
            })),
        )
        .await?;
    assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
    let options = job
        .cleanup_scan
        .as_ref()
        .context("missing cleanup options")?;
    assert_eq!(options.auto_clean.len(), 4);
    assert!(!options.force_invalid_symlinks);

    ensure!(fs::symlink_metadata(f.root.join("Inbox/.DS_Store")).is_err());
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Lonely.lrc")).is_err());
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Empty")).is_err());
    for path in [
        "Inbox/Album/cover.png",
        "Inbox/Album/disc.cue",
        "Inbox/Album/Receipt.txt",
        "Inbox/Album/.DS_Store",
        "Inbox/Album/Ghost.lrc",
        "Inbox/Album/Empty",
        "Inbox/Orphans/One.lrc",
        "Inbox/Orphans/Two.lrc",
        "Inbox/Orphans/Three.lrc",
        "Inbox/Orphans/Change.lrc",
    ] {
        ensure!(f.root.join(path).exists(), "expected {path} to remain");
    }

    let initial_operations = f.operations(&job.id).await?;
    assert_eq!(
        (initial_operations.total, initial_operations.items.len()),
        (0, 0)
    );

    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!((page.total, page.items.len() as i64), (8, 8));
    assert_eq!(page.summary.found, 8);
    assert_eq!(page.summary.pending, 4);
    assert_eq!(page.summary.needs_confirmation, 1);
    assert_eq!(page.summary.scan_issues, 0);
    assert_eq!(page.summary.bytes, expected_bytes);
    assert_eq!(page.summary.unknown_bytes, 0);
    assert_eq!(page.summary.cleaned_automatically, 3);
    assert_eq!(page.summary.cleaned_manually, 0);
    assert_eq!(page.summary.invalidated, 0);
    assert_eq!(page.summary.failed, 0);
    assert_eq!(page.summary.freed_bytes, automatic_freed);
    assert_eq!(page.summary.unknown_freed_bytes, 0);
    let automatic = page
        .summary
        .automatic
        .as_ref()
        .context("missing automatic stage")?;
    assert_eq!(automatic.id, job.id);
    assert_eq!(automatic.status, JobStatus::Completed);
    assert_eq!(automatic.total, 3);
    assert_eq!(automatic.processed, 3);
    assert_eq!(automatic.cleaned, 3);
    assert_eq!(automatic.failed, 0);
    assert_eq!(automatic.invalidated, 0);
    assert_eq!(automatic.deferred, 0);
    assert_eq!(automatic.freed_bytes, automatic_freed);
    assert!(!automatic.cancel_requested);
    assert!(automatic.created_at > 0);
    assert!(automatic.finished_at.is_some());
    assert!(automatic.error.is_none());

    let clutter = candidate(&page, "Inbox/.DS_Store");
    assert_eq!(clutter.status, CleanupStatus::CleanedAutomatically);
    assert!(!clutter.entry.selectable);
    let clutter_result = clutter
        .entry
        .result
        .as_ref()
        .context("missing clutter result")?;
    assert_eq!(clutter_result.trigger, CleanupTrigger::Automatic);
    assert_eq!(clutter_result.outcome, CleanupOutcome::Cleaned);
    assert_eq!(clutter_result.reason, None);
    assert_eq!(clutter_result.freed_bytes, Some(clutter_freed));
    assert_eq!(clutter_result.operation_id, job.id);

    let lonely = candidate(&page, "Inbox/Lonely.lrc");
    assert_eq!(lonely.status, CleanupStatus::CleanedAutomatically);
    assert_eq!(
        lonely.categories,
        [
            CleanupCategory::OrphanLyrics,
            CleanupCategory::EmptySidecarLyrics
        ]
    );
    let lonely_result = lonely
        .entry
        .result
        .as_ref()
        .context("missing multi-hit result")?;
    assert_eq!(lonely_result.trigger, CleanupTrigger::Automatic);
    assert_eq!(lonely_result.outcome, CleanupOutcome::Cleaned);
    assert_eq!(lonely_result.freed_bytes, Some(lonely_freed));
    assert_eq!(lonely_result.operation_id, job.id);

    let empty = candidate(&page, "Inbox/Empty");
    assert_eq!(empty.status, CleanupStatus::CleanedAutomatically);
    assert_eq!(
        empty
            .entry
            .result
            .as_ref()
            .context("missing empty-directory result")?
            .freed_bytes,
        Some(0)
    );

    let album = candidate(&page, "Inbox/Album");
    assert_eq!(album.status, CleanupStatus::NeedsConfirmation);
    assert!(album.entry.selectable);
    assert!(album.entry.result.is_none());
    assert_eq!(album.member_count, 6);
    assert_eq!(album.entry.bytes, Some(album_bytes as i64));
    let album_id = album.entry.id.clone();

    let album_members = f.members(&job.id, &album_id, "limit=500").await?;
    assert_eq!(album_members.total, 6);
    let receipt_member = member(&album_members, "Inbox/Album/Receipt.txt");
    assert!(receipt_member.selectable);
    assert!(receipt_member.result.is_none());
    let receipt_member_id = receipt_member.id.clone();

    let one_id = candidate(&page, "Inbox/Orphans/One.lrc").entry.id.clone();
    let change_id = candidate(&page, "Inbox/Orphans/Change.lrc")
        .entry
        .id
        .clone();
    let two_id = candidate(&page, "Inbox/Orphans/Two.lrc").entry.id.clone();

    let first_request = Uuid::new_v4().to_string();
    let first_items = [(album_id.as_str(), Some(receipt_member_id.as_str()))];
    let (status, value) = f
        .operation_request(&job.id, &first_request, &first_items)
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{value}");
    let first: Operation = serde_json::from_value(value)?;
    assert_ne!(first.id, job.id);
    assert_eq!(first.total, 1);
    assert_eq!(first.processed, 0);
    assert_eq!(first.cleaned, 0);
    assert!(!first.cancel_requested);
    assert!(first.finished_at.is_none());
    let (status, value) = f
        .operation_request(&job.id, &first_request, &first_items)
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{value}");
    let repeated: Operation = serde_json::from_value(value)?;
    assert_eq!(repeated.id, first.id);
    assert_eq!(repeated.total, 1);

    let first = f.wait_operation(&job.id, &first.id).await?;
    assert_eq!(first.status, JobStatus::Completed);
    assert_eq!(first.total, 1);
    assert_eq!(first.processed, 1);
    assert_eq!(first.cleaned, 1);
    assert_eq!(first.failed, 0);
    assert_eq!(first.invalidated, 0);
    assert_eq!(first.deferred, 0);
    assert_eq!(first.freed_bytes, receipt_freed);
    assert!(first.finished_at.is_some());
    assert!(first.error.is_none());
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Album/Receipt.txt")).is_err());
    for path in [
        "Inbox/Album/cover.png",
        "Inbox/Album/disc.cue",
        "Inbox/Album/.DS_Store",
        "Inbox/Album/Ghost.lrc",
        "Inbox/Album/Empty",
    ] {
        ensure!(f.root.join(path).exists(), "expected {path} to remain");
    }

    let after_first = f.page(&job.id, "limit=500").await?;
    assert_eq!(after_first.summary.pending, 4);
    assert_eq!(after_first.summary.needs_confirmation, 1);
    assert_eq!(after_first.summary.cleaned_automatically, 3);
    assert_eq!(after_first.summary.cleaned_manually, 1);
    assert_eq!(after_first.summary.invalidated, 0);
    assert_eq!(after_first.summary.failed, 0);
    assert_eq!(
        after_first.summary.freed_bytes,
        automatic_freed + receipt_freed
    );
    assert_eq!(after_first.summary.unknown_freed_bytes, 0);
    let album_after_first = candidate(&after_first, "Inbox/Album");
    assert_eq!(album_after_first.status, CleanupStatus::NeedsConfirmation);
    assert!(album_after_first.entry.selectable);
    assert!(album_after_first.entry.result.is_none());
    let members_after_first = f.members(&job.id, &album_id, "limit=500").await?;
    let receipt_after = member(&members_after_first, "Inbox/Album/Receipt.txt");
    assert!(!receipt_after.selectable);
    let receipt_result = receipt_after
        .result
        .as_ref()
        .context("missing member result")?;
    assert_eq!(receipt_result.trigger, CleanupTrigger::Manual);
    assert_eq!(receipt_result.outcome, CleanupOutcome::Cleaned);
    assert_eq!(receipt_result.freed_bytes, Some(receipt_freed));
    assert_eq!(receipt_result.operation_id, first.id);
    let operations = f.operations(&job.id).await?;
    assert_eq!((operations.total, operations.items.len()), (1, 1));
    assert_eq!(operations.items[0].id, first.id);

    let replacement = b"[00:01.00]replacement made after the scan\n";
    fs::write(f.root.join("Inbox/Orphans/Change.lrc"), replacement)?;
    let second_request = Uuid::new_v4().to_string();
    let second_items = [(one_id.as_str(), None), (change_id.as_str(), None)];
    let (status, value) = f
        .operation_request(&job.id, &second_request, &second_items)
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{value}");
    let second: Operation = serde_json::from_value(value)?;
    assert_eq!(second.total, 2);
    let (status, value) = f
        .operation_request(&job.id, &second_request, &second_items)
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{value}");
    let repeated_second: Operation = serde_json::from_value(value)?;
    assert_eq!(repeated_second.id, second.id);

    let second = f.wait_operation(&job.id, &second.id).await?;
    assert_eq!(second.status, JobStatus::Completed);
    assert_eq!(second.total, 2);
    assert_eq!(second.processed, 2);
    assert_eq!(second.cleaned, 1);
    assert_eq!(second.failed, 0);
    assert_eq!(second.invalidated, 1);
    assert_eq!(second.deferred, 0);
    assert_eq!(second.freed_bytes, one_freed);
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Orphans/One.lrc")).is_err());
    assert_eq!(
        fs::read(f.root.join("Inbox/Orphans/Change.lrc"))?,
        replacement
    );

    let final_page = f.page(&job.id, "limit=500").await?;
    assert_eq!(final_page.summary.found, 8);
    assert_eq!(final_page.summary.pending, 2);
    assert_eq!(final_page.summary.needs_confirmation, 1);
    assert_eq!(final_page.summary.scan_issues, 0);
    assert_eq!(final_page.summary.bytes, expected_bytes);
    assert_eq!(final_page.summary.cleaned_automatically, 3);
    assert_eq!(final_page.summary.cleaned_manually, 2);
    assert_eq!(final_page.summary.invalidated, 1);
    assert_eq!(final_page.summary.failed, 0);
    assert_eq!(
        final_page.summary.freed_bytes,
        automatic_freed + receipt_freed + one_freed
    );
    assert_eq!(final_page.summary.unknown_freed_bytes, 0);
    assert_eq!(
        final_page
            .summary
            .automatic
            .as_ref()
            .context("missing automatic summary")?
            .cleaned,
        3
    );

    let one = candidate(&final_page, "Inbox/Orphans/One.lrc");
    assert_eq!(one.status, CleanupStatus::CleanedManually);
    assert!(!one.entry.selectable);
    let one_result = one.entry.result.as_ref().context("missing manual result")?;
    assert_eq!(one_result.trigger, CleanupTrigger::Manual);
    assert_eq!(one_result.outcome, CleanupOutcome::Cleaned);
    assert_eq!(one_result.freed_bytes, Some(one_freed));
    assert_eq!(one_result.operation_id, second.id);

    let changed = candidate(&final_page, "Inbox/Orphans/Change.lrc");
    assert_eq!(changed.status, CleanupStatus::Invalidated);
    assert!(!changed.entry.selectable);
    let changed_result = changed
        .entry
        .result
        .as_ref()
        .context("missing invalidated result")?;
    assert_eq!(changed_result.trigger, CleanupTrigger::Manual);
    assert_eq!(changed_result.outcome, CleanupOutcome::Invalidated);
    assert_eq!(changed_result.reason, Some(CleanupReason::Changed));
    assert_eq!(changed_result.freed_bytes, Some(0));
    assert_eq!(changed_result.operation_id, second.id);

    let invalidated = f
        .page(&job.id, "status=invalidated&reason=changed&limit=500")
        .await?;
    assert_eq!(invalidated.total, 1);
    assert_eq!(invalidated.items[0].entry.id, change_id);

    let operations = f.operations(&job.id).await?;
    assert_eq!((operations.total, operations.items.len()), (2, 2));
    assert_eq!(operations.items[0].id, second.id);
    assert_eq!(operations.items[0].cleaned, 1);
    assert_eq!(operations.items[0].invalidated, 1);
    assert_eq!(operations.items[0].freed_bytes, one_freed);
    assert_eq!(operations.items[1].id, first.id);
    assert_eq!(operations.items[1].cleaned, 1);
    assert_eq!(operations.items[1].freed_bytes, receipt_freed);

    let (status, value) = f
        .operation_request(&job.id, &second_request, &second_items)
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{value}");
    let repeated_after: Operation = serde_json::from_value(value)?;
    assert_eq!(repeated_after.id, second.id);
    assert_eq!(repeated_after.status, JobStatus::Completed);

    let (status, value) = f
        .operation_request(&job.id, &second_request, &[(two_id.as_str(), None)])
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(value["code"], "cleanup_selection_unavailable");

    let (status, value) = f
        .operation_request(
            &job.id,
            &Uuid::new_v4().to_string(),
            &[(one_id.as_str(), None)],
        )
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(value["code"], "cleanup_selection_unavailable");

    let (status, value) = f
        .request(
            Method::POST,
            &format!(
                "/api/jobs/{}/cleanup/operations/{}/cancel",
                job.id, first.id
            ),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(value["code"], "job_already_finished");

    let (status, value) = f.get(history_path).await?;
    assert_eq!(status, StatusCode::OK, "{value}");
    let history: Vec<Job> = serde_json::from_value(value)?;
    let added: Vec<_> = history
        .iter()
        .filter(|job| !previous_ids.contains(job.id.as_str()))
        .collect();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].id, job.id);
    assert_eq!(added[0].kind, JobKind::CleanupScan);
    assert_eq!(added[0].run_status.result, Some(RunResult::Succeeded));
    Ok(())
}

#[tokio::test]
async fn cleanup_dual_category_candidate_is_removed_and_counted_once() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    f.write("Inbox/Lonely.lrc", EMPTY_LYRIC.as_bytes())?;
    let freed = allocated(&f.root.join("Inbox/Lonely.lrc"))?;
    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["orphan_lyrics", "empty_sidecar_lyrics"],
                "auto_clean": ["orphan_lyrics", "empty_sidecar_lyrics"]
            })),
        )
        .await?;
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Lonely.lrc")).is_err());
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 1);
    assert_eq!(page.summary.found, 1);
    assert_eq!(page.summary.pending, 0);
    assert_eq!(page.summary.cleaned_automatically, 1);
    assert_eq!(page.summary.freed_bytes, freed);
    assert_eq!(page.summary.unknown_freed_bytes, 0);
    let automatic = page
        .summary
        .automatic
        .as_ref()
        .context("missing automatic stage")?;
    assert_eq!(automatic.total, 1);
    assert_eq!(automatic.processed, 1);
    assert_eq!(automatic.cleaned, 1);
    assert_eq!(automatic.freed_bytes, freed);
    let lonely = candidate(&page, "Inbox/Lonely.lrc");
    assert_eq!(
        lonely.categories,
        [
            CleanupCategory::OrphanLyrics,
            CleanupCategory::EmptySidecarLyrics
        ]
    );
    assert_eq!(lonely.status, CleanupStatus::CleanedAutomatically);
    let result = lonely
        .entry
        .result
        .as_ref()
        .context("missing dual-category result")?;
    assert_eq!(result.outcome, CleanupOutcome::Cleaned);
    assert_eq!(result.freed_bytes, Some(freed));
    assert_eq!(result.operation_id, job.id);
    Ok(())
}

#[tokio::test]
async fn cleanup_layout_selection_preserves_the_entire_nested_album() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    let cover = png_bytes()?;
    for layout in ["CD1", "Scans"] {
        let album = format!("{layout}/Weak");
        fixture.write(&format!("{album}/cover.png"), &cover)?;
        fixture.write(&format!("{album}/receipt.txt"), b"receipt")?;
        fixture.dir(&format!("{album}/Empty"))?;
    }
    fixture.wav("CD2/Track.wav")?;
    fixture.wav("Inbox/Track.wav")?;
    let options = json!({
        "categories": ["orphan_album_attachments", "empty_directory", "system_clutter"],
        "auto_clean": ["empty_directory"]
    });
    let wide = fixture.cleanup("", Some(options.clone())).await?;
    let groups = fixture.page(&wide.id, "").await?;
    assert_eq!(groups.total, 2);
    for layout in ["CD1", "Scans"] {
        let album = format!("{layout}/Weak");
        let empty = format!("{album}/Empty");
        let job = fixture.cleanup(layout, Some(options.clone())).await?;
        let page = fixture.page(&job.id, "").await?;
        assert_eq!(page.total, 1);
        let group = candidate(&page, &album);
        assert_eq!(group, candidate(&groups, &album));
        assert_eq!(group.status, CleanupStatus::NeedsConfirmation);
        assert!(fixture.selection(&job.id, "").await?.ids.is_empty());
        let members = fixture.members(&job.id, &group.entry.id, "").await?;
        assert_eq!(members.total, 3);
        assert!(member(&members, &empty).selectable);
        assert!(member(&members, &format!("{album}/receipt.txt")).selectable);
        let image = member(&members, &format!("{album}/cover.png"));
        let (status, body) = fixture
            .preview(&job.id, &group.entry.id, Some(&image.id))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let Preview::Cover { data, .. } = serde_json::from_value(body)? else {
            bail!("expected nested album cover");
        };
        assert_eq!(STANDARD.decode(data)?, cover);

        let only_empty = fixture
            .cleanup(
                layout,
                Some(json!({"categories": ["empty_directory"], "auto_clean": ["empty_directory"]})),
            )
            .await?;
        assert_eq!(fixture.page(&only_empty.id, "").await?.total, 0);
        assert!(fixture.root.join(&empty).is_dir());
        let operation = fixture
            .start_operation(&job.id, &[(&group.entry.id, Some(&image.id))])
            .await?;
        assert_eq!(operation.cleaned, 1);
        assert!(!fixture.root.join(&image.path).exists());
        assert!(fixture.root.join(empty).is_dir());
        assert!(fixture.root.join(album).join("receipt.txt").is_file());
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_confirmed_members_under_an_existing_album_keep_their_scope() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    let scope = "Top/Chosen/ordinary";
    let clutter = "Top/Chosen/ordinary/.DS_Store";
    let lyric = "Top/Chosen/ordinary/stale.lrc";
    let cover = "Top/Chosen/cover.jpg";
    let receipt = "Top/Chosen/receipt.txt";
    for path in [cover, receipt, clutter, lyric] {
        fixture.write(path, b"content")?;
    }
    let job = fixture
        .cleanup(
            scope,
            Some(json!({"auto_clean": ["system_clutter", "orphan_lyrics"]})),
        )
        .await?;
    let page = fixture.page(&job.id, "").await?;
    assert_eq!((page.total, page.summary.cleaned_automatically), (1, 0));
    let group = candidate(&page, scope);
    assert_eq!(group.status, CleanupStatus::NeedsConfirmation);
    assert!(!group.entry.selectable);
    assert!(group.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::ProtectedDirectory && finding.path == "Top/Chosen"
    }));
    let members = fixture.members(&job.id, &group.entry.id, "").await?;
    assert_eq!(members.total, 2);
    for path in [clutter, lyric] {
        let entry = member(&members, path);
        assert!(entry.selectable);
        let freed = allocated(&fixture.root.join(path))?;
        let operation = fixture
            .start_operation(&job.id, &[(&group.entry.id, Some(&entry.id))])
            .await?;
        assert_eq!((operation.cleaned, operation.invalidated), (1, 0));
        assert_eq!(operation.freed_bytes, freed);
        assert!(!fixture.root.join(path).exists());
        assert!(fixture.root.join(scope).is_dir());
        for kept in [cover, receipt] {
            assert_eq!(fs::read(fixture.root.join(kept))?, b"content");
        }
        if path == clutter {
            let (status, body) = fixture
                .preview(&job.id, &group.entry.id, Some(&member(&members, lyric).id))
                .await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["text"], "content");
        }
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_confirmed_member_rejects_changed_or_new_ancestor_evidence() -> Result<()> {
    let fixture = Fixture::new().await?;
    let scope = "Top/Chosen/Folder/ordinary";
    let lyric = "Top/Chosen/Folder/ordinary/stale.lrc";
    fixture.write(lyric, b"content")?;
    fixture.write("Top/Chosen/cover.jpg", b"original")?;
    for (changed, reason) in [
        (
            "Top/Chosen/Folder/ordinary/new.txt",
            CleanupReason::NewContents,
        ),
        ("Top/Chosen/cover.jpg", CleanupReason::Protected),
        ("Top/Chosen/Folder/cover.jpg", CleanupReason::Protected),
        ("Top/cover.jpg", CleanupReason::Protected),
    ] {
        let job = fixture.cleanup(scope, None).await?;
        let page = fixture.page(&job.id, "").await?;
        let group = candidate(&page, scope);
        let members = fixture.members(&job.id, &group.entry.id, "").await?;
        let entry = member(&members, lyric);
        fixture.write(changed, b"new cover")?;
        let operation = fixture
            .start_operation(&job.id, &[(&group.entry.id, Some(&entry.id))])
            .await?;
        assert_eq!((operation.invalidated, operation.freed_bytes), (1, 0));
        let after = fixture.members(&job.id, &group.entry.id, "").await?;
        let result = member(&after, lyric).result.as_ref().context("rejection")?;
        assert_eq!(result.reason, Some(reason), "{changed}");
        assert_eq!(fs::read(fixture.root.join(changed))?, b"new cover");
        assert_eq!(fs::read(fixture.root.join(lyric))?, b"content");
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_manual_groups_and_members_recheck_new_outer_protection() -> Result<()> {
    let fixture = Fixture::new().await?;
    let outer = "Cross/Outer";
    fixture.write("Cross/Outer/Inner/disc.cue", CUE)?;
    fixture.write("Cross/Outer/Inner/cover.png", &png_bytes()?)?;
    fixture.write("Cross/Outer/Other/rip.log", b"Exact Audio Copy V1.6\n")?;
    fixture.dir("Cross/Outer/Empty")?;
    let job = fixture.cleanup(outer, None).await?;
    let page = fixture.page(&job.id, "").await?;
    let inner = candidate(&page, "Cross/Outer/Inner");
    let empty = candidate(&page, "Cross/Outer/Empty");
    let other = candidate(&page, "Cross/Outer/Other");
    let members = fixture.members(&job.id, &other.entry.id, "").await?;
    let log = member(&members, "Cross/Outer/Other/rip.log");
    fixture.write("Cross/Outer/cover.png", &png_bytes()?)?;
    fixture.write("Cross/Outer/receipt.txt", b"receipt")?;
    let before = tree_snapshot(&fixture.root)?;
    let operation = fixture
        .start_operation(
            &job.id,
            &[
                (&inner.entry.id, None),
                (&empty.entry.id, None),
                (&other.entry.id, Some(&log.id)),
            ],
        )
        .await?;
    assert_eq!((operation.invalidated, operation.freed_bytes), (3, 0));
    let invalidated = fixture.page(&job.id, "reason=protected").await?;
    assert_eq!(invalidated.total, 3);
    let members = fixture.members(&job.id, &other.entry.id, "").await?;
    for entry in [
        &candidate(&invalidated, &inner.entry.path).entry,
        &candidate(&invalidated, &empty.entry.path).entry,
        member(&members, &log.path),
    ] {
        let result = entry.result.as_ref().context("missing rejection")?;
        assert_eq!(result.reason, Some(CleanupReason::Protected));
        assert_eq!(result.detail.as_deref(), Some(outer));
    }
    assert_eq!(tree_snapshot(&fixture.root)?, before);

    fixture.write("Cross/notes.txt", b"unrelated notes")?;
    let fresh = fixture.cleanup("Cross", None).await?;
    let page = fixture.page(&fresh.id, "").await?;
    assert_eq!(page.total, 1);
    let group = candidate(&page, outer);
    assert_eq!(group.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(group.member_count, 8);
    let authorized = fixture
        .start_operation(&fresh.id, &[(&group.entry.id, None)])
        .await?;
    assert_eq!(authorized.cleaned, 1, "{authorized:?}");
    assert!(!fixture.root.join(outer).exists());
    assert_eq!(
        fs::read(fixture.root.join("Cross/notes.txt"))?,
        b"unrelated notes"
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_automatic_group_rechecks_ancestors_after_scan_wait() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(10), 0).await?;
    let album = "Auto/Parent/Inner";
    fixture.write("Auto/Parent/Inner/rip.log", b"Exact Audio Copy V1.6\n")?;
    fixture.write("Auto/Parent/Inner/cover.jpg", &[1; 4096])?;
    fixture.write("Auto/Block.lrc", ACTUAL_LYRIC.as_bytes())?;
    let locked = fs::File::open(fixture.root.join("Auto/Block.lrc"))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let (status, submitted) = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "cleanup_scan",
                "directory": "Auto",
                "cleanup_scan": {
                    "categories": ["orphan_lyrics", "orphan_album_attachments"],
                    "auto_clean": ["orphan_album_attachments"]
                }
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Job = serde_json::from_value(submitted)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let page = fixture.page(&job.id, "status=pending").await?;
            if page
                .items
                .iter()
                .any(|item| item.entry.path == album && item.member_count == 2)
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await??;
    fixture.write("Auto/Parent/cover.png", &png_bytes()?)?;
    fixture.write("Auto/Parent/receipt.txt", b"receipt")?;
    let before = tree_snapshot(&fixture.root)?;
    drop(locked);
    fixture.finish(&job.id).await?;
    let page = fixture.page(&job.id, "").await?;
    let group = candidate(&page, album);
    assert_eq!(group.status, CleanupStatus::Invalidated);
    let result = group.entry.result.as_ref().context("automatic result")?;
    assert_eq!(result.trigger, CleanupTrigger::Automatic);
    assert_eq!(result.reason, Some(CleanupReason::Protected));
    assert_eq!(result.freed_bytes, Some(0));
    assert_eq!(tree_snapshot(&fixture.root)?, before);
    Ok(())
}

#[tokio::test]
async fn cleanup_large_selection_limits_only_external_ancestor_context() -> Result<()> {
    let fixture = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    let lyrics = json!({"categories": ["orphan_lyrics"]});
    fixture.write("Scale/Part/nested.lrc", b"nested")?;
    let narrow = fixture.cleanup("Scale/Part", Some(lyrics.clone())).await?;
    let narrow_page = fixture.page(&narrow.id, "").await?;
    let nested = candidate(&narrow_page, "Scale/Part/nested.lrc");
    for index in 0..2050 {
        fixture.write(&format!("Scale/{index}.bin"), b"")?;
    }
    fixture.write("Scale/single.lrc", b"content")?;
    let wide = fixture.cleanup("Scale", Some(lyrics.clone())).await?;
    let page = fixture.page(&wide.id, "").await?;
    let single = candidate(&page, "Scale/single.lrc");
    let manual = fixture
        .start_operation(&wide.id, &[(&single.entry.id, None)])
        .await?;
    assert_eq!(manual.cleaned, 1, "{manual:?}");
    assert!(!fixture.root.join(&single.entry.path).exists());
    let outside = fixture
        .start_operation(&narrow.id, &[(&nested.entry.id, None)])
        .await?;
    assert_eq!(outside.invalidated, 1, "{outside:?}");
    assert_eq!(fixture.page(&narrow.id, "reason=protected").await?.total, 1);
    assert!(fixture.root.join(&nested.entry.path).is_file());

    fixture.write("Scale/second.lrc", b"second")?;
    let automatic = fixture
        .cleanup(
            "Scale",
            Some(json!({"categories": ["orphan_lyrics"], "auto_clean": ["orphan_lyrics"]})),
        )
        .await?;
    let page = fixture.page(&automatic.id, "").await?;
    assert_eq!(page.summary.cleaned_automatically, 2, "{:?}", page.items);
    assert!(!fixture.root.join(&nested.entry.path).exists());
    assert!(!fixture.root.join("Scale/second.lrc").exists());
    fixture.write("Scale/last.lrc", b"last")?;
    let later = fixture.cleanup("Scale", Some(lyrics)).await?;
    let page = fixture.page(&later.id, "").await?;
    let last = candidate(&page, "Scale/last.lrc");
    fixture.write("Scale/cover.png", &png_bytes()?)?;
    let protected = fixture
        .start_operation(&later.id, &[(&last.entry.id, None)])
        .await?;
    assert_eq!(protected.invalidated, 1);
    assert_eq!(fixture.page(&later.id, "reason=protected").await?.total, 1);
    assert_eq!(fs::read(fixture.root.join(&last.entry.path))?, b"last");
    Ok(())
}

#[tokio::test]
async fn cleanup_manual_revalidation_invalidates_new_contents_association_and_restored_links()
-> Result<()> {
    let f = Fixture::new().await?;
    f.dir("Inbox/LaterEmpty")?;
    f.write("Inbox/Lyrics/Orphan.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.dir("Inbox/Targets")?;
    f.wav("Inbox/Targets/Other.wav")?;
    f.symlink("../Targets/Restored.wav", "Inbox/Links/Restored.wav")?;

    let link_bytes = fs::symlink_metadata(f.root.join("Inbox/Links/Restored.wav"))?.size() as i64;
    let expected_bytes = ACTUAL_LYRIC.len() as i64 + link_bytes;
    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["empty_directory", "orphan_lyrics", "invalid_symlink"]
            })),
        )
        .await?;
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 3);
    assert_eq!(page.summary.bytes, expected_bytes);
    let later_id = candidate(&page, "Inbox/LaterEmpty").entry.id.clone();
    let lyric_id = candidate(&page, "Inbox/Lyrics/Orphan.lrc").entry.id.clone();
    let restored = candidate(&page, "Inbox/Links/Restored.wav");
    assert_eq!(restored.status, CleanupStatus::Pending);
    assert!(has_finding(restored, CleanupFindingKind::TargetMissing));
    let link_id = restored.entry.id.clone();

    f.write("Inbox/LaterEmpty/New.txt", b"new occupant")?;
    f.wav("Inbox/Lyrics/Orphan.wav")?;
    f.wav("Inbox/Targets/Restored.wav")?;

    let operation = f
        .start_operation(
            &job.id,
            &[
                (later_id.as_str(), None),
                (lyric_id.as_str(), None),
                (link_id.as_str(), None),
            ],
        )
        .await?;
    assert_eq!(operation.status, JobStatus::Completed);
    assert_eq!(
        (
            operation.total,
            operation.processed,
            operation.cleaned,
            operation.failed,
            operation.invalidated,
            operation.deferred,
            operation.freed_bytes,
        ),
        (3, 3, 0, 0, 3, 0, 0)
    );

    ensure!(f.root.join("Inbox/LaterEmpty/New.txt").exists());
    ensure!(f.root.join("Inbox/Lyrics/Orphan.lrc").exists());
    ensure!(f.root.join("Inbox/Lyrics/Orphan.wav").exists());
    assert!(fs::symlink_metadata(f.root.join("Inbox/Links/Restored.wav"))?.is_symlink());
    ensure!(f.root.join("Inbox/Targets/Restored.wav").exists());

    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.summary.found, 3);
    assert_eq!(page.summary.pending, 0);
    assert_eq!(page.summary.needs_confirmation, 0);
    assert_eq!(page.summary.scan_issues, 0);
    assert_eq!(page.summary.bytes, expected_bytes);
    assert_eq!(page.summary.cleaned_manually, 0);
    assert_eq!(page.summary.invalidated, 3);
    assert_eq!(page.summary.failed, 0);
    assert_eq!(page.summary.freed_bytes, 0);
    for (path, reason) in [
        ("Inbox/LaterEmpty", CleanupReason::NewContents),
        ("Inbox/Lyrics/Orphan.lrc", CleanupReason::Associated),
        ("Inbox/Links/Restored.wav", CleanupReason::LinkRestored),
    ] {
        let entry = candidate(&page, path);
        assert_eq!(entry.status, CleanupStatus::Invalidated, "{path}");
        assert!(!entry.entry.selectable, "{path}");
        let result = entry.entry.result.as_ref().context("missing result")?;
        assert_eq!(result.trigger, CleanupTrigger::Manual);
        assert_eq!(result.outcome, CleanupOutcome::Invalidated);
        assert_eq!(result.reason, Some(reason));
        assert_eq!(result.freed_bytes, Some(0));
        assert_eq!(result.operation_id, operation.id);
    }
    for (reason, path) in [
        ("new_contents", "Inbox/LaterEmpty"),
        ("associated", "Inbox/Lyrics/Orphan.lrc"),
        ("link_restored", "Inbox/Links/Restored.wav"),
    ] {
        let filtered = f
            .page(
                &job.id,
                &format!("status=invalidated&reason={reason}&limit=500"),
            )
            .await?;
        assert_eq!(filtered.total, 1, "{reason}");
        assert_eq!(filtered.items[0].entry.path, path);
    }
    let operations = f.operations(&job.id).await?;
    assert_eq!((operations.total, operations.items.len()), (1, 1));
    assert_eq!(operations.items[0].id, operation.id);
    assert_eq!(operations.items[0].invalidated, 3);
    Ok(())
}

async fn invalid_link_fixture() -> Result<(Fixture, [i64; 2], [i64; 2])> {
    let f = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    f.dir("Inbox/Targets")?;
    f.write("Blocked/Track.wav", b"permission-blocked target")?;
    f.symlink("../Targets/Missing.wav", "Inbox/Links/Missing.wav")?;
    f.symlink("../Gone/ParentGone.wav", "Inbox/Links/ParentGone.wav")?;
    f.symlink("../../Blocked/Track.wav", "Inbox/Links/Unverifiable.wav")?;
    let missing = f.root.join("Inbox/Links/Missing.wav");
    let parent = f.root.join("Inbox/Links/ParentGone.wav");
    let bytes = [
        fs::symlink_metadata(&missing)?.size() as i64,
        fs::symlink_metadata(&parent)?.size() as i64,
    ];
    let freed = [allocated(&missing)?, allocated(&parent)?];
    Ok((f, bytes, freed))
}

#[tokio::test]
async fn cleanup_force_invalid_symlinks_only_expands_missing_parent_targets() -> Result<()> {
    let (f, bytes, freed) = invalid_link_fixture().await?;
    let restore = RestoreMode::lock(f.root.join("Blocked"))?;
    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["invalid_symlink"],
                "auto_clean": ["invalid_symlink"]
            })),
        )
        .await?;
    ensure!(fs::read_link(f.root.join("Inbox/Links/Missing.wav")).is_err());
    ensure!(fs::read_link(f.root.join("Inbox/Links/ParentGone.wav")).is_ok());
    ensure!(fs::read_link(f.root.join("Inbox/Links/Unverifiable.wav")).is_ok());
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 3);
    assert_eq!(page.summary.found, 2);
    assert_eq!(page.summary.pending, 0);
    assert_eq!(page.summary.needs_confirmation, 1);
    assert_eq!(page.summary.scan_issues, 1);
    assert_eq!(page.summary.bytes, bytes[0] + bytes[1]);
    assert_eq!(page.summary.cleaned_automatically, 1);
    assert_eq!(page.summary.freed_bytes, freed[0]);
    assert_eq!(page.summary.unknown_freed_bytes, 0);
    let automatic = page
        .summary
        .automatic
        .as_ref()
        .context("missing automatic stage")?;
    assert_eq!(automatic.total, 1);
    assert_eq!(automatic.processed, 1);
    assert_eq!(automatic.cleaned, 1);
    assert_eq!(automatic.deferred, 0);
    assert_eq!(automatic.freed_bytes, freed[0]);
    assert_eq!(
        candidate(&page, "Inbox/Links/Missing.wav").status,
        CleanupStatus::CleanedAutomatically
    );
    let parent = candidate(&page, "Inbox/Links/ParentGone.wav");
    assert_eq!(parent.status, CleanupStatus::NeedsConfirmation);
    assert!(parent.entry.result.is_none());
    let unverifiable = candidate(&page, "Inbox/Links/Unverifiable.wav");
    assert_eq!(unverifiable.status, CleanupStatus::ScanIssue);
    assert!(!unverifiable.entry.selectable);
    assert!(has_finding(
        unverifiable,
        CleanupFindingKind::LinkUnverifiable
    ));
    drop(restore);

    let (f, bytes, freed) = invalid_link_fixture().await?;
    let restore = RestoreMode::lock(f.root.join("Blocked"))?;
    for body in [
        json!({
            "kind": "cleanup_scan",
            "directory": "Inbox",
            "cleanup_scan": {
                "categories": ["invalid_symlink"],
                "force_invalid_symlinks": true
            }
        }),
        json!({
            "kind": "cleanup_scan",
            "directory": "Inbox",
            "cleanup_scan": {
                "categories": ["invalid_symlink"],
                "auto_clean": ["orphan_lyrics"],
                "force_invalid_symlinks": true
            }
        }),
    ] {
        let (status, value) = f.request(Method::POST, "/api/jobs", Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["code"], "invalid_job");
    }

    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["invalid_symlink"],
                "auto_clean": ["invalid_symlink"],
                "force_invalid_symlinks": true
            })),
        )
        .await?;
    assert!(
        job.cleanup_scan
            .as_ref()
            .context("missing cleanup options")?
            .force_invalid_symlinks
    );
    ensure!(fs::read_link(f.root.join("Inbox/Links/Missing.wav")).is_err());
    ensure!(fs::read_link(f.root.join("Inbox/Links/ParentGone.wav")).is_err());
    ensure!(fs::read_link(f.root.join("Inbox/Links/Unverifiable.wav")).is_ok());
    drop(restore);
    ensure!(f.root.join("Blocked/Track.wav").exists());
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.summary.found, 2);
    assert_eq!(page.summary.pending, 0);
    assert_eq!(page.summary.needs_confirmation, 0);
    assert_eq!(page.summary.scan_issues, 1);
    assert_eq!(page.summary.bytes, bytes[0] + bytes[1]);
    assert_eq!(page.summary.cleaned_automatically, 2);
    assert_eq!(page.summary.freed_bytes, freed[0] + freed[1]);
    assert_eq!(page.summary.unknown_freed_bytes, 0);
    let automatic = page
        .summary
        .automatic
        .as_ref()
        .context("missing automatic stage")?;
    assert_eq!(automatic.total, 2);
    assert_eq!(automatic.processed, 2);
    assert_eq!(automatic.cleaned, 2);
    assert_eq!(automatic.freed_bytes, freed[0] + freed[1]);
    let parent = candidate(&page, "Inbox/Links/ParentGone.wav");
    assert_eq!(parent.status, CleanupStatus::CleanedAutomatically);
    assert_eq!(
        parent
            .entry
            .result
            .as_ref()
            .context("missing forced link result")?
            .freed_bytes,
        Some(freed[1])
    );
    let unverifiable = candidate(&page, "Inbox/Links/Unverifiable.wav");
    assert_eq!(unverifiable.status, CleanupStatus::ScanIssue);
    assert!(unverifiable.entry.result.is_none());
    Ok(())
}

#[tokio::test]
async fn folders_kept_by_the_cleanup_grace_period_are_not_counted_as_blocked() -> Result<()> {
    let f = Fixture::new().await?;
    let path = "Inbox/A/Nested/.DS_Store";
    f.write(path, b"recent clutter")?;
    let job = submit_clutter_cleanup(&f).await?;
    let job = f.finish(&job.id).await?;
    assert_eq!(job.run_status.reminders.related_incomplete, 0);
    let page = f.page(&job.id, "").await?;
    let automatic = page.summary.automatic.context("automatic cleanup")?;
    assert_eq!(automatic.total, 3);
    assert_eq!(automatic.deferred, 3);
    assert!(f.root.join(path).exists());
    Ok(())
}

#[tokio::test]
async fn cleanup_grace_defers_recent_automatic_candidates_but_allows_manual_override() -> Result<()>
{
    let f = Fixture::new().await?;
    f.write("Inbox/Recent.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.write("Inbox/.DS_Store", b"recent clutter")?;
    let recent_freed = allocated(&f.root.join("Inbox/Recent.lrc"))?;
    let expected_bytes = (ACTUAL_LYRIC.len() + b"recent clutter".len()) as i64;

    let job = f
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["orphan_lyrics", "system_clutter"],
                "auto_clean": ["orphan_lyrics", "system_clutter"]
            })),
        )
        .await?;
    ensure!(f.root.join("Inbox/Recent.lrc").exists());
    ensure!(f.root.join("Inbox/.DS_Store").exists());
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.summary.found, 2);
    assert_eq!(page.summary.pending, 2);
    assert_eq!(page.summary.bytes, expected_bytes);
    assert_eq!(page.summary.cleaned_automatically, 0);
    assert_eq!(page.summary.cleaned_manually, 0);
    assert_eq!(page.summary.freed_bytes, 0);
    let automatic = page
        .summary
        .automatic
        .as_ref()
        .context("missing automatic stage")?;
    assert_eq!(automatic.status, JobStatus::Completed);
    assert_eq!(automatic.total, 2);
    assert_eq!(automatic.processed, 2);
    assert_eq!(automatic.cleaned, 0);
    assert_eq!(automatic.deferred, 2);
    assert_eq!(automatic.freed_bytes, 0);
    for path in ["Inbox/Recent.lrc", "Inbox/.DS_Store"] {
        let entry = candidate(&page, path);
        assert_eq!(entry.status, CleanupStatus::Pending);
        assert!(entry.entry.selectable);
        let result = entry
            .entry
            .result
            .as_ref()
            .context("missing grace result")?;
        assert_eq!(result.trigger, CleanupTrigger::Automatic);
        assert_eq!(result.outcome, CleanupOutcome::Deferred);
        assert_eq!(result.reason, Some(CleanupReason::GracePeriod));
        assert_eq!(result.freed_bytes, Some(0));
        assert_eq!(result.operation_id, job.id);
    }

    let recent_id = candidate(&page, "Inbox/Recent.lrc").entry.id.clone();
    let manual = f
        .start_operation(&job.id, &[(recent_id.as_str(), None)])
        .await?;
    assert_eq!(manual.status, JobStatus::Completed);
    assert_eq!(manual.cleaned, 1);
    assert_eq!(manual.freed_bytes, recent_freed);
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Recent.lrc")).is_err());
    ensure!(f.root.join("Inbox/.DS_Store").exists());
    let after_manual = f.page(&job.id, "limit=500").await?;
    assert_eq!(after_manual.summary.pending, 1);
    assert_eq!(after_manual.summary.cleaned_manually, 1);
    assert_eq!(after_manual.summary.freed_bytes, recent_freed);
    assert_eq!(
        candidate(&after_manual, "Inbox/Recent.lrc").status,
        CleanupStatus::CleanedManually
    );
    assert_eq!(
        candidate(&after_manual, "Inbox/.DS_Store").status,
        CleanupStatus::Pending
    );

    let zero_grace = Fixture::with_timeouts(Duration::from_secs(2), 0).await?;
    zero_grace.write("Inbox/Recent.lrc", ACTUAL_LYRIC.as_bytes())?;
    zero_grace.write("Inbox/.DS_Store", b"recent clutter")?;
    let zero_freed = allocated(&zero_grace.root.join("Inbox/Recent.lrc"))?
        + allocated(&zero_grace.root.join("Inbox/.DS_Store"))?;
    let zero_job = zero_grace
        .cleanup(
            "Inbox",
            Some(json!({
                "categories": ["orphan_lyrics", "system_clutter"],
                "auto_clean": ["orphan_lyrics", "system_clutter"]
            })),
        )
        .await?;
    ensure!(fs::symlink_metadata(zero_grace.root.join("Inbox/Recent.lrc")).is_err());
    ensure!(fs::symlink_metadata(zero_grace.root.join("Inbox/.DS_Store")).is_err());
    let zero_page = zero_grace.page(&zero_job.id, "limit=500").await?;
    assert_eq!(zero_page.summary.found, 2);
    assert_eq!(zero_page.summary.pending, 0);
    assert_eq!(zero_page.summary.cleaned_automatically, 2);
    assert_eq!(zero_page.summary.freed_bytes, zero_freed);
    let zero_automatic = zero_page
        .summary
        .automatic
        .as_ref()
        .context("missing zero-grace automatic stage")?;
    assert_eq!(zero_automatic.cleaned, 2);
    assert_eq!(zero_automatic.deferred, 0);
    assert_eq!(zero_automatic.freed_bytes, zero_freed);
    Ok(())
}

#[tokio::test]
async fn cleanup_manual_operation_waits_for_a_busy_file_then_succeeds_after_unlock() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_millis(600), 0).await?;
    f.write("Inbox/Locked.lrc", ACTUAL_LYRIC.as_bytes())?;
    let freed = allocated(&f.root.join("Inbox/Locked.lrc"))?;
    let job = f
        .cleanup("Inbox", Some(json!({"categories": ["orphan_lyrics"]})))
        .await?;
    let page = f.page(&job.id, "limit=500").await?;
    let candidate_id = page.items[0].entry.id.clone();
    let locked = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.root.join("Inbox/Locked.lrc"))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;

    let request_id = Uuid::new_v4().to_string();
    let operation = f
        .begin_operation(&job.id, &request_id, &[(candidate_id.as_str(), None)])
        .await?;
    f.wait_operation_waiting(&job.id, &operation.id).await?;
    let deferred = f.wait_operation(&job.id, &operation.id).await?;
    assert_eq!(deferred.status, JobStatus::Completed);
    assert_eq!(deferred.total, 1);
    assert_eq!(deferred.processed, 1);
    assert_eq!(deferred.cleaned, 0);
    assert_eq!(deferred.failed, 0);
    assert_eq!(deferred.invalidated, 0);
    assert_eq!(deferred.deferred, 1);
    assert_eq!(deferred.freed_bytes, 0);
    ensure!(f.root.join("Inbox/Locked.lrc").exists());

    let after_timeout = f.page(&job.id, "limit=500").await?;
    let pending = candidate(&after_timeout, "Inbox/Locked.lrc");
    assert_eq!(pending.status, CleanupStatus::Pending);
    assert!(pending.entry.selectable);
    let busy = pending
        .entry
        .result
        .as_ref()
        .context("missing busy result")?;
    assert_eq!(busy.trigger, CleanupTrigger::Manual);
    assert_eq!(busy.outcome, CleanupOutcome::Deferred);
    assert_eq!(busy.reason, Some(CleanupReason::Busy));
    assert_eq!(busy.freed_bytes, Some(0));
    assert_eq!(busy.operation_id, operation.id);

    rustix::fs::flock(&locked, rustix::fs::FlockOperation::Unlock)?;
    let retried = f
        .start_operation(&job.id, &[(candidate_id.as_str(), None)])
        .await?;
    assert_eq!(retried.status, JobStatus::Completed);
    assert_eq!(retried.cleaned, 1);
    assert_eq!(retried.deferred, 0);
    assert_eq!(retried.freed_bytes, freed);
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Locked.lrc")).is_err());
    let final_page = f.page(&job.id, "limit=500").await?;
    assert_eq!(final_page.summary.pending, 0);
    assert_eq!(final_page.summary.cleaned_manually, 1);
    assert_eq!(final_page.summary.freed_bytes, freed);
    Ok(())
}

#[tokio::test]
async fn cleanup_parks_one_target_while_siblings_and_an_unselected_scan_finish() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(15), 0).await?;
    let paths = ["in/a/A.lrc", "in/a/B.lrc", "in/b/C.lrc"];
    for path in paths {
        f.write(path, ACTUAL_LYRIC.as_bytes())?;
    }
    f.wav("in/c/D.wav")?;
    let scan = f
        .cleanup("in", Some(json!({"categories": ["orphan_lyrics"]})))
        .await?;
    let page = f.page(&scan.id, "").await?;
    let locked = fs::File::open(f.root.join(paths[0]))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let items = paths.map(|path| (candidate(&page, path).entry.id.as_str(), None));
    let operation = f
        .begin_operation(&scan.id, &Uuid::new_v4().to_string(), &items)
        .await?;
    f.wait_operation_waiting(&scan.id, &operation.id).await?;

    tokio::time::timeout(
        Duration::from_secs(5),
        f.submit(json!({"kind": "scan", "directory": "in/c"})),
    )
    .await
    .context("unselected scan was blocked by cleanup")??;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let parked = f
                .operation(&scan.id, &operation.id)
                .await?
                .context("parked operation")?;
            assert_eq!(parked.status, JobStatus::Running);
            if (parked.cleaned, parked.processed) == (2, 2) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("confirmed siblings did not settle while A.lrc was locked")??;
    assert!(f.root.join(paths[0]).is_file());
    assert!(!f.root.join(paths[1]).exists());
    assert!(!f.root.join(paths[2]).exists());
    assert!(f.root.join("in/c/D.wav").is_file());

    let (status, value) = f
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({"kind": "scan", "directory": "in/a"})),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let overlapping: Job = serde_json::from_value(value)?;
    let (status, queue) = f.get("/api/queue").await?;
    assert_eq!(status, StatusCode::OK);
    let overlapping_node = queue
        .as_array()
        .context("queue list")?
        .iter()
        .find(|node| node["id"] == overlapping.id)
        .context("overlapping scan left the queue while the target was locked")?;
    assert_eq!(overlapping_node["state"], "queued");
    assert_eq!(
        overlapping_node["blockers"],
        json!([{"id": operation.id, "path": "in/a", "blocking_path": paths[0]}])
    );

    drop(locked);
    let completed = f.wait_operation(&scan.id, &operation.id).await?;
    assert_eq!(completed.id, operation.id);
    assert_eq!(completed.status, JobStatus::Completed);
    assert_eq!((completed.cleaned, completed.processed), (3, 3));
    f.finish(&overlapping.id).await?;
    let page = f.page(&scan.id, "").await?;
    for path in paths {
        assert!(!f.root.join(path).exists());
        let result = candidate(&page, path).entry.result.as_ref().context(path)?;
        assert_eq!(result.operation_id, operation.id);
        assert_eq!(result.outcome, CleanupOutcome::Cleaned);
        assert_eq!(result.reason, None);
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_mutation_yields_the_claim_and_rejects_a_replacement() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(15), 0).await?;
    let blocked = "Inbox/A/Locked.lrc";
    let independent = "Inbox/Z/Disjoint.lrc";
    for path in [blocked, independent] {
        f.write(path, ACTUAL_LYRIC.as_bytes())?;
    }
    let scan = f
        .cleanup("Inbox", Some(json!({"categories": ["orphan_lyrics"]})))
        .await?;
    let page = f.page(&scan.id, "").await?;
    let locked = fs::File::open(f.root.join(blocked))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;
    let operation = f
        .begin_operation(
            &scan.id,
            &Uuid::new_v4().to_string(),
            &[
                (candidate(&page, blocked).entry.id.as_str(), None),
                (candidate(&page, independent).entry.id.as_str(), None),
            ],
        )
        .await?;
    let database = f
        .root
        .parent()
        .context("test database directory")?
        .join("jobs.db");
    let sql = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display())).await?;
    let stage = format!("cleanup_execute:{}", operation.id);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (released, parked): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM task_work WHERE step_id = $1 AND state = 'waiting'),
                        EXISTS (SELECT 1 FROM task_file_work WHERE job_id = $2 AND stage = $3 AND wait_started_at IS NOT NULL)",
            )
            .bind(&operation.id)
            .bind(&scan.id)
            .bind(&stage)
            .fetch_one(&sql)
            .await?;
            if released && parked && !f.root.join(independent).exists() {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.context("disjoint cleanup and durable claim release")??;

    let moved = f.root.join("Moved.lrc");
    fs::rename(f.root.join(blocked), &moved)?;
    f.write(blocked, b"replacement")?;
    let completed = f.wait_operation(&scan.id, &operation.id).await?;
    assert_eq!(
        (
            completed.cleaned,
            completed.invalidated,
            completed.processed
        ),
        (1, 1, 2)
    );
    assert_eq!(fs::read(f.root.join(blocked))?, b"replacement");
    assert_eq!(fs::read(moved)?, ACTUAL_LYRIC.as_bytes());
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM task_file_work WHERE job_id = $1 AND stage = $2")
            .bind(&scan.id)
            .bind(&stage)
            .fetch_one(&sql)
            .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn cleanup_manual_operation_cancels_while_waiting_for_a_busy_file() -> Result<()> {
    let f = Fixture::with_timeouts(Duration::from_secs(30), 0).await?;
    f.write("Inbox/Cancel.lrc", ACTUAL_LYRIC.as_bytes())?;
    let job = f
        .cleanup("Inbox", Some(json!({"categories": ["orphan_lyrics"]})))
        .await?;
    let page = f.page(&job.id, "limit=500").await?;
    let candidate_id = page.items[0].entry.id.clone();
    let locked = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.root.join("Inbox/Cancel.lrc"))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;

    let request_id = Uuid::new_v4().to_string();
    let operation = f
        .begin_operation(&job.id, &request_id, &[(candidate_id.as_str(), None)])
        .await?;
    f.wait_operation_waiting(&job.id, &operation.id).await?;
    let (status, value) = f
        .request(
            Method::POST,
            &format!(
                "/api/jobs/{}/cleanup/operations/{}/cancel",
                job.id, operation.id
            ),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{value}");
    let cancelled = f.wait_operation(&job.id, &operation.id).await?;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.cancel_requested);
    assert_eq!(cancelled.processed, 0);
    assert_eq!(cancelled.cleaned, 0);
    assert_eq!(cancelled.freed_bytes, 0);
    ensure!(f.root.join("Inbox/Cancel.lrc").exists());

    let (status, value) = f
        .request(
            Method::POST,
            &format!(
                "/api/jobs/{}/cleanup/operations/{}/cancel",
                job.id, operation.id
            ),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{value}");
    rustix::fs::flock(&locked, rustix::fs::FlockOperation::Unlock)?;
    let retried = f
        .start_operation(&job.id, &[(candidate_id.as_str(), None)])
        .await?;
    assert_eq!(retried.status, JobStatus::Completed);
    assert_eq!(retried.cleaned, 1);
    ensure!(fs::symlink_metadata(f.root.join("Inbox/Cancel.lrc")).is_err());
    let operations = f.operations(&job.id).await?;
    assert_eq!((operations.total, operations.items.len()), (2, 2));
    assert_eq!(operations.items[0].id, retried.id);
    assert_eq!(operations.items[1].id, operation.id);
    assert_eq!(operations.items[1].status, JobStatus::Cancelled);
    assert!(operations.items[1].cancel_requested);
    Ok(())
}

#[test]
fn cleanup_manual_operation_resumes_after_restart_without_a_second_effect() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("Music");
    let database = base.join("jobs.db");
    let first_runtime = Builder::new_multi_thread().enable_all().build()?;
    let (job_id, operation_id, locked) = first_runtime.block_on(async {
        let f = Fixture::open(root.clone(), database.clone(), Duration::from_secs(30), 0).await?;
        f.write("Inbox/Restart.lrc", ACTUAL_LYRIC.as_bytes())?;
        let job = f
            .cleanup("Inbox", Some(json!({"categories": ["orphan_lyrics"]})))
            .await?;
        let page = f.page(&job.id, "limit=500").await?;
        let candidate_id = page.items[0].entry.id.clone();
        let locked = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f.root.join("Inbox/Restart.lrc"))?;
        rustix::fs::flock(
            &locked,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )?;
        let request_id = Uuid::new_v4().to_string();
        let operation = f
            .begin_operation(&job.id, &request_id, &[(candidate_id.as_str(), None)])
            .await?;
        let operation_id = operation.id.clone();
        f.wait_operation_waiting(&job.id, &operation_id).await?;
        Ok::<_, anyhow::Error>((job.id, operation_id, locked))
    })?;
    drop(first_runtime);

    let second_runtime = Builder::new_multi_thread().enable_all().build()?;
    second_runtime.block_on(async {
        let f = Fixture::open(root.clone(), database.clone(), Duration::from_secs(30), 0).await?;
        f.wait_operation_waiting(&job_id, &operation_id).await?;
        let before = f
            .operation(&job_id, &operation_id)
            .await?
            .context("restarted cleanup operation disappeared")?;
        assert_eq!(before.status, JobStatus::Running);
        assert_eq!(before.processed, 0);
        assert_eq!(before.cleaned, 0);

        rustix::fs::flock(&locked, rustix::fs::FlockOperation::Unlock)?;
        let completed = f.wait_operation(&job_id, &operation_id).await?;
        assert_eq!(completed.status, JobStatus::Completed);
        assert_eq!(completed.total, 1);
        assert_eq!(completed.processed, 1);
        assert_eq!(completed.cleaned, 1);
        assert_eq!(completed.failed, 0);
        assert_eq!(completed.invalidated, 0);
        assert_eq!(completed.deferred, 0);
        ensure!(fs::symlink_metadata(f.root.join("Inbox/Restart.lrc")).is_err());
        let operations = f.operations(&job_id).await?;
        assert_eq!((operations.total, operations.items.len()), (1, 1));
        assert_eq!(operations.items[0].id, operation_id);
        let (_, history) = f.get("/api/jobs").await?;
        let history: Vec<Job> = serde_json::from_value(history)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, job_id);
        Ok::<_, anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn cleanup_reopens_a_published_target_when_its_result_transaction_failed() -> Result<()> {
    let path = "Inbox/Restart.lrc";
    let replacement = b"[00:01.00]Replacement";
    for automatic in [false, true] {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        let database = base.join("jobs.db");
        let url = format!("sqlite://{}", database.display());
        let first = Builder::new_multi_thread().enable_all().build()?;
        let (job, operation) = first.block_on(async {
            let f = Fixture::open(root.clone(), database.clone(), Duration::from_secs(2), 0)
                .await?;
            f.write(path, ACTUAL_LYRIC.as_bytes())?;
            let db = sqlx::SqlitePool::connect(&url).await?;
            sqlx::query(
                "CREATE TRIGGER block_cleanup_result BEFORE UPDATE OF result ON cleanup_targets
                 WHEN NEW.result IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'injected receipt rollback'); END",
            )
            .execute(&db)
            .await?;
            let options = if automatic {
                json!({"categories": ["orphan_lyrics"], "auto_clean": ["orphan_lyrics"]})
            } else {
                json!({"categories": ["orphan_lyrics"]})
            };
            let (status, body) = f.request(
                Method::POST,
                "/api/jobs",
                Some(json!({"kind": "cleanup_scan", "directory": "Inbox", "cleanup_scan": options})),
            ).await?;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let job: Job = serde_json::from_value(body)?;
            let operation = if automatic {
                job.id.clone()
            } else {
                f.finish(&job.id).await?;
                let page = f.page(&job.id, "").await?;
                let id = &candidate(&page, path).entry.id;
                f.begin_operation(&job.id, &Uuid::new_v4().to_string(), &[(id, None)])
                    .await?
                    .id
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM task_work w JOIN cleanup_targets t
                             ON w.step_id = t.operation_id
                         WHERE w.step_id = $1 AND w.state = 'waiting'
                           AND t.checkpoint IS NOT NULL AND t.result IS NULL)",
                    )
                    .bind(&operation)
                    .fetch_one(&db)
                    .await?;
                    if waiting {
                        return anyhow::Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("published cleanup did not enter the engine retry wait")??;
            assert!(!root.join(path).exists());
            Ok::<_, anyhow::Error>((job.id, operation))
        })?;
        drop(first);

        fs::write(root.join(path), replacement)?;
        let reloaded = Builder::new_multi_thread().enable_all().build()?;
        reloaded.block_on(async {
            let db = sqlx::SqlitePool::connect(&url).await?;
            sqlx::query("DROP TRIGGER block_cleanup_result")
                .execute(&db)
                .await?;
            let f =
                Fixture::open(root.clone(), database.clone(), Duration::from_secs(2), 0).await?;
            let receipt = if automatic {
                f.finish(&job).await?;
                f.page(&job, "")
                    .await?
                    .summary
                    .automatic
                    .context("automatic result")?
            } else {
                f.wait_operation(&job, &operation).await?
            };
            assert_eq!(receipt.status, JobStatus::Completed);
            assert_eq!(
                (receipt.total, receipt.processed, receipt.cleaned),
                (1, 1, 1)
            );
            assert_eq!(fs::read(root.join(path))?, replacement);
            Ok::<_, anyhow::Error>(())
        })?;
    }
    Ok(())
}
