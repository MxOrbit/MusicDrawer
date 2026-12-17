use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use lofty::{
    config::WriteOptions,
    file::TaggedFileExt,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunStatus;
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{FileRecord, FileResult, JobFile},
        jobs::{CancelPreview, ItemStatus, Job, JobKind, JobStatus},
        organization::ReleaseMode,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "albums/shared_lyrics.rs"]
mod shared_lyrics;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    store: Store,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_timeout(Duration::from_secs(30 * 60)).await
    }

    async fn with_timeout(timeout: Duration) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("Music");
        for directory in ["Inbox", "Albums", "Extras"] {
            fs::create_dir_all(root.join(directory))?;
        }
        let url = format!("sqlite://{}", parent.join("jobs.db").display());
        let store = Store::connect(&url).await?;
        let app = router(
            Application::start_with_file_busy_timeout(
                root.clone(),
                store.clone(),
                Providers::new()?,
                timeout,
            ),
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
        let body = serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "{method} {path} returned {status}: {}",
                String::from_utf8_lossy(&bytes)
            )
        })?;
        Ok((status, body))
    }

    async fn submit(&self, body: Value) -> Result<(Job, Vec<FileResult>)> {
        self.submit_expecting(body, JobStatus::Completed).await
    }

    async fn submit_expecting(
        &self,
        body: Value,
        expected: JobStatus,
    ) -> Result<(Job, Vec<FileResult>)> {
        let (status, response) = self.request("POST", "/api/jobs", body).await?;
        ensure!(
            status == StatusCode::ACCEPTED,
            "submit: {status} {response}"
        );
        self.finish_expecting(&serde_json::from_value::<Job>(response)?.id, expected)
            .await
    }

    async fn cancel(&self, id: &str) -> Result<()> {
        let route = format!("/api/jobs/{id}/cancel");
        let (status, body) = self
            .request("GET", &format!("{route}-preview?scope=run"), Value::Null)
            .await?;
        ensure!(status == StatusCode::OK, "cancel preview: {status} {body}");
        let preview: CancelPreview = serde_json::from_value(body)?;
        let (status, body) = self
            .request(
                "POST",
                &route,
                json!({"scope": "run", "confirmation": preview}),
            )
            .await?;
        ensure!(status == StatusCode::ACCEPTED, "cancel: {status} {body}");
        Ok(())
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
        self.finish_expecting(id, JobStatus::Completed).await
    }

    async fn finish_expecting(
        &self,
        id: &str,
        expected: JobStatus,
    ) -> Result<(Job, Vec<FileResult>)> {
        let path = format!("/api/jobs/{id}");
        let job = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, body) = self.request("GET", &path, Value::Null).await?;
                ensure!(status == StatusCode::OK, "get job: {status} {body}");
                let job: Job = serde_json::from_value(body)?;
                if job.run_status.state.is_terminal() {
                    let expected_run = RunStatus::from(expected);
                    ensure!(
                        (job.run_status.state, job.run_status.result)
                            == (expected_run.state, expected_run.result),
                        "expected {expected:?}: {job:?}"
                    );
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

    async fn details(&self, job: &Job, source: &str) -> Result<JobFileDetails> {
        let route = format!("/api/jobs/{}/items", job.id);
        let (status, body) = self.request("GET", &route, Value::Null).await?;
        ensure!(status == StatusCode::OK, "get rows: {status} {body}");
        let rows: Vec<JobFile> = serde_json::from_value(body)?;
        let row = rows
            .iter()
            .find(|row| row.result.path == source)
            .context("missing result row")?;
        let (status, body) = self
            .request("GET", &format!("{route}/{}/details", row.id), Value::Null)
            .await?;
        ensure!(status == StatusCode::OK, "get details: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }
}

#[tokio::test]
async fn group_archive_and_rename_report_real_permission_failures() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let fixture = Fixture::new().await?;
    const SOURCE: &str = "Inbox/one.wav";
    let audio = fixture.root.join(SOURCE);
    album_track(&audio, "First", 1, 1)?;
    let original = fs::read(&audio)?;
    fs::write(audio.with_extension("lrc"), b"[00:01.00]First")?;
    let albums = fixture.root.join("Albums");
    let inbox = fixture.root.join("Inbox");

    // The destination can be opened, but checking a child requires search permission.
    fs::set_permissions(&albums, fs::Permissions::from_mode(0o444))?;
    let result = fixture
        .submit_expecting(group("Inbox"), JobStatus::Failed)
        .await;
    fs::set_permissions(&albums, fs::Permissions::from_mode(0o755))?;
    let (job, rows) = result?;
    assert_eq!((job.updated, job.skipped, job.failed), (0, 0, 1));
    let probe = row(&rows, SOURCE);
    assert_eq!(probe.status, ItemStatus::Failed);
    assert_eq!(probe.reason.as_deref(), Some("directory_unavailable"));
    assert_eq!(probe.actual_path, SOURCE);
    let details = fixture.details(&job, SOURCE).await?;
    let [error] = details.file_errors.as_slice() else {
        panic!("expected one destination probe error: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Plan);
    assert!(error.message.contains("Albums/Record - Album Artist"));
    assert!(
        error
            .message
            .contains(&rustix::io::Errno::ACCESS.to_string())
    );

    let cases = [
        (
            group("Inbox"),
            &albums,
            "archive_failed",
            "Create archive destination directory",
            "Albums/Record - Album Artist",
        ),
        (
            json!({"kind":"archive_music","directory":"Inbox","archive_music":{"tracks":{
                "destination":"Albums","directory_template":"{artist}","include_album_tracks":true
            }}}),
            &albums,
            "archive_failed",
            "Create archive destination directory",
            "Albums/Track Artist",
        ),
        (
            json!({"kind":"archive_music","directory":"Inbox","archive_music":{"tracks":{
                "filename_template":"{title}","include_album_tracks":true
            }}}),
            &inbox,
            "archive_failed",
            "Move audio",
            "Inbox/First.wav",
        ),
    ];
    for (request, protected, reason, operation, destination) in cases {
        fs::set_permissions(protected, fs::Permissions::from_mode(0o555))?;
        let result = fixture.submit_expecting(request, JobStatus::Failed).await;
        fs::set_permissions(protected, fs::Permissions::from_mode(0o755))?;
        let (job, rows) = result?;
        assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
        let result = row(&rows, SOURCE);
        assert_eq!(result.status, ItemStatus::Failed);
        assert_eq!(result.reason.as_deref(), Some(reason));
        assert_eq!(result.actual_path, SOURCE);
        let details = fixture.details(&job, SOURCE).await?;
        let [error] = details.file_errors.as_slice() else {
            panic!("expected one filesystem error: {details:?}");
        };
        assert_eq!(error.stage, FileErrorStage::Move);
        assert!(error.message.contains(operation), "{error:?}");
        assert!(error.message.contains(destination), "{error:?}");
        assert!(
            error
                .message
                .contains(&rustix::io::Errno::ACCESS.to_string()),
            "{error:?}"
        );
        assert!(!error.message.contains(fixture.root.to_str().unwrap()));
        assert_eq!(fs::read(&audio)?, original);
        assert_eq!(fs::read(audio.with_extension("lrc"))?, b"[00:01.00]First");
        assert!(!fixture.root.join(destination).exists());
    }
    Ok(())
}

#[tokio::test]
async fn group_joins_an_unregistered_folder_with_only_attachments() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    let target = "Albums/Record - Album Artist";
    fs::create_dir(root.join(target))?;
    fs::create_dir(root.join(target).join("Unrecognized"))?;
    fs::write(root.join(target).join("notes.txt"), b"album notes")?;
    album_track(&root.join("Inbox/one.wav"), "First", 1, 1)?;
    let (job, rows) = fixture.submit(group("Inbox")).await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    assert_eq!(rows[0].actual_path, format!("{target}/1-01 - First.wav"));
    assert_eq!(
        fs::read(root.join(target).join("notes.txt"))?,
        b"album notes"
    );
    assert!(root.join(target).join("Unrecognized").is_dir());
    assert_eq!(fs::read_dir(root.join("Albums"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn group_releases_a_stale_registration_without_removing_its_old_directory() -> Result<()> {
    const RELEASE: &str = "00000000-0000-4000-8000-000000000011";
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    release_track(
        &root.join("Inbox/one.wav"),
        album_tags("First", 1, 1),
        RELEASE,
    )?;
    let (job, rows) = fixture.submit(group("Inbox")).await?;
    let grouped = root.join(&rows[0].actual_path);
    let old_dir = grouped.parent().context("old directory")?;
    fs::write(old_dir.join("notes.txt"), b"keep this")?;
    let outside = root.join("Extras/original.wav");
    let original = fs::read(&grouped)?;
    fs::rename(&grouped, &outside)?;

    let mut tags = album_tags("Next", 1, 2);
    tags.set_album("Corrected Title".into());
    release_track(&root.join("Inbox/two.wav"), tags, RELEASE)?;
    let (next, rows) = fixture.submit(group("Inbox")).await?;
    assert_eq!((next.updated, next.failed), (1, 0));
    let new_folder = "Albums/Corrected Title - Album Artist";
    assert_eq!(rows[0].actual_path, format!("{new_folder}/1-02 - Next.wav"));
    assert_eq!(fs::read(&outside)?, original);
    assert_eq!(fs::read(old_dir.join("notes.txt"))?, b"keep this");
    let scope = fixture
        .store
        .root_key(&job.id)
        .await?
        .context("job root scope")?;
    let row = fixture
        .store
        .album_by_container(&scope, "Albums", &format!("mb:{RELEASE}"), None)
        .await?
        .context("confirmed new location")?;
    assert_eq!(row.directory, new_folder);
    Ok(())
}

#[tokio::test]
async fn a_refused_physical_write_does_not_register_an_empty_release_folder() -> Result<()> {
    const RELEASE: &str = "00000000-0000-4000-8000-000000000011";
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    let target = "Albums/Record - Album Artist";
    fs::create_dir(root.join(target))?;
    fs::write(
        root.join(target).join("1-01 - First.lrc"),
        b"foreign lyrics",
    )?;
    release_track(
        &root.join("Inbox/one.wav"),
        album_tags("First", 1, 1),
        RELEASE,
    )?;
    fs::write(root.join("Inbox/notes.txt"), b"source lyrics")?;
    symlink("notes.txt", root.join("Inbox/one.lrc"))?;
    let (job, rows) = fixture
        .submit_expecting(group("Inbox"), JobStatus::Failed)
        .await?;
    assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
    assert_eq!(rows[0].reason.as_deref(), Some("read_failed"));
    assert_eq!(rows[0].actual_path, "Inbox/one.wav");
    let scope = fixture
        .store
        .root_key(&job.id)
        .await?
        .context("job root scope")?;
    assert_eq!(
        fixture
            .store
            .album_by_container(&scope, "Albums", &format!("mb:{RELEASE}"), None)
            .await?,
        None,
    );
    assert_eq!(fs::read(root.join("Inbox/one.lrc"))?, b"source lyrics");
    assert_eq!(
        fs::read(root.join(target).join("1-01 - First.lrc"))?,
        b"foreign lyrics"
    );

    fs::remove_file(root.join(target).join("1-01 - First.lrc"))?;
    fs::remove_file(root.join("Inbox/one.lrc"))?;
    fs::rename(root.join("Inbox/notes.txt"), root.join("Inbox/one.lrc"))?;
    let (job, rows) = fixture.submit(group("Inbox")).await?;
    assert_eq!((job.updated, job.failed), (1, 0));
    assert_eq!(rows[0].actual_path, format!("{target}/1-01 - First.wav"));
    assert_eq!(
        fixture
            .store
            .album_by_container(&scope, "Albums", &format!("mb:{RELEASE}"), None)
            .await?
            .map(|row| row.directory)
            .as_deref(),
        Some(target),
    );
    Ok(())
}

#[tokio::test]
async fn a_saved_group_plan_rechecks_a_new_release_at_its_target() -> Result<()> {
    const RELEASE: &str = "00000000-0000-4000-8000-000000000011";
    const FOREIGN: &str = "00000000-0000-4000-8000-000000000022";
    const SOURCE: &str = "Inbox/one.wav";
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    release_track(&root.join(SOURCE), album_tags("First", 1, 1), RELEASE)?;
    let original = fs::read(root.join(SOURCE))?;
    let albums = fs::File::open(root.join("Albums"))?;
    flock(&albums, FlockOperation::NonBlockingLockExclusive)?;
    let (status, response) = fixture.request("POST", "/api/jobs", group("Inbox")).await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "submit: {status} {response}"
    );
    let job: Job = serde_json::from_value(response)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.store.deferred_file(&job.id, SOURCE).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let (_, intent) = fixture
        .store
        .next_intent(&job.id, None)
        .await?
        .context("saved group plan")?;
    assert!(intent.contains("Albums/Record - Album Artist/1-01 - First.wav"));
    let foreign_dir = root.join("Albums/Record - Album Artist");
    fs::create_dir(&foreign_dir)?;
    let foreign = foreign_dir.join("1-01 - First.wav");
    release_track(&foreign, album_tags("First", 1, 1), FOREIGN)?;
    let foreign_bytes = fs::read(&foreign)?;
    flock(&albums, FlockOperation::Unlock)?;

    let (job, rows) = fixture.finish(&job.id).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let item = row(&rows, SOURCE);
    assert_eq!(
        item.actual_path,
        "Albums/Record - Album Artist (2)/1-01 - First.wav"
    );
    assert_eq!(item.reason.as_deref(), Some("album_disambiguated"));
    assert_eq!(fs::read(root.join(&item.actual_path))?, original);
    assert_eq!(fs::read(foreign)?, foreign_bytes);
    assert!(!root.join(SOURCE).exists());
    Ok(())
}

#[tokio::test]
async fn in_place_archive_reserves_a_filename_occupied_by_a_lyric() -> Result<()> {
    let fixture = Fixture::new().await?;
    const SOURCE: &str = "Inbox/one.wav";
    let audio = fixture.root.join(SOURCE);
    album_track(&audio, "First", 1, 1)?;
    let original = fs::read(&audio)?;
    let lyric = fixture.root.join("Inbox/First.LRC");
    fs::write(&lyric, b"existing lyric")?;
    let (rename, rows) = fixture
        .submit(json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}
        }))
        .await?;
    assert_eq!(rows[0].status, ItemStatus::Updated);
    assert_eq!(rows[0].actual_path, "Inbox/First (2).wav");
    assert!(fixture.details(&rename, SOURCE).await?.collision_kept);
    assert_eq!(fs::read(&lyric)?, b"existing lyric");
    assert_eq!(fs::read(fixture.root.join(&rows[0].actual_path))?, original);
    Ok(())
}

fn write_wav(path: &Path) -> Result<()> {
    // Mono 8 kHz PCM with eight silent samples.
    let data = b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
                 data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    fs::write(path, data)?;
    Ok(())
}

fn album_tags(title: &str, disc: u32, track: u32) -> Tag {
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist("Track Artist".into());
    tag.set_album("Record".into());
    tag.insert_text(ItemKey::AlbumArtist, "Album Artist".into());
    tag.set_disk(disc);
    tag.set_track(track);
    tag
}

fn album_track(path: &Path, title: &str, disc: u32, track: u32) -> Result<()> {
    write_wav(path)?;
    album_tags(title, disc, track).save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn release_track(path: &Path, tag: Tag, release_id: &str) -> Result<()> {
    write_wav(path)?;
    let mut id3 = Id3v2Tag::from(tag);
    id3.insert_user_text("MusicBrainz Album Id".into(), release_id.into());
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn group(directory: &str) -> Value {
    json!({
        "kind":"archive_music",
        "directory":directory,
        "archive_music":{"albums":{"directory_template":"{album} - {album_artist}", "disc_mode":"flat", "filename_template":"{disc}-{track} - {title}", "lookup_release_date":false, "release_mode":"first", "destination":"Albums"}}
    })
}

fn row<'a>(rows: &'a [FileResult], path: &str) -> &'a FileResult {
    rows.iter()
        .find(|item| item.path == path)
        .unwrap_or_else(|| {
            panic!("missing result for {path}: {rows:?}");
        })
}

#[tokio::test]
async fn whole_directory_builds_an_album_and_leaves_untagged_audio_in_place() -> Result<()> {
    let fixture = Fixture::new().await?;
    let original = fixture.root.join("Inbox/loose-name.wav");
    album_track(&original, "First", 1, 1)?;
    let original_bytes = fs::read(&original)?;
    fs::write(original.with_extension("lrc"), b"[00:01.00]First")?;
    let unknown = fixture.root.join("Inbox/unknown.wav");
    write_wav(&unknown)?;
    let unknown_bytes = fs::read(&unknown)?;

    let (job, rows) = fixture.submit(group("Inbox")).await?;
    assert_eq!(job.kind, JobKind::ArchiveMusic);
    let options = job
        .archive_music
        .and_then(|options| options.albums)
        .context("album rule in durable snapshot")?;
    assert_eq!(options.destination.as_deref(), Some("Albums"));
    assert_eq!(options.release_mode, ReleaseMode::First);
    assert_eq!(options.additional_directory, None);
    assert_eq!((job.updated, job.missing_tags, job.failed), (1, 0, 0));
    let moved = row(&rows, "Inbox/loose-name.wav");
    assert_eq!(moved.status, ItemStatus::Updated);
    assert!(moved.links.is_empty());
    let destination = fixture.root.join(&moved.actual_path);
    assert_eq!(fs::read(&destination)?, original_bytes);
    assert_eq!(
        fs::read(destination.with_extension("lrc"))?,
        b"[00:01.00]First"
    );
    assert!(!original.exists());
    assert!(!original.with_extension("lrc").exists());
    assert_eq!(fs::read_dir(fixture.root.join("Extras"))?.count(), 0);

    assert_eq!(fs::read(&unknown)?, unknown_bytes);
    Ok(())
}

#[tokio::test]
async fn explicit_partial_album_preserves_disc_positions_and_numbers_collision() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    fs::create_dir(root.join("Inbox/Strays"))?;
    album_track(&root.join("Inbox/one.wav"), "First", 1, 1)?;
    album_track(&root.join("Inbox/Strays/two.wav"), "Second", 2, 3)?;
    album_track(&root.join("Inbox/unselected.wav"), "Third", 2, 4)?;
    let unselected = fs::read(root.join("Inbox/unselected.wav"))?;
    let mut input = group("Inbox");
    input["selection"] = fixture
        .select_files(&["Inbox/one.wav", "Inbox/Strays/two.wav"])
        .await?;
    let (job, rows) = fixture.submit(input).await?;
    assert_eq!((job.updated, job.failed), (2, 0));
    assert_eq!(rows.len(), 2);
    let first = Path::new(&row(&rows, "Inbox/one.wav").actual_path);
    let second = Path::new(&row(&rows, "Inbox/Strays/two.wav").actual_path);
    assert_eq!(first.parent(), second.parent());
    assert!(first.starts_with("Albums"));
    assert_eq!(second.file_name().unwrap(), "2-03 - Second.wav");
    assert!(root.join(first).is_file());
    assert!(root.join(second).is_file());
    assert_eq!(fs::read(root.join("Inbox/unselected.wav"))?, unselected);
    assert!(rows.iter().all(|item| item.links.is_empty()));

    let (rerun, rows) = fixture.submit(group("Albums")).await?;
    assert_eq!((rerun.updated, rerun.unchanged, rerun.failed), (0, 2, 0));
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|item| item.path == item.actual_path));

    let occupied = fs::read(root.join(second))?;
    let newcomer = root.join("Inbox/collision.wav");
    fs::write(&newcomer, &occupied)?;
    let mut file = lofty::read_from_path(&newcomer)?;
    let tag = file.primary_tag_mut().context("collision fixture tags")?;
    tag.set_comment("Independent copy".into());
    tag.save_to_path(&newcomer, WriteOptions::default())?;
    let newcomer_bytes = fs::read(&newcomer)?;
    assert_ne!(occupied, newcomer_bytes);
    let mut collision = group("Inbox");
    collision["selection"] = fixture.select_files(&["Inbox/collision.wav"]).await?;
    let (job, rows) = fixture.submit(collision).await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    let item = row(&rows, "Inbox/collision.wav");
    let numbered = second.with_file_name("2-03 - Second (2).wav");
    assert_eq!(Path::new(&item.actual_path), numbered);
    assert!(fixture.details(&job, &item.path).await?.collision_kept);
    assert_eq!(fs::read(root.join(&numbered))?, newcomer_bytes);
    assert_eq!(fs::read(root.join(second))?, occupied);
    assert!(!newcomer.exists());

    fs::remove_file(root.join(second))?;
    let (retry, rows) = fixture.submit(group("Albums")).await?;
    assert_eq!((retry.updated, retry.unchanged, retry.failed), (0, 2, 0));
    assert!(rows.iter().all(|item| item.path == item.actual_path));
    assert_eq!(fs::read(root.join(&numbered))?, newcomer_bytes);
    assert!(!root.join(second).exists());
    Ok(())
}

#[tokio::test]
async fn identical_tracks_keep_both_lyrics_and_skip_a_reserved_number() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    let album = root.join("Albums/Record - Album Artist");
    fs::create_dir(&album)?;
    let original = album.join("1-01 - First.wav");
    album_track(&original, "First", 1, 1)?;
    let bytes = fs::read(&original)?;
    fs::write(original.with_extension("lrc"), b"original lyric")?;
    fs::write(album.join("1-01 - First (2).LrC"), b"occupied")?;
    fs::write(root.join("Inbox/incoming.wav"), &bytes)?;
    fs::write(root.join("Inbox/incoming.lrc"), b"new lyric")?;
    let (job, rows) = fixture.submit(group("Inbox")).await?;
    assert_eq!((job.updated, job.failed, job.skipped), (1, 0, 0));
    let result = row(&rows, "Inbox/incoming.wav");
    assert!(fixture.details(&job, &result.path).await?.collision_kept);
    let numbered = album.join("1-01 - First (3).wav");
    assert_eq!(root.join(&result.actual_path), numbered);
    assert_eq!(fs::read(&numbered)?, bytes);
    assert_eq!(fs::read(numbered.with_extension("lrc"))?, b"new lyric");
    assert_eq!(fs::read(&original)?, bytes);
    assert_eq!(fs::read(original.with_extension("lrc"))?, b"original lyric");
    assert_eq!(fs::read(album.join("1-01 - First (2).LrC"))?, b"occupied");
    let (repeat, _) = fixture.submit(group("Albums")).await?;
    assert_eq!((repeat.unchanged, repeat.updated, repeat.failed), (2, 0, 0));
    assert_eq!(fs::read_dir(album)?.count(), 5);
    Ok(())
}

#[tokio::test]
async fn explicit_extra_link_survives_rename_and_is_skipped_by_discovery() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = &fixture.root;
    album_track(&root.join("Inbox/one.wav"), "First", 1, 1)?;
    let mut input = group("Inbox");
    input["archive_music"]["albums"]["release_mode"] = json!("link");
    input["archive_music"]["albums"]["additional_directory"] = json!("Extras");
    let (job, rows) = fixture.submit(input.clone()).await?;
    assert_eq!((job.updated, job.failed), (1, 0));
    let grouped = row(&rows, "Inbox/one.wav");
    assert_eq!(grouped.links.len(), 1);
    let primary = root.join(&grouped.actual_path);
    let alias = root.join(&grouped.links[0]);
    assert_eq!(alias.parent(), Some(root.join("Extras").as_path()));
    let relative_target = fs::read_link(&alias)?;
    assert!(relative_target.is_relative());
    assert_eq!(alias.canonicalize()?, primary);
    let audio = fs::read(&primary)?;

    input["directory"] = json!("Albums");
    let (rerun, rows) = fixture.submit(input.clone()).await?;
    assert_eq!((rerun.updated, rerun.unchanged, rerun.failed), (0, 1, 0));
    assert_eq!(rows[0].links, grouped.links);
    assert_eq!(fs::read_link(&alias)?, relative_target);

    let release_folder = Path::new(&grouped.actual_path)
        .parent()
        .context("grouped release folder")?;
    input["archive_music"]["albums"]["additional_directory"] = json!(release_folder);
    let (rerun, rows) = fixture.submit(input).await?;
    assert_eq!((rerun.updated, rerun.unchanged, rerun.failed), (0, 1, 0));
    assert!(row(&rows, &grouped.actual_path).links.is_empty());
    assert_eq!(fs::read_dir(root.join(release_folder))?.count(), 1);
    assert_eq!(fs::read_link(&alias)?, relative_target);

    let (job, rows) = fixture
        .submit(json!({
            "kind":"archive_music",
            "directory":"Albums",
            "archive_music":{"tracks":{"include_album_tracks":true,"filename_template":"Renamed - {title}"}}
        }))
        .await?;
    assert_eq!((job.updated, job.failed), (1, 0));
    let renamed = root.join(&rows[0].actual_path);
    assert_ne!(renamed, primary);
    assert!(!primary.exists());
    assert!(fs::read_link(&alias)?.is_relative());
    assert_eq!(alias.canonicalize()?, renamed);
    assert_eq!(fs::read(&alias)?, audio);

    let (_, rows) = fixture.submit(json!({"kind":"scan"})).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, renamed.strip_prefix(root)?.to_str().unwrap());
    Ok(())
}
