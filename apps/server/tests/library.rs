use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use futures_util::StreamExt;
use lofty::{
    config::WriteOptions,
    tag::{Accessor, Tag, TagExt, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{
            FileAvailability, FileRecord, FileScanResult, InventoryChange, InventoryObservation,
            JobFile, ObservationChange, Publish,
        },
        jobs::{ItemStatus, Job, JobKind, JobStatus},
    },
    http::router,
    infrastructure::{audio, filesystem::FileIdentity, providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Library {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    store: Store,
}

impl Library {
    async fn new() -> Result<Self> {
        Self::with_file_busy_timeout(Duration::from_secs(30 * 60)).await
    }

    async fn with_file_busy_timeout(timeout: Duration) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("music");
        fs::create_dir(&root)?;
        let store = Store::connect("sqlite::memory:").await?;
        let app = router(
            Application::start_with_file_busy_timeout(
                root.clone(),
                store.clone(),
                Providers::new()?,
                timeout,
            ),
            root.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
            store,
        })
    }

    fn wav(&self, path: &str, title: Option<&str>) -> Result<()> {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().context("missing fixture parent")?)?;
        write_wav(&path)?;
        if let Some(title) = title {
            let mut tag = Tag::new(TagType::Id3v2);
            tag.set_title(title.into());
            tag.set_artist("Fixture Artist".into());
            tag.set_album("Live".into());
            tag.set_track(3);
            tag.save_to_path(&path, WriteOptions::default())?;
        }
        Ok(())
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn get(&self, path: &str) -> Result<(StatusCode, Value)> {
        self.send(Method::GET, path, None).await
    }

    async fn scan_file(&self, path: &str) -> Result<FileScanResult> {
        let (status, result) = self
            .send(
                Method::POST,
                "/api/library/scan-file",
                Some(json!({"path": path})),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        Ok(serde_json::from_value(result)?)
    }

    async fn start_read_job(&self, kind: &str, directory: &str) -> Result<String> {
        let (status, job) = self
            .send(
                Method::POST,
                "/api/jobs",
                Some(json!({"kind": kind, "directory": directory})),
            )
            .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        Ok(job["id"].as_str().context("missing job ID")?.to_owned())
    }

    async fn wait_for_status(&self, id: &str, target: &str, timeout: Duration) -> Result<()> {
        tokio::time::timeout(timeout, async {
            loop {
                let (status, snapshot) = self.get(&format!("/api/jobs/{id}")).await?;
                assert_eq!(status, StatusCode::OK, "{snapshot}");
                match snapshot["state"].as_str() {
                    Some("finished") if snapshot["result"] == target => {
                        return Ok::<_, anyhow::Error>(());
                    }
                    Some(state) if state == target => return Ok(()),
                    Some("queued" | "running" | "waiting" | "recovering") => {
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    _ => anyhow::bail!("job did not reach {target}: {snapshot}"),
                }
            }
        })
        .await
        .with_context(|| format!("timed out waiting for job to reach {target}"))?
    }

    async fn scan(&self, directory: &str) -> Result<String> {
        self.scan_with_status(directory, "succeeded").await
    }

    async fn scan_with_status(&self, directory: &str, status: &str) -> Result<String> {
        let id = self.start_read_job("scan", directory).await?;
        self.wait_for_status(&id, status, Duration::from_secs(90))
            .await?;
        Ok(id)
    }

    async fn stats(&self, id: &str) -> Result<Value> {
        let (status, result) = self.get(&format!("/api/jobs/{id}/stats")).await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        Ok(result)
    }

    async fn wait_for_locked_read(&self, id: &str, path: &str, ready: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let stats = self.stats(id).await?;
                let rows = self.items(id, "include_unchanged=true").await?;
                if stats["file_waiting"]["paths"] == json!([path])
                    && rows.iter().any(|row| row.result.path == ready)
                {
                    assert_eq!(stats["file_waiting"]["count"], 1);
                    assert!(!rows.iter().any(|row| row.result.path == path));
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("expected a parked read while a later sibling finished")?
    }

    async fn records(&self, query: &str) -> Result<Vec<FileRecord>> {
        let (status, files) = self.get(&format!("/api/library/files?{query}")).await?;
        assert_eq!(status, StatusCode::OK, "{files}");
        Ok(serde_json::from_value(files)?)
    }

    async fn items(&self, job: &str, query: &str) -> Result<Vec<JobFile>> {
        let (status, items) = self.get(&format!("/api/jobs/{job}/items?{query}")).await?;
        assert_eq!(status, StatusCode::OK, "{items}");
        Ok(serde_json::from_value(items)?)
    }
}

fn write_wav(path: &Path) -> Result<()> {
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
    fs::write(path, wave)?;
    Ok(())
}

#[tokio::test]
async fn scans_one_file_synchronously_without_creating_a_job() -> Result<()> {
    let library = Library::new().await?;
    let original_path = "Inbox/Song.wav";
    let moved_path = "Shelf/Song.wav";
    library.wav(original_path, Some("Original"))?;
    library.wav("Inbox/Unrelated.wav", Some("Unscanned"))?;

    let first = library.scan_file(original_path).await?;
    assert_eq!(first.change, InventoryChange::Discovered);
    let original = first.file.context("file was not added")?;
    assert_eq!(
        library.records("").await?.as_slice(),
        std::slice::from_ref(&original)
    );

    library.wav(original_path, Some("Edited in place"))?;
    let second = library.scan_file(original_path).await?;
    assert_eq!(second.change, InventoryChange::Updated);
    let edited = second.file.context("file was not updated")?;
    assert_eq!(edited.id, original.id);
    assert_eq!(
        edited.media.unwrap().title.as_deref(),
        Some("Edited in place")
    );

    fs::create_dir(library.root.join("Shelf"))?;
    fs::rename(
        library.root.join(original_path),
        library.root.join(moved_path),
    )?;
    let moved = library.scan_file(moved_path).await?;
    assert_eq!(moved.change, InventoryChange::Moved);
    assert_eq!(moved.file.context("move wasn't published")?.id, original.id);

    fs::rename(
        library.root.join(moved_path),
        library._temp.path().join("original.wav"),
    )?;
    library.wav(moved_path, Some("Replacement"))?;
    let replaced = library.scan_file(moved_path).await?;
    assert_eq!(replaced.change, InventoryChange::Replaced);
    assert_eq!(
        replaced.replaced_file_id.as_deref(),
        Some(original.id.as_str())
    );
    let current = replaced.file.context("replacement wasn't added")?;
    assert_ne!(current.id, original.id);
    assert_eq!(
        library.records("").await?.as_slice(),
        std::slice::from_ref(&current)
    );

    fs::remove_file(library.root.join(moved_path))?;
    let removed = library.scan_file(moved_path).await?;
    assert_eq!(removed.change, InventoryChange::Removed);
    assert!(removed.file.is_none());
    assert!(library.records("").await?.is_empty());
    let (status, history) = library
        .send(
            Method::POST,
            "/api/library/records",
            Some(json!({"ids": [&original.id, &current.id]})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let history: Vec<FileRecord> = serde_json::from_value(history)?;
    let availability: HashMap<_, _> = history
        .into_iter()
        .map(|record| (record.id, record.availability))
        .collect();
    assert_eq!(availability[&original.id], FileAvailability::Replaced);
    assert_eq!(availability[&current.id], FileAvailability::Removed);
    assert_eq!(library.get("/api/jobs").await?, (StatusCode::OK, json!([])));
    Ok(())
}

#[tokio::test]
async fn batch_scan_reuses_verified_media_and_single_file_scan_forces_a_read() -> Result<()> {
    let library = Library::new().await?;
    let path = "Song.wav";
    library.wav(path, Some("Title on disk"))?;
    let initial = library.scan("").await?;
    let root = library
        .store
        .root_key(&initial)
        .await?
        .context("missing scan root")?;
    let file = library
        .store
        .inventory_path(&root, path)
        .await?
        .context("missing scanned file")?;

    // A recognizable cached title with genuine disk evidence makes re-parsing
    // observable without a test hook in the audio reader.
    let mut media = audio::read(&library.root, path)?;
    assert!(media.cache.is_some());
    media.title = Some("Title from cache".into());
    let receipt = library
        .store
        .observe_file(
            &root,
            &InventoryObservation {
                path: path.into(),
                expected: Some(file.clone()),
                change: ObservationChange::Read {
                    identity: file.identity,
                    version: file.version,
                    media,
                },
            },
        )
        .await?;
    assert!(matches!(
        receipt,
        Publish::Applied {
            change: InventoryChange::Updated,
            ..
        }
    ));
    let cached = library
        .records("")
        .await?
        .pop()
        .context("missing cached row")?;

    let batch = library.scan("").await?;
    assert_eq!(
        library.records("").await?.as_slice(),
        std::slice::from_ref(&cached)
    );
    let rows = library.items(&batch, "include_unchanged=true").await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.observation, Some(InventoryChange::Unchanged));

    let refreshed = library.scan_file(path).await?;
    assert_eq!(refreshed.change, InventoryChange::Updated);
    let refreshed = refreshed.file.context("missing refreshed row")?;
    assert_eq!(refreshed.id, cached.id);
    assert_eq!(
        refreshed.media.unwrap().title.as_deref(),
        Some("Title on disk")
    );
    Ok(())
}

#[tokio::test]
async fn batch_scan_rereads_external_audio_and_lyrics_changes() -> Result<()> {
    let library = Library::new().await?;
    let path = "Song.wav";
    library.wav(path, Some("Disk A"))?;
    library.scan("").await?;
    let original = library
        .records("")
        .await?
        .pop()
        .context("missing original row")?;

    // Modify ID3 in place without changing the fields in FileIdentity.
    let disk = library.root.join(path);
    let bytes = fs::read(&disk)?;
    let title_offset = bytes
        .windows(b"Disk A".len())
        .position(|bytes| bytes == b"Disk A")
        .context("missing fixture title bytes")?;
    let file = fs::OpenOptions::new().write(true).open(&disk)?;
    let identity = FileIdentity::from_file(&file)?;
    let before = file.metadata()?;
    tokio::time::sleep(Duration::from_millis(10)).await;
    file.write_all_at(b"Disk B", title_offset as u64)?;
    file.set_times(fs::FileTimes::new().set_modified(before.modified()?))?;
    let after = file.metadata()?;
    assert_eq!(FileIdentity::from_file(&file)?, identity);
    assert_ne!(
        (before.ctime(), before.ctime_nsec()),
        (after.ctime(), after.ctime_nsec())
    );
    drop(file);

    let edited = library.scan("").await?;
    let rows = library.items(&edited, "observation=updated").await?;
    assert_eq!(rows.len(), 1);
    let current = rows[0].current.as_ref().context("missing edited row")?;
    assert_eq!(current.id, original.id);
    assert_eq!(
        current.media.as_ref().unwrap().title.as_deref(),
        Some("Disk B")
    );

    let lyrics = b"[00:00.10]External lyrics\n";
    fs::write(library.root.join("Song.lrc"), lyrics)?;
    let edited = library.scan("").await?;
    let rows = library.items(&edited, "observation=updated").await?;
    assert_eq!(rows.len(), 1);
    let current = rows[0]
        .current
        .as_ref()
        .context("missing row after lyric edit")?;
    assert_eq!(current.id, original.id);
    assert_eq!(
        current.media.as_ref().unwrap().lyrics_bytes,
        Some(lyrics.len() as u64)
    );
    Ok(())
}

#[tokio::test]
async fn single_file_scan_checks_paths_and_preserves_busy_and_unreadable_records() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let library = Library::new().await?;
    let path = "Song.wav";
    library.wav(path, Some("Last good title"))?;
    let original = library
        .scan_file(path)
        .await?
        .file
        .context("file was not added")?;
    symlink(path, library.root.join("Link.wav"))?;
    for (path, expected) in [
        ("/Song.wav", StatusCode::BAD_REQUEST),
        ("../Outside.wav", StatusCode::BAD_REQUEST),
        ("Folder/../Song.wav", StatusCode::BAD_REQUEST),
        ("Notes.txt", StatusCode::BAD_REQUEST),
        ("Link.wav", StatusCode::NOT_FOUND),
        ("Unknown.wav", StatusCode::NOT_FOUND),
    ] {
        let (status, response) = library
            .send(
                Method::POST,
                "/api/library/scan-file",
                Some(json!({"path": path})),
            )
            .await?;
        assert_eq!(status, expected, "{path}: {response}");
    }

    let disk = library.root.join(path);
    let lock = fs::File::open(&disk)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let busy = library
        .send(
            Method::POST,
            "/api/library/scan-file",
            Some(json!({"path": path})),
        )
        .await;
    flock(&lock, FlockOperation::Unlock)?;
    assert_eq!(busy?, (StatusCode::CONFLICT, json!({"code": "file_busy"})));
    assert_eq!(
        library.records("").await?.as_slice(),
        std::slice::from_ref(&original)
    );

    fs::write(disk, "unreadable WAV")?;
    let result = library.scan_file(path).await?;
    assert_eq!(result.change, InventoryChange::Unreadable);
    let unreadable = result.file.context("last good record wasn't preserved")?;
    assert_eq!(unreadable.id, original.id);
    assert_eq!(unreadable.availability, FileAvailability::Unreadable);
    assert_eq!(unreadable.media, original.media);
    let (status, jobs) = library.get("/api/jobs").await?;
    assert_eq!(status, StatusCode::OK);
    let jobs: Vec<Job> = serde_json::from_value(jobs)?;
    assert!(jobs.is_empty());
    Ok(())
}

#[tokio::test]
async fn overlapping_read_jobs_park_a_locked_file_and_process_a_later_sibling() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let library = Library::with_file_busy_timeout(Duration::ZERO).await?;
    let locked = "A-locked.wav";
    let ready = "Z-ready.wav";
    library.wav(locked, Some("Same recording"))?;
    fs::copy(library.root.join(locked), library.root.join(ready))?;
    let lock = fs::File::open(library.root.join(locked))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let scan = library.start_read_job("scan", "").await?;
    let duplicates = library.start_read_job("find_duplicates", "").await?;
    tokio::try_join!(
        library.wait_for_locked_read(&scan, locked, ready),
        library.wait_for_locked_read(&duplicates, locked, ready),
    )?;
    // With 0 configured, polling must still find the file parked after
    // several attempts, without publishing any skip.
    tokio::time::sleep(Duration::from_millis(550)).await;
    for id in [&scan, &duplicates] {
        assert_eq!(library.stats(id).await?["file_waiting"]["count"], 1);
        assert_eq!(library.items(id, "include_unchanged=true").await?.len(), 1);
    }
    flock(&lock, FlockOperation::Unlock)?;
    for id in [&scan, &duplicates] {
        library
            .wait_for_status(id, "succeeded", Duration::from_secs(5))
            .await?;
        let rows = library.items(id, "include_unchanged=true").await?;
        assert_eq!(
            rows.iter()
                .map(|row| row.result.path.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from([locked, ready])
        );
        assert!(
            rows.iter().all(|row| {
                matches!(
                    row.result.status,
                    ItemStatus::Updated | ItemStatus::Unchanged
                )
            }),
            "{rows:?}"
        );
        let stats = library.stats(id).await?;
        assert_eq!(stats["file_waiting"]["count"], 0);
        assert!(stats["stages"]["file_wait_ms"].as_i64().unwrap_or(0) >= 500);
    }
    let (code, groups) = library
        .get(&format!("/api/jobs/{duplicates}/duplicates"))
        .await?;
    assert_eq!(code, StatusCode::OK, "{groups}");
    let groups = groups.as_array().context("expected duplicate groups")?;
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0]["files"]
            .as_array()
            .context("expected duplicate files")?
            .len(),
        2
    );
    assert_eq!(library.records("").await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn both_read_jobs_skip_continuously_locked_files_on_timeout_and_can_retry() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let library = Library::with_file_busy_timeout(Duration::from_millis(500)).await?;
    let locked = "A-locked.wav";
    library.wav(locked, Some("Retained title"))?;
    let original = library
        .scan_file(locked)
        .await?
        .file
        .context("file missing")?;
    let lock = fs::File::open(library.root.join(locked))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let scan = library.start_read_job("scan", "").await?;
    let duplicates = library.start_read_job("find_duplicates", "").await?;
    for id in [&scan, &duplicates] {
        library
            .wait_for_status(id, "succeeded", Duration::from_secs(5))
            .await?;
        let rows = library.items(id, "reason=file_busy_timeout").await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result.path, locked);
        assert_eq!(rows[0].result.status, ItemStatus::Skipped);
        assert_eq!(rows[0].file_id.as_deref(), Some(original.id.as_str()));
        let stats = library.stats(id).await?;
        assert_eq!(stats["file_waiting"]["count"], 0);
        assert!(stats["stages"]["file_wait_ms"].as_i64().unwrap_or(0) >= 450);
    }
    assert_eq!(library.records("").await?, [original]);
    flock(&lock, FlockOperation::Unlock)?;
    let retry = library.scan("").await?;
    assert_eq!(
        library.items(&retry, "include_unchanged=true").await?[0]
            .result
            .status,
        ItemStatus::Unchanged
    );
    Ok(())
}

#[tokio::test]
async fn both_read_jobs_cancel_while_waiting_without_publishing_a_skip() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let library = Library::with_file_busy_timeout(Duration::ZERO).await?;
    let locked = "A-locked.wav";
    let ready = "Z-ready.wav";
    library.wav(locked, None)?;
    library.wav(ready, None)?;
    let lock = fs::File::open(library.root.join(locked))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let scan = library.start_read_job("scan", "").await?;
    let duplicates = library.start_read_job("find_duplicates", "").await?;
    tokio::try_join!(
        library.wait_for_locked_read(&scan, locked, ready),
        library.wait_for_locked_read(&duplicates, locked, ready),
    )?;
    for id in [&scan, &duplicates] {
        let (status, preview) = library
            .get(&format!("/api/jobs/{id}/cancel-preview"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{preview}");
        let (code, response) = library
            .send(
                Method::POST,
                &format!("/api/jobs/{id}/cancel"),
                Some(json!({"scope":"run", "confirmation":preview})),
            )
            .await?;
        assert!(code.is_success(), "{code}: {response}");
        library
            .wait_for_status(id, "cancelled", Duration::from_secs(5))
            .await?;
        assert_eq!(library.stats(id).await?["file_waiting"]["count"], 0);
        assert_eq!(library.items(id, "include_unchanged=true").await?.len(), 1);
    }
    flock(&lock, FlockOperation::Unlock)?;
    Ok(())
}

#[tokio::test]
async fn single_file_scan_follows_a_move_when_the_source_path_is_reused() -> Result<()> {
    let library = Library::new().await?;
    library.wav("A.wav", Some("Original"))?;
    let original = library
        .scan_file("A.wav")
        .await?
        .file
        .context("missing original")?;

    fs::rename(library.root.join("A.wav"), library.root.join("B.wav"))?;
    library.wav("A.wav", Some("New track"))?;

    let moved = library.scan_file("B.wav").await?;
    assert_eq!(moved.change, InventoryChange::Moved);
    let moved = moved.file.context("missing moved file")?;
    assert_eq!(moved.id, original.id);
    assert_eq!(moved.path, "B.wav");
    assert_eq!(library.records("").await?, [moved]);

    let added = library.scan_file("A.wav").await?;
    assert_eq!(added.change, InventoryChange::Discovered);
    assert_ne!(added.file.context("missing new track")?.id, original.id);
    assert_eq!(library.get("/api/jobs").await?, (StatusCode::OK, json!([])));
    Ok(())
}

async fn missing_artist_request(library: &Library) -> Result<Value> {
    let (status, counts) = library
        .get("/api/library/missing-counts?missing=artist")
        .await?;
    assert_eq!(status, StatusCode::OK, "{counts}");
    let (status, selection) = library
        .send(
            Method::POST,
            "/api/library/selection",
            Some(json!({"missing":"artist"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{selection}");
    Ok(json!({
        "kind":"archive_music",
        "archive_music":{"mode":"full","tracks":{"filename_template":"{artist} - {title}"}},
        "selection":{"mode":"files","ids":selection["ids"],"max_revision":counts["max_revision"]}
    }))
}

#[tokio::test]
async fn missing_selection_rejects_a_moved_member_without_saving_preferences() -> Result<()> {
    let library = Library::new().await?;
    assert_eq!(
        library.get("/api/library/missing-counts").await?.1["max_revision"],
        0
    );
    for path in ["one.wav", "two.wav"] {
        library.wav(path, None)?;
        library.scan_file(path).await?;
    }
    let mut request = missing_artist_request(&library).await?;
    request["remember_configuration"] = true.into();
    let selection = &request["selection"];
    assert_eq!(selection["ids"].as_array().unwrap().len(), 2);
    let jobs = library.get("/api/jobs").await?;
    let preferences = json!({"kind":"archive_music"});
    let before = library
        .send(
            Method::POST,
            "/api/jobs/preferences",
            Some(preferences.clone()),
        )
        .await?;
    assert_eq!(before.0, StatusCode::OK);
    fs::rename(library.root.join("two.wav"), library.root.join("moved.wav"))?;
    let moved = library
        .scan_file("moved.wav")
        .await?
        .file
        .context("missing moved file")?;
    assert!(
        selection["ids"]
            .as_array()
            .unwrap()
            .contains(&json!(moved.id))
    );
    assert_eq!(
        library
            .send(Method::POST, "/api/jobs", Some(request.clone()))
            .await?,
        (StatusCode::CONFLICT, json!({"code":"selection_changed"}))
    );
    assert_eq!(library.get("/api/jobs").await?, jobs);
    assert_eq!(
        library
            .send(Method::POST, "/api/jobs/preferences", Some(preferences))
            .await?,
        before
    );

    Ok(())
}

#[tokio::test]
async fn missing_selection_rejects_unreadable_files_only_with_a_revision_limit() -> Result<()> {
    let library = Library::new().await?;
    library.wav("one.wav", None)?;
    library.scan_file("one.wav").await?;
    let mut request = missing_artist_request(&library).await?;
    fs::write(library.root.join("one.wav"), "unreadable WAV")?;
    let result = library.scan_file("one.wav").await?;
    assert_eq!(result.change, InventoryChange::Unreadable);
    let (_, counts) = library.get("/api/library/missing-counts").await?;
    request["selection"]["max_revision"] = counts["max_revision"].clone();
    assert_eq!(
        library
            .send(Method::POST, "/api/jobs", Some(request.clone()))
            .await?,
        (StatusCode::CONFLICT, json!({"code":"selection_changed"}))
    );
    request["selection"]
        .as_object_mut()
        .unwrap()
        .remove("max_revision");
    let (status, job) = library
        .send(Method::POST, "/api/jobs", Some(request))
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    Ok(())
}

#[tokio::test]
async fn missing_selection_accepts_unchanged_files_even_after_unrelated_edits() -> Result<()> {
    for edit_other in [false, true] {
        let library = Library::new().await?;
        library.wav("one.wav", None)?;
        library.scan_file("one.wav").await?;
        library.wav("other.wav", Some("Other"))?;
        library.scan_file("other.wav").await?;
        let request = missing_artist_request(&library).await?;
        assert_eq!(request["selection"]["ids"].as_array().unwrap().len(), 1);
        if edit_other {
            fs::rename(
                library.root.join("other.wav"),
                library.root.join("renamed.wav"),
            )?;
            let other = library
                .scan_file("renamed.wav")
                .await?
                .file
                .context("missing other file")?;
            assert!(other.revision > request["selection"]["max_revision"].as_i64().unwrap());
        }
        let (status, job) = library
            .send(Method::POST, "/api/jobs", Some(request))
            .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    }
    Ok(())
}

#[tokio::test]
async fn missing_counts_and_selection_use_current_inventory() -> Result<()> {
    let library = Library::new().await?;
    library.wav("A/one.wav", None)?;
    library.wav("A/two.wav", Some("Second"))?;
    library.wav("A+/three.wav", None)?;
    fs::write(library.root.join("A/two.lrc"), b"[00:00.10]Fixture\n")?;
    let scan = library.scan("").await?;
    let files = library.records("directory=A").await?;
    assert_eq!(files.len(), 2);
    for tag in ["title", "artist", "album", "lyrics"] {
        let query = format!("directory=A&missing={tag}");
        assert_eq!(library.records(&query).await?, files[..1]);
        let items = library.items(&scan, &query).await?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].file_id.as_ref(), Some(&files[0].id));
    }
    assert_eq!(library.records("directory=A&missing=artwork").await?, files);
    let (status, counts) = library
        .get("/api/library/missing-counts?directory=A&missing=title&limit=0&offset=9")
        .await?;
    assert_eq!(status, StatusCode::OK, "{counts}");
    assert_eq!(
        counts,
        json!({
            "max_revision": files[0].revision.max(files[1].revision),
            "total":2,"title":1,"artist":1,"album":1,"artwork":2,"lyrics":1
        })
    );
    let (status, counts) = library.get("/api/library/missing-counts?directory=A&q=second&artist=fixture%20artist&album=live&track=3").await?;
    assert_eq!(status, StatusCode::OK, "{counts}");
    assert_eq!(
        counts,
        json!({
            "max_revision": files[1].revision,
            "total":1,"title":0,"artist":0,"album":0,"artwork":1,"lyrics":0
        })
    );
    for path in [
        "/api/library/selection".to_owned(),
        format!("/api/jobs/{scan}/selection"),
    ] {
        let (status, selection) = library
            .send(
                Method::POST,
                &path,
                Some(json!({"directory":"A","missing":"lyrics"})),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{selection}");
        assert_eq!(selection["ids"], json!([files[0].id]));
    }
    for endpoint in ["files", "missing-counts"] {
        assert_eq!(
            library
                .get(&format!("/api/library/{endpoint}?missing=invalid"))
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    Ok(())
}

#[tokio::test]
async fn browses_verified_current_files_and_captures_filtered_ids() -> Result<()> {
    let library = Library::new().await?;
    for (path, title) in [
        ("Intake/A/Beta.WAV", "Beta"),
        ("Intake/A/Disc/Encore.wav", "Encore"),
        ("Intake/A+.wav", "Plus"),
        ("Intake/Z.wav", "Z"),
        ("Outside.wav", "Outside"),
    ] {
        library.wav(path, Some(title))?;
    }
    symlink("../Outside.wav", library.root.join("Intake/escape.wav"))?;
    symlink("..", library.root.join("Intake/loop"))?;
    assert!(library.records("").await?.is_empty());

    let events = library
        .app
        .clone()
        .oneshot(Request::get("/api/library/events").body(Body::empty())?)
        .await?;
    assert_eq!(events.status(), StatusCode::OK);
    let mut body = events.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await?
        .context("missing initial inventory SSE")??;
    assert!(std::str::from_utf8(&first)?.contains("event: library"));
    assert!(std::str::from_utf8(&first)?.contains("\"revision\":0"));

    let scan = library.scan("Intake").await?;
    let next = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await?
        .context("missing inventory SSE after publication")??;
    let next = std::str::from_utf8(&next)?;
    assert!(
        next.contains("event: library") && !next.contains("\"revision\":0"),
        "{next}"
    );

    let all = library.records("directory=Intake").await?;
    assert_eq!(
        all.iter()
            .map(|record| record.path.as_str())
            .collect::<Vec<_>>(),
        [
            "Intake/A+.wav",
            "Intake/A/Beta.WAV",
            "Intake/A/Disc/Encore.wav",
            "Intake/Z.wav"
        ]
    );
    assert_eq!(
        library.records("directory=Intake&offset=1&limit=2").await?,
        all[1..3]
    );
    let query = "directory=Intake&q=a%2Fdisc&album=LIVE&artist=fixture%20artist&track=3";
    assert_eq!(library.records(query).await?, all[2..3]);
    assert!(
        library
            .records(&format!("{query}&disc=2"))
            .await?
            .is_empty()
    );
    let (status, selection) = library.send(
        Method::POST,
        "/api/library/selection",
        Some(json!({"directory":"Intake","q":"a/Disc","album":"LIVE","artist":"fixture artist","track":3})),
    ).await?;
    assert_eq!(status, StatusCode::OK, "{selection}");
    assert_eq!(selection["ids"], json!([all[2].id]));

    fs::remove_file(library.root.join("Intake/A/Beta.WAV"))?;
    assert_eq!(library.records("directory=Intake").await?, all);
    let found = library.items(&scan, "observation=discovered").await?;
    assert_eq!(found.len(), 4);

    for (query, code) in [
        ("directory=%2E%2E", "invalid_query"),
        ("directory=Intake%2F%2E%2E", "invalid_query"),
        ("limit=501", "invalid_page_size"),
        ("limit=0", "invalid_page_size"),
    ] {
        let (status, error) = library.get(&format!("/api/library/files?{query}")).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error, json!({"code":code}));
    }
    Ok(())
}

#[tokio::test]
async fn scan_distinguishes_move_replacement_alias_unreadable_and_missing() -> Result<()> {
    let library = Library::new().await?;
    for path in [
        "A/old.wav",
        "Hard/a.wav",
        "Replace.wav",
        "Read.wav",
        "Blocked/stays.wav",
        "Gone/nested/lost.wav",
    ] {
        library.wav(path, Some("Original"))?;
    }
    fs::hard_link(
        library.root.join("Hard/a.wav"),
        library.root.join("Hard/b.wav"),
    )?;
    let first = library.scan("").await?;
    let before = library
        .records("")
        .await?
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect::<HashMap<_, _>>();
    assert_eq!(before.len(), 7);
    assert_ne!(before["Hard/a.wav"].id, before["Hard/b.wav"].id);

    fs::rename(library.root.join("A"), library.root.join("Z"))?;
    library.wav("incoming.wav", Some("New occupant"))?;
    fs::rename(
        library.root.join("incoming.wav"),
        library.root.join("Replace.wav"),
    )?;
    fs::hard_link(
        library.root.join("Hard/b.wav"),
        library.root.join("Hard/c.wav"),
    )?;
    fs::remove_file(library.root.join("Hard/a.wav"))?;
    fs::remove_dir_all(library.root.join("Gone"))?;
    let outside = tempfile::tempdir()?;
    fs::rename(library.root.join("Blocked"), outside.path().join("Moved"))?;
    symlink(outside.path().join("Moved"), library.root.join("Blocked"))?;
    let inode = fs::metadata(library.root.join("Read.wav"))?.ino();
    fs::write(library.root.join("Read.wav"), b"unparseable audio")?;
    assert_eq!(fs::metadata(library.root.join("Read.wav"))?.ino(), inode);

    let scan = library.scan_with_status("", "partially_failed").await?;
    let after = library
        .records("")
        .await?
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect::<HashMap<_, _>>();
    assert_eq!(after.len(), 6);
    assert_eq!(after["Z/old.wav"].id, before["A/old.wav"].id);
    assert_ne!(after["Replace.wav"].id, before["Replace.wav"].id);
    assert_eq!(after["Hard/b.wav"].id, before["Hard/b.wav"].id);
    assert_ne!(after["Hard/c.wav"].id, before["Hard/a.wav"].id);
    assert_ne!(after["Hard/c.wav"].id, before["Hard/b.wav"].id);
    assert_eq!(after["Blocked/stays.wav"], before["Blocked/stays.wav"]);
    assert_eq!(after["Read.wav"].id, before["Read.wav"].id);
    assert_eq!(after["Read.wav"].media, before["Read.wav"].media);
    assert_eq!(after["Read.wav"].availability, FileAvailability::Unreadable);
    assert!(!after.contains_key("Gone/nested/lost.wav"));

    let replacement = library.items(&scan, "observation=replaced").await?;
    assert_eq!(replacement.len(), 1);
    assert_eq!(
        replacement[0].file_id.as_deref(),
        Some(after["Replace.wav"].id.as_str())
    );
    assert_eq!(
        replacement[0].result.replaced_file_id.as_deref(),
        Some(before["Replace.wav"].id.as_str())
    );
    let moved = library.items(&scan, "observation=moved").await?;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].result.path, "A/old.wav");
    assert_eq!(moved[0].result.actual_path, "Z/old.wav");
    let historical = library.items(&first, "include_unchanged=true").await?;
    let old_replaced = historical
        .iter()
        .find(|item| item.result.path == "Replace.wav")
        .and_then(|item| item.current.as_ref())
        .context("missing replacement history")?;
    assert_eq!(old_replaced.id, before["Replace.wav"].id);
    assert_eq!(old_replaced.availability, FileAvailability::Replaced);

    library.wav("Read.wav", Some("Readable again"))?;
    let update = library.scan("").await?;
    assert_eq!(library.items(&update, "").await?.len(), 1);
    let all = library.items(&update, "include_unchanged=true").await?;
    let edited = all
        .iter()
        .find(|item| item.result.path == "Read.wav")
        .context("missing update")?;
    assert_eq!(
        edited.file_id.as_deref(),
        Some(before["Read.wav"].id.as_str())
    );
    assert_eq!(edited.result.observation, Some(InventoryChange::Updated));
    assert!(
        all.iter()
            .any(|item| item.result.observation == Some(InventoryChange::Unchanged))
    );
    Ok(())
}

#[tokio::test]
async fn a_proven_move_can_retire_an_occupied_destination_in_one_result() -> Result<()> {
    let library = Library::new().await?;
    library.wav("A/source.wav", Some("Moving track"))?;
    library.wav("Z/target.wav", Some("Old occupant"))?;
    library.scan("").await?;
    let before = library.records("").await?;
    fs::rename(
        library.root.join("A/source.wav"),
        library.root.join("Z/target.wav"),
    )?;

    let scan = library.scan("").await?;
    let after = library.records("").await?;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(after[0].path, "Z/target.wav");
    let results = library.items(&scan, "include_unchanged=true").await?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result.path, "A/source.wav");
    assert_eq!(results[0].result.observation, Some(InventoryChange::Moved));
    assert_eq!(
        results[0].result.replaced_file_id.as_deref(),
        Some(before[1].id.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn library_scan_preserves_moves_when_old_paths_are_reused_in_either_order() -> Result<()> {
    let library = Library::new().await?;
    let moves = [
        ("A/Original.wav", "Z/Moved.wav"),
        ("Z/Original.wav", "A/Moved.wav"),
    ];
    for (old_path, _) in moves {
        library.wav(old_path, Some("Original track"))?;
    }
    let original_scan = library.scan("").await?;
    let original_ids: HashMap<_, _> = library
        .records("")
        .await?
        .into_iter()
        .map(|file| (file.path, file.id))
        .collect();

    for (old_path, new_path) in moves {
        let old_disk = library.root.join(old_path);
        let new_disk = library.root.join(new_path);
        fs::rename(&old_disk, &new_disk)?;
        fs::copy(&new_disk, &old_disk)?;
        assert_ne!(fs::metadata(old_disk)?.ino(), fs::metadata(new_disk)?.ino());
    }
    let scan = library.scan("").await?;
    let current: HashMap<_, _> = library
        .records("")
        .await?
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect();
    assert_eq!(current.len(), 4);
    let results = library.items(&scan, "include_unchanged=true").await?;
    assert_eq!(results.len(), 4, "{results:?}");
    let history = library.items(&original_scan, "").await?;
    for (old_path, new_path) in moves {
        assert_eq!(current[new_path].id, original_ids[old_path]);
        assert_ne!(current[old_path].id, original_ids[old_path]);
        let moved = results
            .iter()
            .find(|row| row.file_id.as_deref() == Some(original_ids[old_path].as_str()))
            .context("missing move result for the original ID")?;
        assert_eq!(moved.result.observation, Some(InventoryChange::Moved));
        assert_eq!(moved.result.path, old_path);
        assert_eq!(moved.result.actual_path, new_path);
        let added = results
            .iter()
            .find(|row| row.file_id.as_deref() == Some(current[old_path].id.as_str()))
            .context("missing result for the new file")?;
        assert_eq!(added.result.observation, Some(InventoryChange::Discovered));
        let historic = history
            .iter()
            .find(|row| row.result.path == old_path)
            .context("missing original scan result")?;
        assert_eq!(historic.result.actual_path, old_path);
        assert_eq!(historic.current.as_ref().unwrap().path, new_path);
    }
    Ok(())
}

#[tokio::test]
async fn library_scan_keeps_the_move_when_the_reused_path_is_unreadable() -> Result<()> {
    let library = Library::new().await?;
    library.wav("A.wav", Some("Original"))?;
    library.scan("").await?;
    let original = library.records("").await?.remove(0);

    fs::rename(library.root.join("A.wav"), library.root.join("B.wav"))?;
    fs::write(library.root.join("A.wav"), "invalid replacement WAV")?;
    let scan = library.scan_with_status("", "partially_failed").await?;
    let records = library.records("").await?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, "B.wav");
    assert_eq!(records[0].id, original.id);
    let failures = library.items(&scan, "reason=read_failed").await?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].result.path, "A.wav");
    assert!(failures[0].file_id.is_none());
    Ok(())
}

#[tokio::test]
async fn an_unreadable_replacement_retires_the_old_id_until_a_successful_read() -> Result<()> {
    let library = Library::new().await?;
    library.wav("Radio.wav", Some("Previously readable"))?;
    let first = library.scan("").await?;
    let before = library
        .records("")
        .await?
        .pop()
        .context("missing original")?;
    fs::write(library.root.join("temporary"), b"invalid audio")?;
    fs::rename(
        library.root.join("temporary"),
        library.root.join("Radio.wav"),
    )?;
    fs::write(library.root.join("Broken.wav"), b"never readable")?;

    let scan = library.scan_with_status("", "failed").await?;
    assert!(library.records("").await?.is_empty());
    let bad = library.items(&scan, "include_unchanged=true").await?;
    assert_eq!(bad.len(), 2);
    let replacement = bad
        .iter()
        .find(|item| item.result.path == "Radio.wav")
        .context("missing replacement result")?;
    assert_eq!(replacement.result.status, ItemStatus::Failed);
    assert_eq!(replacement.result.reason.as_deref(), Some("read_failed"));
    assert_eq!(
        replacement.result.observation,
        Some(InventoryChange::Replaced)
    );
    assert_eq!(
        replacement.result.replaced_file_id.as_deref(),
        Some(before.id.as_str())
    );
    let first_failure = bad
        .iter()
        .find(|item| item.result.path == "Broken.wav")
        .context("missing first read failure")?;
    assert_eq!(
        first_failure.result.observation,
        Some(InventoryChange::Unreadable)
    );
    assert!(first_failure.file_id.is_none());
    for row in [replacement, first_failure] {
        let (status, body) = library
            .get(&format!("/api/jobs/{scan}/items/{}/details", row.id))
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let details: JobFileDetails = serde_json::from_value(body)?;
        let [error] = details.file_errors.as_slice() else {
            anyhow::bail!(
                "expected one read error for {}: {details:?}",
                row.result.path
            );
        };
        assert_eq!(error.stage, FileErrorStage::Read);
        assert!(
            error
                .message
                .contains("unrecognized or unexpected audio container"),
            "{error:?}"
        );
    }
    let old = library
        .items(&first, "include_unchanged=true")
        .await?
        .pop()
        .and_then(|item| item.current)
        .context("missing old file record")?;
    assert_eq!(old.id, before.id);
    assert_eq!(old.availability, FileAvailability::Replaced);

    library.wav("Radio.wav", Some("Readable occupant"))?;
    library.scan_with_status("", "partially_failed").await?;
    let after = library
        .records("")
        .await?
        .pop()
        .context("missing readable occupant")?;
    assert_ne!(after.id, before.id);
    assert_eq!(after.availability, FileAvailability::Available);
    Ok(())
}

#[tokio::test]
async fn a_durable_unreconciled_move_fences_source_and_destination() -> Result<()> {
    let library = Library::new().await?;
    library.wav("source.wav", Some("Persisted ID"))?;
    let initial = library.scan("").await?;
    let active = library.records("").await?;
    let root_key = library
        .store
        .root_key(&initial)
        .await?
        .context("missing music root")?;
    let initial =
        serde_json::from_value::<Job>(library.get(&format!("/api/jobs/{initial}")).await?.1)?;
    let job = Job {
        id: uuid::Uuid::new_v4().to_string(),
        status: JobStatus::Failed,
        kind: JobKind::ArchiveMusic,
        archive_music: Some(serde_json::from_value(json!({"tracks":{}}))?),
        ..initial
    };
    library
        .store
        .create_scoped_with_preferences(&job, &root_key, false)
        .await?;
    library
        .store
        .save_intent(&job.id, "source.wav", "{}")
        .await?;
    library
        .store
        .mark_file_inventory_scope(&job.id, "source.wav", "source.wav", "target.wav")
        .await?;
    fs::rename(
        library.root.join("source.wav"),
        library.root.join("target.wav"),
    )?;

    for path in ["source.wav", "target.wav"] {
        let quick = library
            .send(
                Method::POST,
                "/api/library/scan-file",
                Some(json!({"path": path})),
            )
            .await?;
        assert_eq!(quick, (StatusCode::CONFLICT, json!({"code": "file_busy"})));
    }
    let scan = library.scan_with_status("", "failed").await?;
    assert_eq!(library.records("").await?, active);
    assert_eq!(library.stats(&scan).await?["stages"]["file_wait_ms"], 0);
    let (_, snapshot) = library.get(&format!("/api/jobs/{scan}")).await?;
    assert_eq!(snapshot["reminders"]["needs_review"], 2);
    let protected = library.items(&scan, "reason=recovery_unavailable").await?;
    assert_eq!(protected.len(), 2);
    let paths: HashSet<_> = protected
        .iter()
        .map(|item| item.result.path.as_str())
        .collect();
    assert_eq!(paths, HashSet::from(["source.wav", "target.wav"]));
    assert!(
        protected
            .iter()
            .all(|item| item.result.status == ItemStatus::Failed
                && item.result.reason.as_deref() == Some("recovery_unavailable")
                && item.file_id.is_none())
    );

    library.wav("independent.wav", Some("Independent"))?;
    let partial = library.scan_with_status("", "partially_failed").await?;
    let discovered = library.items(&partial, "observation=discovered").await?;
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].result.path, "independent.wav");
    assert_eq!(
        library
            .items(&partial, "reason=recovery_unavailable")
            .await?
            .len(),
        2
    );

    library.store.clear_intent(&job.id, "source.wav").await?;
    let scan = library.scan("").await?;
    let after = library.records("").await?;
    assert_eq!(after.len(), 2);
    let moved = after
        .iter()
        .find(|file| file.id == active[0].id)
        .context("missing original inventory ID after move reconciliation")?;
    assert_eq!(moved.path, "target.wav");
    assert_eq!(library.items(&scan, "observation=moved").await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn unreadable_directory_preserves_old_tags_and_siblings_still_reconcile() -> Result<()> {
    let library = Library::new().await?;
    library.wav("Blocked/track.wav", Some("Keep this metadata"))?;
    library.wav("Open/gone.wav", Some("Remove this"))?;
    library.scan("").await?;
    let before = library.records("directory=Blocked").await?;
    let directory = library.root.join("Blocked");
    let permissions = fs::metadata(&directory)?.permissions();
    fs::remove_file(library.root.join("Open/gone.wav"))?;
    fs::remove_file(directory.join("track.wav"))?;

    fs::set_permissions(&directory, fs::Permissions::from_mode(0o000))?;
    let can_read = fs::read_dir(&directory).is_ok();
    if can_read {
        fs::set_permissions(&directory, permissions)?;
        // Privileged test accounts can read mode-000 directories.
        return Ok(());
    }
    let result = library.scan_with_status("", "partially_failed").await;
    fs::set_permissions(&directory, permissions)?;
    let scan = result?;
    assert_eq!(library.records("").await?, before);
    let problems = library.items(&scan, "reason=discovery_failed").await?;
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].result.path, "Blocked");
    let (status, body) = library
        .get(&format!(
            "/api/jobs/{scan}/items/{}/details",
            problems[0].id
        ))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let details: JobFileDetails = serde_json::from_value(body)?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("expected one discovery error: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Discover);
    assert!(error.message.contains("Permission denied"), "{error:?}");
    assert!(
        !error.message.contains(library.root.to_str().unwrap()),
        "{error:?}"
    );
    let removed = library.items(&scan, "observation=removed").await?;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].result.path, "Open/gone.wav");
    Ok(())
}

#[tokio::test]
async fn scan_sweeps_multiple_inventory_pages_with_incomplete_coverage() -> Result<()> {
    const TRACKS: usize = 137;
    const PRESERVED: &str = "Incomplete/keep.wav";
    let library = Library::new().await?;
    let deleted: HashSet<_> = (0..TRACKS)
        .map(|index| format!("Covered/track-{index:03}.wav"))
        .collect();
    for path in &deleted {
        library.wav(path, None)?;
    }
    library.wav(PRESERVED, Some("Preserve this record"))?;
    library.scan("").await?;
    let before = library.records("directory=Incomplete").await?;
    assert_eq!(before.len(), 1);
    for path in &deleted {
        fs::remove_file(library.root.join(path))?;
    }

    // An excluded directory entry supplies no coverage for its old children.
    let incomplete = library.root.join("Incomplete");
    fs::remove_file(library.root.join(PRESERVED))?;
    fs::remove_dir(&incomplete)?;
    symlink(library._temp.path(), &incomplete)?;

    let scan = library.scan("").await?;
    let removed = library
        .items(&scan, "observation=removed&limit=200")
        .await?;
    let removed_paths: HashSet<_> = removed.into_iter().map(|row| row.result.path).collect();
    assert_eq!(removed_paths, deleted);
    assert_eq!(library.records("").await?, before);

    fs::remove_file(&incomplete)?;
    fs::create_dir(&incomplete)?;
    let scan = library.scan("Incomplete").await?;
    let removed = library.items(&scan, "observation=removed").await?;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].result.path, PRESERVED);
    assert!(library.records("").await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn selects_the_whole_large_library_in_one_snapshot() -> Result<()> {
    let library = Library::new().await?;
    const ARTISTS: usize = 4696;
    const FILES: usize = 6686;
    library.wav("fixture", None)?;
    for index in 0..ARTISTS {
        let dir = library.root.join(format!("Artist {index:04}"));
        fs::create_dir(&dir)?;
        fs::copy(library.root.join("fixture"), dir.join("First.wav"))?;
        if index < FILES - ARTISTS {
            fs::copy(library.root.join("fixture"), dir.join("Second.wav"))?;
        }
    }
    assert!(library.records("").await?.is_empty());
    library.scan("").await?;

    let mut ids = HashSet::new();
    for offset in (0..FILES).step_by(200) {
        for file in library
            .records(&format!("q=artist&limit=200&offset={offset}"))
            .await?
        {
            assert!(ids.insert(file.id), "repeated file between pages");
        }
    }
    assert_eq!(ids.len(), FILES);

    let (status, selection) = library
        .send(
            Method::POST,
            "/api/library/selection",
            Some(json!({"q":"artist"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{selection}");
    let selected = serde_json::from_value::<HashSet<String>>(selection["ids"].clone())?;
    assert_eq!(selected, ids);

    library.wav("Artist 5000/new.wav", None)?;
    library.scan("Artist 5000").await?;
    assert_eq!(library.records("directory=Artist%205000").await?.len(), 1);
    assert!(!selected.contains(&library.records("directory=Artist%205000").await?[0].id));
    Ok(())
}
