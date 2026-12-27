use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use lofty::{
    config::WriteOptions,
    tag::{Accessor, ItemKey, Tag, TagExt, TagType},
};
use musicdrawer::domain::jobs::{RunResult, RunStatus};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        duplicates::{DuplicateEvidence, DuplicateGroup, DuplicatePreview, DuplicateState},
        inventory::{FileRecord, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tower::ServiceExt;

#[path = "duplicates/managed_link.rs"]
mod managed_link;

struct Fixture {
    temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    service: Application,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_busy_limit(Duration::from_secs(1800)).await
    }

    async fn with_busy_limit(timeout: Duration) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        for dir in ["Inbox/Nested", "Outside", "Grouped", "Links"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let url = format!("sqlite://{}", base.join("jobs.db").display());
        let application = Application::start_with_file_busy_timeout(
            root.clone(),
            Store::connect(&url).await?,
            Providers::new()?,
            timeout,
        );
        Ok(Self {
            temp,
            root,
            app: router(application.clone(), base.join("web")),
            service: application,
        })
    }

    async fn request(
        &self,
        method: &str,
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
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn submit(&self, input: Value) -> Result<Job> {
        let queued = self.start(input).await?;
        self.finish(&queued.id).await
    }

    async fn start(&self, input: Value) -> Result<Job> {
        let (status, body) = self.request("POST", "/api/jobs", Some(input)).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    async fn finish(&self, id: &str) -> Result<Job> {
        self.finish_with_status(id, JobStatus::Completed).await
    }

    async fn finish_with_status(&self, id: &str, expected: JobStatus) -> Result<Job> {
        let url = format!("/api/jobs/{id}");
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, body) = self.request("GET", &url, None).await?;
                ensure!(status == StatusCode::OK, "get job: {status} {body}");
                let job: Job = serde_json::from_value(body)?;
                if job.run_status.state.is_terminal() {
                    let expected_run = RunStatus::from(expected);
                    ensure!(
                        (job.run_status.state, job.run_status.result)
                            == (expected_run.state, expected_run.result),
                        "unexpected job status: {job:?}"
                    );
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    async fn select_files(&self, paths: &[&str]) -> Result<Value> {
        self.submit(json!({"kind":"scan"})).await?;
        let files = self.files().await?;
        let ids = paths
            .iter()
            .map(|path| {
                files
                    .iter()
                    .find(|file| file.path == *path)
                    .map(|file| &file.id)
                    .with_context(|| format!("missing inventory file {path}"))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"mode":"files", "ids":ids}))
    }

    async fn files(&self) -> Result<Vec<FileRecord>> {
        let (status, body) = self.request("GET", "/api/library/files", None).await?;
        ensure!(status == StatusCode::OK, "inventory: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    async fn groups(&self, job: &Job, suffix: &str) -> Result<Vec<DuplicateGroup>> {
        let url = format!("/api/jobs/{}/duplicates{suffix}", job.id);
        let (status, body) = self.request("GET", &url, None).await?;
        ensure!(
            status == StatusCode::OK,
            "get duplicate groups: {status} {body}"
        );
        Ok(serde_json::from_value(body)?)
    }

    async fn only_group(&self, job: &Job) -> Result<DuplicateGroup> {
        let mut groups = self.groups(job, "").await?;
        ensure!(groups.len() == 1, "expected one group, got {groups:?}");
        Ok(groups.remove(0))
    }

    async fn preview(&self, url: &str, paths: &[&str]) -> Result<DuplicatePreview> {
        let (status, body) = self
            .request(
                "POST",
                &format!("{url}/preview"),
                Some(json!({ "paths": paths })),
            )
            .await?;
        ensure!(status == StatusCode::OK, "preview: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    fn wav(&self, path: &str, period: u16) -> Result<()> {
        write_wav(&self.root.join(path), period)
    }

    fn copy(&self, source: &str, destination: &str) -> Result<()> {
        fs::copy(self.root.join(source), self.root.join(destination))?;
        Ok(())
    }
}

fn write_wav(path: &Path, period: u16) -> Result<()> {
    const RATE: u32 = 8_000;
    const DATA_LEN: u32 = RATE * 2;
    // One second of deterministic, non-silent mono 16-bit PCM.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + DATA_LEN).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 0, 1, 0]); // PCM, mono
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&[2, 0, 16, 0]); // Block alignment, bit depth
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&DATA_LEN.to_le_bytes());
    for frame in 0..RATE {
        let phase = (frame as u16 % period) as i16;
        let sample = phase * 120 - (period as i16 * 60);
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn write_tags(path: &Path, title: &str) -> Result<()> {
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist("Test Artist".into());
    tag.set_album("Test Album".into());
    tag.insert_text(ItemKey::AlbumArtist, "Test Artist".into());
    tag.set_track(1);
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn group_url(job: &Job, group: &DuplicateGroup) -> String {
    format!("/api/jobs/{}/duplicates/{}", job.id, group.id)
}

fn error(status: StatusCode, code: &str) -> (StatusCode, Value) {
    (status, json!({ "code":code }))
}

fn evidence(group: &DuplicateGroup, left: &str, right: &str) -> Option<DuplicateEvidence> {
    group
        .pairs
        .iter()
        .find(|pair| {
            (pair.left == left && pair.right == right) || (pair.left == right && pair.right == left)
        })
        .map(|pair| pair.evidence)
}

#[tokio::test]
async fn compares_real_wav_files_and_pages_filtered_groups() -> Result<()> {
    const A: &str = "Inbox/First.wav";
    const B: &str = "Inbox/Nested/First.wav";
    const C: &str = "Inbox/Tagged.wav";
    const LYRICS: &[u8] = b"[00:00.50]Selection";
    let f = Fixture::new().await?;
    f.wav(A, 17)?;
    f.copy(A, B)?;
    f.copy(A, C)?;
    write_tags(&f.root.join(C), "Tagged copy")?;
    fs::write(f.root.join("Inbox/Tagged.lrc"), LYRICS)?;
    assert_ne!(fs::read(f.root.join(A))?, fs::read(f.root.join(C))?);
    for path in [A, B, C] {
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options()
            .write(true)
            .open(f.root.join(path))?
            .set_times(FileTimes::new().set_modified(modified))?;
    }

    f.wav("Inbox/Other.wav", 23)?;
    f.copy("Inbox/Other.wav", "Inbox/Nested/Other.wav")?;
    f.wav("Inbox/Nested/Tagged.wav", 29)?; // Same filename, different PCM.
    f.copy(A, "Outside/First.wav")?;
    symlink("First.wav", f.root.join("Inbox/Alias.wav"))?;

    let job = f
        .submit(json!({ "kind":"find_duplicates", "directory":"Inbox" }))
        .await?;
    assert_eq!(job.kind, JobKind::FindDuplicates);
    assert!(
        !job.duplicates
            .as_ref()
            .context("strict defaults in job")?
            .include_weak
    );
    let all = f.groups(&job, "?match_level=all").await?;
    assert_eq!(all.len(), 2);
    assert_eq!(job.run_status.duplicate_group_count, Some(2));
    assert_eq!(f.groups(&job, "").await?, all);
    assert_eq!(f.groups(&job, "?match_level=strict").await?, all);
    assert!(f.groups(&job, "?match_level=weak").await?.is_empty());
    for (offset, group) in all.iter().enumerate() {
        let page = f
            .groups(
                &job,
                &format!("?match_level=strict&limit=1&offset={offset}"),
            )
            .await?;
        assert_eq!(page.as_slice(), std::slice::from_ref(group));
    }
    assert!(f.groups(&job, "?limit=1&offset=2").await?.is_empty());

    let group = all
        .iter()
        .find(|group| group.files.iter().any(|file| file.path == A))
        .context("group containing first WAV")?;
    let mut paths: Vec<_> = group.files.iter().map(|file| file.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, [A, B, C]);
    assert_eq!(group.state, DuplicateState::Open);
    assert!(group.deleted.is_empty());
    assert_eq!(group.recommended, C);
    assert_eq!(
        evidence(group, A, B),
        Some(DuplicateEvidence::IdenticalFile)
    );
    assert_eq!(evidence(group, A, C), Some(DuplicateEvidence::IdenticalPcm));
    assert_eq!(evidence(group, B, C), Some(DuplicateEvidence::IdenticalPcm));
    for file in &group.files {
        assert!(file.codec.as_ref().is_some_and(|codec| !codec.is_empty()));
        assert_eq!(file.lossless, Some(true));
        assert_eq!(file.duration_ms, Some(1_000));
        assert_eq!(file.bitrate_kbps, Some(128));
        assert_eq!(file.sample_rate, Some(8_000));
        assert_eq!(file.bit_depth, Some(16));
        assert_eq!(file.channels, Some(1));
        assert_eq!(file.size, fs::metadata(f.root.join(&file.path))?.len());
        assert_eq!(file.modified_ms, 1_700_000_000_000);
        if file.path == C {
            assert_eq!(file.media.title.as_deref(), Some("Tagged copy"));
            assert_eq!(file.media.artist.as_deref(), Some("Test Artist"));
            assert_eq!(file.media.lyrics_bytes, Some(LYRICS.len() as u64));
        } else {
            assert!(file.media.title.is_none());
            assert!(file.media.lyrics_bytes.is_none());
        }
    }
    assert!(f.root.join("Inbox/Alias.wav").is_symlink());
    assert!(f.root.join("Outside/First.wav").is_file());
    Ok(())
}

#[tokio::test]
async fn directory_scan_groups_matches_across_pages_after_a_discovery_error() -> Result<()> {
    const FIRST: &str = "Inbox/A-first.wav";
    const LAST: &str = "Inbox/Z-match.wav";
    const BLOCKED: &str = "Inbox/Blocked";
    const OTHER: u16 = 137;
    let f = Fixture::new().await?;
    f.wav(FIRST, 211)?;
    f.copy(FIRST, LAST)?;
    for index in 0..OTHER {
        f.wav(&format!("Inbox/Solo-{index:03}.wav"), index + 10)?;
    }
    let blocked = f.root.join(BLOCKED);
    fs::create_dir(&blocked)?;
    f.wav("Inbox/Blocked/hidden.wav", 197)?;
    let original_permissions = fs::metadata(&blocked)?.permissions();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))?;
    let unreadable = fs::read_dir(&blocked).is_err();
    let result = async {
        let queued = f
            .start(json!({"kind":"find_duplicates", "directory":"Inbox"}))
            .await?;
        let expected = if unreadable {
            JobStatus::PartiallyFailed
        } else {
            JobStatus::Completed
        };
        f.finish_with_status(&queued.id, expected).await
    }
    .await;
    fs::set_permissions(&blocked, original_permissions)?;

    let job = result?;
    assert_eq!(job.failed, if unreadable { 1 } else { 0 });
    assert_eq!(
        job.unchanged,
        i64::from(OTHER) + if unreadable { 2 } else { 3 }
    );
    let group = f.only_group(&job).await?;
    assert_eq!(
        evidence(&group, FIRST, LAST),
        Some(DuplicateEvidence::IdenticalFile)
    );
    assert_eq!(
        f.preview(&group_url(&job, &group), &[LAST]).await?.audio,
        [LAST]
    );

    let items = format!(
        "/api/jobs/{}/items?include_unchanged=true&offset=128",
        job.id
    );
    let (status, rows) = f.request("GET", &items, None).await?;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let rows: Vec<JobFile> = serde_json::from_value(rows)?;
    assert!(rows.iter().any(|row| row.result.path == LAST));
    if unreadable {
        let (status, rows) = f
            .request(
                "GET",
                &format!("/api/jobs/{}/items?reason=discovery_failed", job.id),
                None,
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{rows}");
        let rows: Vec<JobFile> = serde_json::from_value(rows)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result.path, BLOCKED);
        let url = format!("/api/jobs/{}/items/{}/details", job.id, rows[0].id);
        let (status, body) = f.request("GET", &url, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let details: JobFileDetails = serde_json::from_value(body)?;
        assert_eq!(details.file_errors[0].stage, FileErrorStage::Discover);
    }
    Ok(())
}

#[tokio::test]
async fn selected_ids_compare_edited_audio_and_exclude_same_path_replacements() -> Result<()> {
    const EDITED: &str = "Inbox/Edited.wav";
    const COPY: &str = "Inbox/Copy.wav";
    const REPLACED: &str = "Inbox/Replaced.wav";
    let f = Fixture::new().await?;
    f.wav(EDITED, 17)?;
    f.wav(COPY, 29)?;
    f.wav(REPLACED, 29)?;
    let selection = f.select_files(&[EDITED, COPY, REPLACED]).await?;
    let edited = f.root.join(EDITED);
    let original = fs::metadata(&edited)?;
    f.wav(EDITED, 29)?;
    File::open(&edited)?.set_modified(original.modified()?)?;
    assert_eq!(fs::metadata(&edited)?.ino(), original.ino());
    f.copy(COPY, "Outside/new.wav")?;
    fs::rename(f.root.join("Outside/new.wav"), f.root.join(REPLACED))?;

    let job = f
        .submit(json!({"kind":"find_duplicates", "directory":"Inbox", "selection":selection}))
        .await?;
    assert_eq!((job.unchanged, job.skipped, job.failed), (2, 1, 0));
    let group = f.only_group(&job).await?;
    assert_eq!(group.files.len(), 2);
    assert_eq!(
        evidence(&group, EDITED, COPY),
        Some(DuplicateEvidence::IdenticalFile)
    );
    f.preview(&group_url(&job, &group), &[EDITED]).await?;
    let (status, body) = f
        .request("GET", &format!("/api/jobs/{}/items", job.id), None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<JobFile> = serde_json::from_value(body)?;
    assert!(rows.iter().any(|row| {
        row.result.path == REPLACED && row.result.reason.as_deref() == Some("source_file_changed")
    }));
    Ok(())
}

#[tokio::test]
async fn manual_selected_comparison_waits_for_an_in_place_edit_and_refuses_a_replacement()
-> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    const EDITED: &str = "Inbox/A-Edited.wav";
    const COPY: &str = "Inbox/Copy.wav";
    const REPLACED: &str = "Inbox/Replaced.wav";
    let f = Fixture::with_busy_limit(Duration::ZERO).await?;
    f.wav(EDITED, 17)?;
    for path in [COPY, REPLACED] {
        f.wav(path, 29)?;
    }
    let selection = f.select_files(&[EDITED, COPY, REPLACED]).await?;
    let locked = File::open(f.root.join(EDITED))?;
    flock(&locked, FlockOperation::LockExclusive)?;
    f.copy(COPY, "Outside/replacement.wav")?;
    fs::rename(
        f.root.join("Outside/replacement.wav"),
        f.root.join(REPLACED),
    )?;
    let before = fs::read(f.root.join(REPLACED))?;
    let (status, body) = f
        .request(
            "POST",
            "/api/jobs",
            Some(json!({"kind":"find_duplicates","directory":"Inbox","selection":selection})),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let queued: Job = serde_json::from_value(body)?;
    let stats_url = format!("/api/jobs/{}/stats", queued.id);
    let items_url = format!("/api/jobs/{}/items?include_unchanged=true", queued.id);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, stats) = f.request("GET", &stats_url, None).await?;
            ensure!(status == StatusCode::OK, "{status}: {stats}");
            let (status, rows) = f.request("GET", &items_url, None).await?;
            ensure!(status == StatusCode::OK, "{status}: {rows}");
            let rows: Vec<JobFile> = serde_json::from_value(rows)?;
            ensure!(
                rows.iter().all(|row| row.result.path != EDITED),
                "the locked file produced a terminal row: {rows:?}"
            );
            if stats["file_waiting"]["paths"] == json!([EDITED])
                && rows.iter().any(|row| row.result.path == COPY)
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("locked file did not park while a later file progressed")??;
    f.wav(EDITED, 29)?;
    assert_eq!(
        fs::metadata(f.root.join(EDITED))?.ino(),
        locked.metadata()?.ino()
    );
    flock(locked, FlockOperation::Unlock)?;
    let job = f.finish(&queued.id).await?;
    assert_eq!((job.unchanged, job.skipped, job.failed), (2, 1, 0));
    let group = f.only_group(&job).await?;
    assert_eq!(group.files.len(), 2);
    assert_eq!(
        evidence(&group, EDITED, COPY),
        Some(DuplicateEvidence::IdenticalFile)
    );
    let (status, body) = f.request("GET", &items_url, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<JobFile> = serde_json::from_value(body)?;
    assert!(rows.iter().any(|row| row.result.path == REPLACED
        && row.result.reason.as_deref() == Some("source_file_changed")));
    assert_eq!(fs::read(f.root.join(REPLACED))?, before);
    Ok(())
}

#[tokio::test]
async fn directory_scan_rejects_a_replacement_while_a_candidate_is_waiting() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    const LOCKED: &str = "Inbox/A-locked.wav";
    const FIRST: &str = "Inbox/First.wav";
    const COPY: &str = "Inbox/Second.wav";
    let f = Fixture::new().await?;
    f.wav(LOCKED, 17)?;
    f.wav(FIRST, 29)?;
    f.copy(FIRST, COPY)?;
    let lock = File::open(f.root.join(LOCKED))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    let queued = f
        .start(json!({"kind":"find_duplicates", "directory":"Inbox"}))
        .await?;
    let stats_url = format!("/api/jobs/{}/stats", queued.id);
    let items_url = format!("/api/jobs/{}/items?include_unchanged=true", queued.id);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, stats) = f.request("GET", &stats_url, None).await?;
            ensure!(status == StatusCode::OK, "{stats}");
            let (status, items) = f.request("GET", &items_url, None).await?;
            ensure!(status == StatusCode::OK, "{items}");
            let rows: Vec<JobFile> = serde_json::from_value(items)?;
            if stats["file_waiting"]["paths"] == json!([LOCKED])
                && rows.iter().any(|row| row.result.path == COPY)
            {
                assert!(rows.iter().all(|row| row.result.path != LOCKED));
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("locked candidate did not wait while its siblings were compared")??;

    f.copy(FIRST, "Outside/replacement.wav")?;
    fs::rename(f.root.join("Outside/replacement.wav"), f.root.join(LOCKED))?;
    flock(lock, FlockOperation::Unlock)?;
    let job = f.finish(&queued.id).await?;
    assert_eq!((job.unchanged, job.skipped, job.failed), (2, 1, 0));
    let group = f.only_group(&job).await?;
    assert_eq!(group.files.len(), 2);
    assert_eq!(
        evidence(&group, FIRST, COPY),
        Some(DuplicateEvidence::IdenticalFile)
    );
    let (status, items) = f.request("GET", &items_url, None).await?;
    assert_eq!(status, StatusCode::OK, "{items}");
    let rows: Vec<JobFile> = serde_json::from_value(items)?;
    assert!(rows.iter().any(|row| {
        row.result.path == LOCKED && row.result.reason.as_deref() == Some("source_file_changed")
    }));
    Ok(())
}

#[tokio::test]
async fn persists_read_and_decode_diagnostics_without_losing_identical_file_evidence() -> Result<()>
{
    const A: &str = "Inbox/unrecognized-original.wav";
    const B: &str = "Inbox/unrecognized-copy.wav";
    let f = Fixture::new().await?;
    fs::write(f.root.join(A), b"text saved with an audio extension")?;
    f.copy(A, B)?;
    let job = f
        .submit(json!({"kind":"find_duplicates", "directory":"Inbox"}))
        .await?;
    assert_eq!(job.failed, 0);
    assert_eq!(job.unchanged, 2);
    let group = f.only_group(&job).await?;
    assert_eq!(
        evidence(&group, A, B),
        Some(DuplicateEvidence::IdenticalFile)
    );

    let items = format!("/api/jobs/{}/items?include_unchanged=true", job.id);
    let (status, body) = f.request("GET", &items, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<JobFile> = serde_json::from_value(body)?;
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.result.status, ItemStatus::Unchanged);
        let path = format!("/api/jobs/{}/items/{}/details", job.id, row.id);
        let (status, body) = f.request("GET", &path, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let details: JobFileDetails = serde_json::from_value(body)?;
        assert!(
            details.file_errors.iter().any(|error| {
                error.stage == FileErrorStage::Read
                    && error.message.contains(&row.result.path)
                    && error
                        .message
                        .contains("unrecognized or unexpected audio container")
            }),
            "{details:?}"
        );
        assert!(
            details.file_errors.iter().any(|error| {
                error.stage == FileErrorStage::Verify
                    && error.message.contains(&row.result.path)
                    && error.message.contains("probe audio container")
            }),
            "{details:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn persists_discovery_failure_after_a_queued_scope_disappears() -> Result<()> {
    let f = Fixture::new().await?;
    let mut queued = f
        .submit(json!({"kind":"find_duplicates", "directory":"Outside"}))
        .await?;
    let db = f.temp.path().canonicalize()?.join("jobs.db");
    let store = Store::connect(&format!("sqlite://{}", db.display())).await?;
    let key = store.root_key(&queued.id).await?.context("scan root")?;
    queued.id = uuid::Uuid::new_v4().to_string();
    queued.status = JobStatus::Queued;
    queued.revision = 0;
    // Seed the persisted state after acceptance and after the folder was removed.
    fs::remove_dir(f.root.join(&queued.directory))?;
    store
        .create_scoped_with_preferences(&queued, &key, false)
        .await?;
    f.submit(json!({"kind":"find_duplicates", "directory":"Inbox"}))
        .await?;

    let url = format!("/api/jobs/{}", queued.id);
    let failed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, body) = f.request("GET", &url, None).await?;
            ensure!(status == StatusCode::OK, "{status} {body}");
            let job: Job = serde_json::from_value(body)?;
            if job.run_status.state.is_terminal() {
                break anyhow::Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(failed.run_status.result, Some(RunResult::Failed));
    assert_eq!(failed.reason.as_deref(), Some("directory_unavailable"));
    let diagnostic = failed.failure.context("missing scope diagnostic")?;
    assert_eq!(diagnostic.stage, FileErrorStage::Discover);
    assert!(diagnostic.message.contains("Outside"), "{diagnostic:?}");
    assert!(
        diagnostic.message.contains("No such file or directory"),
        "{diagnostic:?}"
    );
    Ok(())
}

#[tokio::test]
async fn reports_denied_deletion_workspace_in_group() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return Ok(());
    }
    const A: &str = "Inbox/keep.wav";
    const B: &str = "Inbox/Nested/remove.wav";
    let f = Fixture::new().await?;
    f.wav(A, 17)?;
    f.copy(A, B)?;
    let job = f
        .submit(json!({"kind":"find_duplicates", "directory":"Inbox"}))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[B]).await?;
    let parent = f.root.join("Inbox/Nested");
    let original_permissions = fs::metadata(&parent)?.permissions();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;
    let response = f
        .request(
            "POST",
            &format!("{url}/delete"),
            Some(json!({
                "paths": [B], "token": preview.token
            })),
        )
        .await;
    fs::set_permissions(parent, original_permissions)?;
    let (status, body) = response?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let group: DuplicateGroup = serde_json::from_value(body)?;
    assert_eq!(group.state, DuplicateState::Conflict);
    assert!(group.deleted.is_empty());
    let diagnostic = group
        .diagnostic
        .as_ref()
        .context("missing deletion diagnostic")?;
    assert_eq!(diagnostic.stage, FileErrorStage::Delete);
    assert!(diagnostic.message.contains(B), "{diagnostic:?}");
    assert!(
        diagnostic.message.contains("create deletion workspace"),
        "{diagnostic:?}"
    );
    assert!(
        diagnostic.message.contains("Permission denied"),
        "{diagnostic:?}"
    );
    assert_eq!(f.only_group(&job).await?, group);
    assert_eq!(fs::read(f.root.join(A))?, fs::read(f.root.join(B))?);
    Ok(())
}

#[tokio::test]
async fn validates_job_scope_filter_paging_and_delete_selection() -> Result<()> {
    const A: &str = "Inbox/one.wav";
    const B: &str = "Inbox/two.wav";
    const SYMLINK: &str = "Inbox/explicit-symlink.wav";
    const HARD_LINK: &str = "Inbox/zz-explicit-hard-link.wav";
    let f = Fixture::new().await?;
    f.wav(A, 17)?;
    f.copy(A, B)?;
    f.copy(A, "Inbox/unselected.wav")?;
    symlink("one.wav", f.root.join(SYMLINK))?;
    fs::hard_link(f.root.join(A), f.root.join(HARD_LINK))?;
    let selection = f.select_files(&[A, B, HARD_LINK]).await?;
    let job = f
        .submit(json!({
            "kind":"find_duplicates",
            "directory":"Inbox",
            "duplicates": {},
            "selection": selection
        }))
        .await?;
    let group = f.only_group(&job).await?;
    assert_eq!(group.files.len(), 2);
    assert!(
        group
            .files
            .iter()
            .all(|file| [A, B].contains(&file.path.as_str()))
    );
    let (status, body) = f
        .request(
            "GET",
            &format!("/api/jobs/{}/items?include_unchanged=true", job.id),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<JobFile> = serde_json::from_value(body)?;
    let row = rows
        .iter()
        .find(|row| row.result.path == HARD_LINK)
        .context(HARD_LINK)?;
    assert_eq!(row.result.status, ItemStatus::Skipped);
    assert_eq!(row.result.reason.as_deref(), Some("duplicate_link_skipped"));
    assert!(rows.iter().all(|row| row.result.path != SYMLINK));
    assert!(group.files.iter().all(|file| file.file_id.is_some()));
    let url = group_url(&job, &group);

    for paths in [
        json!([]),
        json!([A, B]),
        json!([A, A]),
        json!([SYMLINK]),
        json!([HARD_LINK]),
        json!(["Inbox/unselected.wav"]),
        json!(["../Outside/bad.wav"]),
    ] {
        assert_eq!(
            f.request(
                "POST",
                &format!("{url}/preview"),
                Some(json!({"paths":paths}))
            )
            .await?,
            error(StatusCode::BAD_REQUEST, "invalid_selection")
        );
    }
    assert_eq!(
        f.request("POST", &format!("{url}/delete"), Some(json!({"paths":[A]})))
            .await?,
        error(StatusCode::BAD_REQUEST, "invalid_selection")
    );
    let preview = f.preview(&url, &[B]).await?;
    for alias in [SYMLINK, HARD_LINK] {
        assert_eq!(
            f.request(
                "POST",
                &format!("{url}/delete"),
                Some(json!({"paths":[alias],"token":preview.token}))
            )
            .await?,
            error(StatusCode::BAD_REQUEST, "invalid_selection")
        );
    }

    for (query, code) in [
        ("?match_level=other", "invalid_query"),
        ("?offset=-1", "invalid_query"),
        ("?limit=0", "invalid_page_size"),
        ("?limit=501", "invalid_page_size"),
    ] {
        assert_eq!(
            f.request(
                "GET",
                &format!("/api/jobs/{}/duplicates{query}", job.id),
                None
            )
            .await?,
            error(StatusCode::BAD_REQUEST, code)
        );
    }
    assert_eq!(
        f.request("GET", "/api/jobs/missing/duplicates", None)
            .await?,
        error(StatusCode::NOT_FOUND, "job_not_found")
    );
    let unknown_group = format!("/api/jobs/{}/duplicates/no-such-group/keep", job.id);
    assert_eq!(
        f.request("POST", &unknown_group, None).await?,
        error(StatusCode::NOT_FOUND, "duplicate_group_not_found")
    );
    let other_duplicate_job = f
        .submit(json!({"kind":"find_duplicates", "directory":"Outside"}))
        .await?;
    assert_eq!(
        f.request(
            "POST",
            &format!("{}/keep", group_url(&other_duplicate_job, &group)),
            None
        )
        .await?,
        error(StatusCode::NOT_FOUND, "duplicate_group_not_found")
    );
    let scan = f
        .submit(json!({"kind":"scan", "directory":"Outside"}))
        .await?;
    assert_eq!(
        f.request("GET", &format!("/api/jobs/{}/duplicates", scan.id), None)
            .await?,
        error(StatusCode::BAD_REQUEST, "invalid_job")
    );

    f.wav("Outside/file.wav", 17)?;
    let outside = f.select_files(&["Outside/file.wav"]).await?;
    for (body, code) in [
        (json!({"kind":"scan", "duplicates": {}}), "invalid_job"),
        (
            json!({"kind":"find_duplicates", "selection":{"mode":"missing_tags","job_id":scan.id}}),
            "invalid_selection",
        ),
        (
            json!({"kind":"find_duplicates", "directory":"Inbox", "selection":outside}),
            "selection_changed",
        ),
        (
            json!({"kind":"find_duplicates", "directory":"Absent"}),
            "directory_unavailable",
        ),
    ] {
        assert_eq!(
            f.request("POST", "/api/jobs", Some(body)).await?,
            error(
                if code == "selection_changed" {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                },
                code
            )
        );
    }
    let (status, kept) = f.request("POST", &format!("{url}/keep"), None).await?;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let kept: DuplicateGroup = serde_json::from_value(kept)?;
    assert_eq!(kept.state, DuplicateState::Kept);
    assert!(kept.deleted.is_empty());
    assert_eq!(f.only_group(&job).await?, kept);
    assert_eq!(
        f.request("POST", &format!("{url}/keep"), None).await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    for path in [A, B, "Inbox/unselected.wav"] {
        assert!(f.root.join(path).is_file(), "{path}");
    }
    assert!(f.root.join(SYMLINK).is_symlink());
    assert_eq!(fs::read(f.root.join(HARD_LINK))?, fs::read(f.root.join(A))?);
    Ok(())
}

#[tokio::test]
async fn missing_fingerprint_tool_preserves_strict_results_and_reports_degradation() -> Result<()> {
    const EMPTY_BIN: &str = "MUSICDRAWER_DUPLICATES_EMPTY_BIN";
    let Some(empty) = std::env::var_os(EMPTY_BIN) else {
        let empty = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "missing_fingerprint_tool_preserves_strict_results_and_reports_degradation",
                "--nocapture",
            ])
            .env(EMPTY_BIN, empty.path())
            .env("PATH", empty.path())
            .output()?;
        ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    };
    assert_eq!(std::env::split_paths(&empty).count(), 1);
    assert_eq!(std::env::var_os("PATH").as_ref(), Some(&empty));
    assert!(fs::read_dir(empty)?.next().is_none());

    let fixture = Fixture::new().await?;
    let first = "Inbox/first.wav";
    let second = "Inbox/second.wav";
    fixture.wav(first, 17)?;
    fixture.copy(first, second)?;
    let job = fixture
        .submit(json!({"kind":"find_duplicates","duplicates":{"include_weak":true}}))
        .await?;
    assert!(
        job.duplicates
            .as_ref()
            .context("weak options")?
            .include_weak
    );
    assert_eq!(job.failed, 0);
    let group = fixture.only_group(&job).await?;
    assert_eq!(
        evidence(&group, first, second),
        Some(DuplicateEvidence::IdenticalFile)
    );
    let items = format!("/api/jobs/{}/items?include_unchanged=true", job.id);
    let (status, body) = fixture.request("GET", &items, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<JobFile> = serde_json::from_value(body)?;
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.result.status, ItemStatus::Unchanged);
        assert_eq!(
            row.result.reason.as_deref(),
            Some("fingerprint_unavailable_for_file")
        );
        let endpoint = format!("/api/jobs/{}/items/{}/details", job.id, row.id);
        let (status, body) = fixture.request("GET", &endpoint, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let details: JobFileDetails = serde_json::from_value(body)?;
        assert!(
            details
                .file_errors
                .iter()
                .any(|error| error.stage == FileErrorStage::Fingerprint)
        );
    }
    Ok(())
}

#[tokio::test]
async fn weak_chain_cannot_authorize_deleting_an_endpoint_and_its_only_match() -> Result<()> {
    use sqlx::{Connection, SqliteConnection};

    let fixture = Fixture::new().await?;
    let first = "Inbox/first.wav";
    let bridge = "Inbox/bridge.wav";
    let last = "Inbox/last.wav";
    fixture.wav(first, 17)?;
    fixture.copy(first, bridge)?;
    fixture.copy(first, last)?;
    let job = fixture.submit(json!({"kind":"find_duplicates"})).await?;
    let group = fixture.only_group(&job).await?;
    let url = group_url(&job, &group);
    let preview = fixture.preview(&url, &[first, bridge]).await?;
    let mut db = SqliteConnection::connect(&format!(
        "sqlite://{}",
        fixture.temp.path().join("jobs.db").display()
    ))
    .await?;
    let pairs = json!([
        {"left": first, "right": bridge, "evidence": "similar_audio"},
        {"left": bridge, "right": last, "evidence": "similar_audio"}
    ]);
    sqlx::query(
        "UPDATE duplicate_groups SET group_json = json_set(group_json,'$.pairs',json(?)),
         has_weak = TRUE, has_strict = FALSE WHERE job_id = ? AND group_id = ?",
    )
    .bind(pairs.to_string())
    .bind(&job.id)
    .bind(&group.id)
    .execute(&mut db)
    .await?;
    for (endpoint, body) in [
        ("preview", json!({"paths":[first,bridge]})),
        (
            "delete",
            json!({"paths":[first,bridge],"token":preview.token}),
        ),
    ] {
        assert_eq!(
            fixture
                .request("POST", &format!("{url}/{endpoint}"), Some(body))
                .await?,
            error(StatusCode::BAD_REQUEST, "invalid_selection")
        );
    }
    assert_eq!(fixture.only_group(&job).await?.state, DuplicateState::Open);
    for path in [first, bridge, last] {
        assert!(fixture.root.join(path).is_file());
    }
    let direct = fixture.preview(&url, &[first, last]).await?;
    assert_eq!(direct.audio, [first, last]);
    Ok(())
}

#[tokio::test]
async fn timed_out_removal_can_be_filtered_and_confirmed_again() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let f = Fixture::with_busy_limit(Duration::from_millis(200)).await?;
    let keep = "Inbox/keep.wav";
    let remove = "Inbox/remove.wav";
    f.wav(keep, 17)?;
    f.copy(keep, remove)?;
    let keeper_lyric = "Inbox/keep.zh.lrc";
    fs::write(f.root.join(keeper_lyric), b"keeper lyric")?;
    let job = f
        .submit(json!({"kind":"find_duplicates","directory":"Inbox"}))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[remove]).await?;
    let delete_url = format!("{url}/delete");
    let request = json!({"paths":[remove],"token":preview.token});
    for path in [remove, keeper_lyric] {
        let lock = File::open(f.root.join(path))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            f.request("POST", &delete_url, Some(request.clone())),
        )
        .await??;
        assert_eq!(result, error(StatusCode::CONFLICT, "file_busy_timeout"));
        let skipped = f.groups(&job, "?timed_out=true&match_level=strict").await?;
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].deletion_timed_out);
        assert_eq!(skipped[0].state, DuplicateState::Open);
        assert!(f.root.join(remove).is_file());
        flock(&lock, FlockOperation::Unlock)?;
    }
    let (status, result) = f.request("POST", &delete_url, Some(request)).await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(f.groups(&job, "?timed_out=true").await?.is_empty());
    assert!(!f.root.join(remove).exists());
    assert_eq!(fs::read(f.root.join(keeper_lyric))?, b"keeper lyric");
    Ok(())
}

#[tokio::test]
async fn late_subtitle_lock_and_replacement_protect_the_whole_selection() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let fixture = Fixture::with_busy_limit(Duration::from_millis(200)).await?;
    let keep = "Inbox/keep.wav";
    let remove = "Inbox/remove.wav";
    let lyrics = "Inbox/remove.en.lrc";
    let subtitle = "Inbox/remove.zh.VTT";
    fixture.wav(keep, 17)?;
    fixture.copy(keep, remove)?;
    fs::write(fixture.root.join(lyrics), b"lyrics")?;
    fs::write(fixture.root.join(subtitle), b"before")?;
    let job = fixture.submit(json!({"kind":"find_duplicates"})).await?;
    let url = group_url(&job, &fixture.only_group(&job).await?);
    let preview = fixture.preview(&url, &[remove]).await?;
    assert_eq!(preview.lyrics, [lyrics, subtitle]);
    let request = json!({"paths":[remove],"token":preview.token});
    let lock = File::open(fixture.root.join(subtitle))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let endpoint = format!("{url}/delete");
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.request("POST", &endpoint, Some(request.clone())),
    )
    .await??;
    assert_eq!(response, error(StatusCode::CONFLICT, "file_busy_timeout"));
    assert!(fixture.only_group(&job).await?.deletion_timed_out);
    flock(&lock, FlockOperation::Unlock)?;
    let replacement = fixture.root.join("Outside/new.vtt");
    fs::write(&replacement, b"after!")?;
    File::options()
        .write(true)
        .open(&replacement)?
        .set_times(FileTimes::new().set_modified(lock.metadata()?.modified()?))?;
    fs::rename(replacement, fixture.root.join(subtitle))?;
    assert_eq!(
        fixture.request("POST", &endpoint, Some(request)).await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert_eq!(fs::read(fixture.root.join(subtitle))?, b"after!");
    assert_eq!(fs::read(fixture.root.join(lyrics))?, b"lyrics");
    assert_eq!(
        fs::read(fixture.root.join(remove))?,
        fs::read(fixture.root.join(keep))?
    );
    Ok(())
}

#[tokio::test]
async fn deletion_waits_for_locked_audio_without_blocking_an_unrelated_move() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let f = Fixture::new().await?;
    let keep = "Inbox/keep.wav";
    let remove = "Inbox/remove.wav";
    f.wav(keep, 17)?;
    f.copy(keep, remove)?;
    let job = f
        .submit(json!({"kind":"find_duplicates","directory":"Inbox"}))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[remove]).await?;
    let lock = File::open(f.root.join(remove))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let delete_url = format!("{url}/delete");
    let request = f.request(
        "POST",
        &delete_url,
        Some(json!({"paths":[remove],"token":preview.token})),
    );
    let observe = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, queue) = f.request("GET", "/api/queue", None).await?;
                if queue[0]["deletion"] == true && queue[0]["file_waiting"] == 1 {
                    break anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        f.wav("Outside/other.wav", 29)?;
        write_tags(&f.root.join("Outside/other.wav"), "Independent")?;
        let moved = f
            .submit(json!({
                "kind":"archive_music","directory":"Outside",
                "archive_music":{"mode":"full","tracks":{
                    "filename_template":"{artist} - {title}","include_album_tracks":true
                }}
            }))
            .await?;
        assert_eq!(moved.updated, 1);
        assert!(f.root.join(remove).is_file());
        flock(&lock, FlockOperation::Unlock)?;
        anyhow::Ok(())
    };
    let ((status, group), ()) = tokio::try_join!(request, observe)?;
    assert_eq!(status, StatusCode::OK, "{group}");
    assert_eq!(group["state"], "resolved");
    assert!(!f.root.join(remove).exists());
    assert!(f.root.join(keep).is_file());
    Ok(())
}

#[tokio::test]
async fn deletion_queues_behind_a_writer_and_rechecks_the_survivor_before_removal() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    const KEEP: &str = "Inbox/keep.wav";
    const REMOVE: &str = "Inbox/remove.wav";
    let f = Fixture::new().await?;
    f.wav(KEEP, 17)?;
    f.copy(KEEP, REMOVE)?;
    let job = f
        .submit(json!({"kind":"find_duplicates","directory":"Inbox"}))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[REMOVE]).await?;
    let delete_url = format!("{url}/delete");
    let confirmation = json!({"paths":[REMOVE], "token":preview.token});

    // Keep the writer in another folder. Only its destination overlaps the
    // duplicate group, and no filesystem lease on either copy is held yet.
    f.wav("Outside/stalled.wav", 29)?;
    let lock = File::open(f.root.join("Outside/stalled.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let (status, writer) = f
        .request(
            "POST",
            "/api/jobs",
            Some(json!({
                "kind":"archive_music","directory":"Outside",
                "archive_music":{"mode":"full","tracks":{"destination":"Inbox","directory_template":""}}
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    for cancel in [true, false] {
        let request = f.request("POST", &delete_url, Some(confirmation.clone()));
        let observe = async {
            let id = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (_, queue) = f.request("GET", "/api/queue", None).await?;
                    if let Some(operation) = queue
                        .as_array()
                        .context("queue")?
                        .iter()
                        .find(|node| node["deletion"] == true)
                    {
                        assert_eq!(operation["job_id"], job.id);
                        assert_eq!(operation["state"], "queued");
                        assert_eq!(operation["blockers"][0]["id"], writer["id"]);
                        break anyhow::Ok(
                            operation["id"].as_str().context("deletion id")?.to_owned(),
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            assert!(f.root.join(REMOVE).exists());
            if cancel {
                let response = f
                    .app
                    .clone()
                    .oneshot(Request::post(format!("/api/queue/{id}/cancel")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
            } else {
                f.wav(KEEP, 31)?;
                flock(&lock, FlockOperation::Unlock)?;
            }
            anyhow::Ok(())
        };
        let (result, ()) = tokio::try_join!(request, observe)?;
        let expected = if cancel {
            "duplicate_cancelled"
        } else {
            "duplicate_conflict"
        };
        assert_eq!(result, error(StatusCode::CONFLICT, expected));
    }
    assert!(f.root.join(REMOVE).exists());
    assert!(f.root.join(KEEP).exists());
    Ok(())
}

#[tokio::test]
async fn timestamp_only_keeper_lyrics_invalidate_the_recommended_deletion() -> Result<()> {
    let fixture = Fixture::new().await?;
    let keep = "Inbox/A.wav";
    let remove = "Inbox/B.wav";
    fixture.wav(keep, 17)?;
    fixture.copy(keep, remove)?;
    File::options()
        .write(true)
        .open(fixture.root.join(remove))?
        .set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
        )?;
    let kept_lyric = fixture.root.join("Inbox/A.lrc");
    let selected_lyric = fixture.root.join("Inbox/B.lrc");
    let original = b"[00:01.00]Hello";
    fs::write(&kept_lyric, original)?;
    fs::write(&selected_lyric, original)?;
    let job = fixture.submit(json!({"kind":"find_duplicates"})).await?;
    let group = fixture.only_group(&job).await?;
    assert_eq!(group.recommended, keep);
    assert!(group.files.iter().all(|file| file.scan_lyrics_bytes > 0));
    let url = group_url(&job, &group);
    let preview = fixture.preview(&url, &[remove]).await?;
    assert_eq!(preview.lyrics, ["Inbox/B.lrc"]);
    let endpoint = format!("{url}/delete");
    let request = json!({"paths":[remove],"token":preview.token});
    let modified = kept_lyric.metadata()?.modified()?;
    fs::write(&kept_lyric, b"[00:01.00]     ")?;
    File::options()
        .write(true)
        .open(&kept_lyric)?
        .set_times(FileTimes::new().set_modified(modified))?;
    assert_eq!(
        fixture.request("POST", &endpoint, Some(request)).await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert_eq!(
        fixture
            .request(
                "POST",
                &format!("{url}/preview"),
                Some(json!({"paths":[remove]}))
            )
            .await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert_eq!(fixture.only_group(&job).await?.state, DuplicateState::Open);
    assert_eq!(
        fs::read(fixture.root.join(remove))?,
        fs::read(fixture.root.join(keep))?
    );
    assert_eq!(fs::read(selected_lyric)?, original);
    Ok(())
}

#[tokio::test]
async fn rejects_delete_when_audio_is_replaced_after_preview() -> Result<()> {
    const A: &str = "Inbox/retained.wav";
    const B: &str = "Inbox/selected.wav";
    let f = Fixture::new().await?;
    f.wav(A, 17)?;
    f.copy(A, B)?;
    fs::write(f.root.join("Inbox/selected.lrc"), b"original lyrics")?;
    let job = f
        .submit(json!({"kind":"find_duplicates", "directory":"Inbox"}))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[B]).await?;
    assert_eq!(preview.audio, [B]);
    assert_eq!(preview.lyrics, ["Inbox/selected.lrc"]);
    assert!(preview.affected_links.is_empty());

    f.wav("Outside/replacement.wav", 29)?;
    let replacement = fs::read(f.root.join("Outside/replacement.wav"))?;
    fs::rename(f.root.join("Outside/replacement.wav"), f.root.join(B))?;
    assert_eq!(
        f.request(
            "POST",
            &format!("{url}/delete"),
            Some(json!({"paths":[B],"token":preview.token}))
        )
        .await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert_eq!(fs::read(f.root.join(B))?, replacement);
    assert_eq!(
        fs::read(f.root.join("Inbox/selected.lrc"))?,
        b"original lyrics"
    );
    assert!(f.root.join(A).is_file());
    Ok(())
}

#[tokio::test]
async fn concurrent_delete_removes_once_and_keeps_foreign_shared_lyrics() -> Result<()> {
    const A: &str = "Inbox/retained.wav";
    const B: &str = "Inbox/selected.wav";
    const C: &str = "Inbox/shared.wav";
    // A valid, 80-frame mono FLAC. It owns the shared LRC but is outside the
    // exact path selection of this scan.
    const OTHER_AUDIO: &[u8] = b"fLaC\x00\x00\x00\x22\x00\x50\x00\x50\x00\x00\x00\x00\x00\xb5\x01\xf4\x00\xf0\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x84\x00\x00\x0e\x06\x00\x00\x00ffmpeg\x00\x00\x00\x00\xff\xf8\x64\x08\x00\x4f\x09\x00\x00\x00\x7c\xa7";
    let f = Fixture::new().await?;
    f.wav(A, 17)?;
    f.copy(A, B)?;
    f.copy(A, C)?;
    let shared_audio = f.root.join("Inbox/shared.flac");
    fs::write(f.root.join("Inbox/selected.lrc"), b"private lyrics")?;
    fs::write(f.root.join("Inbox/shared.lrc"), b"shared lyrics")?;
    for suffix in ["en.SrT", "zh.aSS", "繁体.VtT"] {
        for stem in ["selected", "shared"] {
            fs::write(f.root.join(format!("Inbox/{stem}.{suffix}")), suffix)?;
        }
    }
    fs::write(f.root.join("Inbox/selected (Live).lrc"), b"Live")?;

    let job = f
        .submit(json!({
            "kind":"find_duplicates", "selection":f.select_files(&[A, B, C]).await?
        }))
        .await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let delete_url = format!("{url}/delete");
    let before_owner_arrived = f.preview(&url, &[C, B]).await?;
    let private = [
        "Inbox/selected.en.SrT",
        "Inbox/selected.lrc",
        "Inbox/selected.zh.aSS",
        "Inbox/selected.繁体.VtT",
    ];
    let shared = private.map(|path| path.replace("selected", "shared"));
    let mut expected = private.map(String::from).to_vec();
    expected.extend_from_slice(&shared);
    assert_eq!(before_owner_arrived.lyrics, expected);
    fs::write(&shared_audio, OTHER_AUDIO)?;
    assert!(lofty::read_from_path(&shared_audio).is_ok());
    assert_eq!(
        f.request(
            "POST",
            &delete_url,
            Some(json!({"paths":[C,B],"token":before_owner_arrived.token}))
        )
        .await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );

    let preview = f.preview(&url, &[C, B]).await?;
    let mut audio = preview.audio.clone();
    audio.sort_unstable();
    assert_eq!(audio, [B, C]);
    assert_eq!(preview.lyrics, private);
    assert!(preview.affected_links.is_empty());
    assert!(!preview.token.is_empty());

    // The token is bound to the exact previewed set of files.
    assert_eq!(
        f.request(
            "POST",
            &delete_url,
            Some(json!({"paths":[B],"token":preview.token}))
        )
        .await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert!(f.root.join(B).is_file());
    assert!(f.root.join(C).is_file());
    let payload = json!({"paths":[C,B],"token":preview.token});
    let (first, second) = tokio::join!(
        f.request("POST", &delete_url, Some(payload.clone())),
        f.request("POST", &delete_url, Some(payload.clone())),
    );
    let first = first?;
    let second = second?;
    assert_ne!(first.0, second.0, "{first:?}, {second:?}");
    let resolved = f.only_group(&job).await?;
    assert_eq!(resolved.state, DuplicateState::Resolved);
    let mut deleted = resolved.deleted.clone();
    deleted.sort_unstable();
    assert_eq!(deleted, [B, C]);
    for (status, body) in [first, second] {
        if status == StatusCode::OK {
            assert_eq!(serde_json::from_value::<DuplicateGroup>(body)?, resolved);
        } else {
            assert_eq!(
                (status, body),
                error(StatusCode::CONFLICT, "duplicate_conflict")
            );
        }
    }

    // A replacement at a formerly deleted path survives the replay.
    f.wav(B, 31)?;
    let replacement = fs::read(f.root.join(B))?;
    assert_eq!(
        f.request("POST", &delete_url, Some(payload)).await?,
        error(StatusCode::CONFLICT, "duplicate_conflict")
    );
    assert_eq!(f.only_group(&job).await?, resolved);
    assert_eq!(fs::read(f.root.join(B))?, replacement);
    assert!(f.root.join(A).is_file());
    assert!(!f.root.join(C).exists());
    for path in private {
        assert!(!f.root.join(path).exists(), "{path}");
    }
    for path in shared {
        assert!(f.root.join(&path).is_file(), "{path}");
    }
    assert_eq!(fs::read(f.root.join("Inbox/selected (Live).lrc"))?, b"Live");
    assert_eq!(fs::read(shared_audio)?, OTHER_AUDIO);
    assert_eq!(fs::read(f.root.join("Inbox/shared.lrc"))?, b"shared lyrics");
    Ok(())
}

#[tokio::test]
async fn previews_and_deletes_only_verified_audio_and_lyric_aliases_after_history_prune()
-> Result<()> {
    const ORIGINAL: &str = "Inbox/source.wav";
    const COPY: &str = "Outside/copy.wav";
    let f = Fixture::new().await?;
    f.wav(ORIGINAL, 17)?;
    write_tags(&f.root.join(ORIGINAL), "With alias")?;
    let grouped = f.submit(json!({
        "kind":"archive_music",
        "directory":"Inbox",
        "archive_music":{"albums":{"directory_template":"{album}", "lookup_release_date":false, "destination":"Grouped","release_mode":"link","additional_directory":"Links"}}
    })).await?;
    let (status, body) = f
        .request("GET", &format!("/api/jobs/{}/items", grouped.id), None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result: Vec<JobFile> = serde_json::from_value(body)?;
    let items: Vec<_> = result.into_iter().map(|file| file.result).collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].links.len(), 1, "{items:?}");
    let selected = items[0].actual_path.as_str();
    let alias = &items[0].links[0];
    let alias_path = f.root.join(alias);
    assert_eq!(alias_path.canonicalize()?, f.root.join(selected));
    f.copy(selected, COPY)?;

    let url = format!("sqlite://{}", f.temp.path().join("jobs.db").display());
    let store = Store::connect(&url).await?;
    let key = store.root_key(&grouped.id).await?.context("grouped root")?;
    let lyric = Path::new(selected).with_extension("zh.lrc");
    let lyric = lyric.to_str().context("UTF-8 lyric path")?;
    fs::write(f.root.join(lyric), b"[00:01.00]lyrics")?;
    const MANAGED_LYRIC: &str = "Links/managed.zh.lrc";
    const CHANGED: &str = "Links/changed.wav";
    const USER: &str = "Links/user.wav";
    const KEEPER: &str = "Links/keeper.wav";
    managed_link::register(&f.root, &store, &key, MANAGED_LYRIC, lyric).await?;
    managed_link::register(&f.root, &store, &key, CHANGED, selected).await?;
    managed_link::register(&f.root, &store, &key, KEEPER, COPY).await?;
    fs::remove_file(f.root.join(CHANGED))?;
    symlink("../Outside/copy.wav", f.root.join(CHANGED))?;
    let user_target = format!("../{selected}");
    symlink(&user_target, f.root.join(USER))?;

    let mut db = SqliteConnection::connect(&url).await?;
    sqlx::query("UPDATE jobs SET ended_at = 0 WHERE id = $1")
        .bind(&grouped.id)
        .execute(&mut db)
        .await?;
    f.service.spawn_history_cleanup(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.snapshot(&grouped.id).await?.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    assert!(store.managed_link(&key, alias).await?.is_some());

    let job = f.submit(json!({"kind":"find_duplicates"})).await?;
    let group = f.only_group(&job).await?;
    assert_eq!(group.files.len(), 2);
    assert!(group.files.iter().all(|file| file.path != *alias));
    let url = group_url(&job, &group);
    let preview = f.preview(&url, &[selected]).await?;
    assert_eq!(preview.audio, [selected]);
    assert_eq!(preview.lyrics, [lyric]);
    let mut planned = vec![alias.as_str(), MANAGED_LYRIC];
    planned.sort_unstable();
    assert_eq!(preview.affected_links, planned);
    let (status, body) = f
        .request(
            "POST",
            &format!("{url}/delete"),
            Some(json!({
                "paths":[selected],
                "token":preview.token
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resolved: DuplicateGroup = serde_json::from_value(body)?;
    assert_eq!(resolved.state, DuplicateState::Resolved);
    assert_eq!(resolved.deleted, [selected]);
    assert!(!f.root.join(selected).exists());
    assert!(f.root.join(COPY).is_file());
    assert!(!f.root.join(lyric).exists());
    for removed in [alias.as_str(), MANAGED_LYRIC] {
        assert_eq!(
            f.root.join(removed).symlink_metadata().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(store.managed_link(&key, removed).await?.is_none());
    }
    assert_eq!(fs::read_link(f.root.join(USER))?, Path::new(&user_target));
    assert_eq!(
        fs::read_link(f.root.join(CHANGED))?,
        Path::new("../Outside/copy.wav")
    );
    assert!(store.managed_link(&key, CHANGED).await?.is_none());
    assert_eq!(f.root.join(KEEPER).canonicalize()?, f.root.join(COPY));
    Ok(())
}

#[tokio::test]
async fn queued_confirmation_reserves_verified_alias_and_rechecks_a_manual_retarget() -> Result<()>
{
    use rustix::fs::{FlockOperation, flock};

    const KEEP: &str = "Inbox/keep.wav";
    const REMOVE: &str = "Inbox/remove.wav";
    const ALIAS: &str = "Links/managed.wav";
    let f = Fixture::new().await?;
    f.wav(KEEP, 17)?;
    f.copy(KEEP, REMOVE)?;
    let job = f.submit(json!({"kind":"find_duplicates"})).await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let db_url = format!("sqlite://{}", f.temp.path().join("jobs.db").display());
    let store = Store::connect(&db_url).await?;
    let key = store.root_key(&job.id).await?.context("duplicate root")?;
    managed_link::register(&f.root, &store, &key, ALIAS, REMOVE).await?;
    let preview = f.preview(&url, &[REMOVE]).await?;
    assert_eq!(preview.affected_links, [ALIAS]);

    let lock = File::open(f.root.join(REMOVE))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let endpoint = format!("{url}/delete");
    let request = f.request(
        "POST",
        &endpoint,
        Some(json!({"paths":[REMOVE], "token":preview.token})),
    );
    let retarget = async {
        let mut db = SqliteConnection::connect(&db_url).await?;
        let paths: Vec<String> = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let row: Option<String> =
                    sqlx::query_scalar("SELECT paths FROM duplicate_queue WHERE job_id = $1")
                        .bind(&job.id)
                        .fetch_optional(&mut db)
                        .await?;
                if let Some(paths) = row {
                    return anyhow::Ok(serde_json::from_str(&paths)?);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(paths, [KEEP, REMOVE, ALIAS]);
        fs::remove_file(f.root.join(ALIAS))?;
        symlink("../Inbox/keep.wav", f.root.join(ALIAS))?;
        flock(&lock, FlockOperation::Unlock)?;
        anyhow::Ok(())
    };
    let (outcome, ()) = tokio::try_join!(request, retarget)?;
    assert_eq!(outcome, error(StatusCode::CONFLICT, "duplicate_conflict"));
    assert!(f.root.join(REMOVE).is_file());
    let fresh = f.preview(&url, &[REMOVE]).await?;
    assert!(fresh.affected_links.is_empty());
    let (status, body) = f
        .request(
            "POST",
            &endpoint,
            Some(json!({"paths":[REMOVE], "token":fresh.token})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "resolved");
    assert_eq!(f.root.join(ALIAS).canonicalize()?, f.root.join(KEEP));
    assert!(store.managed_link(&key, ALIAS).await?.is_none());
    Ok(())
}
