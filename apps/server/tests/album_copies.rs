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
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{AlbumAction, JobFileDetails},
        inventory::{FileAvailability, FileRecord, JobFile},
        jobs::{ItemStatus, Job, JobKind},
        organization::{ArchiveMode, ReleaseMode},
        sources::Source,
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
use tower::ServiceExt;

#[path = "sources/plans.rs"]
mod source_plans;
use source_plans::{inline_step, plan, run_path, source_config};

const SOURCE: &str = "Inbox/input.wav";
const PRIMARY_DIR: &str = "Albums/Original";
const SECONDARY_DIR: &str = "Albums/Collection";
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
            .album_by_container(&scope, "Albums", &format!("mb:{release}"), None)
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
                if job.run_status.state.is_terminal() {
                    ensure!(
                        job.run_status.result == Some(RunResult::Succeeded),
                        "{job:?}"
                    );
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
async fn queued_releases_and_companions_keep_the_original_rule_after_an_edit() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    for mode in ["copy", "link"] {
        let fixture = Fixture::new(true).await?;
        let root = &fixture.root;
        let source = root.join(SOURCE);
        let original = fs::read(&source)?;
        let book = root.join("Inbox/book.pdf");
        fs::write(&book, b"source book")?;
        for folder in [PRIMARY_DIR, SECONDARY_DIR, "Next"] {
            fs::create_dir(root.join(folder))?;
            fs::write(root.join(folder).join("book.pdf"), b"occupied")?;
        }
        let config = |output: &str, destination: &str, conflict: &str, releases: &str| {
            json!({"kind":"archive_music","archive_music":{"albums":{
                "directory_template":"{album}", "lookup_release_date":false,
                "destination":destination, "output":output, "conflict":conflict,
                "release_mode":releases
            }}})
        };
        let rule: Value = fixture
            .request(
                Method::POST,
                "/api/rules",
                json!({"name":"Both editions","config":config(mode, "Albums", "keep_both", "link")}),
                StatusCode::CREATED,
            )
            .await?;
        let step = json!({"id":"archive","mode":"full",
            "task":{"kind":"rule","rule_id":rule["id"],"task_kind":"archive_music"}});
        let folder: Source = fixture
            .request(
                Method::POST,
                "/api/sources",
                source_config("Inbox", 0, [plan("archive", [step])]),
                StatusCode::CREATED,
            )
            .await?;
        let lock = fs::File::open(&source)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let queued: Job = fixture
            .request(
                Method::POST,
                &run_path(&folder, "archive", "daily"),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let updated: Value = fixture
            .request(
                Method::PUT,
                &format!("/api/rules/{}", rule["id"].as_str().unwrap()),
                json!({"version":rule["version"], "name":"One edition",
                    "config":config("link", "Next", "skip", "first")}),
                StatusCode::OK,
            )
            .await?;
        assert_eq!(updated["affected_runs"], json!([queued.id]));
        flock(&lock, FlockOperation::Unlock)?;
        let (job, _) = fixture.finish(&queued.id).await?;
        assert_eq!((job.updated, job.failed), (1, 0));
        assert_eq!(fs::read(&source)?, original);
        assert_eq!(fs::read_dir(root.join("Next"))?.count(), 1);
        for (track, album) in [
            (UNIFIED_PRIMARY, PRIMARY_DIR),
            (UNIFIED_SECONDARY, SECONDARY_DIR),
        ] {
            let target = root.join(track);
            let directory = root.join(album);
            assert_eq!(fs::read(directory.join("book.pdf"))?, b"occupied");
            for (output, input) in [
                (target.clone(), source.clone()),
                (target.with_extension("lrc"), source.with_extension("lrc")),
                (directory.join("book (2).pdf"), book.clone()),
            ] {
                assert_eq!(fs::read(&output)?, fs::read(&input)?, "{output:?}");
                if mode == "link" {
                    assert!(fs::read_link(&output)?.is_relative());
                    assert_eq!(output.canonicalize()?, input);
                } else {
                    assert!(fs::symlink_metadata(&output)?.is_file());
                    assert_ne!(fs::metadata(output)?.ino(), fs::metadata(input)?.ino());
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn database_archive_plan_copies_the_scanned_file_and_keeps_its_primary_id() -> Result<()> {
    let fixture = Fixture::new(true).await?;
    let copy = inline_step(
        "copy",
        json!({
            "kind":"archive_music",
            "archive_music":{"albums":{
                "directory_template":"{album}", "lookup_release_date":false,
                "destination":"Albums", "release_mode":"copy"
            }}
        }),
        "database",
    );
    let scan_step = json!({"id":"scan","task":{"kind":"scan"},"mode":"whole_directory"});
    let source: Source = fixture
        .request(
            Method::POST,
            "/api/sources",
            source_config(
                "Inbox",
                0,
                [plan("scan", [scan_step]), plan("copy", [copy])],
            ),
            StatusCode::CREATED,
        )
        .await?;
    let scan: Job = fixture
        .request(
            Method::POST,
            &run_path(&source, "scan", "daily"),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let (_, discovered) = fixture.finish(&scan.id).await?;
    let discovery = only_row(&discovered);
    assert_eq!(discovery.result.path, SOURCE);
    let file_id = discovery.file_id.as_deref().context("discovered file ID")?;

    let group: Job = fixture
        .request(
            Method::POST,
            &run_path(&source, "copy", "daily"),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    assert_eq!(group.kind, JobKind::ArchiveMusic);
    let options = group.archive_music.as_ref().context("archive options")?;
    assert_eq!(options.mode, ArchiveMode::Database);
    assert_eq!(
        options.albums.as_ref().context("album rule")?.release_mode,
        ReleaseMode::Copy
    );
    let (job, grouped) = fixture.finish(&group.id).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{grouped:?}");
    let row = only_row(&grouped);
    assert_eq!(row.file_id.as_deref(), Some(file_id));
    assert_eq!(
        row.current.as_ref().context("current primary file")?.path,
        UNIFIED_PRIMARY
    );
    assert_eq!(
        fixture.details(&job, row).await?.copies,
        [UNIFIED_SECONDARY]
    );
    let inventory: Vec<FileRecord> = fixture.get("/api/library/files").await?;
    let copy = inventory
        .iter()
        .find(|file| file.path == UNIFIED_SECONDARY)
        .context("current copy")?;
    assert_ne!(copy.id, file_id);
    assert_eq!(
        fs::read(fixture.root.join(UNIFIED_SECONDARY).with_extension("lrc"))?,
        LYRICS
    );
    Ok(())
}
