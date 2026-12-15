use rustix::fs::{FlockOperation, flock};
use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::IntoResponse,
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails, LookupOutcome},
        inventory::{FileRecord, FileResult, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus},
        sources::Trigger,
    },
    http::router,
    infrastructure::{audio, filesystem::release_archive, providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tower::ServiceExt;

#[path = "archive_planning/mod.rs"]
mod archive_planning;

#[path = "archive_planning/source_dates.rs"]
mod source_dates;

#[path = "archive_merge/merge.rs"]
mod archive_merge;

struct Fixture {
    _temp: Arc<tempfile::TempDir>,
    root: PathBuf,
    app: Router,
    store: Store,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_providers(local_providers("http://127.0.0.1:9")?).await
    }

    async fn with_providers(providers: Providers) -> Result<Self> {
        Self::open(Arc::new(tempfile::tempdir()?), providers).await
    }

    async fn open(temp: Arc<tempfile::TempDir>, providers: Providers) -> Result<Self> {
        let parent = temp.path().canonicalize()?;
        let root = parent.join("Music");
        for directory in ["Inbox", "Library", "Grouped", "Extras"] {
            fs::create_dir_all(root.join(directory))?;
        }
        let url = format!("sqlite://{}", parent.join("jobs.db").display());
        let store = Store::connect(&url).await?;
        let app = router(
            Application::start(root.clone(), store.clone(), providers),
            parent.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
            store,
        })
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> Result<(StatusCode, Value)> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn submit(&self, body: Value) -> Result<(Job, Vec<FileResult>)> {
        self.finish(&self.enqueue(body).await?.id).await
    }

    async fn enqueue(&self, body: Value) -> Result<Job> {
        let (status, response) = self.request("POST", "/api/jobs", body).await?;
        ensure!(
            status == StatusCode::ACCEPTED,
            "submit: {status} {response}"
        );
        Ok(serde_json::from_value(response)?)
    }

    async fn select_files(&self, paths: &[&str]) -> Result<Value> {
        self.submit(json!({"kind":"scan"})).await?;
        let (status, body) = self
            .request("GET", "/api/library/files", Value::Null)
            .await?;
        ensure!(status == StatusCode::OK, "inventory: {status} {body}");
        let files: Vec<FileRecord> = serde_json::from_value(body)?;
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
        Ok(json!({"mode":"files", "ids": ids}))
    }

    async fn finish(&self, id: &str) -> Result<(Job, Vec<FileResult>)> {
        let path = format!("/api/jobs/{id}");
        let job = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, body) = self.request("GET", &path, Value::Null).await?;
                ensure!(status == StatusCode::OK, "get job: {status} {body}");
                let job: Job = serde_json::from_value(body)?;
                if job.status.is_terminal() {
                    ensure!(job.status == JobStatus::Completed, "job failed: {job:?}");
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        let (status, body) = self
            .request(
                "GET",
                &format!("{path}/items?include_unchanged=true"),
                Value::Null,
            )
            .await?;
        ensure!(status == StatusCode::OK, "get items: {status} {body}");
        let rows: Vec<JobFile> = serde_json::from_value(body)?;
        Ok((job, rows.into_iter().map(|row| row.result).collect()))
    }

    async fn details(&self, job: &Job, path: &str) -> Result<JobFileDetails> {
        Ok(serde_json::from_value(self.details_json(job, path).await?)?)
    }

    async fn details_json(&self, job: &Job, path: &str) -> Result<Value> {
        let url = format!("/api/jobs/{}/items", job.id);
        let (status, body) = self
            .request("GET", &format!("{url}?include_unchanged=true"), Value::Null)
            .await?;
        ensure!(status == StatusCode::OK, "get items: {status} {body}");
        let rows: Vec<JobFile> = serde_json::from_value(body)?;
        let row = rows
            .iter()
            .find(|row| row.result.path == path)
            .context("missing job row")?;
        let (status, body) = self
            .request("GET", &format!("{url}/{}/details", row.id), Value::Null)
            .await?;
        ensure!(
            status == StatusCode::OK,
            "get item details: {status} {body}"
        );
        Ok(body)
    }
}

const RELEASE: &str = "00000000-0000-4000-8000-000000000001";
const OTHER_RELEASE: &str = "00000000-0000-4000-8000-000000000002";
const FIRST_DISC: &str = "Searching/CD1/Original one.wav";
const SECOND_DISC: &str = "Searching/Disc 02/02-original.WAV";

fn write_wav(path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().context("WAV parent")?)?;
    // Mono 8 kHz PCM with eight silent samples.
    fs::write(
        path,
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    )?;
    Ok(())
}

fn track(path: &Path, album: &str, disc: u32, release: &str) -> Result<()> {
    write_track(path, album, disc, Some(release), None, Some("Album Artist"))
}

fn write_track(
    path: &Path,
    album: &str,
    disc: u32,
    release: Option<&str>,
    date: Option<(ItemKey, &str)>,
    album_artist: Option<&str>,
) -> Result<()> {
    write_wav(path)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(format!("Song {disc}"));
    tag.set_artist("Track Artist".into());
    tag.set_album(album.into());
    if let Some(artist) = album_artist {
        tag.insert_text(ItemKey::AlbumArtist, artist.into());
    }
    tag.set_disk(disc);
    tag.set_track(1);
    if let Some((key, date)) = date {
        tag.insert_text(key, date.into());
    }
    let mut id3 = Id3v2Tag::from(tag);
    if let Some(release) = release {
        id3.insert_user_text("MusicBrainz Album Id".into(), release.into());
    }
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn multi_disc(root: &Path) -> Result<()> {
    track(&root.join("Inbox").join(FIRST_DISC), "Record", 1, RELEASE)?;
    track(&root.join("Inbox").join(SECOND_DISC), "Record", 2, RELEASE)
}

fn archive(directory: &str) -> Value {
    json!({
        "kind":"archive_albums",
        "directory":directory,
        "archive_albums":{"destination":"Library"}
    })
}

#[tokio::test]
async fn queued_selection_archives_a_track_renamed_in_its_album() -> Result<()> {
    queued_selection_after_move(false, false).await
}

#[tokio::test]
async fn queued_selection_archives_a_track_moved_to_another_folder() -> Result<()> {
    queued_selection_after_move(true, false).await
}

#[tokio::test]
async fn queued_selection_does_not_include_other_tracks_in_the_moved_to_folder() -> Result<()> {
    queued_selection_after_move(true, true).await
}

const SELECTED_ORIGINAL: &str = "Inbox/Record/start.wav";
const UNSELECTED_PEER: &str = "Extras/Relocated/other.wav";
const SELECTED_TARGET: &str = "Library/Album Artist/Record/Song 1.wav";

async fn queued_selection_after_move(other_folder: bool, unselected: bool) -> Result<()> {
    let f = Fixture::new().await?;
    let (later, file_id, inode, relocated) =
        enqueue_selected_archive(&f, other_folder, unselected).await?;
    let (done, rows) = f.finish(&later.id).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].path, SELECTED_ORIGINAL);
    let target = if unselected {
        assert_eq!((done.updated, done.skipped), (0, 1), "{rows:?}");
        assert_eq!(rows[0].reason.as_deref(), Some("album_partial_selection"));
        assert!(f.root.join(UNSELECTED_PEER).is_file());
        assert!(!f.root.join("Library/Album Artist").exists());
        relocated
    } else {
        assert_eq!((done.updated, done.skipped), (1, 0), "{rows:?}");
        assert!(!f.root.join(relocated).exists());
        SELECTED_TARGET
    };
    assert_eq!(rows[0].actual_path, target);
    assert_selected_archive_history(&f, &later, &file_id, inode, target).await
}

async fn enqueue_selected_archive(
    f: &Fixture,
    other_folder: bool,
    unselected: bool,
) -> Result<(Job, String, u64, &'static str)> {
    let original = SELECTED_ORIGINAL;
    track(&f.root.join(original), "Record", 1, RELEASE)?;
    if unselected {
        track(&f.root.join(UNSELECTED_PEER), "Record", 2, RELEASE)?;
    }
    let selection = f.select_files(&[original]).await?;
    let file_id = selection["ids"][0]
        .as_str()
        .context("selected ID")?
        .to_owned();
    let inode = fs::metadata(f.root.join(original))?.ino();
    let locked = File::open(f.root.join(original))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let earlier_request = if other_folder {
        json!({
            "kind":"archive_music","directory":"Inbox","selection":selection,
            "archive_music":{"tracks":{"destination":"Extras","directory_template":"Relocated",
                       "filename_template":"{title}","include_album_tracks":true}}
        })
    } else {
        json!({
            "kind":"archive_music","directory":"Inbox","selection":selection,
            "archive_music":{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}
        })
    };
    let (status, body) = f.request("POST", "/api/jobs", earlier_request).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let earlier: Job = serde_json::from_value(body)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.store.deferred_file(&earlier.id, original).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("predecessor to reach the held file lock")??;

    let mut request = archive("Inbox");
    request["selection"] = selection;
    let (status, body) = f.request("POST", "/api/jobs", request).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let later: Job = serde_json::from_value(body)?;
    let (status, queue) = f.request("GET", "/api/queue", Value::Null).await?;
    assert_eq!(status, StatusCode::OK, "{queue}");
    let waiter = queue
        .as_array()
        .context("queue entries")?
        .iter()
        .find(|node| node["job_id"] == later.id)
        .context("queued album archive")?;
    assert_eq!(waiter["status"], "queued");
    assert_eq!(waiter["blockers"][0]["id"], earlier.id);
    assert!(!f.store.archive_inputs_sealed(&later.id).await?);

    flock(locked, FlockOperation::Unlock)?;
    let (done, rows) = f.finish(&earlier.id).await?;
    let relocated = if other_folder {
        "Extras/Relocated/Song 1.wav"
    } else {
        "Inbox/Record/Song 1.wav"
    };
    assert_eq!(done.updated, 1, "{rows:?}");
    assert_eq!(rows[0].actual_path, relocated);
    Ok((later, file_id, inode, relocated))
}

async fn assert_selected_archive_history(
    f: &Fixture,
    archive: &Job,
    file_id: &str,
    inode: u64,
    target: &str,
) -> Result<()> {
    assert_eq!(fs::metadata(f.root.join(target))?.ino(), inode);
    let (status, body) = f
        .request(
            "GET",
            &format!("/api/jobs/{}/items?include_unchanged=true", archive.id),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history: Vec<JobFile> = serde_json::from_value(body)?;
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0].result.path, SELECTED_ORIGINAL);
    assert_eq!(history[0].result.actual_path, target);
    assert_eq!(history[0].file_id.as_deref(), Some(file_id));
    assert_eq!(
        history[0].current.as_ref().context("current file")?.path,
        target
    );
    Ok(())
}

#[test]
fn restart_acknowledges_rebound_album_at_its_original_history_path() -> Result<()> {
    let temp = Arc::new(tempfile::tempdir()?);
    let database = format!(
        "sqlite://{}",
        temp.path().canonicalize()?.join("jobs.db").display()
    );
    let before = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (archive, file_id, inode) = before.block_on(async {
        let f = Fixture::open(temp.clone(), local_providers("http://127.0.0.1:9")?).await?;
        let mut sql = SqliteConnection::connect(&database).await?;
        sqlx::query(
            "CREATE TRIGGER block_rebound_archive_receipt BEFORE INSERT ON job_items
             WHEN NEW.actual_path = 'Library/Album Artist/Record/Song 1.wav'
             BEGIN SELECT RAISE(ABORT, 'block rebound archive receipt'); END",
        )
        .execute(&mut sql)
        .await?;
        let (archive, file_id, inode, relocated) =
            enqueue_selected_archive(&f, true, false).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = f
                    .request("GET", &format!("/api/jobs/{}", archive.id), Value::Null)
                    .await?;
                assert_eq!(status, StatusCode::OK, "{body}");
                let job: Job = serde_json::from_value(body)?;
                if job
                    .failure
                    .is_some_and(|error| error.message.contains("block rebound archive receipt"))
                {
                    break anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("archive to publish the move and hit the injected receipt failure")??;
        assert!(f.root.join(SELECTED_TARGET).is_file());
        assert!(!f.root.join(relocated).exists());
        assert!(
            f.store
                .archive_group_intent(&archive.id, "Extras/Relocated")
                .await?
                .is_some()
        );
        anyhow::Ok((archive, file_id, inode))
    })?;
    drop(before);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut sql = SqliteConnection::connect(&database).await?;
            sqlx::query("DROP TRIGGER block_rebound_archive_receipt")
                .execute(&mut sql)
                .await?;
            let f = Fixture::open(temp, local_providers("http://127.0.0.1:9")?).await?;
            let (done, rows) = f.finish(&archive.id).await?;
            assert_eq!(done.updated, 1, "{rows:?}");
            assert_selected_archive_history(&f, &archive, &file_id, inode, SELECTED_TARGET).await?;
            assert!(
                f.store
                    .archive_group_intent(&archive.id, "Extras/Relocated")
                    .await?
                    .is_none()
            );
            Ok(())
        })
}

fn local_providers(base: &str) -> Result<Providers> {
    Providers::with_endpoints(base, base, base)?
        .with_qqmusic(base)?
        .with_netease(base)?
        .with_kugou(base)?
        .with_migu(base)?
        .with_kuwo(base)
}

async fn release_date_fixture() -> Result<(Fixture, Arc<Mutex<Vec<String>>>)> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let service = Router::new().fallback({
        let requests = requests.clone();
        move |request: Request<Body>| {
            let requests = requests.clone();
            async move {
                let method = request.method();
                let path = request.uri().path();
                requests.lock().unwrap().push(format!("{method} {path}"));
                if method == Method::GET && path == format!("/ws/2/release/{RELEASE}") {
                    Json(json!({
                        "id": RELEASE,
                        "title": "Record",
                        "date": "2004-03-15",
                        "artist-credit": [{"name": "Album Artist"}],
                        "media": source_dates::musicbrainz_tracks(&["Song 1", "Song 2"])
                    }))
                    .into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, service).await });
    Ok((
        Fixture::with_providers(local_providers(&base)?).await?,
        requests,
    ))
}

fn assert_reason(item: &FileResult, reason: &str) {
    assert!(
        item.reason.as_deref() == Some(reason)
            || item.other_reasons.iter().any(|other| other == reason),
        "missing {reason}: {item:?}"
    );
}

fn row<'a>(rows: &'a [FileResult], path: &str) -> &'a FileResult {
    rows.iter()
        .find(|item| item.path == path)
        .unwrap_or_else(|| panic!("missing result for {path}: {rows:?}"))
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[tokio::test]
async fn archive_uses_same_file_tags_edited_after_library_scan() -> Result<()> {
    let fixture = Fixture::new().await?;
    let relative = "Inbox/Searching/song.wav";
    let source = fixture.root.join(relative);
    track(&source, "Old Album", 1, RELEASE)?;
    let selection = fixture.select_files(&[relative]).await?;
    let original = identity(&source)?;

    track(&source, "Updated Album", 1, RELEASE)?;
    assert_eq!(identity(&source)?, original);
    let mut request = archive("Inbox");
    request["selection"] = selection;
    let (job, rows) = fixture.submit(request).await?;

    let target = "Library/Album Artist/Updated Album/song.wav";
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    assert_eq!(row(&rows, relative).actual_path, target);
    assert_eq!(identity(&fixture.root.join(target))?, original);
    assert!(!source.exists());
    assert!(!fixture.root.join("Library/Album Artist/Old Album").exists());
    Ok(())
}

const SAVED_ALBUM: &str = "Inbox/Searching";
const SAVED_TRACK: &str = "Inbox/Searching/song.wav";
const SAVED_TARGET: &str = "Library/Album Artist/Old Album";

async fn interrupted_archive(fixture: &Fixture) -> Result<Job> {
    let album = SAVED_ALBUM;
    let path = SAVED_TRACK;
    let source = fixture.root.join(path);
    let lyric = source.with_extension("lrc");
    track(&source, "Old Album", 1, RELEASE)?;
    fs::write(&lyric, b"old lyrics")?;
    let (scan, _) = fixture.submit(json!({"kind":"scan"})).await?;
    let key = fixture
        .store
        .root_key(&scan.id)
        .await?
        .context("scan root")?;
    let version = fixture
        .store
        .inventory_path(&key, path)
        .await?
        .context("scanned track")?;
    let release_archive::Inspection::Ready(inventory) =
        release_archive::inventory(&fixture.root, album)?
    else {
        anyhow::bail!("expected a verified album inventory");
    };
    let release_archive::Plan::Ready(intent) =
        release_archive::prepare(&fixture.root, &inventory, "Library", SAVED_TARGET)?
    else {
        anyhow::bail!("expected an unpublished album move");
    };
    let metadata = fs::metadata(&source)?;
    let payload = json!({
        "intent": intent,
        "release_key": format!("mb:{RELEASE}"),
        "companions": inventory.companions(),
        "members": [{
            "path": path,
            "identity": inventory.audio()[0].1,
            "media": audio::read(&fixture.root, path)?,
            "version": {
                "physical_identity": version.identity,
                "version": version.version,
                "changed": [metadata.ctime(), metadata.ctime_nsec()]
            }
        }]
    });
    let job = Job {
        id: "unpublished-album".into(),
        kind: JobKind::ArchiveAlbums,
        status: JobStatus::Interrupted,
        directory: "Inbox".into(),
        archive_albums: Some(serde_json::from_value(
            archive("Inbox")["archive_albums"].clone(),
        )?),
        ..scan
    };
    fixture
        .store
        .create_inventory_job(&job, &key, &[version.id])
        .await?;
    fixture
        .store
        .add_archive_inputs(&job.id, &[(album.into(), path.into())])
        .await?;
    fixture.store.seal_archive_inputs(&job.id).await?;
    fixture
        .store
        .save_archive_group_intent(&job.id, album, &payload.to_string())
        .await?;
    Ok(job)
}

async fn resume_archive(fixture: &Fixture, job: &Job) -> Result<(Job, Vec<FileResult>)> {
    let (status, output) = fixture
        .request("POST", &format!("/api/jobs/{}/resume", job.id), Value::Null)
        .await?;
    ensure!(status == StatusCode::ACCEPTED, "resume: {status} {output}");
    fixture.finish(&job.id).await
}

#[tokio::test]
async fn archive_replaces_an_unpublished_plan_after_same_file_edits() -> Result<()> {
    for edited_album in [None, Some("Updated Album")] {
        let fixture = Fixture::new().await?;
        let job = interrupted_archive(&fixture).await?;
        let source = fixture.root.join(SAVED_TRACK);
        let original = identity(&source)?;
        if let Some(album) = edited_album {
            track(&source, album, 1, RELEASE)?;
        }
        fs::write(source.with_extension("lrc"), b"new lyrics")?;
        assert_eq!(identity(&source)?, original);

        let (job, rows) = resume_archive(&fixture, &job).await?;
        let album = edited_album.unwrap_or("Old Album");
        let target = format!("Library/Album Artist/{album}/song.wav");
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{rows:?}"
        );
        assert_eq!(row(&rows, SAVED_TRACK).actual_path, target);
        assert_eq!(
            fs::read(fixture.root.join(target).with_extension("lrc"))?,
            b"new lyrics"
        );
        if edited_album.is_some() {
            assert!(!fixture.root.join(SAVED_TARGET).exists());
        }
        assert!(
            fixture
                .store
                .archive_group_intent(&job.id, SAVED_ALBUM)
                .await?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn archive_resume_disambiguates_a_saved_target_occupied_by_another_release() -> Result<()> {
    let fixture = Fixture::new().await?;
    let job = interrupted_archive(&fixture).await?;
    let source = fixture.root.join(SAVED_TRACK);
    let source_lyrics = source.with_extension("lrc");
    let source_id = identity(&source)?;
    let source_bytes = fs::read(&source)?;
    let lyrics_id = identity(&source_lyrics)?;
    let lyrics_bytes = fs::read(&source_lyrics)?;
    let saved_target = fixture.root.join(SAVED_TARGET);
    let foreign = saved_target.join("foreign.wav");
    track(&foreign, "Old Album", 1, OTHER_RELEASE)?;
    let foreign_id = identity(&foreign)?;
    let foreign_bytes = fs::read(&foreign)?;
    let foreign_directory_id = identity(&saved_target)?;

    let (job, rows) = resume_archive(&fixture, &job).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let adjusted_directory = "Library/Album Artist/Old Album (2)";
    let adjusted = format!("{adjusted_directory}/song.wav");
    let item = row(&rows, SAVED_TRACK);
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(item.reason.as_deref(), Some("album_disambiguated"));
    assert_eq!(item.actual_path, adjusted);
    archive_planning::assert_plan(
        &fixture.details_json(&job, SAVED_TRACK).await?,
        SAVED_ALBUM,
        SAVED_TARGET,
        adjusted_directory,
        "disambiguate",
        "different_release",
    );
    let archived = fixture.root.join(adjusted);
    assert_eq!(identity(&archived)?, source_id);
    assert_eq!(fs::read(&archived)?, source_bytes);
    assert_eq!(identity(&archived.with_extension("lrc"))?, lyrics_id);
    assert_eq!(fs::read(archived.with_extension("lrc"))?, lyrics_bytes);
    assert!(!fixture.root.join(SAVED_ALBUM).exists());
    assert_eq!(identity(&saved_target)?, foreign_directory_id);
    assert_eq!(identity(&foreign)?, foreign_id);
    assert_eq!(fs::read(&foreign)?, foreign_bytes);
    assert_eq!(fs::read_dir(&saved_target)?.count(), 1);
    assert!(
        fixture
            .store
            .archive_group_intent(&job.id, SAVED_ALBUM)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn archive_reports_a_changed_published_tree_at_its_verified_destination() -> Result<()> {
    let fixture = Fixture::new().await?;
    let job = interrupted_archive(&fixture).await?;
    let target = fixture.root.join(SAVED_TARGET);
    fs::create_dir_all(target.parent().context("archive parent")?)?;
    fs::rename(fixture.root.join(SAVED_ALBUM), &target)?;
    let actual = target.join("song.wav");
    let original = identity(&actual)?;
    track(&actual, "Edited after publication", 1, RELEASE)?;
    assert_eq!(identity(&actual)?, original);

    let (job, rows) = resume_archive(&fixture, &job).await?;
    let item = row(&rows, SAVED_TRACK);
    assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
    assert_eq!(item.reason.as_deref(), Some("album_archive_conflict"));
    assert_eq!(item.actual_path, format!("{SAVED_TARGET}/song.wav"));
    let details = fixture.details(&job, SAVED_TRACK).await?;
    assert!(
        details
            .file_errors
            .iter()
            .any(|error| error.stage == FileErrorStage::Verify)
    );
    assert_eq!(identity(&actual)?, original);
    Ok(())
}

#[tokio::test]
async fn explicit_full_release_moves_directory_and_sidecars_then_repeats_in_place() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    multi_disc(root)?;
    let source = root.join("Inbox/Searching");
    let attachments: [(&str, &[u8]); 5] = [
        (
            "Record.cue",
            b"FILE \"CD1/Original one.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\n",
        ),
        ("cover.jpg", b"cover bytes"),
        ("folder.png", b"alternate cover bytes"),
        ("booklet.pdf", b"%PDF-1.4\nbooklet bytes"),
        ("CD1/Original one.lrc", b"[00:00.10]lyrics"),
    ];
    for (name, bytes) in attachments {
        fs::write(source.join(name), bytes)?;
    }
    let directory_identity = identity(&source)?;
    let sources = [FIRST_DISC, SECOND_DISC].map(|p| format!("Inbox/{p}"));
    let bytes = sources
        .iter()
        .map(|p| fs::read(root.join(p)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut request = archive("Inbox");
    request["selection"] = fixture.select_files(&[&sources[0], &sources[1]]).await?;

    let (job, rows) = fixture.submit(request).await?;
    assert_eq!(job.kind, JobKind::ArchiveAlbums);
    let options = job
        .archive_albums
        .context("durable archive album options")?;
    assert_eq!(options.destination, "Library");
    assert_eq!(options.directory_template, "{album_artist}/{album}");
    assert!(options.update_cue);
    assert_eq!(serde_json::to_value(options.attachment_policy)?, "best");
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 2);
    let target = root.join("Library/Album Artist/Record");
    assert!(!source.exists());
    assert_eq!(identity(&target)?, directory_identity);
    for (path, content) in sources.iter().zip(bytes) {
        let item = row(&rows, path);
        let relative = path.strip_prefix("Inbox/Searching/").unwrap();
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(
            item.actual_path,
            format!("Library/Album Artist/Record/{relative}")
        );
        assert_eq!(fs::read(target.join(relative))?, content);
    }
    for (name, bytes) in attachments {
        assert_eq!(fs::read(target.join(name))?, bytes);
    }

    let (repeat, rows) = fixture.submit(archive("Library")).await?;
    assert_eq!(
        (
            repeat.updated,
            repeat.unchanged,
            repeat.skipped,
            repeat.failed
        ),
        (0, 2, 0, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|item| item.path == item.actual_path && item.reason.is_none())
    );
    assert_eq!(identity(&target)?, directory_identity);
    Ok(())
}

#[tokio::test]
async fn date_presets_archive_undated_albums_and_lyrics_without_empty_parentheses() -> Result<()> {
    for (template, target) in [
        (
            "{album_artist}/{album} ({date})",
            "Library/Album Artist/Record",
        ),
        ("{album} ({date})", "Library/Record"),
    ] {
        let fixture = Fixture::new().await?;
        let path = "Inbox/Searching/song.wav";
        let source = fixture.root.join(path);
        write_track(&source, "Record", 1, None, None, Some("Album Artist"))?;
        let lyrics = b"[00:00.10]lyrics";
        fs::write(source.with_extension("lrc"), lyrics)?;

        let mut request = archive("Inbox");
        request["archive_albums"]["directory_template"] = json!(template);
        request["archive_albums"]["lookup_release_date"] = json!(false);
        let (job, rows) = fixture.submit(request).await?;

        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{template}: {rows:?}"
        );
        let item = row(&rows, path);
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.actual_path, format!("{target}/song.wav"));
        assert!(!fixture.root.join("Inbox/Searching").exists());
        assert!(fixture.root.join(&item.actual_path).is_file());
        assert_eq!(
            fs::read(fixture.root.join(target).join("song.lrc"))?,
            lyrics
        );
    }
    Ok(())
}

#[tokio::test]
async fn archive_uses_the_only_known_date_for_the_whole_album() -> Result<()> {
    let fixture = Fixture::new().await?;
    let tracks = [
        ("first.wav", None),
        ("second.wav", Some("2001")),
        ("third.wav", Some("2001")),
    ];
    let source = fixture.root.join("Inbox/Searching");
    for (name, date) in tracks {
        write_track(
            &source.join(name),
            "Record",
            1,
            None,
            date.map(|date| (ItemKey::ReleaseDate, date)),
            Some("Album Artist"),
        )?;
    }
    let original = identity(&source)?;

    let mut request = archive("Inbox");
    request["archive_albums"]["directory_template"] = json!("{album_artist}/{album} ({date})");
    request["archive_albums"]["lookup_release_date"] = json!(false);
    let (job, rows) = fixture.submit(request).await?;

    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (3, 0, 0),
        "{rows:?}"
    );
    assert!(!source.exists());
    let target = "Library/Album Artist/Record (2001)";
    assert_eq!(identity(&fixture.root.join(target))?, original);
    for (name, _) in tracks {
        let item = row(&rows, &format!("Inbox/Searching/{name}"));
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.actual_path, format!("{target}/{name}"));
        assert!(fixture.root.join(&item.actual_path).is_file());
    }
    Ok(())
}

#[tokio::test]
async fn archive_leaves_an_album_with_conflicting_dates_in_place() -> Result<()> {
    let fixture = Fixture::new().await?;
    let tracks = [
        ("Inbox/Searching/first.wav", "2001"),
        ("Inbox/Searching/second.wav", "2002"),
    ];
    for (path, date) in tracks {
        write_track(
            &fixture.root.join(path),
            "Record",
            1,
            None,
            Some((ItemKey::ReleaseDate, date)),
            Some("Album Artist"),
        )?;
    }
    let source = fixture.root.join("Inbox/Searching");
    let original = identity(&source)?;

    let mut request = archive("Inbox");
    request["archive_albums"]["directory_template"] = json!("{album} ({date})");
    request["archive_albums"]["lookup_release_date"] = json!(false);
    let (job, rows) = fixture.submit(request).await?;

    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 2, 0),
        "{rows:?}"
    );
    assert_eq!(identity(&source)?, original);
    assert_eq!(fs::read_dir(fixture.root.join("Library"))?.count(), 0);
    for (path, _) in tracks {
        let item = row(&rows, path);
        assert_eq!(item.status, ItemStatus::Skipped);
        assert_eq!(item.reason.as_deref(), Some("album_date_conflict"));
        assert_eq!(item.actual_path, path);
        assert!(fixture.root.join(path).is_file());
    }
    let details = fixture.details(&job, tracks[0].0).await?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("expected release date conflict details: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Plan);
    for (path, date) in tracks {
        assert!(error.message.contains(path) && error.message.contains(date));
    }
    Ok(())
}

#[tokio::test]
async fn archive_looks_up_the_exact_release_date_once_without_rewriting_tracks() -> Result<()> {
    let (fixture, requests) = release_date_fixture().await?;
    let tracks = ["Inbox/Searching/first.wav", "Inbox/Searching/second.wav"];
    let recording_date = Some((ItemKey::RecordingDate, "1999"));
    let mut original = Vec::new();
    for (path, disc) in tracks.into_iter().zip([1, 2]) {
        let source = fixture.root.join(path);
        write_track(
            &source,
            "Record",
            disc,
            Some(RELEASE),
            recording_date,
            Some("Album Artist"),
        )?;
        original.push(fs::read(source)?);
    }

    let mut request = archive("Inbox");
    request["archive_albums"]["directory_template"] = json!("{album} ({date}) - {album_artist}");
    request["archive_albums"]["catalogs"] = json!(["qqmusic", "musicbrainz", "netease"]);
    let (job, rows) = fixture.submit(request.clone()).await?;

    assert_eq!(
        *requests.lock().unwrap(),
        [
            "GET /soso/fcgi-bin/client_search_cp".to_owned(),
            format!("GET /ws/2/release/{RELEASE}"),
        ]
    );
    let details = fixture.details(&job, tracks[0]).await?;
    assert_eq!(details.sources.len(), 3);
    assert_eq!(details.sources[0].outcome, LookupOutcome::Failed);
    assert_eq!(details.sources[1].outcome, LookupOutcome::Found);
    assert_eq!(details.sources[2].outcome, LookupOutcome::NotQueried);
    assert_eq!(
        details.sources[2].reason.as_deref(),
        Some("fields_filled_by_previous_sources")
    );
    assert_eq!(details.sources[2].usage, Default::default());
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    assert!(!fixture.root.join("Inbox/Searching").exists());
    for (path, bytes) in tracks.into_iter().zip(original) {
        let item = row(&rows, path);
        let name = path.strip_prefix("Inbox/Searching/").unwrap();
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(
            item.actual_path,
            format!("Library/Record (2004-03-15) - Album Artist/{name}")
        );
        assert_eq!(fs::read(fixture.root.join(&item.actual_path))?, bytes);
    }

    request["directory"] = json!("Library");
    request["archive_albums"]["catalogs"] = json!(["musicbrainz"]);
    let (repeat, _) = fixture.submit(request).await?;
    assert_eq!(repeat.unchanged, 2);
    assert_eq!(requests.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn archive_skips_lookup_when_disabled_or_template_needs_neither_field() -> Result<()> {
    let (fixture, requests) = release_date_fixture().await?;
    for (album, template, lookup, target) in [
        (
            "Record",
            "{album} ({date}) - {album_artist}",
            Some(false),
            "Library/Record",
        ),
        ("Other Record", "{album}", None, "Library/Other Record"),
    ] {
        let path = "Inbox/Searching/song.wav";
        write_track(
            &fixture.root.join(path),
            album,
            1,
            Some(RELEASE),
            None,
            None,
        )?;
        let mut request = archive("Inbox");
        request["archive_albums"]["directory_template"] = json!(template);
        if let Some(lookup) = lookup {
            request["archive_albums"]["lookup_release_date"] = json!(lookup);
        }
        let (job, rows) = fixture.submit(request).await?;

        assert!(
            requests.lock().unwrap().is_empty(),
            "unexpected lookup for {template}"
        );
        let details = fixture.details(&job, path).await?;
        let source = &details.sources[0];
        assert_eq!(source.outcome, LookupOutcome::NotQueried);
        assert_eq!(source.usage, Default::default());
        assert_eq!(
            source.reason.as_deref(),
            Some(if lookup == Some(false) {
                "album_lookup_disabled"
            } else {
                "album_info_complete"
            })
        );
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{template}: {rows:?}"
        );
        let item = row(&rows, path);
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.actual_path, format!("{target}/song.wav"));
        assert!(!fixture.root.join("Inbox/Searching").exists());
        assert!(fixture.root.join(&item.actual_path).is_file());
    }
    Ok(())
}

#[tokio::test]
async fn disc_scope_and_explicit_partial_selection_skip_and_allow_a_complete_neighbor() -> Result<()>
{
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    multi_disc(root)?;
    let first = format!("Inbox/{FIRST_DISC}");
    let second = format!("Inbox/{SECOND_DISC}");
    let sources = [&first, &second];
    let bytes = [fs::read(root.join(&first))?, fs::read(root.join(&second))?];
    let neighbor = "Inbox/ZZ Neighbor/song.wav";
    track(&root.join(neighbor), "Neighbor Record", 1, OTHER_RELEASE)?;

    let (job, rows) = fixture.submit(archive("Inbox/Searching/CD1")).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        row(&rows, &first).reason.as_deref(),
        Some("album_partial_selection")
    );
    assert_eq!(row(&rows, &first).actual_path, first);
    assert!(fixture.details(&job, &first).await?.file_errors.is_empty());

    let mut request = archive("Inbox");
    request["selection"] = fixture.select_files(&[&first, neighbor]).await?;
    let (job, rows) = fixture.submit(request).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(
        row(&rows, &first).reason.as_deref(),
        Some("album_partial_selection")
    );
    assert!(fixture.details(&job, &first).await?.file_errors.is_empty());
    assert_eq!(
        row(&rows, neighbor).actual_path,
        "Library/Album Artist/Neighbor Record/song.wav"
    );
    assert!(root.join(&row(&rows, neighbor).actual_path).is_file());
    assert!(!root.join("Inbox/ZZ Neighbor").exists());
    assert!(!root.join("Library/Album Artist/Record").exists());
    for (path, content) in sources.into_iter().zip(bytes) {
        assert_eq!(fs::read(root.join(path))?, content);
    }
    Ok(())
}

#[tokio::test]
async fn empty_destination_receives_audio_and_mixed_release_is_preserved() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    let occupied = "Inbox/Occupied/song.wav";
    let first = "Inbox/Mixed/first.wav";
    let second = "Inbox/Mixed/second.wav";
    track(&root.join(occupied), "Existing", 1, RELEASE)?;
    track(&root.join(first), "Same Album Labels", 1, RELEASE)?;
    track(&root.join(second), "Same Album Labels", 1, OTHER_RELEASE)?;
    let target = root.join("Library/Album Artist/Existing");
    fs::create_dir_all(&target)?;
    // A plain rename can replace an empty directory; no-replace must preserve it.
    let occupied_identity = identity(&target)?;
    let paths = [occupied, first, second];
    let bytes = paths
        .iter()
        .map(|p| fs::read(root.join(p)))
        .collect::<std::io::Result<Vec<_>>>()?;

    let (job, rows) = fixture.submit(archive("Inbox")).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 2, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 3);
    let moved = row(&rows, occupied);
    assert_reason(moved, "album_merged");
    assert_eq!(moved.actual_path, "Library/Album Artist/Existing/song.wav");
    assert_eq!(fs::read(root.join(&moved.actual_path))?, bytes[0]);
    archive_planning::assert_plan(
        &fixture.details_json(&job, occupied).await?,
        "Inbox/Occupied",
        "Library/Album Artist/Existing",
        "Library/Album Artist/Existing",
        "merge",
        "existing_folder",
    );
    for path in [first, second] {
        assert_eq!(
            row(&rows, path).reason.as_deref(),
            Some("album_mixed_releases")
        );
        assert!(fixture.details(&job, path).await?.file_errors.is_empty());
    }
    for (path, content) in paths.into_iter().zip(bytes).skip(1) {
        assert_eq!(row(&rows, path).actual_path, path);
        assert_eq!(fs::read(root.join(path))?, content);
    }
    assert_eq!(identity(&target)?, occupied_identity);
    assert!(!root.join("Inbox/Occupied").exists());
    assert!(!root.join("Library/Album Artist/Same Album Labels").exists());
    Ok(())
}

#[tokio::test]
async fn item_details_distinguish_retained_entries_from_audio_read_failure() -> Result<()> {
    let fixture = Fixture::new().await?;
    let unsafe_track = "Inbox/Unsafe/song.wav";
    let unsafe_entry = "Inbox/Unsafe/cover.jpg";
    let opaque_entry = "Inbox/Unsafe/memo.bin";
    let corrupt_track = "Inbox/Corrupt/broken.wav";
    let independent = "Inbox/Independent/ready.wav";
    track(&fixture.root.join(unsafe_track), "Unsafe Album", 1, RELEASE)?;
    symlink("song.wav", fixture.root.join(unsafe_entry))?;
    fs::write(fixture.root.join(opaque_entry), b"unknown attachment")?;
    fs::create_dir(fixture.root.join("Inbox/Corrupt"))?;
    fs::write(fixture.root.join(corrupt_track), b"not a WAV")?;
    track(&fixture.root.join(independent), "Ready", 1, OTHER_RELEASE)?;
    let independent_before = identity(&fixture.root.join(independent))?;

    let (job, rows) = fixture.submit(archive("Inbox")).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 1),
        "{rows:?}"
    );
    let moved = row(&rows, independent);
    assert_eq!(moved.actual_path, "Library/Album Artist/Ready/ready.wav");
    assert_eq!(
        identity(&fixture.root.join(&moved.actual_path))?,
        independent_before
    );
    let unsafe_row = row(&rows, unsafe_track);
    assert_eq!(unsafe_row.status, ItemStatus::Updated);
    assert_reason(unsafe_row, "album_merged");
    let details = fixture.details_json(&job, unsafe_track).await?;
    archive_planning::assert_plan(
        &details,
        "Inbox/Unsafe",
        "Library/Album Artist/Unsafe Album",
        "Library/Album Artist/Unsafe Album",
        "merge",
        "retained_entries",
    );
    assert_eq!(
        details["album_plan"]["retained"],
        json!([unsafe_entry, opaque_entry])
    );
    assert_eq!(details["file_errors"], json!([]));
    assert_eq!(
        fs::read_link(fixture.root.join(unsafe_entry))?,
        Path::new("song.wav")
    );
    assert!(!fixture.root.join(unsafe_track).exists());
    assert_eq!(
        unsafe_row.actual_path,
        "Library/Album Artist/Unsafe Album/song.wav"
    );
    assert!(fixture.root.join(&unsafe_row.actual_path).is_file());
    assert_eq!(
        fs::read(fixture.root.join(opaque_entry))?,
        b"unknown attachment"
    );

    let corrupt = row(&rows, corrupt_track);
    assert_eq!(corrupt.status, ItemStatus::Failed);
    assert_eq!(corrupt.reason.as_deref(), Some("read_failed"));
    let details = fixture.details(&job, corrupt_track).await?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("expected read diagnostic: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Read);
    assert!(error.message.contains(corrupt_track), "{error:?}");
    assert!(
        error.message.contains(" · "),
        "missing parser cause: {error:?}"
    );
    Ok(())
}

#[tokio::test]
async fn denied_directory_rename_keeps_move_errno_and_both_archive_paths() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let fixture = Fixture::new().await?;
    let source = "Inbox/Protected";
    let path = "Inbox/Protected/song.wav";
    let target = "Library/Album Artist/Protected";
    track(&fixture.root.join(path), "Protected", 1, RELEASE)?;
    let before = identity(&fixture.root.join(source))?;
    let parent = fixture.root.join("Inbox");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;
    let result = fixture.submit(archive("Inbox")).await;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))?;
    let (job, rows) = result?;
    let item = row(&rows, path);
    assert_eq!(item.status, ItemStatus::Skipped);
    assert_eq!(item.reason.as_deref(), Some("album_archive_conflict"));
    assert_eq!(item.actual_path, path);
    let details = fixture.details(&job, path).await?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("expected rename failure diagnostic: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Move);
    assert!(error.message.contains(source), "{error:?}");
    assert!(error.message.contains(target), "{error:?}");
    assert!(
        error.message.contains("Rename album directory"),
        "{error:?}"
    );
    assert!(error.message.contains("Permission denied"), "{error:?}");
    assert_eq!(identity(&fixture.root.join(source))?, before);
    assert!(!fixture.root.join(target).exists());
    Ok(())
}

#[tokio::test]
async fn missing_album_tags_feed_a_followup_tag_job() -> Result<()> {
    let fixture = Fixture::new().await?;
    let missing = "Inbox/No Tags/untagged.wav";
    write_wav(&fixture.root.join(missing))?;
    let mergeable = "Inbox/Blocked/second.wav";
    track(&fixture.root.join(mergeable), "Blocked", 1, RELEASE)?;
    fs::create_dir_all(fixture.root.join("Library/Album Artist/Blocked"))?;

    let (job, rows) = fixture.submit(archive("Inbox")).await?;
    assert_eq!(
        (job.missing_tags, job.updated, job.skipped, job.failed),
        (1, 1, 1, 0),
        "{rows:?}"
    );
    let merged = row(&rows, mergeable);
    assert_reason(merged, "album_merged");
    assert_eq!(
        merged.actual_path,
        "Library/Album Artist/Blocked/second.wav"
    );
    let item = row(&rows, missing);
    assert_eq!(item.reason.as_deref(), Some("missing_tags"));
    assert!(item.missing.iter().any(|field| field == "album"));
    assert!(fixture.details(&job, missing).await?.file_errors.is_empty());

    let (tag, rows) = fixture
        .submit(json!({"kind":"tag","selection":{"mode":"missing_tags","job_id":job.id}}))
        .await?;
    assert_eq!(tag.directory, "Inbox");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, missing);
    Ok(())
}

#[tokio::test]
async fn existing_managed_external_alias_follows_the_archived_release() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    track(&root.join("Inbox/song.wav"), "Record", 1, RELEASE)?;
    let (grouped, rows) = fixture
        .submit(json!({
            "kind":"group_albums",
            "directory":"Inbox",
            "group_albums":{"destination":"Grouped","release_mode":"link","additional_directory":"Extras"}
        }))
        .await?;
    assert_eq!((grouped.updated, grouped.failed), (1, 0), "{rows:?}");
    let original = row(&rows, "Inbox/song.wav");
    assert_eq!(original.links, ["Extras/Song 1.wav"]);
    let alias = root.join(&original.links[0]);
    let before = fs::read_link(&alias)?;
    assert!(before.is_relative());
    let old_path = root.join(&original.actual_path);
    let old_folder = old_path.parent().context("original grouping folder")?;
    assert_eq!(alias.canonicalize()?, old_path);
    let audio = fs::read(&alias)?;

    let (job, rows) = fixture.submit(archive("Grouped")).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let archived = row(&rows, &original.actual_path);
    assert_eq!(
        archived.actual_path,
        "Library/Album Artist/Record/1-01 - Song 1.wav"
    );
    assert!(!old_folder.exists());
    let after = fs::read_link(&alias)?;
    assert!(after.is_relative());
    assert_ne!(before, after);
    assert_eq!(alias.canonicalize()?, root.join(&archived.actual_path));
    assert_eq!(fs::read(&alias)?, audio);

    track(&root.join("Inbox/later.wav"), "Record", 2, RELEASE)?;
    let (added, rows) = fixture
        .submit(json!({
            "kind":"group_albums",
            "directory":"Inbox",
            "group_albums":{"destination":"Library"}
        }))
        .await?;
    assert_eq!((added.updated, added.failed), (1, 0), "{rows:?}");
    assert_eq!(
        row(&rows, "Inbox/later.wav").actual_path,
        "Library/Album Artist/Record/2-01 - Song 2.wav"
    );
    assert_eq!(fs::read_dir(root.join("Library"))?.count(), 1);

    track(
        &root.join("Inbox/revised.wav"),
        "Revised Record",
        3,
        RELEASE,
    )?;
    let (added, rows) = fixture
        .submit(json!({
            "kind":"group_albums",
            "directory":"Inbox",
            "group_albums":{"destination":"Grouped"}
        }))
        .await?;
    assert_eq!((added.updated, added.failed), (1, 0), "{rows:?}");
    assert_eq!(
        row(&rows, "Inbox/revised.wav").actual_path,
        "Grouped/Revised Record - Album Artist/3-01 - Song 3.wav"
    );
    assert!(!old_folder.exists());
    assert_eq!(alias.canonicalize()?, root.join(&archived.actual_path));
    Ok(())
}

#[tokio::test]
async fn validates_job_payload_and_persists_source_action_on_create_and_update() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    symlink("Library", root.join("Library Alias"))?;
    write_wav(&root.join("Library/extra.wav"))?;
    let outside = fixture.select_files(&["Library/extra.wav"]).await?;
    for (body, code) in [
        (json!({"kind":"archive_albums"}), "invalid_job"),
        (
            json!({"kind":"scan","archive_albums":{"destination":"Library"}}),
            "invalid_job",
        ),
        (
            json!({"kind":"archive_albums","archive_albums":{"destination":"Library","directory_template":"{track}"}}),
            "invalid_template",
        ),
        (
            json!({"kind":"archive_albums","archive_albums":{"destination":"Missing"}}),
            "directory_unavailable",
        ),
        (
            json!({"kind":"archive_albums","archive_albums":{"destination":"Library Alias"}}),
            "directory_unavailable",
        ),
        (
            json!({"kind":"archive_albums","directory":"Inbox","archive_albums":{"destination":"Library"},"selection":outside}),
            "selection_changed",
        ),
        (
            json!({"kind":"archive_albums","archive_albums":{"destination":"Library"},"selection":{"mode":"missing_tags","job_id":"any"}}),
            "invalid_selection",
        ),
    ] {
        assert_eq!(
            fixture.request("POST", "/api/jobs", body).await?,
            (
                if code == "selection_changed" {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                },
                json!({"code":code})
            )
        );
    }

    let mut config = json!({
        "directory":"Inbox",
        "grace_seconds":0,
        "actions":[{"action":{"kind":"archive_albums","archive_albums":{"destination":"Library"}}}]
    });
    let mut malformed = config.clone();
    malformed["actions"][0]["action"] = json!({"kind":"archive_albums"});
    assert_eq!(
        fixture.request("POST", "/api/sources", malformed).await?,
        (StatusCode::BAD_REQUEST, json!({"code":"invalid_source"}))
    );
    let (status, source) = fixture
        .request("POST", "/api/sources", config.clone())
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{source}");
    assert_eq!(
        source["config"]["actions"][0]["action"]["kind"],
        "archive_albums"
    );
    assert_eq!(
        source["config"]["actions"][0]["action"]["archive_albums"]["directory_template"],
        "{album_artist}/{album}"
    );
    let id = source["id"].as_str().context("source id")?;
    let path = format!("/api/sources/{id}");
    let scan = format!("{path}/run/archive_albums");

    config["actions"][0]["action"]["archive_albums"]["directory_template"] = json!("../{album}");
    assert_eq!(
        fixture.request("PUT", &path, config.clone()).await?,
        (StatusCode::BAD_REQUEST, json!({"code":"invalid_template"}))
    );
    config["actions"][0]["action"]["archive_albums"]["directory_template"] = json!("Saved/{album}");
    let (status, source) = fixture.request("PUT", &path, config).await?;
    assert_eq!(status, StatusCode::OK, "{source}");
    assert_eq!(
        source["config"]["actions"][0]["action"]["archive_albums"]["directory_template"],
        "Saved/{album}"
    );

    fs::remove_file(root.join("Library/extra.wav"))?;
    fs::remove_dir(root.join("Library"))?;
    assert_eq!(
        fixture.request("POST", &scan, Value::Null).await?,
        (
            StatusCode::BAD_REQUEST,
            json!({"code":"directory_unavailable"})
        )
    );
    fs::create_dir(root.join("Library"))?;
    let input = "Inbox/Unsorted/song.wav";
    track(&root.join(input), "Source Record", 1, RELEASE)?;
    let (status, response) = fixture.request("POST", &scan, Value::Null).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{response}");
    let queued: Job = serde_json::from_value(response)?;
    assert_eq!(queued.kind, JobKind::ArchiveAlbums);
    let origin = queued.origin.context("source job origin")?;
    assert_eq!(origin.source_id, id);
    assert_eq!(origin.trigger, Trigger::Manual);
    let (job, rows) = fixture.finish(&queued.id).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    assert_eq!(
        row(&rows, input).actual_path,
        "Library/Saved/Source Record/song.wav"
    );
    assert!(root.join(&row(&rows, input).actual_path).is_file());
    assert!(!root.join("Inbox/Unsorted").exists());
    Ok(())
}
