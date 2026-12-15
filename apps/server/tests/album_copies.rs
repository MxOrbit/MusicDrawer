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
        diagnostics::{AlbumAction, FileErrorStage, JobFileDetails},
        inventory::{FileAvailability, FileRecord, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus, JobTrigger},
        organization::ReleaseMode,
        sources::{Source, Trigger},
        stats::JobStatistics,
    },
    http::router,
    infrastructure::{
        filesystem::{identity, links},
        providers::Providers,
        storage::Store,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tower::ServiceExt;

const SOURCE: &str = "Inbox/input.wav";
const PRIMARY_DIR: &str = "Albums/Original";
const PRIMARY: &str = "Albums/Original/2-04 - Song.wav";
const SECONDARY_DIR: &str = "Albums/Collection";
const SECONDARY: &str = "Albums/Collection/Song.wav";
const UNIFIED_PRIMARY: &str = "Albums/Original/CD2/input.wav";
const UNIFIED_SECONDARY: &str = "Albums/Collection/input.wav";
const FIRST_RELEASE: &str = "00000000-0000-4000-8000-000000000001";
const SECOND_RELEASE: &str = "00000000-0000-4000-8000-000000000002";
const LYRICS: &[u8] = b"[00:01.00]One line\n[00:02.00]Another line\n";
const SIDECARS: [(&str, &[u8]); 5] = [
    ("lrc", LYRICS),
    ("en.lrc", b"[00:01.00]English\n"),
    ("zh.SRT", b"1\n00:00:01,000 --> 00:00:02,000\nSubtitle\n"),
    (
        "繁体.ass",
        b"[Events]\nDialogue: 0,0:00:00.00,0:00:02.00,Default\n",
    ),
    ("ja.vtt", b"WEBVTT\n\n00:01.000 --> 00:03.000\nSubtitle\n"),
];

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    store: Store,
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
                store.clone(),
                Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
            ),
            base.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
            store,
        })
    }

    async fn registered_folder(&self, job: &Job, release: &str) -> Result<Option<String>> {
        let scope = self
            .store
            .root_key(&job.id)
            .await?
            .context("job root scope")?;
        Ok(self
            .store
            .album_by_key(&scope, "Albums", &format!("mb:{release}"))
            .await?
            .map(|row| row.directory))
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

    async fn unified(
        &self,
        directory: &str,
        overrides: Value,
        selected: Option<&str>,
    ) -> Result<(Job, Vec<JobFile>)> {
        let mut rule = json!({
            "destination":"Albums", "directory_template":"{album}", "lookup_release_date":false
        });
        rule.as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        let mut request = json!({
            "kind":"archive_music", "directory":directory, "archive_music":{"albums":rule}
        });
        if let Some(id) = selected {
            request["selection"] = json!({"mode":"files","ids":[id]});
        }
        let queued: Job = self
            .request(Method::POST, "/api/jobs", request, StatusCode::ACCEPTED)
            .await?;
        let (job, rows) = self.finish(&queued.id).await?;
        assert_eq!(job.kind, JobKind::ArchiveMusic);
        assert_eq!((job.failed, job.skipped), (0, 0), "{rows:?}");
        assert_eq!(self.stats(&job).await?.network_requests, 0);
        Ok((job, rows))
    }

    fn unit_inodes(&self, path: &str, audio: &[u8]) -> Result<Vec<u64>> {
        let file = self.root.join(path);
        let mut inodes = Vec::new();
        for (entry, bytes) in std::iter::once((file.clone(), audio))
            .chain(SIDECARS.map(|(suffix, content)| (file.with_extension(suffix), content)))
        {
            let metadata = fs::symlink_metadata(&entry)?;
            assert!(metadata.is_file(), "{entry:?}");
            assert_eq!(fs::read(&entry)?, bytes, "{entry:?}");
            inodes.push(metadata.ino());
        }
        Ok(inodes)
    }

    async fn verified_alias(&self, job: &Job, path: &str) -> Result<u64> {
        let link = self.root.join(path);
        assert!(fs::read_link(&link)?.is_relative());
        assert_eq!(link.canonicalize()?, self.root.join(UNIFIED_PRIMARY));
        let scope = self.store.root_key(&job.id).await?.context("job root")?;
        let record = self
            .store
            .managed_link(&scope, path)
            .await?
            .context("managed alias")?;
        assert_eq!(record.target_path, UNIFIED_PRIMARY);
        let receipt: links::Receipt = serde_json::from_str(&record.receipt)?;
        assert_eq!(receipt.link_path(), path);
        assert!(links::verify(
            &self.root,
            &receipt,
            UNIFIED_PRIMARY,
            &identity(&self.root, UNIFIED_PRIMARY)?
        )?);
        Ok(fs::symlink_metadata(link)?.ino())
    }

    fn add_translations(&self) -> Result<()> {
        for (suffix, content) in SIDECARS {
            fs::write(self.root.join(SOURCE).with_extension(suffix), content)?;
        }
        Ok(())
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

    async fn stats(&self, job: &Job) -> Result<JobStatistics> {
        self.get(&format!("/api/jobs/{}/stats", job.id)).await
    }
}

fn only_row(rows: &[JobFile]) -> &JobFile {
    let [row] = rows else {
        panic!("expected one result: {rows:?}")
    };
    row
}

#[tokio::test]
async fn unified_default_links_and_explicit_extra_follow_the_primary_unit() -> Result<()> {
    for extra in [false, true] {
        let fixture = Fixture::new(true).await?;
        fixture.add_translations()?;
        let audio = fs::read(fixture.root.join(SOURCE))?;
        let original = fixture.unit_inodes(SOURCE, &audio)?;
        let mut links = vec![UNIFIED_SECONDARY];
        let options = if extra {
            fs::create_dir(fixture.root.join("Extra"))?;
            links.push("Extra/input.wav");
            json!({"release_mode":"link","additional_directory":"Extra"})
        } else {
            json!({})
        };
        let (job, rows) = fixture.unified("Inbox", options.clone(), None).await?;
        let row = only_row(&rows);
        assert_eq!(job.updated, 1, "{rows:?}");
        assert_eq!(
            job.archive_music
                .as_ref()
                .unwrap()
                .albums
                .as_ref()
                .unwrap()
                .release_mode,
            ReleaseMode::Link
        );
        assert_eq!(row.result.actual_path, UNIFIED_PRIMARY);
        assert_eq!(row.result.links, links);
        assert!(fixture.details(&job, row).await?.copies.is_empty());
        assert_eq!(fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?, original);
        assert!(!fixture.root.join(SOURCE).exists());
        for (suffix, _) in SIDECARS {
            assert!(!fixture.root.join(SOURCE).with_extension(suffix).exists());
        }
        assert_eq!(
            fixture
                .registered_folder(&job, FIRST_RELEASE)
                .await?
                .as_deref(),
            Some(PRIMARY_DIR)
        );
        assert_eq!(fixture.registered_folder(&job, SECOND_RELEASE).await?, None);
        let records: Vec<FileRecord> = fixture.get("/api/library/files").await?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].path, UNIFIED_PRIMARY);
        assert_eq!(row.file_id.as_ref(), Some(&records[0].id));
        let mut aliases = Vec::new();
        for link in &links {
            aliases.push((*link, fixture.verified_alias(&job, link).await?));
        }

        let (again, rows) = fixture.unified("Albums", options, None).await?;
        assert_eq!((again.updated, again.unchanged), (0, 1), "{rows:?}");
        assert_eq!(only_row(&rows).file_id, row.file_id);
        for (path, inode) in aliases {
            assert_eq!(fixture.verified_alias(&again, path).await?, inode);
        }
        assert_eq!(fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?, original);
        assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
        assert_eq!(
            fixture.registered_folder(&again, SECOND_RELEASE).await?,
            None
        );
    }
    Ok(())
}

#[tokio::test]
async fn unified_copy_reruns_then_selected_secondary_keeps_its_own_release() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    fixture.add_translations()?;
    let audio = fs::read(fixture.root.join(SOURCE))?;
    let original = fixture.unit_inodes(SOURCE, &audio)?;
    let options = json!({"release_mode":"copy"});
    let (job, rows) = fixture.unified("Inbox", options.clone(), None).await?;
    let row = only_row(&rows);
    assert_eq!(row.result.status, ItemStatus::Updated);
    assert_eq!(row.result.actual_path, UNIFIED_PRIMARY);
    assert!(row.result.links.is_empty());
    assert_eq!(row.result.copies, [UNIFIED_SECONDARY]);
    let details = fixture.details(&job, row).await?;
    assert_eq!(details.copies, [UNIFIED_SECONDARY]);
    assert!(details.file_errors.is_empty());
    assert_eq!(fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?, original);
    let copied = fixture.unit_inodes(UNIFIED_SECONDARY, &audio)?;
    assert!(copied.iter().all(|inode| !original.contains(inode)));
    let inventory: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    assert_eq!(inventory.len(), 2);
    let copy = inventory
        .iter()
        .find(|file| file.path == UNIFIED_SECONDARY)
        .context("secondary copy")?;
    assert_eq!(copy.availability, FileAvailability::Available);
    assert_ne!(row.file_id.as_ref(), Some(&copy.id));
    assert_eq!(
        fixture
            .registered_folder(&job, SECOND_RELEASE)
            .await?
            .as_deref(),
        Some(SECONDARY_DIR)
    );

    let (again, rows) = fixture.unified("Albums", options, None).await?;
    assert_eq!((again.updated, again.unchanged), (0, 2), "{rows:?}");
    for file in &inventory {
        let result = rows
            .iter()
            .find(|row| row.file_id.as_ref() == Some(&file.id))
            .context("rerun file ID")?;
        assert_eq!(result.result.actual_path, file.path);
        assert_eq!(result.result.status, ItemStatus::Unchanged);
    }
    assert_eq!(fixture.unit_inodes(UNIFIED_SECONDARY, &audio)?, copied);
    assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
    fs::create_dir(fixture.root.join("Saved"))?;
    let (selected, rows) = fixture
        .unified(
            "Albums",
            json!({"destination":"Saved","release_mode":"copy"}),
            Some(&copy.id),
        )
        .await?;
    let moved = only_row(&rows);
    assert_eq!(moved.result.status, ItemStatus::Updated);
    assert_eq!(moved.file_id.as_ref(), Some(&copy.id));
    assert_eq!(moved.result.path, UNIFIED_SECONDARY);
    assert_eq!(moved.result.actual_path, "Saved/Collection/input.wav");
    assert_eq!(
        moved.current.as_ref().unwrap().path,
        moved.result.actual_path
    );
    assert!(moved.result.copies.is_empty() && moved.result.links.is_empty());
    assert_eq!(
        fixture.unit_inodes(&moved.result.actual_path, &audio)?,
        copied
    );
    assert_eq!(fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?, original);
    assert!(!fixture.root.join(UNIFIED_SECONDARY).exists());
    assert_eq!(fs::read_dir(fixture.root.join("Saved"))?.count(), 1);
    let scope = fixture
        .store
        .root_key(&selected.id)
        .await?
        .context("selected job root")?;
    let saved = fixture
        .store
        .album_by_path(&scope, "saved/collection")
        .await?
        .context("saved registry")?;
    assert_eq!(saved.release_key, format!("mb:{SECOND_RELEASE}"));
    assert_eq!(saved.directory, "Saved/Collection");
    assert_eq!(
        fixture.registered_folder(&selected, SECOND_RELEASE).await?,
        None
    );
    assert_eq!(
        fixture
            .registered_folder(&selected, FIRST_RELEASE)
            .await?
            .as_deref(),
        Some(PRIMARY_DIR)
    );
    Ok(())
}

#[tokio::test]
async fn unified_selected_copy_keeps_the_old_registration_while_another_member_remains()
-> Result<()> {
    let fixture = Fixture::new(true).await?;
    let (job, _) = fixture
        .unified("Inbox", json!({"release_mode":"copy"}), None)
        .await?;
    let inventory: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let copy = inventory
        .iter()
        .find(|file| file.path == UNIFIED_SECONDARY)
        .context("secondary copy")?;
    let peer = fixture.root.join("Albums/Collection/peer.wav");
    fs::copy(fixture.root.join(UNIFIED_SECONDARY), &peer)?;
    let peer_inode = fs::metadata(&peer)?.ino();
    let scope = fixture.store.root_key(&job.id).await?.context("job root")?;
    let previous = fixture
        .store
        .album_by_path(&scope, "albums/collection")
        .await?
        .context("original secondary registration")?;
    fs::create_dir(fixture.root.join("Saved"))?;
    let (_, rows) = fixture
        .unified(
            "Albums",
            json!({"destination":"Saved","release_mode":"copy"}),
            Some(&copy.id),
        )
        .await?;
    assert_eq!(
        only_row(&rows).result.actual_path,
        "Saved/Collection/input.wav"
    );
    assert_eq!(fs::metadata(&peer)?.ino(), peer_inode);
    assert_eq!(
        fixture
            .store
            .album_by_path(&scope, "albums/collection")
            .await?,
        Some(previous)
    );
    Ok(())
}

#[tokio::test]
async fn unified_recreated_input_directory_is_a_distinct_physical_set() -> Result<()> {
    let fixture = Fixture::new(false).await?;
    let seed = fixture.root.join(SOURCE);
    let mut audio = fs::read(&seed)?;
    fs::rename(&seed, fixture._temp.path().join("seed.wav"))?;
    fs::rename(
        seed.with_extension("lrc"),
        fixture._temp.path().join("seed.lrc"),
    )?;
    let offset = audio
        .windows(8)
        .position(|bytes| bytes == b"data\x10\0\0\0")
        .context("PCM chunk")?
        + 8;
    let options = json!({"merge_albums":false});
    let source = fixture.root.join("Inbox/Rip");
    let mut sources = Vec::<fs::File>::new();
    let mut outputs = Vec::new();
    for (sample, folder) in [(1, PRIMARY_DIR), (2, "Albums/Original (2)")] {
        fs::create_dir(&source)?;
        let directory = fs::File::open(&source)?;
        if let Some(first) = sources.first() {
            assert_ne!(first.metadata()?.ino(), directory.metadata()?.ino());
        }
        sources.push(directory);
        audio[offset..offset + 16].fill(sample);
        for name in ["1.wav", "2.wav"] {
            fs::write(source.join(name), &audio)?;
        }
        fs::write(source.join("book.pdf"), [sample])?;
        let (job, rows) = fixture.unified("Inbox", options.clone(), None).await?;
        assert_eq!((job.updated, rows.len()), (2, 2), "{rows:?}");
        assert!(!source.exists());
        let scope = fixture.store.root_key(&job.id).await?.context("job root")?;
        let mappings = fixture
            .store
            .album_candidates(&scope, "Albums", "original")
            .await?;
        assert_eq!(mappings.len(), sources.len());
        assert!(
            mappings
                .iter()
                .all(|row| row.release_key == format!("mb:{FIRST_RELEASE}"))
        );
        assert!(mappings.iter().any(|row| row.directory == folder));
        for name in ["1.wav", "2.wav"] {
            let target = format!("{folder}/CD2/{name}");
            let row = rows
                .iter()
                .find(|row| row.result.actual_path == target)
                .context("physical set output")?;
            let path = fixture.root.join(&target);
            assert_eq!(fs::read(&path)?, audio);
            outputs.push((
                target,
                row.file_id.clone(),
                fs::metadata(path)?.ino(),
                audio.clone(),
            ));
        }
    }
    let (again, rows) = fixture.unified("Albums", options, None).await?;
    assert_eq!((again.updated, again.unchanged), (0, 4), "{rows:?}");
    for (target, id, inode, contents) in outputs {
        let row = rows
            .iter()
            .find(|row| row.result.path == target)
            .context("settled track")?;
        assert_eq!(row.file_id, id);
        assert_eq!(row.result.actual_path, target);
        assert_eq!(fs::metadata(fixture.root.join(&target))?.ino(), inode);
        assert_eq!(fs::read(fixture.root.join(target))?, contents);
    }
    for (sample, folder) in [(1, PRIMARY_DIR), (2, "Albums/Original (2)")] {
        assert_eq!(
            fs::read(fixture.root.join(folder).join("book.pdf"))?,
            [sample]
        );
    }
    Ok(())
}

#[tokio::test]
async fn unified_independent_homonymous_releases_keep_distinct_ids_and_paths() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    fixture.add_translations()?;
    let mut tags = Id3v2Tag::new();
    tags.set_title("Song".into());
    tags.set_album("Original\0Original".into());
    tags.set_disk(2);
    tags.set_track(4);
    tags.insert_user_text(
        "MusicBrainz Album Id".into(),
        format!("{FIRST_RELEASE}\0{SECOND_RELEASE}"),
    );
    tags.save_to_path(fixture.root.join(SOURCE), WriteOptions::default())?;
    let audio = fs::read(fixture.root.join(SOURCE))?;
    let options = json!({"release_mode":"copy","merge_albums":false});
    let (job, rows) = fixture.unified("Inbox", options.clone(), None).await?;
    let row = only_row(&rows);
    let alternate = "Albums/Original (2)/input.wav";
    assert_eq!(row.result.actual_path, UNIFIED_PRIMARY);
    assert_eq!(row.result.copies, [alternate]);
    let plan = fixture
        .details(&job, row)
        .await?
        .album_plan
        .context("disambiguation")?;
    assert_eq!(plan.action, AlbumAction::Disambiguate);
    assert_eq!(plan.proposed, PRIMARY_DIR);
    assert_eq!(plan.target, "Albums/Original (2)");
    let first = fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?;
    let second = fixture.unit_inodes(alternate, &audio)?;
    assert!(second.iter().all(|inode| !first.contains(inode)));
    let scope = fixture
        .store
        .root_key(&job.id)
        .await?
        .context("independent job root")?;
    let (again, rows) = fixture.unified("Albums", options, None).await?;
    assert_eq!((again.updated, again.unchanged), (0, 2), "{rows:?}");
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].file_id, rows[1].file_id);
    for (path, directory, release) in [
        (UNIFIED_PRIMARY, PRIMARY_DIR, FIRST_RELEASE),
        (alternate, "Albums/Original (2)", SECOND_RELEASE),
    ] {
        let item = rows
            .iter()
            .find(|row| row.result.path == path)
            .context("independent result")?;
        assert_eq!(item.result.actual_path, path);
        assert!(item.file_id.is_some());
        let evidence = fixture
            .store
            .album_by_path(&scope, &directory.to_lowercase())
            .await?
            .context("independent mapping")?;
        assert_eq!(evidence.release_key, format!("mb:{release}"));
        assert_eq!(evidence.directory, directory);
    }
    assert_eq!(fixture.unit_inodes(UNIFIED_PRIMARY, &audio)?, first);
    assert_eq!(fixture.unit_inodes(alternate, &audio)?, second);
    assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
    Ok(())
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
    let stats = fixture.stats(&job).await?;
    assert_eq!(
        (stats.processed_files, stats.processed_albums),
        (1, Some(1))
    );
    assert_eq!(
        fixture
            .registered_folder(&job, FIRST_RELEASE)
            .await?
            .as_deref(),
        Some(PRIMARY_DIR),
    );
    assert_eq!(fixture.registered_folder(&job, SECOND_RELEASE).await?, None);
    let link_inode = fs::symlink_metadata(&link)?.ino();
    let (rerun, rows) = fixture.group("Albums", Some("link")).await?;
    assert_eq!((rerun.updated, rerun.unchanged, rerun.failed), (0, 1, 0));
    assert_eq!(only_row(&rows).result.links, [SECONDARY]);
    assert_eq!(fs::symlink_metadata(&link)?.ino(), link_inode);
    assert_eq!(fixture.registered_folder(&job, SECOND_RELEASE).await?, None);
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
    assert_eq!(
        fixture
            .registered_folder(&job, FIRST_RELEASE)
            .await?
            .as_deref(),
        Some(PRIMARY_DIR),
    );
    assert_eq!(
        fixture
            .registered_folder(&job, SECOND_RELEASE)
            .await?
            .as_deref(),
        Some(SECONDARY_DIR),
    );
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
    let stats = fixture.stats(&job).await?;
    assert_eq!(
        (stats.processed_files, stats.processed_albums),
        (1, Some(2))
    );
    assert_eq!(stats.network_requests, 0);
    assert!(stats.providers.is_empty());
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
async fn selected_group_copy_carries_all_languages_and_preserves_the_unselected_owner() -> Result<()>
{
    let fixture = Fixture::new(true).await?;
    fixture.add_translations()?;
    let input = fixture.root.join(SOURCE);
    let sibling = input.with_extension("flac");
    fs::write(&sibling, b"unselected audio")?;
    let sibling_inode = fs::metadata(&sibling)?.ino();
    let other = input.with_file_name("input (Live).lrc");
    fs::write(&other, b"unrelated")?;
    let _: Value = fixture
        .request(
            Method::POST,
            "/api/library/scan-file",
            json!({"path":SOURCE}),
            StatusCode::OK,
        )
        .await?;
    let files: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let file = files
        .iter()
        .find(|file| file.path == SOURCE)
        .context("selected WAV")?;
    let queued: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            json!({
                "kind":"group_albums", "directory":"Inbox",
                "selection":{"mode":"files","ids":[file.id]},
                "group_albums":{"destination":"Albums","release_mode":"copy"}
            }),
            StatusCode::ACCEPTED,
        )
        .await?;
    let (job, rows) = fixture.finish(&queued.id).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    assert_eq!(only_row(&rows).result.copies, [SECONDARY]);
    assert_eq!(fs::metadata(&sibling)?.ino(), sibling_inode);
    assert_eq!(fs::read(sibling)?, b"unselected audio");
    assert_eq!(fs::read(other)?, b"unrelated");
    assert!(!input.exists());
    let mut copies = Vec::new();
    for (suffix, content) in SIDECARS {
        let mut inodes = std::collections::HashSet::new();
        for audio in [SOURCE, PRIMARY, SECONDARY] {
            let path = fixture.root.join(audio).with_extension(suffix);
            assert_eq!(fs::read(&path)?, content, "{path:?}");
            let metadata = fs::symlink_metadata(&path)?;
            assert!(metadata.is_file());
            assert!(inodes.insert(metadata.ino()), "{path:?}");
            copies.push((path, metadata.ino()));
        }
    }
    let (again, rows) = fixture.group("Albums", Some("copy")).await?;
    assert_eq!((again.unchanged, again.failed), (2, 0), "{rows:?}");
    for (path, inode) in copies {
        assert_eq!(fs::metadata(&path)?.ino(), inode, "{path:?}");
    }
    for folder in [PRIMARY_DIR, SECONDARY_DIR] {
        assert_eq!(
            fs::read_dir(fixture.root.join(folder))?.count(),
            SIDECARS.len() + 1
        );
    }
    Ok(())
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn cancelled_copy() -> Result<(tempfile::TempDir, PathBuf, String, String, u64)> {
    runtime()?.block_on(async {
        let fixture = Fixture::new(true).await?;
        fixture.add_translations()?;
        let url = format!(
            "sqlite://{}",
            fixture._temp.path().join("jobs.db").display()
        );
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query(
            "CREATE TRIGGER defer_copy BEFORE INSERT ON inventory_files
             WHEN NEW.path = 'Albums/Collection/Song.wav'
             BEGIN SELECT RAISE(ABORT, 'interrupt album copy receipt'); END",
        )
        .execute(&mut db)
        .await?;
        db.close().await?;
        let queued: Job = fixture
            .request(
                Method::POST,
                "/api/jobs",
                json!({"kind":"group_albums","directory":"Inbox",
                   "group_albums":{"destination":"Albums","release_mode":"copy"}}),
                StatusCode::ACCEPTED,
            )
            .await?;
        let copy = fixture.root.join(SECONDARY);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !copy.is_file() || !fixture.store.deferred_file(&queued.id, SOURCE).await? {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        for (suffix, bytes) in SIDECARS {
            assert_eq!(fs::read(copy.with_extension(suffix))?, bytes);
        }
        let route = format!("/api/jobs/{}", queued.id);
        let _: Job = fixture
            .request(
                Method::POST,
                &format!("{route}/cancel"),
                json!({}),
                StatusCode::ACCEPTED,
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.get::<Job>(&route).await?.status != JobStatus::Cancelled {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        assert!(fixture.store.next_intent(&queued.id, None).await?.is_some());
        anyhow::Ok((
            fixture._temp,
            fixture.root,
            url,
            queued.id,
            fs::metadata(copy)?.ino(),
        ))
    })
}

#[test]
fn cancelled_copy_keeps_a_verified_prefix_until_explicit_resume() -> Result<()> {
    let (temp, root, url, id, inode) = cancelled_copy()?;
    let copy = root.join(SECONDARY);
    // Reconstruct a crash after the first publication in filename order.
    let lyrics = copy.with_extension("en.lrc");
    let first = fs::metadata(&lyrics)?.ino();
    for (suffix, _) in SIDECARS {
        if suffix != "en.lrc" {
            fs::rename(copy.with_extension(suffix), temp.path().join(suffix))?;
        }
    }
    runtime()?.block_on(async {
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("DROP TRIGGER defer_copy")
            .execute(&mut db)
            .await?;
        db.close().await?;
        let store = Store::connect(&url).await?;
        const OFFLINE: &str = "http://127.0.0.1:0";
        let app = router(
            Application::start(
                root.clone(),
                store.clone(),
                Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
            ),
            temp.path().join("web"),
        );
        let fixture = Fixture {
            root,
            app,
            store,
            _temp: temp,
        };
        let route = format!("/api/jobs/{id}");
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.store.items(&id, 0, 1, None).await?.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        assert!(fixture.store.next_intent(&id, None).await?.is_some());
        assert_eq!(
            fixture.get::<Job>(&route).await?.status,
            JobStatus::Cancelled
        );
        assert!(!copy.with_extension("ja.vtt").exists());
        let _: Job = fixture
            .request(
                Method::POST,
                &format!("{route}/resume"),
                json!({}),
                StatusCode::ACCEPTED,
            )
            .await?;
        let done = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let job = fixture.get::<Job>(&route).await?;
                if job.status.is_terminal() {
                    return anyhow::Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert_eq!(
            (done.status, done.updated, done.failed),
            (JobStatus::Completed, 1, 0)
        );
        assert!(fixture.store.next_intent(&id, None).await?.is_none());
        assert_eq!(fs::metadata(&copy)?.ino(), inode);
        assert_eq!(fs::metadata(&lyrics)?.ino(), first);
        for (suffix, bytes) in SIDECARS {
            assert_eq!(fs::read(copy.with_extension(suffix))?, bytes);
        }
        Ok(())
    })
}

#[test]
fn cancelled_group_replays_only_proven_multilingual_outputs_after_restart() -> Result<()> {
    let (temp, root, url, id, inode) = cancelled_copy()?;
    let copy = root.join(SECONDARY);
    let missing = copy.with_extension("ja.vtt");
    fs::rename(&missing, temp.path().join("removed.vtt"))?;
    let replaced = copy.with_extension("en.lrc");
    fs::rename(&replaced, temp.path().join("replaced.lrc"))?;
    fs::write(&replaced, b"external lyrics")?;
    let replaced_inode = fs::metadata(&replaced)?.ino();
    runtime()?.block_on(async {
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("DROP TRIGGER defer_copy")
            .execute(&mut db)
            .await?;
        db.close().await?;
        let store = Store::connect(&url).await?;
        const OFFLINE: &str = "http://127.0.0.1:0";
        let _app = Application::start(
            root.clone(),
            store.clone(),
            Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.next_intent(&id, None).await?.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let job = store.snapshot(&id).await?.context("cancelled job")?;
        assert_eq!(job.status, JobStatus::Cancelled);
        assert_eq!((job.failed, job.updated), (1, 0));
        let scope = store.root_key(&id).await?.context("inventory root")?;
        assert!(store.inventory_path(&scope, SECONDARY).await?.is_some());
        assert_eq!(fs::metadata(&copy)?.ino(), inode);
        assert!(!missing.exists());
        assert_eq!(fs::metadata(&replaced)?.ino(), replaced_inode);
        assert_eq!(fs::read(replaced)?, b"external lyrics");
        for (suffix, bytes) in SIDECARS {
            assert_eq!(fs::read(root.join(PRIMARY).with_extension(suffix))?, bytes);
        }
        Ok(())
    })
}

#[tokio::test]
async fn regroup_in_first_or_link_mode_leaves_a_registered_independent_copy_in_place() -> Result<()>
{
    let fixture = Fixture::new(true).await?;
    let original = fs::read(fixture.root.join(SOURCE))?;
    let (grouped, _) = fixture.group("Inbox", Some("copy")).await?;
    assert_eq!((grouped.updated, grouped.failed), (1, 0));
    let primary = fixture.root.join(PRIMARY);
    let secondary = fixture.root.join(SECONDARY);
    let primary_inode = fs::metadata(&primary)?.ino();
    let copy_inode = fs::metadata(&secondary)?.ino();
    let records: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let copy = records
        .iter()
        .find(|record| record.path == SECONDARY)
        .unwrap();
    let other_destination = fixture.root.join("Another Library");
    fs::create_dir(&other_destination)?;

    for mode in ["first", "link"] {
        let selected: Job = fixture
            .request(
                Method::POST,
                "/api/jobs",
                json!({
                    "kind":"group_albums", "directory":SECONDARY_DIR,
                    "selection":{"mode":"files","ids":[copy.id]},
                    "group_albums":{"destination":"Another Library","release_mode":mode}
                }),
                StatusCode::ACCEPTED,
            )
            .await?;
        let (job, rows) = fixture.finish(&selected.id).await?;
        assert_eq!((job.updated, job.unchanged, job.failed), (0, 1, 0));
        assert_eq!(only_row(&rows).result.actual_path, SECONDARY);
        assert_eq!(fs::read_dir(&other_destination)?.count(), 0);
        let (job, rows) = fixture.group("Albums", Some(mode)).await?;
        assert_eq!(
            (job.updated, job.unchanged, job.skipped, job.failed),
            (0, 2, 0, 0),
            "{mode}: {rows:?}"
        );
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.result.status, ItemStatus::Unchanged);
            assert_eq!(row.result.path, row.result.actual_path);
            assert!(row.result.links.is_empty());
            assert!(row.result.copies.is_empty());
            let before = records
                .iter()
                .find(|file| file.path == row.result.path)
                .context("original file record")?;
            assert_eq!(row.file_id.as_deref(), Some(before.id.as_str()));
        }
        assert_eq!(fs::symlink_metadata(&primary)?.ino(), primary_inode);
        assert_eq!(fs::symlink_metadata(&secondary)?.ino(), copy_inode);
        assert_eq!(fs::read(&primary)?, original);
        assert_eq!(fs::read(&secondary)?, original);
        assert_eq!(fs::read(secondary.with_extension("lrc"))?, LYRICS);
        assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
        assert_eq!(fs::read_dir(fixture.root.join(PRIMARY_DIR))?.count(), 2);
        assert_eq!(fs::read_dir(fixture.root.join(SECONDARY_DIR))?.count(), 2);
    }
    fs::rename(&primary, fixture.root.join("Inbox/relocated.wav"))?;
    fs::rename(
        primary.with_extension("lrc"),
        fixture.root.join("Inbox/relocated.lrc"),
    )?;
    let (job, rows) = fixture.group("Albums", Some("first")).await?;
    assert_eq!((job.updated, job.unchanged, job.failed), (0, 1, 0));
    assert_eq!(only_row(&rows).result.actual_path, SECONDARY);
    assert!(!primary.exists());
    assert_eq!(fs::symlink_metadata(&secondary)?.ino(), copy_inode);
    Ok(())
}

#[tokio::test]
async fn archive_uses_the_registered_secondary_release_of_an_independent_copy() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let original = fs::read(fixture.root.join(SOURCE))?;
    let (grouped, _) = fixture.group("Inbox", Some("copy")).await?;
    assert_eq!((grouped.updated, grouped.failed), (1, 0));
    let copy_inode = fs::metadata(fixture.root.join(SECONDARY))?.ino();
    let records: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let copy = records
        .iter()
        .find(|record| record.path == SECONDARY)
        .context("copied file inventory")?;
    fs::create_dir(fixture.root.join("Saved"))?;
    let archived: Job = fixture.request(
        Method::POST,
        "/api/jobs",
        json!({
            "kind":"archive_albums", "directory":SECONDARY_DIR,
            "archive_albums":{
                "destination":"Saved", "directory_template":"{album}", "lookup_release_date":false
            }
        }),
        StatusCode::ACCEPTED,
    ).await?;
    let (job, rows) = fixture.finish(&archived.id).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let row = only_row(&rows);
    assert_eq!(row.file_id.as_deref(), Some(copy.id.as_str()));
    assert_eq!(row.result.actual_path, "Saved/Collection/Song.wav");
    let target = fixture.root.join(&row.result.actual_path);
    assert_eq!(fs::symlink_metadata(&target)?.ino(), copy_inode);
    assert_eq!(fs::read(&target)?, original);
    assert_eq!(fs::read(target.with_extension("lrc"))?, LYRICS);
    assert_eq!(fs::read(fixture.root.join(PRIMARY))?, original);
    assert!(!fixture.root.join("Saved/Original").exists());
    assert!(!fixture.root.join(SECONDARY_DIR).exists());
    let scope = fixture
        .store
        .root_key(&job.id)
        .await?
        .context("archive job root scope")?;
    let confirmed = fixture
        .store
        .album_by_key(&scope, "Saved", &format!("mb:{SECOND_RELEASE}"))
        .await?
        .context("secondary registry at archive destination")?;
    assert_eq!(confirmed.directory, "Saved/Collection");
    assert!(
        fixture
            .store
            .album_by_key(&scope, "Saved", &format!("mb:{FIRST_RELEASE}"))
            .await?
            .is_none()
    );
    assert_eq!(
        fixture
            .registered_folder(&grouped, FIRST_RELEASE)
            .await?
            .as_deref(),
        Some(PRIMARY_DIR)
    );
    assert_eq!(
        fixture.registered_folder(&grouped, SECOND_RELEASE).await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn homonymous_releases_of_one_track_keep_separate_destinations_on_rerun() -> Result<()> {
    const OTHER_FOLDER: &str = "Albums/Original (2)";
    const OTHER_TRACK: &str = "Albums/Original (2)/Song.wav";
    for mode in ["link", "copy"] {
        let fixture = Fixture::new(true).await?;
        let mut tags = Id3v2Tag::new();
        tags.set_title("Song".into());
        tags.set_album("Original\0Original".into());
        tags.set_disk(2);
        tags.set_track(4);
        tags.insert_user_text(
            "MusicBrainz Album Id".into(),
            format!("{FIRST_RELEASE}\0{SECOND_RELEASE}"),
        );
        tags.save_to_path(fixture.root.join(SOURCE), WriteOptions::default())?;
        let (job, rows) = fixture.group("Inbox", Some(mode)).await?;
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{rows:?}"
        );
        let row = only_row(&rows);
        let path = fixture.root.join(OTHER_TRACK);
        let inode = fs::symlink_metadata(&path)?.ino();
        assert_eq!(row.result.actual_path, PRIMARY);
        let plan = fixture
            .details(&job, row)
            .await?
            .album_plan
            .context("secondary placement plan")?;
        assert_eq!(plan.action, AlbumAction::Disambiguate);
        assert_eq!(plan.target, OTHER_FOLDER);
        assert_eq!(plan.source, "Inbox");
        assert_eq!(row.result.reason.as_deref(), Some("album_disambiguated"));

        let (rerun, rows) = fixture.group("Albums", Some(mode)).await?;
        assert_eq!(
            (rerun.updated, rerun.skipped, rerun.failed),
            (0, 0, 0),
            "{rows:?}"
        );
        assert_eq!(fs::symlink_metadata(&path)?.ino(), inode);
        assert_eq!(fs::read_dir(fixture.root.join("Albums"))?.count(), 2);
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

#[tokio::test]
async fn a_primary_join_and_an_adjusted_secondary_share_one_filterable_result() -> Result<()> {
    for mode in ["link", "copy"] {
        let fixture = Fixture::new(true).await?;
        for (folder, title, id) in [
            (PRIMARY_DIR, "Original", FIRST_RELEASE),
            (
                SECONDARY_DIR,
                "Collection",
                "00000000-0000-4000-8000-000000000003",
            ),
        ] {
            let dir = fixture.root.join(folder);
            fs::create_dir(&dir)?;
            let occupant = dir.join("Existing.wav");
            fs::copy(fixture.root.join(SOURCE), &occupant)?;
            let mut tags = Id3v2Tag::new();
            tags.set_title("Existing".into());
            tags.set_album(title.into());
            tags.insert_user_text("MusicBrainz Album Id".into(), id.into());
            tags.save_to_path(occupant, WriteOptions::default())?;
        }
        let (job, rows) = fixture.group("Inbox", Some(mode)).await?;
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{rows:?}"
        );
        let row = only_row(&rows);
        assert_eq!(row.result.reason.as_deref(), Some("album_joined"));
        assert_eq!(row.result.other_reasons, ["album_disambiguated"]);
        let details = fixture.details(&job, row).await?;
        assert_eq!(details.album_plan.unwrap().target, PRIMARY_DIR);
        assert_eq!(details.other_album_plans.len(), 1);
        assert_eq!(details.other_album_plans[0].target, "Albums/Collection (2)");
        let base = format!("/api/jobs/{}", job.id);
        let counts: Value = fixture.get(&format!("{base}/reason-counts")).await?;
        for reason in ["album_joined", "album_disambiguated"] {
            assert_eq!(counts[reason], 1);
            let filtered: Vec<JobFile> = fixture
                .get(&format!("{base}/items?reason={reason}"))
                .await?;
            assert_eq!(only_row(&filtered).file_id, row.file_id);
            let selected: Value = fixture
                .request(
                    Method::POST,
                    &format!("{base}/selection"),
                    json!({"reason":reason}),
                    StatusCode::OK,
                )
                .await?;
            assert_eq!(selected["ids"], json!([row.file_id]));
        }
    }
    Ok(())
}
