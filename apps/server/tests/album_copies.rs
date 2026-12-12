use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{FileAvailability, FileRecord, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus, JobTrigger},
        organization::ReleaseMode,
        sources::{Source, Trigger},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt;

const SOURCE: &str = "Inbox/input.wav";
const PRIMARY_DIR: &str = "Albums/Original";
const PRIMARY: &str = "Albums/Original/2-04 - Song.wav";
const SECONDARY: &str = "Albums/Collection/Song.wav";
const FIRST_RELEASE: &str = "00000000-0000-4000-8000-000000000001";
const SECOND_RELEASE: &str = "00000000-0000-4000-8000-000000000002";
const LYRICS: &[u8] = b"[00:01.00]One line\n[00:02.00]Another line\n";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
}

impl Fixture {
    async fn new(multiple_releases: bool) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        fs::create_dir_all(root.join("Inbox"))?;
        fs::create_dir(root.join("Albums"))?;
        let source = root.join(SOURCE);
        // RIFF PCM, mono at 8 kHz with eight samples.
        fs::write(
            &source,
            b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
              data\x10\0\0\0\x01\0\x02\0\x03\0\x04\0\x05\0\x06\0\x07\0\x08\0",
        )?;
        let (albums, releases) = if multiple_releases {
            (
                "Original\0Collection",
                format!("{FIRST_RELEASE}\0{SECOND_RELEASE}"),
            )
        } else {
            ("Original", FIRST_RELEASE.to_owned())
        };
        let mut tags = Id3v2Tag::new();
        tags.set_title("Song".into());
        tags.set_album(albums.into());
        tags.set_disk(2);
        tags.set_track(4);
        tags.insert_user_text("MusicBrainz Album Id".into(), releases);
        tags.save_to_path(&source, WriteOptions::default())?;
        fs::write(source.with_extension("lrc"), LYRICS)?;

        let store = Store::connect(&format!("sqlite://{}", base.join("jobs.db").display())).await?;
        const OFFLINE: &str = "http://127.0.0.1:0";
        let app = router(
            Application::start(
                root.clone(),
                store,
                Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
            ),
            base.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
        })
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(route)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{route}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn get<T: DeserializeOwned>(&self, route: &str) -> Result<T> {
        self.request(Method::GET, route, Value::Null, StatusCode::OK)
            .await
    }

    async fn group(&self, directory: &str, mode: Option<&str>) -> Result<(Job, Vec<JobFile>)> {
        let mut options = json!({"destination":"Albums", "additional_directory":null});
        if let Some(mode) = mode {
            options["release_mode"] = json!(mode);
        }
        let queued: Job = self
            .request(
                Method::POST,
                "/api/jobs",
                json!({
                    "kind":"group_albums", "directory":directory, "group_albums":options,
                }),
                StatusCode::ACCEPTED,
            )
            .await?;
        self.finish(&queued.id).await
    }

    async fn finish(&self, id: &str) -> Result<(Job, Vec<JobFile>)> {
        let route = format!("/api/jobs/{id}");
        let job = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let job: Job = self.get(&route).await?;
                if job.status.is_terminal() {
                    ensure!(job.status == JobStatus::Completed, "{job:?}");
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("job {id} did not finish"))??;
        let rows = self
            .get(&format!("{route}/items?include_unchanged=true"))
            .await?;
        Ok((job, rows))
    }

    async fn details(&self, job: &Job, row: &JobFile) -> Result<JobFileDetails> {
        self.get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
            .await
    }
}

fn only_row(rows: &[JobFile]) -> &JobFile {
    let [row] = rows else {
        panic!("expected one result: {rows:?}")
    };
    row
}

#[tokio::test]
async fn first_is_default_and_single_release_copy_adds_nothing() -> Result<()> {
    for (multiple, mode) in [(true, None), (true, Some("first")), (false, Some("copy"))] {
        let fixture = Fixture::new(multiple).await?;
        let (job, rows) = fixture.group("Inbox", mode).await?;
        assert_eq!((job.updated, job.failed), (1, 0), "mode {mode:?}: {rows:?}");
        let row = only_row(&rows);
        assert_eq!(row.result.actual_path, PRIMARY);
        assert!(row.result.links.is_empty());
        assert!(fixture.details(&job, row).await?.copies.is_empty());
        assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 1);
        assert!(!fixture.root.join(SOURCE).exists());
    }
    Ok(())
}

#[tokio::test]
async fn link_creates_a_relative_symlink_for_the_secondary_release() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let (job, rows) = fixture.group("Inbox", Some("link")).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let row = only_row(&rows);
    assert_eq!(row.result.actual_path, PRIMARY);
    assert_eq!(row.result.links, [SECONDARY]);
    let link = fixture.root.join(SECONDARY);
    assert!(fs::read_link(&link)?.is_relative());
    assert_eq!(link.canonicalize()?, fixture.root.join(PRIMARY));
    assert!(fixture.details(&job, row).await?.copies.is_empty());
    Ok(())
}

#[tokio::test]
async fn copy_preserves_audio_and_lyrics_and_publishes_a_distinct_inventory_file() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let original = fs::read(fixture.root.join(SOURCE))?;
    let primary = fixture.root.join(PRIMARY);
    let copy = fixture.root.join(SECONDARY);

    let (job, rows) = fixture.group("Inbox", Some("copy")).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let row = only_row(&rows);
    assert_eq!(row.result.actual_path, PRIMARY);
    assert!(row.result.links.is_empty());
    assert_eq!(row.result.copies, [SECONDARY]);
    let details = fixture.details(&job, row).await?;
    assert_eq!(details.copies, [SECONDARY]);
    assert!(details.file_errors.is_empty());
    assert!(!fixture.root.join(SOURCE).exists());
    for file in [&primary, &copy] {
        assert!(fs::symlink_metadata(file)?.is_file(), "{file:?}");
        assert_eq!(fs::read(file)?, original, "{file:?}");
        assert!(fs::symlink_metadata(file.with_extension("lrc"))?.is_file());
        assert_eq!(fs::read(file.with_extension("lrc"))?, LYRICS);
    }
    let copy_inode = fs::metadata(&copy)?.ino();
    assert_ne!(fs::metadata(&primary)?.ino(), copy_inode);
    assert_ne!(
        fs::metadata(primary.with_extension("lrc"))?.ino(),
        fs::metadata(copy.with_extension("lrc"))?.ino()
    );

    // Read the published inventory directly, before any scan can discover the copy.
    let records: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    assert_eq!(records.len(), 2, "{records:?}");
    let current = |path| {
        records
            .iter()
            .find(|file| file.path == path)
            .with_context(|| format!("inventory is missing {path}: {records:?}"))
    };
    let primary_record = current(PRIMARY)?;
    let secondary_record = current(SECONDARY)?;
    assert_eq!(row.file_id.as_deref(), Some(primary_record.id.as_str()));
    assert_ne!(primary_record.id, secondary_record.id);
    assert_eq!(secondary_record.availability, FileAvailability::Available);
    assert_eq!(
        secondary_record
            .media
            .as_ref()
            .and_then(|media| media.title.as_deref()),
        Some("Song")
    );

    let (rerun, rows) = fixture.group("Albums", Some("copy")).await?;
    assert_eq!(
        (rerun.updated, rerun.unchanged, rerun.failed),
        (0, 2, 0),
        "{rows:?}"
    );
    let mut paths: Vec<_> = rows
        .iter()
        .map(|row| {
            assert_eq!(row.result.status, ItemStatus::Unchanged);
            assert_eq!(row.result.path, row.result.actual_path);
            row.result.path.as_str()
        })
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, [SECONDARY, PRIMARY]);
    assert_eq!(fs::metadata(&copy)?.ino(), copy_inode);
    assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
    for path in [PRIMARY, SECONDARY] {
        assert_eq!(
            fs::read_dir(fixture.root.join(path).parent().unwrap())?.count(),
            2
        );
    }
    Ok(())
}

#[tokio::test]
async fn copy_conflict_keeps_the_foreign_audio_and_lyrics() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let original = fs::read(fixture.root.join(SOURCE))?;
    let (first, _) = fixture.group("Inbox", Some("copy")).await?;
    assert_eq!((first.updated, first.failed), (1, 0));
    let target = fixture.root.join(SECONDARY);
    let lyric = target.with_extension("lrc");
    fs::remove_file(&target)?;
    fs::write(&target, b"foreign audio")?;
    fs::write(&lyric, b"foreign lyrics")?;

    let (job, rows) = fixture.group(PRIMARY_DIR, Some("copy")).await?;
    let row = only_row(&rows);
    assert_eq!(row.result.actual_path, PRIMARY);
    assert_eq!(row.result.reason.as_deref(), Some("album_copy_conflict"));
    let details = fixture.details(&job, row).await?;
    assert!(details.copies.is_empty());
    let [error] = details.file_errors.as_slice() else {
        panic!("expected one copy diagnostic: {details:?}")
    };
    assert_eq!(error.stage, FileErrorStage::Copy);
    assert_eq!(fs::read(&target)?, b"foreign audio");
    assert_eq!(fs::read(&lyric)?, b"foreign lyrics");
    assert_eq!(fs::read(fixture.root.join(PRIMARY))?, original);
    assert_eq!(
        fs::read(fixture.root.join(PRIMARY).with_extension("lrc"))?,
        LYRICS
    );
    Ok(())
}

#[tokio::test]
async fn discovery_runs_the_saved_copy_rule_on_the_scanned_file_id() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let source: Source = fixture.request(Method::POST, "/api/sources", json!({
        "directory":"Inbox", "grace_seconds":0, "watch":false,
        "actions":[{"on_discovery":true, "action":{
            "kind":"group_albums", "group_albums":{"destination":"Albums", "release_mode":"copy"}
        }}]
    }), StatusCode::CREATED).await?;
    let scan: Job = fixture
        .request(
            Method::POST,
            &format!("/api/sources/{}/scan", source.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let (_, discovered) = fixture.finish(&scan.id).await?;
    let discovery = only_row(&discovered);
    assert_eq!(discovery.result.path, SOURCE);
    let file_id = discovery.file_id.as_deref().context("discovered file ID")?;

    let jobs: Vec<Job> = fixture.get("/api/jobs").await?;
    let group = jobs
        .iter()
        .find(|job| {
            job.kind == JobKind::GroupAlbums
                && job.origin.as_ref().is_some_and(|origin| {
                    origin.source_id == source.id && origin.trigger == Trigger::Discovery
                })
        })
        .context("saved Group Albums rule did not run on discovery")?;
    assert_eq!(group.trigger, JobTrigger::Automatic);
    assert_eq!(
        group
            .group_albums
            .as_ref()
            .context("saved group options")?
            .release_mode,
        ReleaseMode::Copy
    );
    let (job, grouped) = fixture.finish(&group.id).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{grouped:?}");
    let row = only_row(&grouped);
    assert_eq!(row.file_id.as_deref(), Some(file_id));
    assert_eq!(
        row.current.as_ref().context("current primary file")?.path,
        PRIMARY
    );
    assert_eq!(fixture.details(&job, row).await?.copies, [SECONDARY]);
    let inventory: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let copy = inventory
        .iter()
        .find(|file| file.path == SECONDARY)
        .context("current copy")?;
    assert_ne!(copy.id, file_id);
    Ok(())
}
