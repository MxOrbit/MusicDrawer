use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::*;
use crate::{
    application::{queued, root_key},
    domain::{jobs::JobStatus, sources::FileScope},
    infrastructure::{
        filesystem,
        providers::Providers,
        storage::{ArchiveCheckpoint, Store},
    },
};

fn write_wav(path: &Path, fill: u8) -> Result<()> {
    let audio = [fill; 160];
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

fn application(root: PathBuf, store: Store) -> Result<Application> {
    Ok(Application {
        inventory_root: Some(Arc::from(root_key(&root)?)),
        root: Arc::new(root),
        telemetry: crate::application::telemetry::Telemetry::new(store.clone()),
        store,
        queue: crate::application::queue::Queue::new(Duration::ZERO),
        activity: Default::default(),
        wake: Default::default(),
        providers: Arc::new(Providers::new()?),
        album_lookups: Default::default(),
        refinement_reads: Arc::new(tokio::sync::Semaphore::new(1)),
        cleanup_grace_ms: 0,
        reload_sources: mpsc::channel(1).0,
        reload_listeners: mpsc::channel(1).0,
        mutation: Default::default(),
        shutdown: Default::default(),
    })
}

#[tokio::test]
async fn event_scope_scan_sweeps_only_authorized_missing_inputs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let key = root_key(&root)?;
    let app = application(root.clone(), Store::connect("sqlite::memory:").await?)?;
    fs::create_dir_all(root.join("Inbox/A/Sub"))?;
    let paths = [
        "Inbox/A/a.wav",
        "Inbox/A/b.wav",
        "Inbox/A/Sub/c.wav",
        "Inbox/A/secret.wav",
    ];
    for path in paths {
        write_wav(&root.join(path), 1)?;
    }
    let scan = |scope, paths: &[&str]| {
        let mut job = queued(JobKind::Scan, "Inbox".into())
            .unwrap()
            .with_file_event(scope, paths);
        job.status = JobStatus::Running;
        job
    };
    let initial = scan(FileScope::Source, &["Inbox"]);
    app.store.create_scoped(&initial, &key).await?;
    app.run_library_scan(&initial, None).await?;
    for path in paths {
        assert!(
            app.store.inventory_path(&key, path).await?.is_some(),
            "{path}"
        );
        fs::remove_file(root.join(path))?;
    }
    for (scope, selected, remaining) in [
        (FileScope::Unit, vec![], 4),
        (FileScope::Unit, vec![paths[0]], 3),
        (FileScope::Folder, vec!["Inbox/A"], 2),
        (FileScope::Tree, vec!["Inbox/A"], 1),
    ] {
        let mut job = scan(scope, &selected);
        job.origin
            .as_mut()
            .unwrap()
            .ignore
            .push("secret.wav".into());
        app.store.create_scoped(&job, &key).await?;
        app.run_library_scan(&job, None).await?;
        for (index, path) in paths.iter().enumerate() {
            assert_eq!(
                app.store.inventory_path(&key, path).await?.is_some(),
                index >= paths.len() - remaining,
                "{scope:?} {path}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn event_scope_archive_writes_external_output_without_enrolling_its_neighbors() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let app = application(root.clone(), Store::connect("sqlite::memory:").await?)?;
    fs::create_dir(root.join("Inbox"))?;
    fs::create_dir(root.join("Library"))?;
    let original = "Inbox/one.wav";
    for (i, path) in [original, "Inbox/two.wav", "Library/previous.wav"]
        .iter()
        .enumerate()
    {
        write_wav(&root.join(path), i as u8)?;
    }
    fs::write(root.join("Inbox/one.zh.lrc"), b"[00:01]lyric")?;
    let mut job = queued(JobKind::ArchiveMusic, "Inbox".into())?
        .with_file_event(FileScope::Unit, &[original]);
    job.archive_music = Some(serde_json::from_str(
        r#"{"mode":"full","tracks":{"destination":"Library","directory_template":"New","output":"move"}}"#,
    )?);
    job.status = JobStatus::Running;
    let key = root_key(&root)?;
    app.store.create_scoped(&job, &key).await?;
    app.run_music_archive(&job).await?;
    assert!(root.join("Library/New/one.wav").exists());
    assert!(root.join("Library/New/one.zh.lrc").exists());
    for path in ["Inbox/two.wav", "Library/previous.wav"] {
        assert!(root.join(path).exists());
        assert!(app.store.inventory_path(&key, path).await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn lyrics_lock_moves_originals_and_keeps_skipped_merge_donors() -> Result<()> {
    use crate::domain::tagging::TagField;
    use lofty::{
        config::WriteOptions,
        id3::v2::Id3v2Tag,
        prelude::{Accessor, TagExt},
    };

    for locked in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let key = root_key(&root)?;
        let app = application(root.clone(), Store::connect("sqlite::memory:").await?)?;
        fs::create_dir(root.join("Inbox"))?;
        fs::create_dir(root.join("Library"))?;
        let winner = "Inbox/raw.wav";
        let donor = "Inbox/donor.wav";
        write_wav(&root.join(winner), 1)?;
        let mut tags = Id3v2Tag::new();
        tags.set_title("Song".into());
        tags.set_artist("Artist".into());
        tags.save_to_path(root.join(winner), WriteOptions::default())?;
        fs::copy(root.join(winner), root.join(donor))?;
        fs::File::open(root.join(donor))?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))?;
        let original = "手工校对";
        let timed = "[00:00.00]在线版本";
        let translation = "[00:00.00]Translation";
        fs::write(root.join("Inbox/raw.zh.lrc"), original)?;
        let lyric_id = filesystem::identity(&root, "Inbox/raw.zh.lrc")?;
        fs::write(root.join("Inbox/donor.zh.lrc"), timed)?;
        fs::write(root.join("Inbox/donor.en.lrc"), translation)?;

        let scan = queued(JobKind::Scan, "Inbox".into())?;
        app.store.create_scoped(&scan, &key).await?;
        app.run_library_scan(&scan, None).await?;
        let file = app.store.inventory_path(&key, winner).await?.unwrap();
        if locked {
            let input = app.store.inventory_input(&key, &file.id).await?.unwrap();
            assert!(
                app.store
                    .update_tag_locks(&key, &input, &[], &[TagField::Lyrics])
                    .await?
            );
        }
        let mut job = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        job.archive_music = Some(serde_json::from_str(
            r#"{"mode":"full","tracks":{"destination":"Library","directory_template":"",
            "filename_template":"{title}","output":"move",
            "unit_selection":{"strategy":"merge","disposition":"delete"}}}"#,
        )?);
        job.status = JobStatus::Running;
        app.store.create_scoped(&job, &key).await?;
        app.run_music_archive(&job).await?;

        let rows = app.store.job_records(&key, &job.id, &[file.id]).await?;
        let row = rows.first().context("missing winner")?;
        assert_eq!(row.result.actual_path, "Library/Song.wav", "{rows:?}");
        let selection = app
            .store
            .job_file_details(&key, &job.id, &row.id)
            .await?
            .and_then(|details| details.archive_selection)
            .context("missing merge report")?;
        assert!(!root.join("Inbox/raw.zh.lrc").exists());
        assert_eq!(root.join(donor).exists(), locked);
        let output = fs::read_to_string(root.join("Library/Song.zh.lrc"))?;
        if locked {
            assert_eq!(output, original);
            assert_eq!(
                filesystem::identity(&root, "Library/Song.zh.lrc")?,
                lyric_id
            );
            assert!(!root.join("Library/Song.en.lrc").exists());
            assert_eq!(fs::read_to_string(root.join("Inbox/donor.zh.lrc"))?, timed);
            assert_eq!(
                fs::read_to_string(root.join("Inbox/donor.en.lrc"))?,
                translation
            );
            assert!(selection.contributions.is_empty());
        } else {
            assert_eq!(output, timed);
            assert_eq!(
                fs::read_to_string(root.join("Library/Song.en.lrc"))?,
                translation
            );
            assert_eq!(
                selection.contributions["sidecar/.zh.lrc"],
                "Inbox/donor.zh.lrc"
            );
            assert_eq!(
                selection.contributions["sidecar/.en.lrc"],
                "Inbox/donor.en.lrc"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn event_scope_bound_input_cannot_follow_a_move_out_of_its_folder() -> Result<()> {
    use crate::domain::inventory::{InventoryObservation, ObservationChange};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let key = root_key(&root)?;
    let app = application(root.clone(), Store::connect("sqlite::memory:").await?)?;
    fs::create_dir_all(root.join("Inbox/A/Sub"))?;
    let original = "Inbox/A/song.wav";
    let moved = "Inbox/A/Sub/song.wav";
    write_wav(&root.join(original), 1)?;
    let scan = queued(JobKind::Scan, "Inbox".into())?;
    app.store.create_scoped(&scan, &key).await?;
    app.run_library_scan(&scan, None).await?;
    let prior = app.store.inventory_path(&key, original).await?.unwrap();
    let job =
        queued(JobKind::Tag, "Inbox".into())?.with_file_event(FileScope::Folder, &["Inbox/A"]);
    app.store
        .create_inventory_job(&job, &key, std::slice::from_ref(&prior.id))
        .await?;
    fs::rename(root.join(original), root.join(moved))?;
    write_wav(&root.join(original), 2)?;
    let file = filesystem::identity(&root, moved)?;
    let observed = discovery::observe_file(&root, moved, &file)?;
    app.store
        .observe_file(
            &key,
            &InventoryObservation {
                path: moved.into(),
                expected: None,
                change: ObservationChange::Move {
                    source: original.into(),
                    prior,
                    identity: observed.identity,
                    version: observed.version,
                    media: Default::default(),
                },
            },
        )
        .await?;
    assert!(app.resolve_job_path(&job, original).await?.is_err());
    let entries = app.store.admission_queue().await?;
    let entry = entries.iter().find(|entry| entry.job.id == job.id).unwrap();
    let scan = queued(JobKind::Scan, "Inbox/A/Sub".into())?;
    assert!(
        entry
            .scope()
            .conflict(&crate::domain::admission::Scope::for_job(
                &scan, false, None
            ))
            .is_none()
    );
    Ok(())
}

struct Archive {
    _temp: TempDir,
    app: Application,
    db: SqlitePool,
    url: String,
    job: Job,
}

impl Archive {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("music");
        fs::create_dir(&root)?;
        let url = format!("sqlite://{}/state.db", temp.path().display());
        // Keep the test job outside the dispatcher and run the actual
        // disposition entry points directly.
        let store = Store::connect(&url).await?;
        let mut job = queued(JobKind::ArchiveMusic, "".into())?;
        job.archive_music = Some(crate::domain::organization::MusicArchiveOptions::default());
        job.status = JobStatus::Completed;
        store.create_scoped(&job, &root_key(&root)?).await?;
        job.status = JobStatus::Running;
        let app = application(root, store)?;
        let db = SqlitePool::connect(&url).await?;
        Ok(Self {
            _temp: temp,
            app,
            db,
            url,
            job,
        })
    }

    fn unit(&self, path: &str) -> Result<VerifiedUnit> {
        let file = filesystem::identity(&self.app.root, path)?;
        let observation = discovery::observe_file(&self.app.root, path, &file)?;
        VerifiedUnit::capture(&self.app.root, path, &file, &observation)?
            .context("expected verified test unit")
    }

    async fn restart(&mut self) -> Result<()> {
        self.app = application(
            self.app.root.as_ref().clone(),
            Store::connect(&self.url).await?,
        )?;
        Ok(())
    }

    fn plan(
        &self,
        policy: LoserDisposition,
        strategy: UnitStrategy,
        winner: &str,
        loser: &str,
    ) -> Result<Option<Plan>> {
        Ok(Plan::new(
            ArchiveOutput::Move,
            &UnitSelection {
                strategy,
                disposition: policy,
                directory: None,
            },
            self.unit(winner)?,
            vec![self.unit(loser)?],
        ))
    }

    async fn publish_winner(&self, source: &str, target: &str, assembled: bool) -> Result<()> {
        let identity = filesystem::identity(&self.app.root, target)?;
        let receipt = PublishedPrimary::observe(&self.app.root, target, &identity)?;
        let mut item = JobItem::failed(source.into(), "test");
        item.actual_path = target.into();
        item.status = ItemStatus::Updated;
        item.reason = None;
        record_winner(
            &self.app,
            &self.job,
            &item,
            &receipt,
            assembled.then_some(&identity),
            None,
        )
        .await?;
        self.app.store.put_item(&self.job.id, &item).await
    }
}

#[tokio::test]
async fn terminal_repair_acknowledges_unlink_or_restores_loser_without_deleting_lyrics()
-> Result<()> {
    for (unlinked, replaced) in [(false, false), (true, false), (true, true)] {
        let mut archive = Archive::new().await?;
        let root = archive.app.root.clone();
        write_wav(&root.join("winner.wav"), 0)?;
        write_wav(&root.join("loser.wav"), 1)?;
        fs::write(root.join("loser.en.lrc"), b"[00:02]loser")?;
        let loser = archive.unit("loser.wav")?;
        let frozen = serde_json::json!({
            "report": {
                "winner": "winner.wav",
                "candidates": [{"path": "original-loser.wav", "evidence": "identical_pcm"}]
            },
            "stamps": {
                "original-loser.wav": {
                    "path": loser.path,
                    "identity": loser.physical,
                    "version": loser.version,
                    "changed": loser.changed,
                    "file": loser.identity
                }
            }
        });
        let key = "group/test";
        let version = "test";
        let group = serde_json::json!({
            "members": ["original-loser.wav", "winner.wav"],
            "decisions": { "winner.wav": { "selection": frozen } },
        });
        archive
            .app
            .store
            .save_archive_checkpoint_page(
                &archive.job.id,
                "selection",
                &[
                    ArchiveCheckpoint {
                        key: key.into(),
                        version: version.into(),
                        payload: group.to_string(),
                    },
                    ArchiveCheckpoint {
                        key: "path/winner.wav".into(),
                        version: version.into(),
                        payload: serde_json::to_string(key)?,
                    },
                    ArchiveCheckpoint {
                        key: "path/original-loser.wav".into(),
                        version: version.into(),
                        payload: serde_json::to_string(key)?,
                    },
                ],
            )
            .await?;
        let plan = archive.plan(
            LoserDisposition::Delete,
            UnitStrategy::Best,
            "winner.wav",
            "loser.wav",
        )?;
        before_placement(
            &archive.app,
            &archive.job,
            "winner.wav",
            "winner.wav",
            "final.wav",
            plan,
        )
        .await?;
        fs::rename(root.join("winner.wav"), root.join("final.wav"))?;
        archive
            .publish_winner("winner.wav", "final.wav", false)
            .await?;
        let trigger = if unlinked {
            r#"CREATE TRIGGER interrupt_disposition BEFORE UPDATE ON archive_disposition_work
               WHEN instr(NEW.payload, '"deleted_audio":["loser.wav"]') > 0
               BEGIN SELECT RAISE(FAIL, 'lost unlink acknowledgment'); END"#
        } else {
            r#"CREATE TRIGGER interrupt_disposition BEFORE UPDATE ON archive_disposition_work
               WHEN instr(NEW.payload, '"phase":"staged"') > 0
               BEGIN SELECT RAISE(FAIL, 'lost staging acknowledgment'); END"#
        };
        sqlx::query(trigger).execute(&archive.db).await?;
        assert!(
            outcome(&archive.app, &archive.job, "winner.wav", "loser.wav")
                .await
                .is_err()
        );
        assert!(!root.join("loser.wav").exists());
        let foreign = if replaced {
            write_wav(&root.join("loser.wav"), 2)?;
            fs::remove_file(root.join("loser.en.lrc"))?;
            fs::write(root.join("loser.en.lrc"), b"[00:03]replacement")?;
            Some((
                filesystem::identity(&root, "loser.wav")?,
                filesystem::identity(&root, "loser.en.lrc")?,
                fs::read(root.join("loser.wav"))?,
            ))
        } else {
            None
        };
        sqlx::query("DROP TRIGGER interrupt_disposition")
            .execute(&archive.db)
            .await?;
        archive
            .app
            .store
            .set_status(&archive.job.id, JobStatus::Cancelled, None)
            .await?;
        archive.restart().await?;
        let selections =
            super::super::selection::published_selections(&archive.app, &archive.job).await?;
        assert!(selections.protects_path("winner.wav"));
        assert!(selections.protects_path("original-loser.wav"));
        assert!(
            !archive
                .app
                .store
                .has_input_item(&archive.job.id, "original-loser.wav")
                .await?
        );
        for _ in 0..2 {
            archive.app.repair_archive_dispositions(None).await?;
        }
        assert_eq!(root.join("loser.wav").exists(), !unlinked || replaced);
        if let Some((audio, lyric, bytes)) = foreign {
            assert_eq!(filesystem::identity(&root, "loser.wav")?, audio);
            assert_eq!(filesystem::identity(&root, "loser.en.lrc")?, lyric);
            assert_eq!(fs::read(root.join("loser.wav"))?, bytes);
            assert_eq!(fs::read(root.join("loser.en.lrc"))?, b"[00:03]replacement");
        } else {
            assert_eq!(fs::read(root.join("loser.en.lrc"))?, b"[00:02]loser");
        }
        let repaired = archive
            .app
            .store
            .items(&archive.job.id, 0, 10, Some("archive_copy_deleted"))
            .await?;
        assert_eq!(repaired.len(), usize::from(unlinked));
        if let Some(item) = repaired.first() {
            assert_eq!(item.path, "original-loser.wav");
            assert_eq!(item.actual_path, "loser.wav");
        }
        assert!(
            archive
                .app
                .store
                .archive_disposition_repairs(archive.app.inventory_root_key()?, None)
                .await?
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_displacement_recovers_the_original_numbered_pair() -> Result<()> {
    let mut archive = Archive::new().await?;
    let root = archive.app.root.clone();
    write_wav(&root.join("winner.wav"), 0)?;
    write_wav(&root.join("Song.wav"), 1)?;
    write_wav(&root.join("Song (2).wav"), 2)?;
    fs::write(root.join("Song.en.lrc"), b"[00:01]original")?;
    let plan = archive.plan(
        LoserDisposition::StandardPath,
        UnitStrategy::Best,
        "winner.wav",
        "Song.wav",
    )?;
    sqlx::query(
        r#"CREATE TRIGGER fail_move_ack BEFORE UPDATE ON archive_disposition_work
           WHEN instr(NEW.payload, '"published":true') > 0
           BEGIN SELECT RAISE(FAIL, 'lost move receipt'); END"#,
    )
    .execute(&archive.db)
    .await?;
    assert!(
        before_placement(
            &archive.app,
            &archive.job,
            "winner.wav",
            "winner.wav",
            "Song.wav",
            plan
        )
        .await
        .is_err()
    );
    assert!(!root.join("Song.wav").exists());
    assert_eq!(fs::read(root.join("Song (3).en.lrc"))?, b"[00:01]original");
    sqlx::query("DROP TRIGGER fail_move_ack")
        .execute(&archive.db)
        .await?;
    archive.restart().await?;
    before_placement(
        &archive.app,
        &archive.job,
        "winner.wav",
        "winner.wav",
        "Song.wav",
        None,
    )
    .await?;
    assert_eq!(
        outcome(&archive.app, &archive.job, "winner.wav", "Song.wav").await?,
        Outcome::Moved("Song (3).wav".into()),
    );
    assert!(root.join("winner.wav").exists());
    assert!(root.join("Song (2).wav").exists());
    assert!(!root.join("Song (4).wav").exists());
    Ok(())
}

#[tokio::test]
async fn nonblocking_loser_moves_once_after_the_winner_and_preserves_public_files() -> Result<()> {
    let archive = Archive::new().await?;
    let root = archive.app.root.clone();
    fs::create_dir(root.join("Retained"))?;
    write_wav(&root.join("winner.wav"), 0)?;
    write_wav(&root.join("loser.wav"), 1)?;
    write_wav(&root.join("Retained/loser.wav"), 2)?;
    fs::write(root.join("loser.en.lrc"), b"[00:02]loser")?;
    fs::write(root.join("booklet.pdf"), b"public")?;
    let plan = Plan::new(
        ArchiveOutput::Move,
        &UnitSelection {
            strategy: UnitStrategy::Best,
            disposition: LoserDisposition::MoveToDirectory,
            directory: Some("Retained".into()),
        },
        archive.unit("winner.wav")?,
        vec![archive.unit("loser.wav")?],
    );
    before_placement(
        &archive.app,
        &archive.job,
        "winner.wav",
        "winner.wav",
        "final.wav",
        plan,
    )
    .await?;
    assert!(root.join("loser.wav").exists());
    let occupied = fs::read(root.join("Retained/loser.wav"))?;
    fs::rename(root.join("winner.wav"), root.join("final.wav"))?;
    archive
        .publish_winner("winner.wav", "final.wav", false)
        .await?;
    for _ in 0..2 {
        assert_eq!(
            outcome(&archive.app, &archive.job, "winner.wav", "loser.wav").await?,
            Outcome::Moved("Retained/loser (2).wav".into()),
        );
    }
    assert!(!root.join("loser.wav").exists());
    assert_eq!(fs::read(root.join("Retained/loser.wav"))?, occupied);
    assert_eq!(
        fs::read(root.join("Retained/loser (2).en.lrc"))?,
        b"[00:02]loser"
    );
    assert_eq!(fs::read(root.join("booklet.pdf"))?, b"public");
    Ok(())
}

#[tokio::test]
async fn changed_winner_or_loser_stops_deletion() -> Result<()> {
    for changed_path in ["final.wav", "loser.wav", "final.lrc"] {
        let archive = Archive::new().await?;
        let root = archive.app.root.clone();
        write_wav(&root.join("winner.wav"), 0)?;
        write_wav(&root.join("loser.wav"), 1)?;
        fs::write(root.join("winner.lrc"), b"[00:01]original")?;
        let plan = archive.plan(
            LoserDisposition::Delete,
            UnitStrategy::Best,
            "winner.wav",
            "loser.wav",
        )?;
        before_placement(
            &archive.app,
            &archive.job,
            "winner.wav",
            "winner.wav",
            "final.wav",
            plan,
        )
        .await?;
        fs::rename(root.join("winner.wav"), root.join("final.wav"))?;
        fs::rename(root.join("winner.lrc"), root.join("final.lrc"))?;
        archive
            .publish_winner("winner.wav", "final.wav", false)
            .await?;
        fs::write(root.join(changed_path), b"outside edit")?;
        assert_eq!(
            outcome(&archive.app, &archive.job, "winner.wav", "loser.wav").await?,
            Outcome::Kept,
        );
        assert!(root.join("loser.wav").exists());
        assert_eq!(fs::read(root.join(changed_path))?, b"outside edit");
    }
    Ok(())
}

#[tokio::test]
async fn default_keep_and_non_move_outputs_create_no_mutation_journal() -> Result<()> {
    let archive = Archive::new().await?;
    let root = &archive.app.root;
    write_wav(&root.join("winner.wav"), 0)?;
    write_wav(&root.join("Song.wav"), 1)?;
    let loser = fs::read(root.join("Song.wav"))?;
    let cases = [
        (
            ArchiveOutput::Move,
            UnitStrategy::Best,
            LoserDisposition::Keep,
        ),
        (
            ArchiveOutput::Move,
            UnitStrategy::Independent,
            LoserDisposition::Delete,
        ),
        (
            ArchiveOutput::Copy,
            UnitStrategy::Best,
            LoserDisposition::Delete,
        ),
        (
            ArchiveOutput::Link,
            UnitStrategy::Best,
            LoserDisposition::StandardPath,
        ),
    ];
    for (output, strategy, disposition) in cases {
        let plan = Plan::new(
            output,
            &UnitSelection {
                strategy,
                disposition,
                directory: None,
            },
            archive.unit("winner.wav")?,
            vec![archive.unit("Song.wav")?],
        );
        assert!(plan.is_none());
        before_placement(
            &archive.app,
            &archive.job,
            "winner.wav",
            "winner.wav",
            "Song.wav",
            plan,
        )
        .await?;
        assert_eq!(
            outcome(&archive.app, &archive.job, "winner.wav", "Song.wav").await?,
            Outcome::Kept
        );
        assert_eq!(fs::read(root.join("Song.wav"))?, loser);
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM archive_disposition_work")
        .fetch_one(&archive.db)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn resumes_deletion_after_the_unlink_acknowledgement_is_lost() -> Result<()> {
    let mut archive = Archive::new().await?;
    let root = archive.app.root.clone();
    write_wav(&root.join("winner.wav"), 0)?;
    write_wav(&root.join("loser.wav"), 1)?;
    fs::write(root.join("winner.lrc"), b"[00:01]winner")?;
    fs::write(root.join("loser.en.lrc"), b"[00:02]loser")?;
    fs::write(root.join("booklet.pdf"), b"public")?;
    let plan = archive.plan(
        LoserDisposition::Delete,
        UnitStrategy::Best,
        "winner.wav",
        "loser.wav",
    )?;
    before_placement(
        &archive.app,
        &archive.job,
        "winner.wav",
        "winner.wav",
        "final.wav",
        plan,
    )
    .await?;
    assert_eq!(
        outcome(&archive.app, &archive.job, "winner.wav", "loser.wav").await?,
        Outcome::Pending
    );
    fs::rename(root.join("winner.wav"), root.join("final.wav"))?;
    fs::rename(root.join("winner.lrc"), root.join("final.lrc"))?;
    archive
        .publish_winner("winner.wav", "final.wav", false)
        .await?;
    sqlx::query(
        r#"CREATE TRIGGER fail_delete_ack BEFORE UPDATE ON archive_disposition_work
           WHEN instr(NEW.payload, '"deleted_audio":["loser.wav"]') > 0
           BEGIN SELECT RAISE(FAIL, 'lost delete receipt'); END"#,
    )
    .execute(&archive.db)
    .await?;
    assert!(
        outcome(&archive.app, &archive.job, "winner.wav", "loser.wav")
            .await
            .is_err()
    );
    assert!(!root.join("loser.wav").exists());
    assert!(root.join("loser.en.lrc").exists());
    sqlx::query("DROP TRIGGER fail_delete_ack")
        .execute(&archive.db)
        .await?;
    archive.restart().await?;
    for _ in 0..2 {
        assert_eq!(
            outcome(&archive.app, &archive.job, "winner.wav", "loser.wav").await?,
            Outcome::Deleted
        );
    }
    assert!(!root.join("loser.en.lrc").exists());
    assert_eq!(fs::read(root.join("final.lrc"))?, b"[00:01]winner");
    assert_eq!(fs::read(root.join("booklet.pdf"))?, b"public");
    Ok(())
}

#[tokio::test]
async fn different_merge_content_requires_the_durable_assembly_receipt() -> Result<()> {
    for assembled in [false, true] {
        let archive = Archive::new().await?;
        let root = &archive.app.root;
        write_wav(&root.join("winner.wav"), 0)?;
        write_wav(&root.join("loser.wav"), 1)?;
        fs::write(root.join("loser.lrc"), b"[00:01]better")?;
        let plan = archive.plan(
            LoserDisposition::Delete,
            UnitStrategy::Merge,
            "winner.wav",
            "loser.wav",
        )?;
        before_placement(
            &archive.app,
            &archive.job,
            "winner.wav",
            "winner.wav",
            "final.wav",
            plan,
        )
        .await?;
        if assembled {
            // The real content writer may replace the audio inode.
            fs::copy(root.join("winner.wav"), root.join("final.wav"))?;
            fs::copy(root.join("loser.lrc"), root.join("final.lrc"))?;
        } else {
            fs::rename(root.join("winner.wav"), root.join("final.wav"))?;
        }
        archive
            .publish_winner("winner.wav", "final.wav", assembled)
            .await?;
        let actual = outcome(&archive.app, &archive.job, "winner.wav", "loser.wav").await?;
        assert_eq!(
            actual,
            if assembled {
                Outcome::Deleted
            } else {
                Outcome::Kept
            }
        );
        assert_eq!(root.join("loser.wav").exists(), !assembled);
    }
    Ok(())
}
