//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, num::NonZeroUsize, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        cleanup::CleanupOptions,
        diagnostics::{
            AttachmentAction, AttachmentResult, FileError, FileErrorStage, JobFileDetails,
        },
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicateState,
        },
        inventory::{
            FileAvailability, FileFilter, InventoryChange, InventoryObservation, JobOutcome,
            MissingTag, MissingTagCounts, ObservationChange, Publish, TagFilter,
        },
        jobs::{
            ItemStatus, Job, JobItem, JobKind, JobStatus, JobTrigger, ManualJobConfig, TagSelection,
        },
        media::Media,
        organization::MusicArchiveOptions,
        refinement::Catalog,
        sources::{Source, SourceConfig},
        tagging::{MatchMode, TagField, TaggingOptions},
    },
    infrastructure::{
        filesystem::{FileIdentity, observe_identity},
        storage::{
            AlbumDirectory, ArchiveOutputRecord, InventorySelectionChanged, ManagedLink, Store,
        },
    },
};
use sqlx::{Connection, PgConnection, SqliteConnection, postgres::PgConnectOptions};
use task_engine::Dispatch;
use tokio::{sync::Barrier, task::JoinSet};

#[path = "storage_statistics/contract.rs"]
mod statistics;

enum Fixture {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

macro_rules! with_fixture {
    ($fixture:expr, $conn:ident, $body:block) => {
        match $fixture {
            Fixture::Sqlite($conn) => $body,
            Fixture::Postgres($conn) => $body,
        }
    };
}

macro_rules! with_fixture_transaction {
    ($fixture:expr, $tx:ident, $body:block) => {
        with_fixture!($fixture, conn, {
            let mut $tx = conn.begin().await?;
            let result = $body;
            $tx.commit().await?;
            result
        })
    };
}

#[path = "storage/archive_checkpoints.rs"]
mod archive_checkpoints;
#[path = "storage/archive_scope.rs"]
mod archive_scope;
mod automation {
    use super::ScopedJobFixture;
    include!("storage/automation.rs");
}
#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod console_fixture;
#[path = "storage_source_cache/contract.rs"]
mod source_cache;

trait ScopedJobFixture {
    async fn create_scoped(&self, job: &Job, root: &str) -> Result<()>;
}

impl ScopedJobFixture for Store {
    async fn create_scoped(&self, job: &Job, root: &str) -> Result<()> {
        self.create_scoped_with_preferences(job, root, false).await
    }
}

impl Fixture {
    async fn execute(&mut self, script: &'static str) -> Result<()> {
        with_fixture!(self, conn, {
            sqlx::raw_sql(script).execute(conn).await?;
        });
        Ok(())
    }

    async fn queue_position(&mut self) -> Result<i64> {
        Ok(with_fixture_transaction!(self, tx, {
            sqlx::query_scalar("SELECT last_position FROM queue_clock WHERE singleton = 1")
                .fetch_one(&mut *tx)
                .await?
        }))
    }
}

fn job(id: &str, created_at: i64) -> Job {
    Job {
        id: id.into(),
        created_at,
        kind: JobKind::Tag,
        directory: "live/现场".into(),
        tagging: TaggingOptions::default(),
        selection: None,
        selected_count: None,
        archive_music: None,
        cleanup_scan: None,
        duplicates: None,
        origin: None,
        trigger: JobTrigger::Manual,
        can_resume: false,
        stages: Vec::new(),
        recovery: None,
        revision: 0,
        run_status: JobStatus::Queued.into(),
        status: JobStatus::Queued,
        reason: None,
        failure: None,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
    }
}

fn item(path: &str) -> JobItem {
    JobItem {
        path: path.into(),
        actual_path: path.into(),
        status: ItemStatus::Skipped,
        reason: Some("missing_tags".into()),
        missing: vec!["title".into(), "artist".into()],
        media: None,
        links: Vec::new(),
        updated_fields: Vec::new(),
        details: None,
    }
}

async fn competing_starters(url: &str) -> Result<Store> {
    let mut starters = JoinSet::new();
    let barrier = Arc::new(Barrier::new(8));
    for _ in 0..8 {
        let barrier = barrier.clone();
        let url = url.to_owned();
        starters.spawn(async move {
            barrier.wait().await;
            Store::connect(&url).await
        });
    }
    let first = starters.join_next().await.unwrap()??;
    while let Some(store) = starters.join_next().await {
        store??;
    }
    Ok(first)
}

async fn initialization_contract(url: &str, fixture: &mut Fixture) -> Result<Store> {
    fixture
        .execute(
            "CREATE TABLE unrelated_table (probe TEXT NOT NULL);
             INSERT INTO unrelated_table VALUES ('existing data');
             CREATE TABLE jobs (probe TEXT NOT NULL);
             INSERT INTO jobs VALUES ('original job')",
        )
        .await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("initialization should fail on a conflicting jobs table")?;
    assert!(
        format!("{rejected:#}").contains("initializing the MusicDrawer database schema"),
        "{rejected:#}"
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let original: String = sqlx::query_scalar("SELECT probe FROM jobs")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(original, "original job");
        tx.commit().await?;
    });
    fixture.execute("DROP TABLE jobs").await?;

    // A conflict late in the same transaction rolls back both schema scripts.
    fixture
        .execute("CREATE TABLE manual_job_configs (probe TEXT NOT NULL)")
        .await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("a table collision should abort initialization")?;
    assert!(format!("{rejected:#}").contains("initializing the MusicDrawer database schema"));
    for query in [
        "SELECT id FROM jobs",
        "SELECT file_id FROM job_inventory_inputs",
        "SELECT rule_id FROM task_rule_references",
        "SELECT last_position FROM queue_clock",
    ] {
        assert!(fixture.execute(query).await.is_err(), "{query}");
    }
    fixture.execute("DROP TABLE manual_job_configs").await?;
    let store = competing_starters(url).await?;
    assert!(store.list_job_page(0, 1).await?.is_empty());
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let original: String = sqlx::query_scalar("SELECT probe FROM unrelated_table")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(original, "existing data");
        tx.commit().await?;
    });
    Ok(store)
}

async fn admitted_job_ids(store: &Store) -> Result<Vec<String>> {
    Ok(store
        .admission_queue()
        .await?
        .into_iter()
        .filter(|entry| {
            entry.deletion.is_none()
                && entry.cleanup_operation.is_none()
                && matches!(entry.job.status, JobStatus::Queued | JobStatus::Running)
        })
        .map(|entry| entry.job.id)
        .collect())
}

async fn admission_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    use musicdrawer::application::telemetry::Telemetry;

    let root = "admission-root";
    let first = job("admission-z", 2);
    let second = job("admission-a", 2);
    store.create_scoped(&first, root).await?;
    store.create_scoped(&second, root).await?;
    let entries = store.admission_queue().await?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].job, first);
    assert_eq!(entries[0].root_key, root);
    assert!(entries[0].paths.is_none());
    assert!(entries[0].position < entries[1].position);
    let position = entries[0].position;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.admission_queue().await?[0].position, position);
    assert_eq!(
        admitted_job_ids(&reopened).await?,
        [first.id.as_str(), &second.id]
    );
    let now = jiff::Timestamp::now().as_millisecond();
    let slots = NonZeroUsize::MIN;
    assert!(matches!(
        store
            .claim_task(&first.id, entries[1].position, root, now, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    let telemetry = Telemetry::new(store.clone());
    assert!(
        telemetry
            .snapshot(&first.id)
            .await?
            .unwrap()
            .started_at
            .is_none()
    );
    assert!(matches!(
        store
            .claim_task(&first.id, position, root, now, slots)
            .await?,
        Dispatch::Claimed(_)
    ));
    let started = telemetry.snapshot(&first.id).await?.unwrap().started_at;
    assert!(started.is_some());
    assert!(matches!(
        reopened
            .claim_task(&first.id, position, root, now, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    assert_eq!(
        telemetry.snapshot(&first.id).await?.unwrap().started_at,
        started
    );
    assert!(
        store
            .cancel_confirmed(&second.id, &Default::default())
            .await?
            .is_some()
    );
    assert!(matches!(
        reopened
            .claim_task(&second.id, entries[1].position, root, now, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    assert_eq!(store.admission_queue().await?.len(), 1);
    store
        .set_status(&first.id, JobStatus::Completed, None)
        .await?;
    assert!(matches!(
        store
            .claim_task(&first.id, position, root, now, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    assert!(store.admission_queue().await?.is_empty());

    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'admission-root'")
        .await?;
    let mut workers = JoinSet::new();
    for index in 0..12 {
        let writer = store.clone();
        workers.spawn(async move {
            writer
                .create_scoped(&job(&format!("admission-{index}"), 1), root)
                .await
        });
    }
    while let Some(result) = workers.join_next().await {
        result??;
    }
    let concurrent = reopened.admission_queue().await?;
    assert_eq!(concurrent.len(), 12);
    assert!(concurrent[0].position > entries[1].position);
    assert!(
        concurrent
            .windows(2)
            .all(|pair| pair[0].position < pair[1].position)
    );
    assert_eq!(
        admitted_job_ids(store).await?,
        concurrent
            .iter()
            .map(|entry| entry.job.id.as_str())
            .collect::<Vec<_>>()
    );
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'admission-root'")
        .await?;
    Ok(())
}

async fn tag_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let id = "tag-paths";
    let mut by_path = job(id, 50);
    by_path.kind = JobKind::Tag;
    by_path.tagging = TaggingOptions {
        match_mode: MatchMode::Relaxed,
        overwrite: true,
        prefer_cache: false,
        catalogs: vec![Catalog::Qqmusic, Catalog::Musicbrainz],
        fields: vec![TagField::Lyrics, TagField::Artwork],
    };
    by_path.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&by_path, "tag-root").await?;
    by_path.selected_count = Some(2);
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(by_path.clone()));
    assert_eq!(admitted_job_ids(&reopened).await?, [id]);
    by_path.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(by_path.clone()));
    assert_eq!(reopened.snapshot("absent").await?, None);
    assert_eq!(reopened.list_job_page(0, 1).await?.first(), Some(&by_path));

    assert_eq!(reopened.root_key(id).await?.as_deref(), Some("tag-root"));
    let tagged = JobItem {
        status: ItemStatus::Updated,
        reason: None,
        missing: vec!["artwork".into()],
        updated_fields: vec![TagField::Lyrics, TagField::AlbumArtist],
        ..item("early.flac")
    };
    store.put_item(id, &tagged).await?;
    assert_eq!(reopened.items(id, 0, 1, None).await?, [tagged]);
    store.save_intent(id, "é.flac", "later payload").await?;
    store
        .save_intent(id, "early.flac", "retained payload")
        .await?;
    assert_eq!(
        reopened.next_intent(id, None).await?,
        Some(("early.flac".into(), "retained payload".into()))
    );
    assert_eq!(
        reopened.next_intent(id, Some("early.flac")).await?,
        Some(("é.flac".into(), "later payload".into()))
    );
    assert_eq!(reopened.next_intent(id, Some("é.flac")).await?, None);

    fixture
        .execute("DELETE FROM jobs WHERE kind = 'tag'")
        .await?;
    assert_eq!(reopened.next_intent(id, None).await?, None);
    assert!(reopened.items(id, 0, 1, None).await?.is_empty());
    assert!(
        reopened
            .save_intent(id, "orphan.flac", "orphan")
            .await
            .is_err()
    );
    Ok(())
}

async fn refinement_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let mut refine = job("refine-'現場", 51);
    refine.kind = JobKind::Refine;
    let edit = candidate("live/音楽.flac", "{\"lyrics\":\"[00:01]L'été 现场\"}\n");
    let interrupted = candidate("live/pending.mp3", "second edit");
    let other = candidate("live/next.wav", "third edit");
    let inputs = [edit.clone(), interrupted.clone(), other.clone()];
    refine.selection = Some(TagSelection::Paths {
        paths: inputs.iter().map(|(path, _)| path.clone()).collect(),
    });
    let id = refine.id.as_str();
    let root = "refine-root";
    let mut frozen = Vec::new();
    for (path, payload) in &inputs {
        let obs = read_observation(path, None, path, "initial", Media::default());
        let id = published_id(store.observe_file(root, &obs).await?);
        frozen.push((
            store.inventory_input(root, &id).await?.unwrap(),
            payload.clone(),
        ));
    }
    let confirmation = "refinement-token";
    let patch = "shared edit";
    store
        .save_refinement_confirmation(confirmation, root, "preview", 500, 100)
        .await?;
    assert!(
        store
            .accept_refinement(
                confirmation,
                root,
                &refine,
                &[frozen[0].clone(), frozen[0].clone()],
                patch,
                100,
                false,
                None,
            )
            .await
            .is_err()
    );
    assert_eq!(store.get(id).await?, None);
    assert_eq!(store.refinement_input(id, &edit.0).await?, None);
    assert_eq!(
        store
            .accept_refinement(
                confirmation,
                root,
                &refine,
                &frozen,
                patch,
                100,
                false,
                None
            )
            .await?
            .as_deref(),
        Some(id)
    );
    let retry = job("refine-retry", 55);
    let mut retry = Job {
        kind: JobKind::Refine,
        ..retry
    };
    retry.directory.clone_from(&refine.directory);
    assert_eq!(
        store
            .accept_refinement(confirmation, root, &retry, &frozen, patch, 600, false, None)
            .await?
            .as_deref(),
        Some(id)
    );
    assert!(store.get(&retry.id).await?.is_none());
    let reopened = Store::connect(url).await?;
    assert!(admitted_job_ids(&reopened).await?.contains(&refine.id));
    let admission = reopened.admission_queue().await?.pop().unwrap();
    assert!(!admission.single_edit);
    assert_eq!(admission.paths.unwrap().len(), 3);
    assert_eq!(reopened.root_key(id).await?.as_deref(), Some(root));
    assert_eq!(
        reopened.refinement_input("unrelated-job", &edit.0).await?,
        None
    );
    assert_eq!(reopened.refinement_input(id, "Live/音楽.flac").await?, None);

    store.set_status(id, JobStatus::Running, None).await?;
    let mut finished = item(&edit.0);
    finished.actual_path = other.0.clone();
    store.save_intent(id, &edit.0, "applied checkpoint").await?;
    store.complete_intent(id, &finished).await?;
    store
        .save_intent(id, &interrupted.0, "pending checkpoint")
        .await?;
    store.put_item(id, &item(&interrupted.0)).await?;

    let (block_cleanup, unblock_cleanup) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_refinement_cleanup BEFORE DELETE ON refinement_inputs
             BEGIN SELECT RAISE(ABORT, 'refinement cleanup blocked'); END;",
            "DROP TRIGGER block_refinement_cleanup",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_refinement_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'refinement cleanup blocked'; END;
             $$;
             CREATE TRIGGER block_refinement_cleanup BEFORE DELETE ON refinement_inputs
             FOR EACH ROW EXECUTE FUNCTION block_refinement_cleanup();",
            "DROP TRIGGER block_refinement_cleanup ON refinement_inputs;
             DROP FUNCTION block_refinement_cleanup()",
        ),
    };
    fixture.execute(block_cleanup).await?;
    assert!(
        store
            .set_status(id, JobStatus::Completed, None)
            .await
            .is_err()
    );
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    for (input, payload) in &frozen {
        assert_eq!(
            reopened.refinement_input(id, &input.path).await?,
            Some((input.file.id.clone(), payload.clone(), patch.into()))
        );
    }
    fixture.execute(unblock_cleanup).await?;

    store.set_status(id, JobStatus::Completed, None).await?;
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Completed
    );
    assert_eq!(reopened.refinement_input(id, &edit.0).await?, None);
    for (input, payload) in &frozen[1..] {
        assert_eq!(
            reopened.refinement_input(id, &input.path).await?,
            Some((input.file.id.clone(), payload.clone(), patch.into()))
        );
    }
    assert_eq!(
        reopened.file_intent(id, &interrupted.0).await?.as_deref(),
        Some("pending checkpoint")
    );

    reopened.complete_intent(id, &item(&interrupted.0)).await?;
    reopened.put_item(id, &item(&other.0)).await?;
    reopened.set_status(id, JobStatus::Completed, None).await?;
    for (path, _) in &inputs {
        assert_eq!(store.refinement_input(id, path).await?, None);
    }
    assert_eq!(store.get(id).await?.unwrap().selection, refine.selection);
    assert_eq!(store.snapshot(id).await?.unwrap().selected_count, Some(3));
    assert_eq!(store.items(id, 0, 10, None).await?.len(), inputs.len());
    for single in [false, true] {
        let token = format!("refine-one-{single}");
        let one = Job {
            kind: JobKind::Refine,
            directory: String::new(),
            ..job(&token, 56)
        };
        store
            .save_refinement_confirmation(&token, root, "preview", 500, 100)
            .await?;
        assert_eq!(
            store
                .accept_refinement(&token, root, &one, &frozen[..1], patch, 100, single, None)
                .await?,
            Some(one.id.clone())
        );
        let entry = reopened.admission_queue().await?.pop().unwrap();
        assert_eq!(entry.single_edit, single);
        assert_eq!(entry.job.selected_count, Some(1));
        assert_eq!(entry.paths.unwrap(), [edit.0.as_str()]);
        assert!(
            store
                .cancel_confirmed(&one.id, &Default::default())
                .await?
                .is_some()
        );
    }
    Ok(())
}

fn read_observation(
    path: &str,
    expected: Option<musicdrawer::domain::inventory::FileVersion>,
    identity: &str,
    version: &str,
    media: Media,
) -> InventoryObservation {
    InventoryObservation {
        path: path.into(),
        expected,
        change: ObservationChange::Read {
            identity: identity.into(),
            version: version.into(),
            media,
        },
    }
}

fn published_id(receipt: Publish) -> String {
    match receipt {
        Publish::Applied {
            file_id: Some(id), ..
        } => id,
        invalid => panic!("missing inventory ID: {invalid:?}"),
    }
}

async fn missing_tags_contract(store: &Store) -> Result<()> {
    let root = "missing-tags-root";
    let scan = Job {
        kind: JobKind::Scan,
        ..job("missing-tags-scan", 80)
    };
    store.create_scoped(&scan, root).await?;
    let mut ids = Vec::new();
    for (path, media) in [
        (
            "a.wav",
            Media {
                title: Some("  ".into()),
                lyrics_bytes: Some(0),
                ..Media::default()
            },
        ),
        (
            "b.wav",
            Media {
                artist: Some("Artist".into()),
                lyrics_unknown: true,
                has_cover: true,
                ..Media::default()
            },
        ),
        (
            "c.wav",
            Media {
                title: Some("Song".into()),
                album: Some("Album".into()),
                lyrics_bytes: Some(12),
                ..Media::default()
            },
        ),
        ("d.wav", Media::default()),
    ] {
        let observation = read_observation(path, None, path, "one", media);
        ids.push(published_id(
            store
                .record_scan_observation(root, &scan.id, &observation, &item(path))
                .await?,
        ));
    }
    let last = store.inventory_path(root, "d.wav").await?.unwrap();
    store
        .observe_file(
            root,
            &InventoryObservation {
                path: "d.wav".into(),
                change: ObservationChange::Unreadable {
                    identity: Some(last.identity.clone()),
                },
                expected: Some(last),
            },
        )
        .await?;
    let expected = MissingTagCounts {
        max_revision: store.inventory_revision(root).await?,
        total: 4,
        title: 2,
        artist: 2,
        album: 2,
        artwork: 2,
        lyrics: 1,
    };
    for (missing, matches) in [
        (MissingTag::Title, vec![ids[0].clone(), ids[1].clone()]),
        (MissingTag::Artist, vec![ids[0].clone(), ids[2].clone()]),
        (MissingTag::Album, vec![ids[0].clone(), ids[1].clone()]),
        (MissingTag::Artwork, vec![ids[0].clone(), ids[2].clone()]),
        (MissingTag::Lyrics, vec![ids[0].clone()]),
    ] {
        let filter = FileFilter {
            missing: Some(missing),
            include_normal: true,
            ..FileFilter::default()
        };
        assert_eq!(store.missing_tag_counts(root, &filter).await?, expected);
        for job in [None, Some(scan.id.as_str())] {
            assert_eq!(store.matching_file_ids(root, job, &filter).await?, matches);
            let review = store.selection_review(root, job, &filter, &ids).await?;
            assert_eq!(review.matching, matches.len() as i64);
            assert_eq!(review.hidden, 4 - review.matching);
        }
    }
    Ok(())
}

// This runs unchanged through SQLite, PostgreSQL and both PgBouncer modes.
async fn inventory_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    let root = "inventory-contract-root";
    let scan = Job {
        kind: JobKind::Scan,
        ..job("inventory-contract-scan", 80)
    };
    store.create_scoped(&scan, root).await?;
    let path = "Album/50%_!.flac";
    let media = Media {
        title: Some(" First ".into()),
        album: Some("世界 Ä".into()),
        artist: Some("Åsa & Company".into()),
        album_artist: Some("Ensemble 100%_!".into()),
        track: Some(2),
        has_cover: true,
        ..Media::default()
    };
    let first = read_observation(path, None, "physical-1", "one", media.clone());

    // An SQL failure after inventory publication cannot leave an inventory row,
    // result, revision, counters or first-discovery candidate behind.
    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_inventory_result BEFORE INSERT ON job_items
             BEGIN SELECT RAISE(ABORT, 'inventory result blocked'); END",
            "DROP TRIGGER block_inventory_result",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_inventory_result() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'inventory result blocked'; END; $$;
             CREATE TRIGGER block_inventory_result BEFORE INSERT ON job_items
             FOR EACH ROW EXECUTE FUNCTION block_inventory_result()",
            "DROP TRIGGER block_inventory_result ON job_items; DROP FUNCTION block_inventory_result()",
        ),
    };
    fixture.execute(block).await?;
    assert!(
        store
            .record_scan_observation(root, &scan.id, &first, &item(path))
            .await
            .is_err()
    );
    assert_eq!(store.inventory_revision(root).await?, 0);
    assert_eq!(store.snapshot(&scan.id).await?.unwrap().revision, 0);
    assert!(store.inventory_path(root, path).await?.is_none());
    fixture.execute(unblock).await?;

    let file_id = published_id(
        store
            .record_scan_observation(root, &scan.id, &first, &item(path))
            .await?,
    );
    let before = store.inventory_path(root, path).await?.unwrap();
    for search in ["ÅSA", "ensemble 100%_!"] {
        let query = FileFilter {
            q: Some(search.into()),
            ..FileFilter::default()
        };
        assert_eq!(
            store.inventory_files(root, &query, 0, 1).await?[0].id,
            file_id
        );
        for job in [None, Some(scan.id.as_str())] {
            assert_eq!(
                store.matching_file_ids(root, job, &query).await?,
                std::slice::from_ref(&file_id)
            );
            assert_eq!(
                store
                    .selection_review(root, job, &query, &[])
                    .await?
                    .matching,
                1
            );
        }
    }
    let mut filters = FileFilter {
        directory: Some("Album".into()),
        q: Some("50%_!".into()),
        tags: TagFilter {
            album: Some("世界 ä".into()),
            title: Some("first".into()),
            track: Some(2),
            ..TagFilter::default()
        },
        ..FileFilter::default()
    };
    assert_eq!(
        store.matching_file_ids(root, None, &filters).await?,
        std::slice::from_ref(&file_id)
    );
    assert_eq!(store.inventory_files(root, &filters, 1, 1).await?, []);
    assert_eq!(
        store.inventory_files(root, &filters, 0, 1).await?[0]
            .media
            .as_ref(),
        Some(&media)
    );
    assert_eq!(
        store
            .inventory_descendants(root, "Album", false, None, 5)
            .await?[0]
            .file,
        before
    );
    assert_eq!(
        store.inventory_identity(root, "physical-1").await?,
        [(path.into(), before.clone())]
    );
    assert_eq!(
        store
            .selection_review(root, None, &filters, &[])
            .await?
            .matching,
        1
    );
    filters.tags.track = Some(1);
    let review = store
        .selection_review(root, None, &filters, &[file_id.clone(), "bogus".into()])
        .await?;
    assert_eq!(
        (
            review.total,
            review.hidden,
            review.unavailable,
            review.matching
        ),
        (2, 1, 1, 0)
    );
    assert_eq!(review.unavailable_ids, ["bogus"]);
    assert!(review.hidden_ids.is_empty());
    filters.tags.track = Some(2);

    let chosen = Job {
        directory: "Album".into(),
        ..job("inventory-contract-picked", 83)
    };
    store
        .create_inventory_job_with_preferences(
            &chosen,
            root,
            &[file_id.clone(), file_id.clone()],
            false,
        )
        .await?;
    assert_eq!(
        store.get(&chosen.id).await?.unwrap().selection,
        Some(TagSelection::Paths {
            paths: vec![path.into()]
        })
    );
    let frozen = store.job_inventory_input(&chosen.id, path).await?.unwrap();
    assert_eq!(
        store.snapshot(&chosen.id).await?.unwrap().selected_count,
        Some(1)
    );
    assert_eq!(frozen.path, path);
    assert_eq!(frozen.file.id, before.id);
    assert_eq!(frozen.file.revision, 0);
    assert!(frozen.file.identity.is_empty());
    assert!(frozen.file.version.is_empty());
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM job_inventory_inputs WHERE job_id = $1")
                .bind(&chosen.id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(count, 1);
        tx.commit().await?;
    });

    let before_change = store.job_files(root, &scan.id, &filters, 0, 5).await?;
    assert_eq!(before_change.len(), 1);
    assert_eq!(
        before_change[0].result.observation,
        Some(InventoryChange::Discovered)
    );
    assert_eq!(before_change[0].result.outcome, JobOutcome::Discovered);
    let row = &before_change[0].id;
    let revision = store.snapshot(&scan.id).await?.unwrap().revision;

    let retry = read_observation(
        path,
        Some(before.clone()),
        "physical-1",
        "one",
        media.clone(),
    );
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path))
        .await?;
    assert!(store.snapshot(&scan.id).await?.unwrap().revision > revision);
    assert!(
        store
            .job_files(root, &scan.id, &filters, 0, 5)
            .await?
            .is_empty()
    );
    filters.include_normal = true;
    let unchanged = store.job_files(root, &scan.id, &filters, 0, 5).await?;
    assert_eq!(&unchanged[0].id, row);
    assert_eq!(
        unchanged[0].result.observation,
        Some(InventoryChange::Unchanged)
    );
    assert_eq!(unchanged[0].result.outcome, JobOutcome::Unchanged);
    let same_result = store.snapshot(&scan.id).await?.unwrap().revision;
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path))
        .await?;
    assert_eq!(
        store.snapshot(&scan.id).await?.unwrap().revision,
        same_result
    );

    let mut changed_reason = item(path);
    changed_reason.reason = Some("read_unchanged".into());
    store
        .record_scan_observation(root, &scan.id, &retry, &changed_reason)
        .await?;
    assert!(store.snapshot(&scan.id).await?.unwrap().revision > same_result);
    assert_eq!(store.snapshot(&scan.id).await?.unwrap().unchanged, 1);
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path))
        .await?;

    let writer = Job {
        kind: JobKind::Tag,
        ..job("inventory-contract-writer", 82)
    };
    store.create_scoped(&writer, root).await?;
    let read_id = published_id(
        store
            .observe_job_file(root, &writer.id, path, &retry)
            .await?,
    );
    assert_eq!(read_id, file_id);
    let mut prior_failure = JobItem::failed(path.into(), "staging_failed");
    prior_failure.actual_path.clear();
    store.put_item(&writer.id, &prior_failure).await?;
    let failed = store.job_files(root, &writer.id, &filters, 0, 5).await?;
    assert_eq!(failed[0].file_id.as_deref(), Some(file_id.as_str()));
    assert_eq!(failed[0].result.reason.as_deref(), Some("staging_failed"));

    assert!(
        store
            .mark_file_inventory_scope(&writer.id, path, path, "Album/new.flac")
            .await
            .is_err()
    );
    store
        .save_intent(&writer.id, path, "about to publish")
        .await?;
    store
        .mark_file_inventory_scope(&writer.id, path, path, "Album/new.flac")
        .await?;
    store.save_intent(&writer.id, path, "checkpointed").await?;
    assert!(store.inventory_path_pending(root, path).await?);
    assert!(store.inventory_path_pending(root, "Album/new.flac").await?);
    assert!(!store.inventory_path_pending("other-root", path).await?);
    assert_eq!(
        store
            .record_scan_observation(root, &scan.id, &retry, &item(path))
            .await?,
        Publish::Stale
    );
    store.clear_intent(&writer.id, path).await?;
    assert!(!store.inventory_path_pending(root, path).await?);

    let write = InventoryObservation {
        path: path.into(),
        expected: Some(before.clone()),
        change: ObservationChange::Write {
            identity: "app-selected-inode".into(),
            version: "two".into(),
            media: Media {
                title: Some("New title".into()),
                ..media.clone()
            },
        },
    };
    let written = published_id(store.observe_file(root, &write).await?);
    assert_eq!(written, file_id);
    store
        .put_file_item(&writer.id, Some(&written), &item(path))
        .await?;
    assert_eq!(
        store
            .record_scan_observation(root, &scan.id, &retry, &item(path))
            .await?,
        Publish::Stale
    );
    filters.tags.title = Some("NEW TITLE".into());
    let after_write = store.job_files(root, &scan.id, &filters, 0, 5).await?;
    assert_eq!(&after_write[0].id, row);
    assert_eq!(
        after_write[0].result.observation,
        Some(InventoryChange::Unchanged)
    );
    assert_eq!(
        after_write[0].result.reason.as_deref(),
        Some("missing_tags")
    );
    assert_eq!(
        store
            .job_records(root, &scan.id, std::slice::from_ref(&file_id))
            .await?,
        after_write
    );
    assert_eq!(
        store.job_files(root, &writer.id, &filters, 0, 5).await?[0]
            .result
            .observation,
        None
    );

    let latest = store.inventory_path(root, path).await?.unwrap();
    let unavailable = InventoryObservation {
        path: path.into(),
        expected: Some(latest.clone()),
        change: ObservationChange::Unreadable {
            identity: Some(latest.identity.clone()),
        },
    };
    let read_failed = JobItem::failed(path.into(), "read_failed")
        .with_file_error(FileErrorStage::Read, "fixture read error".into());
    assert_eq!(
        published_id(
            store
                .record_scan_observation(root, &scan.id, &unavailable, &read_failed)
                .await?
        ),
        file_id
    );
    let mut read_issue = FileFilter {
        observation: Some(InventoryChange::Unreadable),
        outcomes: Some(vec![JobOutcome::Unreadable, JobOutcome::NoData]),
        ..FileFilter::default()
    };
    let unreadable_rows = store.job_files(root, &scan.id, &read_issue, 0, 5).await?;
    assert_eq!(unreadable_rows.len(), 1);
    assert_eq!(unreadable_rows[0].result.status, ItemStatus::Failed);
    assert_eq!(unreadable_rows[0].result.outcome, JobOutcome::Unreadable);
    read_issue.observation = Some(InventoryChange::Unchanged);
    assert!(
        store
            .job_files(root, &scan.id, &read_issue, 0, 5)
            .await?
            .is_empty()
    );
    let current = store.inventory_file(root, &file_id).await?.unwrap();
    assert_eq!(current.availability, FileAvailability::Unreadable);
    assert_eq!(current.media.unwrap().title.as_deref(), Some("New title"));

    let latest = store.inventory_path(root, path).await?.unwrap();
    let out = "Sorted/inside.flac";
    let move_obs = InventoryObservation {
        path: out.into(),
        expected: None,
        change: ObservationChange::Move {
            source: path.into(),
            prior: latest.clone(),
            identity: latest.identity.clone(),
            version: "three".into(),
            media: media.clone(),
        },
    };
    let moved_item = JobItem {
        actual_path: out.into(),
        ..item(path)
    };
    assert_eq!(
        published_id(
            store
                .record_scan_observation(root, &scan.id, &move_obs, &moved_item)
                .await?
        ),
        file_id
    );
    assert_eq!(
        store.inventory_input(root, &file_id).await?.unwrap().path,
        out
    );
    assert!(store.inventory_path(root, path).await?.is_none());
    let queue = store.admission_queue().await?;
    let picked = queue
        .iter()
        .find(|entry| entry.job.id == chosen.id)
        .unwrap();
    assert_eq!(picked.paths.as_ref().unwrap(), &[path, out]);

    let reimport = read_observation(path, None, "new-source-occupant", "reimport", media.clone());
    let reimport_id = published_id(
        store
            .record_scan_observation(root, &scan.id, &reimport, &item(path))
            .await?,
    );
    let results = store
        .job_files(
            root,
            &scan.id,
            &FileFilter {
                include_normal: true,
                ..FileFilter::default()
            },
            0,
            10,
        )
        .await?;
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result.result.path == path));
    assert!(
        results
            .iter()
            .any(|result| result.id == *row && result.file_id.as_deref() == Some(file_id.as_str()))
    );
    let reimport_row = results
        .iter()
        .find(|result| result.file_id.as_deref() == Some(reimport_id.as_str()))
        .unwrap();
    for (row, expected) in [
        (row, read_failed.details.as_deref().cloned().unwrap()),
        (&reimport_row.id, JobFileDetails::default()),
    ] {
        assert_eq!(
            store.job_file_details(root, &scan.id, row).await?,
            Some(expected)
        );
    }

    let other_scan = Job {
        kind: JobKind::Scan,
        ..job("inventory-contract-replacement", 81)
    };
    store.create_scoped(&other_scan, root).await?;
    let moved_version = store.inventory_path(root, out).await?.unwrap();
    let replacement = read_observation(
        out,
        Some(moved_version),
        "different-physical",
        "four",
        media,
    );
    let new_id = published_id(
        store
            .record_scan_observation(root, &other_scan.id, &replacement, &item(out))
            .await?,
    );
    assert_ne!(file_id, new_id);
    assert_eq!(
        store
            .inventory_records(root, &[file_id.clone(), new_id.clone()])
            .await?
            .len(),
        2
    );
    let historical = store
        .job_files(
            root,
            &scan.id,
            &FileFilter {
                include_normal: true,
                ..FileFilter::default()
            },
            0,
            5,
        )
        .await?;
    let original = historical.iter().find(|item| item.id == *row).unwrap();
    assert_eq!(original.result.path, path);
    let retired = original.current.as_ref().unwrap();
    assert_eq!(retired.id, file_id);
    assert_eq!(retired.availability, FileAvailability::Replaced);
    assert!(retired.media.is_none());
    let history = store
        .job_files(root, &other_scan.id, &FileFilter::default(), 0, 5)
        .await?;
    assert_eq!(
        store.job_file_details(root, &other_scan.id, row).await?,
        None
    );
    assert_eq!(
        store.job_file_details("other-root", &scan.id, row).await?,
        None
    );
    assert_eq!(
        store
            .job_file_details(root, &scan.id, "missing-row")
            .await?,
        None
    );
    assert_eq!(history[0].file_id.as_deref(), Some(new_id.as_str()));
    assert_eq!(
        history[0].result.replaced_file_id.as_deref(),
        Some(file_id.as_str())
    );
    assert_eq!(
        history[0].result.observation,
        Some(InventoryChange::Replaced)
    );
    assert_eq!(
        store
            .job_records(
                root,
                &scan.id,
                &[file_id.clone(), new_id.clone(), file_id.clone()],
            )
            .await?
            .as_slice(),
        std::slice::from_ref(original)
    );
    // Both results have the same original path. Reverse the input to check the row ID tiebreak.
    let reversed: Vec<_> = historical
        .iter()
        .rev()
        .map(|row| row.file_id.clone().unwrap())
        .collect();
    assert_eq!(
        store.job_records(root, &scan.id, &reversed).await?,
        historical
    );
    assert!(
        store
            .job_records("other-root", &scan.id, &reversed)
            .await?
            .is_empty()
    );

    let wrong = Job {
        directory: String::new(),
        ..job("inventory-contract-stale", 84)
    };
    let err = store
        .create_inventory_job_with_preferences(
            &wrong,
            root,
            &[file_id.clone(), new_id.clone()],
            true,
        )
        .await
        .unwrap_err();
    assert!(err.is::<InventorySelectionChanged>());
    assert!(store.get(&wrong.id).await?.is_none());
    assert!(
        store
            .manual_job_config(root, JobKind::Tag, "")
            .await?
            .is_none()
    );
    assert_eq!(store.prune_inventory(10).await?, 0);
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'inventory-contract-root'")
        .await?;
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let details: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM job_file_details WHERE result_id = $1")
                .bind(row)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        assert_eq!(details, 0);
    });
    assert_eq!(store.prune_inventory(10).await?, 1);
    assert!(store.inventory_file(root, &file_id).await?.is_none());
    assert!(store.inventory_file(root, &new_id).await?.is_some());
    Ok(())
}

async fn job_outcome_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use ItemStatus::{Failed, Skipped, Unchanged, Updated};
    use JobOutcome::NoData;

    let root = "job-outcome-contract";
    let tagging = Job {
        kind: JobKind::Tag,
        ..job("job-outcome-contract-tag", 85)
    };
    let id = &tagging.id;
    store.create_scoped(&tagging, root).await?;
    let cases = [
        ("Album/a-lyrics.wav", Unchanged, None, true, NoData),
        (
            "Album/b-current.wav",
            Skipped,
            Some("tag_no_data"),
            true,
            NoData,
        ),
        (
            "Album/c-no-match.wav",
            Skipped,
            Some("no_match"),
            false,
            NoData,
        ),
        (
            "Album/d-insufficient.wav",
            Skipped,
            Some("insufficient_evidence"),
            true,
            JobOutcome::Skipped,
        ),
        (
            "Other/e-ambiguous.wav",
            Skipped,
            Some("ambiguous_match"),
            false,
            JobOutcome::Skipped,
        ),
        (
            "Album/f-missing-tags.wav",
            Skipped,
            Some("missing_tags"),
            true,
            JobOutcome::MissingTags,
        ),
        (
            "Album/g-partial.wav",
            Updated,
            Some("tag_no_data"),
            true,
            JobOutcome::Updated,
        ),
        (
            "Album/h-failed.wav",
            Failed,
            Some("no_match"),
            true,
            JobOutcome::Failed,
        ),
        (
            "Album/i-skipped.wav",
            Skipped,
            Some("tag_read_only"),
            true,
            JobOutcome::Skipped,
        ),
        (
            "Album/j-complete.wav",
            Unchanged,
            None,
            false,
            JobOutcome::Unchanged,
        ),
    ];
    let mut ids = Vec::new();
    for (path, status, reason, missing_lyrics, _) in cases {
        let result = JobItem {
            status,
            reason: reason.map(str::to_owned),
            missing: if missing_lyrics {
                vec!["lyrics".into()]
            } else {
                Vec::new()
            },
            ..item(path)
        };
        let observed = read_observation(
            path,
            None,
            path,
            "one",
            Media {
                artist: Some(
                    if path.contains("insufficient") {
                        "Another artist"
                    } else {
                        "Artist"
                    }
                    .into(),
                ),
                ..Media::default()
            },
        );
        let file_id = published_id(store.observe_job_file(root, id, path, &observed).await?);
        store.put_item(id, &result).await?;
        ids.push(file_id);
    }
    let default = store
        .job_files(root, id, &FileFilter::default(), 0, 20)
        .await?;
    assert_eq!(default.len(), cases.len() - 1);
    let all = store.job_records(root, id, &ids).await?;
    assert_eq!(all.len(), cases.len());
    for (path, status, reason, missing_lyrics, outcome) in cases {
        let result = &all
            .iter()
            .find(|row| row.result.path == path)
            .unwrap()
            .result;
        assert_eq!(
            (result.status, result.reason.as_deref(), result.outcome),
            (status, reason, outcome)
        );
        assert_eq!(
            result.missing.first().map(String::as_str),
            missing_lyrics.then_some("lyrics")
        );
        assert_eq!(
            default.iter().any(|row| row.result.path == path),
            outcome != JobOutcome::Unchanged,
        );
    }
    assert_eq!(
        store
            .job_outcome_counts(root, id)
            .await?
            .into_iter()
            .map(|row| (row.outcome, row.count))
            .collect::<Vec<_>>(),
        [
            (JobOutcome::Failed, 1),
            (JobOutcome::MissingTags, 1),
            (NoData, 3),
            (JobOutcome::Skipped, 3),
            (JobOutcome::Unchanged, 1),
            (JobOutcome::Updated, 1)
        ],
    );
    assert!(store.job_outcome_counts("other-root", id).await?.is_empty());

    let mut filter = FileFilter {
        q: Some("Album/".into()),
        tags: TagFilter {
            artist: Some("ARTIST".into()),
            ..TagFilter::default()
        },
        outcomes: Some(vec![NoData, JobOutcome::Unchanged]),
        ..FileFilter::default()
    };
    let selected = [0, 1, 2, 9].map(|index| ids[index].clone());
    let listed = store.job_files(root, id, &filter, 0, 20).await?;
    assert_eq!(
        listed
            .iter()
            .map(|row| row.file_id.clone().unwrap())
            .collect::<Vec<_>>(),
        selected,
    );
    assert_eq!(
        store.matching_file_ids(root, Some(id), &filter).await?,
        selected
    );
    let review = store
        .selection_review(root, Some(id), &filter, &ids)
        .await?;
    assert_eq!(
        (review.matching, review.hidden, review.unavailable),
        (4, 6, 0)
    );
    let mut hidden = ids[3..9].to_vec();
    hidden.sort_unstable();
    assert_eq!(review.hidden_ids, hidden);

    filter.reason = Some("no_match".into());
    filter.status = Some(Skipped);
    filter.outcomes = Some(vec![NoData, JobOutcome::Failed]);
    assert_eq!(
        store.matching_file_ids(root, Some(id), &filter).await?,
        [ids[2].clone()],
    );
    filter.outcomes = Some(Vec::new());
    assert!(store.job_files(root, id, &filter, 0, 20).await?.is_empty());
    assert!(
        store
            .matching_file_ids(root, Some(id), &filter)
            .await?
            .is_empty()
    );
    let review = store
        .selection_review(root, Some(id), &filter, &ids)
        .await?;
    assert_eq!((review.matching, review.hidden), (0, 10));
    assert!(review.hidden_ids.is_empty());
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'job-outcome-contract'")
        .await?;
    Ok(())
}

async fn track_rule_archive_contract(url: &str, store: &Store) -> Result<()> {
    let mut archive = job("archive'一", 75);
    archive.kind = JobKind::ArchiveMusic;
    archive.archive_music = Some(serde_json::from_value(serde_json::json!({
        "mode":"scan",
        "tracks": {
            "destination":"Archive/现场's Records",
            "directory_template":"{album_artist}/{album}",
            "custom_directory":true,
            "filename_template":"{track} - {title}",
            "custom_filename":true,
            "include_album_tracks":true
        },
        "update_cue":false
    }))?);
    archive.archive_music.as_mut().unwrap().normalize();
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&archive, "archive-root").await?;
    archive.selected_count = Some(2);

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&archive.id).await?, Some(archive.clone()));
    assert_eq!(admitted_job_ids(&reopened).await?, [archive.id.as_str()]);
    assert_eq!(
        reopened.root_key(&archive.id).await?.as_deref(),
        Some("archive-root")
    );
    archive.selection = None;
    assert_eq!(reopened.snapshot(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.list_job_page(0, 1).await?.first(), Some(&archive));
    reopened
        .set_status(&archive.id, JobStatus::Completed, None)
        .await?;
    Ok(())
}

async fn music_archive_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let root = "music-archive-root";
    let mut archive = job("unified-archive", 80);
    archive.kind = JobKind::ArchiveMusic;
    archive.archive_music = Some(serde_json::from_value(serde_json::json!({
        "albums": {
            "destination":"Albums", "directory_template":"{album} ({date})",
            "merge_albums":false, "disc_mode":"custom", "disc_template":"Vol. {disc}",
            "fallback_disc":"Disc", "additional_directory":"Links",
            "lookup_release_date":true,
            "catalogs":["netease","musicbrainz"], "match_mode":"relaxed", "prefer_cache":false
        },
        "tracks": {
            "destination":"", "directory_template":"Loose/{artist}", "custom_directory":true,
            "fallback_directory":"Singles", "filename_template":"{artist} - {title}"
        },
        "update_cue":false
    }))?);
    archive.archive_music.as_mut().unwrap().normalize();
    for (target, link) in [
        ("live/现场/a.wav", "Alias/a.wav"),
        ("Albums/B/b.wav", "Alias/b.wav"),
        ("Outside/c.wav", "Alias/c.wav"),
    ] {
        store
            .save_managed_link(
                root,
                &ManagedLink {
                    target_path: target.into(),
                    link_path: link.into(),
                    receipt: "test".into(),
                },
                None,
            )
            .await?;
    }
    store.create_scoped(&archive, root).await?;
    let evidence: Vec<_> = (0..257)
        .map(|index| {
            (
                format!("原始路径/{index:03}.wav"),
                serde_json::json!({"disc": index, "release":"A 'quoted' edition"}).to_string(),
            )
        })
        .collect();
    store.save_music_evidence(&archive.id, &evidence).await?;
    store
        .save_music_evidence(&archive.id, &[(evidence[0].0.clone(), "later".into())])
        .await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.music_evidence(&archive.id).await?, evidence);
    assert_eq!(reopened.get(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.snapshot(&archive.id).await?, Some(archive.clone()));
    let queued = reopened.admission_queue().await?.pop().unwrap();
    assert_eq!(queued.job, archive);
    assert_eq!(queued.extra_paths, ["Alias/a.wav", "Alias/b.wav"]);
    let submitted = [
        (
            "a.wav",
            ItemStatus::Failed,
            Some("album_assignment_ambiguous"),
            None,
        ),
        (
            "b.wav",
            ItemStatus::Skipped,
            Some("non_album_track_excluded"),
            None,
        ),
        (
            "c.wav",
            ItemStatus::Updated,
            Some("filename_preserved"),
            Some("title"),
        ),
        (
            "d.wav",
            ItemStatus::Unchanged,
            Some("filename_preserved"),
            Some("title"),
        ),
        (
            "e.wav",
            ItemStatus::Updated,
            Some("album_joined"),
            Some("track"),
        ),
        ("f.wav", ItemStatus::Updated, None, Some("track")),
        (
            "g.wav",
            ItemStatus::Skipped,
            Some("missing_tags"),
            Some("disc"),
        ),
        (
            "h.wav",
            ItemStatus::Skipped,
            Some("archive_peer_changed"),
            None,
        ),
        ("i.wav", ItemStatus::Updated, None, None),
    ];
    let mut ids = Vec::new();
    for (path, status, reason, field) in submitted {
        let id = published_id(
            store
                .observe_file(
                    root,
                    &read_observation(path, None, path, "version", Media::default()),
                )
                .await?,
        );
        let result = JobItem {
            status,
            reason: reason.map(str::to_owned),
            missing: field.into_iter().map(str::to_owned).collect(),
            details: Some(Box::new(JobFileDetails {
                collision_kept: path == "c.wav",
                ..Default::default()
            })),
            ..item(path)
        };
        store.put_file_item(&archive.id, Some(&id), &result).await?;
        ids.push(id);
    }
    let counts = reopened.reason_counts(&archive.id).await?;
    for (reason, total) in [
        ("album_assignment_ambiguous", 1),
        ("non_album_track_excluded", 1),
        ("filename_preserved", 2),
        ("album_collision_kept", 1),
        ("archive_peer_changed", 1),
        ("missing_tags", 5),
    ] {
        let filter = FileFilter {
            reason: Some(reason.into()),
            ..Default::default()
        };
        let rows = reopened
            .job_files(root, &archive.id, &filter, 0, 10)
            .await?;
        assert_eq!(rows.len(), total);
        assert_eq!(counts[reason], total as i64);
        assert_eq!(
            reopened
                .matching_file_ids(root, Some(&archive.id), &filter)
                .await?
                .len(),
            total
        );
        if reason == "filename_preserved" {
            assert!(rows.iter().all(|row| row.result.missing == ["title"]));
        }
        if reason == "album_collision_kept" {
            assert_eq!(
                rows[0].result.other_reasons,
                ["album_collision_kept", "missing_tags"]
            );
        }
    }
    let missing = FileFilter {
        outcomes: Some(vec![JobOutcome::MissingTags]),
        ..Default::default()
    };
    let review = reopened
        .selection_review(root, Some(&archive.id), &missing, &ids)
        .await?;
    assert_eq!((review.matching, review.hidden), (5, 4));
    assert_eq!(
        reopened
            .matching_file_ids(root, Some(&archive.id), &missing)
            .await?,
        ids[2..7]
    );
    let rows = reopened
        .job_files(root, &archive.id, &missing, 1, 4)
        .await?;
    for (row, (path, status, reason, _)) in rows.iter().zip(&submitted[3..7]) {
        assert_eq!(row.result.path, *path);
        assert_eq!(row.result.status, *status);
        assert_eq!(row.result.reason.as_deref(), *reason);
        assert_eq!(
            row.result
                .other_reasons
                .iter()
                .any(|reason| reason == "missing_tags"),
            *reason != Some("missing_tags")
        );
    }
    assert_eq!(rows[0].result.outcome, JobOutcome::Unchanged);
    assert_eq!(rows[1].result.outcome, JobOutcome::Updated);
    assert_eq!(rows[3].result.outcome, JobOutcome::MissingTags);
    assert_eq!(
        reopened
            .items(&archive.id, 0, 20, Some("missing_tags"))
            .await?
            .len(),
        5
    );
    let counts = reopened.job_outcome_counts(root, &archive.id).await?;
    assert_eq!(
        counts.iter().map(|entry| entry.count).sum::<i64>(),
        submitted.len() as i64
    );
    let intersect = FileFilter {
        reason: Some("missing_tags".into()),
        outcomes: Some(vec![JobOutcome::Updated]),
        ..Default::default()
    };
    assert_eq!(
        reopened
            .matching_file_ids(root, Some(&archive.id), &intersect)
            .await?,
        [ids[2].clone(), ids[4].clone(), ids[5].clone()]
    );
    let combined = FileFilter {
        outcomes: Some(vec![JobOutcome::Updated, JobOutcome::MissingTags]),
        ..Default::default()
    };
    assert_eq!(
        reopened
            .job_files(root, &archive.id, &combined, 0, 20)
            .await?
            .len(),
        6
    );
    reopened
        .set_status(&archive.id, JobStatus::Completed, None)
        .await?;
    fixture
        .execute("DELETE FROM jobs WHERE id = 'unified-archive'")
        .await?;
    assert!(reopened.music_evidence(&archive.id).await?.is_empty());
    Ok(())
}

fn duplicate_group(id: &str, evidence: &[DuplicateEvidence]) -> (DuplicateGroup, String) {
    let files = (0..=evidence.len())
        .map(|index| DuplicateFile {
            scan_lyrics_bytes: 0,
            file_id: None,
            path: format!("音楽/{id}-{index}.flac"),
            media: Media::default(),
            codec: Some("FLAC".into()),
            lossless: Some(true),
            duration_ms: Some(1_500),
            bitrate_kbps: Some(1_000),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            size: 200_000,
            modified_ms: 1_700_000_000_000,
        })
        .collect::<Vec<_>>();
    let pairs = evidence
        .iter()
        .enumerate()
        .map(|(index, &evidence)| DuplicatePair {
            left: files[0].path.clone(),
            right: files[index + 1].path.clone(),
            evidence,
        })
        .collect();
    (
        DuplicateGroup {
            id: id.into(),
            recommended: files[0].path.clone(),
            recommendation_reason: musicdrawer::domain::quality::AudioQualityReason::StableOrder,
            files,
            pairs,
            state: DuplicateState::Open,
            deletion_timed_out: false,
            deleted: Vec::new(),
            diagnostic: None,
        },
        serde_json::json!({ "hash": format!("scan evidence for {id}") }).to_string(),
    )
}

async fn duplicate_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    use DuplicateEvidence::{IdenticalFile, IdenticalPcm, SimilarAudio};

    let root = "duplicate-root";
    let mut scan = job("duplicates-'一", 90);
    scan.kind = JobKind::FindDuplicates;
    scan.duplicates = Some(DuplicateOptions { include_weak: true });
    scan.selection = Some(TagSelection::Paths {
        paths: vec!["音楽/some.flac".into()],
    });
    let id = scan.id.as_str();
    store.create_scoped(&scan, root).await?;
    let reopened = Store::connect(url).await?;
    scan.selected_count = Some(1);
    assert_eq!(reopened.get(id).await?, Some(scan.clone()));
    assert!(admitted_job_ids(&reopened).await?.contains(&scan.id));
    let mut snapshot = scan.clone();
    snapshot.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(snapshot.clone()));
    assert_eq!(reopened.list_job_page(0, 1).await?.first(), Some(&snapshot));
    assert!(store.reset_duplicate_scan(id).await.is_err());
    assert!(store.reset_duplicate_scan("unrelated-job").await.is_err());
    assert!(store.publish_duplicate_groups(id, &[]).await.is_err());
    store
        .set_status(id, JobStatus::Running, Some("interrupted"))
        .await?;
    store.put_item(id, &item("partial.flac")).await?;
    assert_eq!(reopened.snapshot(id).await?.unwrap().missing_tags, 1);
    store.reset_duplicate_scan(id).await?;
    assert!(reopened.items(id, 0, 10, None).await?.is_empty());
    snapshot.status = JobStatus::Running;
    snapshot.run_status = snapshot.status.into();
    let after_reset = reopened.snapshot(id).await?.unwrap();
    assert!(after_reset.revision > snapshot.revision);
    snapshot.revision = after_reset.revision;
    assert_eq!(after_reset, snapshot);

    let strict = duplicate_group("a'strict", &[IdenticalFile, IdenticalPcm]);
    let weak = duplicate_group("b-weak", &[SimilarAudio]);
    let mixed = duplicate_group("現場", &[IdenticalPcm, SimilarAudio]);
    store.put_item(id, &item(&strict.0.files[0].path)).await?;
    let mut first_removed = item(&strict.0.files[1].path);
    first_removed.status = ItemStatus::Unchanged;
    first_removed.reason = Some("fingerprint_unavailable_for_file".into());
    first_removed.missing.clear();
    let mut last_removed = item(&strict.0.files[2].path);
    last_removed.status = ItemStatus::Failed;
    last_removed.reason = Some("audio_metadata_unavailable".into());
    last_removed.missing.clear();
    for candidate in [&first_removed, &last_removed] {
        store.put_item(id, candidate).await?;
    }
    assert!(
        store
            .publish_duplicate_groups(id, &[strict.clone(), strict.clone()])
            .await
            .is_err()
    );
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    assert!(reopened.duplicate_groups(id, None, 0, 10).await?.is_empty());
    store
        .publish_duplicate_groups(id, &[mixed.clone(), weak.clone(), strict.clone()])
        .await?;
    let done = reopened.snapshot(id).await?.unwrap();
    assert_eq!(done.status, JobStatus::PartiallyFailed);
    assert_eq!(done.skipped, 1);
    assert!(store.reset_duplicate_scan(id).await.is_err());
    assert!(store.publish_duplicate_groups(id, &[]).await.is_err());
    assert_eq!(
        reopened.duplicate_group(id, &strict.0.id).await?,
        Some(strict.clone())
    );
    assert_eq!(
        reopened.duplicate_groups(id, None, 1, 1).await?,
        std::slice::from_ref(&weak.0)
    );
    assert_eq!(
        reopened.duplicate_groups(id, Some(true), 0, 1).await?,
        std::slice::from_ref(&weak.0)
    );
    assert_eq!(
        reopened.duplicate_groups(id, Some(false), 0, 1).await?,
        std::slice::from_ref(&strict.0)
    );
    for filter in [false, true] {
        assert_eq!(
            reopened.duplicate_groups(id, Some(filter), 1, 1).await?,
            std::slice::from_ref(&mixed.0)
        );
    }
    assert!(reopened.duplicate_groups(id, None, 3, 1).await?.is_empty());
    assert_eq!(
        reopened
            .duplicate_group("unrelated-job", &strict.0.id)
            .await?,
        None
    );

    let mut kept = weak.0.clone();
    kept.state = DuplicateState::Kept;
    assert!(store.keep_duplicate_group(id, &kept).await?);
    assert!(!store.keep_duplicate_group(id, &kept).await?);
    assert_eq!(
        reopened.duplicate_group(id, &kept.id).await?,
        Some((kept, weak.1))
    );

    let mut deleting = strict.0;
    deleting.state = DuplicateState::Deleting;
    let paths = deleting
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    let request = serde_json::json!({"paths": &paths[1..], "token": "confirmed"}).to_string();
    let (left, right) = tokio::join!(
        store.enqueue_deletion("left", root, id, &deleting.id, &paths, &request),
        reopened.enqueue_deletion("right", root, id, &deleting.id, &paths, &request),
    );
    let (left, right) = (left?, right?);
    assert_ne!(left, right);
    let operation = if left { "left" } else { "right" };
    assert!(
        store
            .begin_duplicate_deletion(operation, id, &deleting, "initial")
            .await?
    );
    assert_eq!(
        reopened.deletion_checkpoint(operation).await?.as_deref(),
        Some("initial")
    );
    let mut progress = deleting.clone();
    progress.deleted.push(first_removed.path.clone());
    let update = Some((&progress, progress.deleted.as_slice()));
    let (block_items, unblock_items) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_duplicate_item BEFORE UPDATE OF actual_path ON job_items
             WHEN NEW.reason = 'duplicate_deleted' BEGIN
                SELECT RAISE(ABORT, 'duplicate item update blocked');
             END;",
            "DROP TRIGGER block_duplicate_item",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_duplicate_item() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                RAISE EXCEPTION 'duplicate item update blocked';
             END;
             $$;
             CREATE TRIGGER block_duplicate_item BEFORE UPDATE OF actual_path ON job_items
             FOR EACH ROW WHEN (NEW.reason = 'duplicate_deleted') EXECUTE FUNCTION block_duplicate_item();",
            "DROP TRIGGER block_duplicate_item ON job_items; DROP FUNCTION block_duplicate_item()",
        ),
    };
    fixture.execute(block_items).await?;
    assert!(
        store
            .save_duplicate_action(operation, id, &deleting.id, "checkpoint", update, &[])
            .await
            .is_err()
    );
    assert_eq!(
        reopened.deletion_checkpoint(operation).await?.as_deref(),
        Some("initial")
    );
    assert_eq!(
        reopened.duplicate_group(id, &deleting.id).await?,
        Some((deleting.clone(), strict.1.clone()))
    );
    assert_eq!(reopened.snapshot(id).await?, Some(done));
    assert_eq!(
        reopened.items(id, 1, 1, None).await?,
        std::slice::from_ref(&first_removed)
    );
    fixture.execute(unblock_items).await?;
    store
        .save_duplicate_action(operation, id, &deleting.id, "checkpoint", update, &[])
        .await?;
    store
        .save_duplicate_action(operation, id, &deleting.id, "checkpoint", None, &[])
        .await?;
    assert_eq!(
        reopened.duplicate_group(id, &deleting.id).await?,
        Some((progress.clone(), strict.1.clone()))
    );
    let first_deleted_item = JobItem {
        status: ItemStatus::Updated,
        actual_path: String::new(),
        reason: Some("duplicate_deleted".into()),
        ..first_removed
    };
    assert_eq!(
        reopened.items(id, 0, 10, Some("duplicate_deleted")).await?,
        std::slice::from_ref(&first_deleted_item)
    );
    let checkpoint_snapshot = reopened.snapshot(id).await?.unwrap();
    let original_reason = "fingerprint_unavailable_for_file";
    assert_eq!(
        reopened.reason_counts(id).await?.get(original_reason),
        Some(&1)
    );
    let filtered = reopened
        .job_files(
            root,
            id,
            &FileFilter {
                reason: Some(original_reason.into()),
                ..Default::default()
            },
            0,
            10,
        )
        .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered[0].result.reason.as_deref(),
        Some("duplicate_deleted")
    );
    assert_eq!(filtered[0].result.other_reasons, [original_reason]);
    assert_eq!(
        (
            checkpoint_snapshot.updated,
            checkpoint_snapshot.unchanged,
            checkpoint_snapshot.skipped,
            checkpoint_snapshot.failed,
            checkpoint_snapshot.missing_tags,
        ),
        (1, 0, 1, 1, 1)
    );
    let mut another_scan = scan.clone();
    another_scan.id = "duplicates-z".into();
    another_scan.status = JobStatus::Running;
    another_scan.run_status = another_scan.status.into();
    store.create_scoped(&another_scan, root).await?;
    let repeated_group = duplicate_group(&deleting.id, &[IdenticalFile, IdenticalPcm]);
    store.put_item(&another_scan.id, &last_removed).await?;
    store
        .publish_duplicate_groups(&another_scan.id, &[repeated_group])
        .await?;
    let other = "other-operation";
    assert!(
        store
            .enqueue_deletion(
                other,
                root,
                &another_scan.id,
                &deleting.id,
                &paths,
                &request
            )
            .await?
    );
    assert!(
        store
            .begin_duplicate_deletion(other, &another_scan.id, &deleting, "other job")
            .await?
    );
    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted.deletion_checkpoint(operation).await?.as_deref(),
        Some("checkpoint")
    );
    assert_eq!(
        restarted.deletion_checkpoint(other).await?.as_deref(),
        Some("other job")
    );
    // Identical group names on different scans must not authorize each other's writes.
    assert!(
        restarted
            .save_duplicate_action(other, id, &deleting.id, "wrong job", None, &[])
            .await
            .is_err()
    );

    let removed = &deleting.files[1].path;
    for (link_root, alias, target) in [
        (root, "alias.flac", removed.as_str()),
        (root, "retained.flac", deleting.recommended.as_str()),
        ("other-root", "alias.flac", removed.as_str()),
    ] {
        assert!(
            store
                .save_managed_link(
                    link_root,
                    &ManagedLink {
                        link_path: alias.into(),
                        target_path: target.into(),
                        receipt: "receipt".into()
                    },
                    None,
                )
                .await?
        );
    }
    let mut final_group = progress.clone();
    final_group.deleted.push(last_removed.path.clone());
    final_group.state = DuplicateState::Conflict;
    // A late result write failure rolls back the final state and keeps its checkpoint.
    fixture.execute(block_items).await?;
    assert!(
        store
            .finish_duplicate_action(operation, id, &final_group, &[])
            .await
            .is_err()
    );
    assert_eq!(
        restarted.duplicate_group(id, &deleting.id).await?,
        Some((progress, strict.1.clone()))
    );
    assert_eq!(
        restarted.deletion_checkpoint(operation).await?.as_deref(),
        Some("checkpoint")
    );
    assert_eq!(restarted.snapshot(id).await?, Some(checkpoint_snapshot));
    assert_eq!(
        restarted.items(id, 2, 1, None).await?,
        std::slice::from_ref(&last_removed)
    );
    fixture.execute(unblock_items).await?;
    restarted
        .finish_duplicate_action(operation, id, &final_group, &[])
        .await?;
    restarted
        .finish_duplicate_action(operation, id, &final_group, &[])
        .await?;
    assert_eq!(
        restarted.items(&another_scan.id, 0, 10, None).await?,
        std::slice::from_ref(&last_removed)
    );
    assert_eq!(
        restarted
            .items(id, 0, 10, Some("duplicate_deleted"))
            .await?,
        [
            first_deleted_item,
            JobItem {
                status: ItemStatus::Updated,
                actual_path: String::new(),
                reason: Some("duplicate_deleted".into()),
                ..last_removed
            }
        ]
    );
    let completed = restarted.snapshot(id).await?.unwrap();
    assert_eq!(
        (
            completed.updated,
            completed.unchanged,
            completed.skipped,
            completed.failed,
            completed.missing_tags,
        ),
        (2, 0, 1, 0, 1)
    );
    // Only verified alias work can release a managed-link receipt.
    assert!(store.managed_link(root, "alias.flac").await?.is_some());
    assert!(store.managed_link(root, "retained.flac").await?.is_some());
    assert!(
        store
            .managed_link("other-root", "alias.flac")
            .await?
            .is_some()
    );
    assert_eq!(
        store.duplicate_group(id, &deleting.id).await?,
        Some((final_group.clone(), strict.1))
    );
    assert_eq!(
        restarted.duplicate_request_group(operation).await?,
        Some(final_group)
    );
    assert!(
        store
            .save_duplicate_action(operation, id, &deleting.id, "late", None, &[])
            .await
            .is_err()
    );
    let entries = restarted.admission_queue().await?;
    let deletion_position = |operation| {
        entries
            .iter()
            .find(|entry| entry.deletion.as_deref() == Some(operation))
            .unwrap()
            .position
    };
    let Dispatch::Claimed(claim) = restarted
        .claim_task(
            operation,
            deletion_position(operation),
            root,
            100,
            NonZeroUsize::MIN,
        )
        .await?
    else {
        anyhow::bail!("completed receipt missing its engine work");
    };
    let report = task_engine::Report::verified_failure(
        claim,
        task_engine::Failure {
            kind: task_engine::FailureKind::Retry(task_engine::RetryClass::DatabaseConnection),
            detail: "lost final commit acknowledgement".into(),
        },
    );
    assert!(restarted.complete_task(&report, 101, 0).await?);
    assert!(
        restarted
            .duplicate_request_group(operation)
            .await?
            .is_none()
    );

    let Dispatch::Claimed(claim) = restarted
        .claim_task(
            other,
            deletion_position(other),
            root,
            102,
            NonZeroUsize::MIN,
        )
        .await?
    else {
        anyhow::bail!("pending receipt missing its engine work");
    };
    let report = task_engine::Report::verified_failure(
        claim,
        task_engine::Failure {
            kind: task_engine::FailureKind::Permanent,
            detail: "Cannot verify duplicate workspace".into(),
        },
    );
    assert!(restarted.complete_task(&report, 103, 0).await?);
    let entries = restarted.admission_queue().await?;
    assert!(
        !entries
            .iter()
            .any(|entry| entry.deletion.as_deref() == Some(operation))
    );
    let fence = entries
        .iter()
        .find(|entry| entry.deletion.as_deref() == Some(other))
        .context("review admission fence")?;
    assert_eq!(fence.job.status, JobStatus::Interrupted);
    assert_eq!(fence.paths.as_ref(), Some(&paths));
    assert_eq!(
        store.deletion_checkpoint(other).await?.as_deref(),
        Some("other job")
    );
    let needs_review = store
        .duplicate_request_group(other)
        .await?
        .context("review group")?;
    assert_eq!(needs_review.state, DuplicateState::Deleting);
    let diagnostic = needs_review.diagnostic.context("review diagnostic")?;
    assert_eq!(diagnostic.stage, FileErrorStage::Delete);
    assert!(diagnostic.message.contains("Manual verification required"));
    assert!(
        diagnostic
            .message
            .contains("Cannot verify duplicate workspace")
    );
    // The group and pending deletion cascade with their job.
    fixture
        .execute("DELETE FROM jobs WHERE id = 'duplicates-z'")
        .await?;
    assert_eq!(
        store
            .duplicate_group(&another_scan.id, &deleting.id)
            .await?,
        None
    );
    assert!(store.duplicate_request_group(other).await?.is_none());
    Ok(())
}

async fn managed_links_contract(url: &str, store: &Store) -> Result<()> {
    let root = "link-root";
    let first = ManagedLink {
        link_path: "Compilations/a'一.flac".into(),
        target_path: "Studio/现场.flac".into(),
        receipt: r#"{"inode":1,"target":"../Studio/现场.flac"}"#.into(),
    };
    let sibling = ManagedLink {
        link_path: "Compilations/é.flac".into(),
        ..first.clone()
    };
    let moved = ManagedLink {
        target_path: "Moved/现场.flac".into(),
        receipt: r#"{"inode":2,"target":"../Moved/现场.flac"}"#.into(),
        ..first.clone()
    };
    assert!(!store.save_managed_link(root, &moved, Some(&first)).await?);
    assert!(store.save_managed_link(root, &sibling, None).await?);
    assert!(store.save_managed_link(root, &first, None).await?);
    assert!(store.save_managed_link(root, &first, None).await?);
    assert!(!store.save_managed_link(root, &moved, None).await?);
    assert!(
        store
            .save_managed_link("another-root", &first, None)
            .await?
    );

    let reopened = Store::connect(url).await?;
    assert_eq!(
        reopened.managed_links(root, &first.target_path).await?,
        vec![first.clone(), sibling.clone()]
    );
    assert_eq!(
        reopened.managed_link(root, &first.link_path).await?,
        Some(first.clone())
    );
    assert_eq!(
        reopened
            .managed_link("absent-root", &first.link_path)
            .await?,
        None
    );
    let wrong_receipt = ManagedLink {
        receipt: "{}".into(),
        ..first.clone()
    };
    assert!(
        !reopened
            .save_managed_link(root, &moved, Some(&wrong_receipt))
            .await?
    );
    assert!(
        !reopened
            .save_managed_link(root, &moved, Some(&sibling))
            .await?
    );

    let alternative = ManagedLink {
        receipt: r#"{"inode":3}"#.into(),
        ..moved.clone()
    };
    let (updated, competing) = tokio::join!(
        store.save_managed_link(root, &moved, Some(&first)),
        reopened.save_managed_link(root, &alternative, Some(&first)),
    );
    let updated = updated?;
    assert_ne!(updated, competing?);
    let (winner, loser) = if updated {
        (moved, alternative)
    } else {
        (alternative, moved)
    };
    assert!(
        reopened
            .save_managed_link(root, &winner, Some(&first))
            .await?
    );
    assert!(
        !reopened
            .save_managed_link(root, &loser, Some(&first))
            .await?
    );
    assert_eq!(
        reopened.managed_links(root, &first.target_path).await?,
        vec![sibling]
    );
    assert_eq!(
        reopened.managed_links(root, &winner.target_path).await?,
        vec![winner]
    );
    assert_eq!(
        reopened
            .managed_link("another-root", &first.link_path)
            .await?,
        Some(first)
    );
    Ok(())
}

fn verified_mapping(destination: &str, release_key: &str, directory: &str) -> AlbumDirectory {
    AlbumDirectory {
        destination: destination.into(),
        release_key: release_key.into(),
        directory: directory.into(),
        normalized_path: directory.to_lowercase(),
        evidence: Some(r#"{"date":"2017-03-03","title":"现场"}"#.into()),
        normalized_title: Some("现场".into()),
        revision: uuid::Uuid::new_v4().to_string(),
    }
}

async fn verified_album_directory_contract(url: &str, store: &Store) -> Result<()> {
    let root = "verified-album-root";
    let original = verified_mapping("Inbox", "release-a", "Inbox/现场");
    assert!(store.confirm_album_directory(root, &original, &[]).await?);
    let elsewhere = verified_mapping("Archive", "release-a", "Archive/Old/现场");
    let sibling = AlbumDirectory {
        evidence: Some(r#"{"date":"2017","title":"现场"}"#.into()),
        ..verified_mapping("Archive", "tags:partial", "Archive/现场 (2)")
    };
    let archived = verified_mapping("Archive", "release-a", "Archive/Artist/现场");
    for mapping in [&elsewhere, &sibling] {
        assert!(store.confirm_album_directory(root, mapping, &[]).await?);
    }
    assert!(
        store
            .confirm_album_directory("foreign", &archived, &[])
            .await?
    );
    assert_eq!(
        store.album_candidates(root, "Archive", "现场").await?,
        [elsewhere.clone(), sibling.clone()]
    );
    assert_eq!(
        store.album_by_path(root, &archived.normalized_path).await?,
        None
    );
    assert!(
        !store
            .confirm_album_directory(root, &archived, std::slice::from_ref(&original))
            .await?
    );
    assert_eq!(
        store.album_by_path(root, "inbox/现场").await?,
        Some(original.clone())
    );
    let stale = AlbumDirectory {
        evidence: None,
        ..elsewhere.clone()
    };
    assert!(!store.release_album_directory(root, &stale).await?);
    assert!(
        !store
            .confirm_album_directory(root, &archived, &[original.clone(), stale])
            .await?
    );
    assert_eq!(
        store.album_by_path(root, "inbox/现场").await?,
        Some(original.clone())
    );

    let observed = [original.clone(), elsewhere.clone()];
    assert!(
        store
            .confirm_album_directory(root, &archived, &observed)
            .await?
    );
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.album_by_path(root, "inbox/现场").await?, None);
    assert_eq!(
        reopened
            .album_by_path(root, &elsewhere.normalized_path)
            .await?,
        None
    );
    assert_eq!(
        reopened
            .album_by_container(root, "Archive", "release-a", None)
            .await?,
        Some(archived.clone())
    );
    let reimported = verified_mapping("Inbox", "release-a", "Inbox/现场");
    assert!(
        reopened
            .confirm_album_directory(root, &reimported, &[])
            .await?
    );
    assert!(
        reopened
            .confirm_album_directory(root, &archived, &observed)
            .await?
    );
    assert!(!reopened.release_album_directory(root, &original).await?);
    assert_eq!(
        reopened.album_by_path(root, "inbox/现场").await?,
        Some(reimported)
    );
    assert_eq!(
        reopened
            .album_by_path("foreign", &archived.normalized_path)
            .await?,
        Some(archived.clone())
    );
    assert_eq!(
        reopened.album_candidates(root, "Archive", "现场").await?,
        [archived.clone(), sibling]
    );
    let refreshed = AlbumDirectory {
        revision: uuid::Uuid::new_v4().to_string(),
        ..archived.clone()
    };
    assert!(
        reopened
            .confirm_album_directory(root, &refreshed, std::slice::from_ref(&archived))
            .await?
    );
    assert!(!reopened.release_album_directory(root, &archived).await?);
    assert!(
        !reopened
            .confirm_album_directory(root, &archived, &observed)
            .await?
    );
    assert_eq!(
        reopened
            .album_by_path(root, &refreshed.normalized_path)
            .await?,
        Some(refreshed)
    );

    let first = verified_mapping("Archive", "first", "Archive/Shared");
    let second = verified_mapping("Archive", "second", "Archive/SHARED");
    let (one, two) = tokio::join!(
        store.confirm_album_directory(root, &first, &[]),
        reopened.confirm_album_directory(root, &second, &[]),
    );
    let one = one?;
    assert_ne!(one, two?);
    let winner = if one { first } else { second };
    assert_eq!(
        store.album_by_path(root, &winner.normalized_path).await?,
        Some(winner.clone())
    );
    assert!(store.release_album_directory(root, &winner).await?);
    assert!(!store.release_album_directory(root, &winner).await?);
    assert_eq!(
        store.album_by_path(root, &winner.normalized_path).await?,
        None
    );
    Ok(())
}

async fn item_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let j = job("job'一", 100);
    let id = &j.id;
    let root = "device:inode:现场";
    store.create_scoped(&j, root).await?;
    assert!(store.create_scoped(&j, "replacement").await.is_err());
    assert_eq!(store.root_key(id).await?.as_deref(), Some(root));
    assert_eq!(store.get(id).await?, Some(j.clone()));
    assert_eq!(store.get("absent").await?, None);
    assert!(
        store
            .set_status("absent", JobStatus::Failed, None)
            .await
            .is_err()
    );
    assert_eq!(admitted_job_ids(store).await?, [id.as_str()]);
    store
        .set_status(id, JobStatus::Running, Some("resuming"))
        .await?;
    assert_eq!(admitted_job_ids(store).await?, [id.as_str()]);
    let running = store.get(id).await?.unwrap();
    assert_eq!(running.status, JobStatus::Running);
    assert_eq!(running.reason.as_deref(), Some("resuming"));

    let mut first = item("a'一.flac");
    first.links = vec!["Compilations/old.flac".into()];
    let mut next = item("c.flac");
    let after = item("é.flac");
    for result in [&after, &next, &first] {
        store.put_item(id, result).await?;
    }
    let mut filter = FileFilter {
        reason: Some("missing_tags".into()),
        ..Default::default()
    };
    assert!(store.job_files(root, id, &filter, 0, 0).await?.is_empty());
    let page = store.job_files(root, id, &filter, 1, 1).await?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].result.path, next.path);
    assert_eq!(page[0].result.missing, next.missing);
    assert_eq!(page[0].result.outcome, JobOutcome::MissingTags);
    let first_row = store.job_files(root, id, &filter, 0, 1).await?.remove(0).id;
    filter.reason = Some("other".into());
    assert!(store.job_files(root, id, &filter, 0, 2).await?.is_empty());
    next.status = ItemStatus::Failed;
    next.reason = Some("decode_failed".into());
    next.missing.clear();
    next.media = None;
    store.put_item(id, &next).await?;
    let mut moved = first.clone();
    moved.actual_path = "moved/现场.flac".into();
    moved.reason = None;
    moved.missing.clear();
    moved.status = ItemStatus::Updated;
    moved.links = vec!["Compilations/a'一.flac".into(), "Highlights/é.flac".into()];
    let with_details = moved
        .clone()
        .with_file_error(FileErrorStage::Write, "fixture write issue".into());

    store.save_intent(id, &first.path, "old").await?;
    store.save_intent(id, &first.path, "new'payload").await?;
    let reopened = Store::connect(url).await?;
    let expected_intent = Some((first.path.clone(), "new'payload".into()));
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);

    // Force the second half of completion to fail. The previous item, counts
    // and the intent must all survive the transaction rollback.
    fixture
        .execute(
            "CREATE TABLE hold_intent (job_id TEXT, path TEXT,
             FOREIGN KEY (job_id, path) REFERENCES file_intents (job_id, path));
         INSERT INTO hold_intent SELECT job_id, path FROM file_intents",
        )
        .await?;
    assert!(reopened.complete_intent(id, &with_details).await.is_err());
    assert_eq!(reopened.items(id, 0, 1, None).await?, vec![first]);
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);
    assert_eq!(reopened.get(id).await?.unwrap().updated, 0);
    assert_eq!(
        reopened.job_file_details(root, id, &first_row).await?,
        Some(JobFileDetails::default())
    );
    fixture.execute("DROP TABLE hold_intent").await?;
    reopened.complete_intent(id, &with_details).await?;
    reopened.complete_intent(id, &moved).await?;
    assert_eq!(
        store.job_file_details(root, id, &first_row).await?,
        with_details.details.map(|details| *details)
    );
    let previous_revision = store.snapshot(id).await?.unwrap().revision;
    let corrected = moved
        .clone()
        .with_file_error(FileErrorStage::Verify, "a more precise cause".into());
    reopened.put_item(id, &corrected).await?;
    reopened.put_item(id, &corrected).await?;
    assert_eq!(
        store.snapshot(id).await?.unwrap().revision,
        previous_revision + 1
    );
    assert_eq!(
        store.job_file_details(root, id, &first_row).await?,
        corrected.details.map(|details| *details)
    );
    let cleared = JobItem {
        details: Some(Box::default()),
        ..moved.clone()
    };
    reopened.put_item(id, &cleared).await?;
    assert_eq!(
        store.job_file_details(root, id, &first_row).await?,
        Some(JobFileDetails::default())
    );
    assert_eq!(
        store.snapshot(id).await?.unwrap().revision,
        previous_revision + 2
    );
    assert_eq!(store.items(id, 0, 1, None).await?, vec![moved.clone()]);
    assert_eq!(store.next_intent(id, None).await?, None);
    assert!(store.has_input_item(id, &moved.path).await?);
    assert!(!store.has_input_item(id, &moved.actual_path).await?);
    assert!(!store.has_input_item("unrelated-job", &moved.path).await?);
    assert_eq!(
        store.items(id, 1, 2, None).await?,
        vec![next, after.clone()]
    );
    filter.reason = Some("missing_tags".into());
    let remaining = store.job_files(root, id, &filter, 0, 10).await?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].result.path, after.path);
    assert_eq!(remaining[0].result.missing, after.missing);
    let result = store.get(id).await?.unwrap();
    assert_eq!(
        (
            result.updated,
            result.unchanged,
            result.skipped,
            result.failed,
            result.missing_tags
        ),
        (1, 0, 1, 1, 1)
    );
    store.set_status(id, JobStatus::Completed, None).await?;
    assert!(admitted_job_ids(store).await?.is_empty());
    assert_eq!(store.get(id).await?.unwrap().reason, None);
    Ok(())
}

async fn concurrency_contract(store: &Store) -> Result<()> {
    let mut shared = job("parallel", 200);
    shared.kind = JobKind::Scan;
    store.create_scoped(&shared, "parallel-root").await?;
    let mut clients = JoinSet::new();
    for client in 0..16 {
        let store = store.clone();
        clients.spawn(async move {
            for turn in 0..4 {
                let mut output = item(&format!("file-{client}-{turn}"));
                output.status = ItemStatus::Unchanged;
                store.put_item("parallel", &output).await?;
                assert!(store.has_input_item("parallel", &output.path).await?);
                // Writers contend on both a common path and the job counters.
                output.path = "common".into();
                store.put_item("parallel", &output).await?;
                let snapshot = store.get("parallel").await?.unwrap();
                assert_eq!(snapshot.unchanged, snapshot.missing_tags);
            }
            anyhow::Ok(())
        });
    }
    while let Some(done) = clients.join_next().await {
        done??;
    }
    assert_eq!(store.get("parallel").await?.unwrap().unchanged, 65);

    for n in 0..101 {
        let mut recent = job(&format!("recent-{n:03}"), 201 + n / 2);
        recent.status = JobStatus::Completed;
        recent.run_status = recent.status.into();
        store.create_scoped(&recent, "parallel-root").await?;
    }
    let first_page = store.list_job_page(0, 100).await?;
    assert_eq!(first_page.len(), 100);
    assert_eq!(first_page[0].id, shared.id);
    assert_eq!(first_page[1].id, "recent-100");
    assert_eq!(first_page[2].id, "recent-099");
    assert_eq!(first_page[3].id, "recent-098");
    assert_eq!(first_page[99].id, "recent-002");

    let second_page = store.list_job_page(100, 2).await?;
    assert_eq!(second_page[0].id, "recent-001");
    assert_eq!(second_page[1].id, "recent-000");
    assert_eq!(admitted_job_ids(store).await?, [shared.id]);
    Ok(())
}

async fn queue_contract(url: &str, store: &Store) -> Result<()> {
    let queued = "queue-idle";
    let cancel = musicdrawer::domain::jobs::CancelJob::default();
    assert!(
        store
            .cancel_confirmed("missing-queue-job", &cancel)
            .await?
            .is_none()
    );
    assert!(!store.cancel_requested("missing-queue-job").await?);
    store.create_scoped(&job(queued, 1), "queue-root").await?;
    store
        .defer_file_with_fields(queued, "waiting.flac", "grace_period", 1, &[])
        .await?;
    assert_eq!(
        store.cancel_confirmed(queued, &cancel).await?.as_deref(),
        Some(queued)
    );
    assert!(store.cancel_confirmed(queued, &cancel).await?.is_none());
    store.set_status(queued, JobStatus::Running, None).await?;
    assert_eq!(
        store.snapshot(queued).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(!admitted_job_ids(store).await?.iter().any(|id| id == queued));
    assert_eq!(store.earliest_deferred(queued).await?, None);

    let start_race = "queue-start-cas";
    store
        .create_scoped(&job(start_race, 2), "queue-root")
        .await?;
    let (requested, started) = tokio::join!(
        store.cancel_confirmed(start_race, &cancel),
        store.set_status(start_race, JobStatus::Running, None)
    );
    assert_eq!(requested?.as_deref(), Some(start_race));
    started?;
    assert!(store.cancel_requested(start_race).await?);
    assert!(matches!(
        store.snapshot(start_race).await?.unwrap().status,
        JobStatus::Running | JobStatus::Cancelled
    ));
    store
        .set_status(start_race, JobStatus::Failed, None)
        .await?;
    assert_eq!(
        store.snapshot(start_race).await?.unwrap().status,
        JobStatus::Cancelled
    );

    let planned = "queue-with-unpublished-plan";
    store.create_scoped(&job(planned, 2), "queue-root").await?;
    store
        .save_intent(planned, "held.flac", "unpublished")
        .await?;
    let entries = store.admission_queue().await?;
    let waiting = entries
        .iter()
        .find(|entry| entry.job.id == planned)
        .unwrap();
    assert!(store.cancel_confirmed(planned, &cancel).await?.is_some());
    let now = jiff::Timestamp::now().as_millisecond();
    assert!(matches!(
        store
            .claim_task(
                planned,
                waiting.position,
                "queue-root",
                now,
                NonZeroUsize::MIN
            )
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    assert_eq!(
        store.snapshot(planned).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        store.file_intent(planned, "held.flac").await?.as_deref(),
        Some("unpublished")
    );
    assert!(
        !admitted_job_ids(store)
            .await?
            .iter()
            .any(|id| id == planned)
    );

    let running = "queue-with-checkpoint";
    store.create_scoped(&job(running, 2), "queue-root").await?;
    store
        .save_intent(running, "held.flac", "durable write")
        .await?;
    store
        .mark_file_inventory_scope(running, "held.flac", "held.flac", "out.flac")
        .await?;
    assert!(store.cancel_confirmed(running, &cancel).await?.is_some());
    assert_eq!(
        store.snapshot(running).await?.unwrap().status,
        JobStatus::Queued
    );
    let pending = store.admission_queue().await?;
    let saved = pending
        .iter()
        .find(|entry| entry.job.id == running)
        .unwrap();
    assert!(matches!(
        store
            .claim_task(
                running,
                saved.position,
                "queue-root",
                now,
                NonZeroUsize::MIN
            )
            .await?,
        Dispatch::Claimed(_)
    ));
    assert!(
        store
            .inventory_path_pending("queue-root", "out.flac")
            .await?
    );
    for delay in [45_000, 60_000, 60_000] {
        let before = jiff::Timestamp::now().as_millisecond();
        store.defer_busy(running, "held.flac", 45_000, None).await?;
        let after = jiff::Timestamp::now().as_millisecond();
        let ready = store.earliest_deferred(running).await?.unwrap();
        assert!((before + delay..=after + delay).contains(&ready));
    }
    let deadline = jiff::Timestamp::now().as_millisecond() + 1_000;
    store
        .defer_busy(running, "held.flac", 10, Some(deadline))
        .await?;
    assert_eq!(store.earliest_deferred(running).await?, Some(deadline));
    store.defer_busy(running, "held.flac", 10, None).await?;
    assert!(store.earliest_deferred(running).await?.unwrap() > deadline);
    store
        .defer_file_with_fields(running, "a.flac", "grace_period", 0, &[])
        .await?;
    store
        .defer_file_with_fields(running, "b.flac", "waiting_for_tags", 0, &[])
        .await?;
    store
        .defer_file_with_fields(running, "z.flac", "grace_period", 0, &[])
        .await?;
    let reopened = Store::connect(url).await?;
    let now = jiff::Timestamp::now().as_millisecond();
    assert!(reopened.cancel_requested(running).await?);
    assert!(reopened.deferred_file(running, "a.flac").await?);
    assert!(!reopened.deferred_file(running, "A.flac").await?);
    let first = reopened.scheduled_file_work(running, &[], 1).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, "a.flac");
    assert!(first[0].1 <= now);
    let without_active = reopened
        .scheduled_file_work(running, &["a.flac"], 2)
        .await?;
    assert_eq!(
        without_active
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["b.flac", "z.flac"],
    );
    assert!(without_active.iter().all(|(_, at)| *at <= now));
    reopened
        .save_intent(running, "a.flac", "acknowledge this write")
        .await?;
    reopened.complete_intent(running, &item("a.flac")).await?;
    assert_eq!(reopened.file_intent(running, "a.flac").await?, None);
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened.defer_busy(running, "a.flac", 1, None).await?;
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened.clear_deferred(running, "b.flac").await?;
    assert_eq!(
        reopened
            .scheduled_file_work(running, &[], 3)
            .await?
            .into_iter()
            .filter(|(_, at)| *at <= now)
            .map(|(path, _)| path)
            .collect::<Vec<_>>(),
        ["z.flac"]
    );
    reopened
        .set_status(running, JobStatus::Completed, None)
        .await?;
    assert_eq!(
        reopened.snapshot(running).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(reopened.earliest_deferred(running).await?, None);
    assert_eq!(
        reopened.file_intent(running, "held.flac").await?.as_deref(),
        Some("durable write")
    );
    reopened.clear_intent(running, "held.flac").await?;
    reopened.clear_intent(running, "held.flac").await?;
    assert_eq!(reopened.file_intent(running, "held.flac").await?, None);

    let duplicate = duplicate_group("cancel-publication", &[DuplicateEvidence::IdenticalFile]);
    for (id, find_duplicates) in [
        ("queue-completion-cas", false),
        ("queue-cancel-publish", true),
    ] {
        let mut candidate = job(id, 3);
        if find_duplicates {
            candidate.kind = JobKind::FindDuplicates;
        }
        store.create_scoped(&candidate, "queue-root").await?;
        store.set_status(id, JobStatus::Running, None).await?;
        let finish = async {
            if find_duplicates {
                store
                    .publish_duplicate_groups(id, std::slice::from_ref(&duplicate))
                    .await
            } else {
                store.set_status(id, JobStatus::Completed, None).await
            }
        };
        let (accepted, finished) = tokio::join!(reopened.cancel_confirmed(id, &cancel), finish);
        finished?;
        let accepted = accepted?.is_some();
        let status = store.snapshot(id).await?.unwrap().status;
        assert_eq!(
            status,
            if accepted {
                JobStatus::Cancelled
            } else {
                JobStatus::Completed
            }
        );
        assert!(store.cancel_confirmed(id, &cancel).await?.is_none());
        assert_eq!(store.cancel_requested(id).await?, accepted);
        if find_duplicates {
            assert_eq!(
                store.duplicate_group(id, &duplicate.0.id).await?.is_some(),
                !accepted
            );
        }
    }

    let duplicate_cancelled = "queue-cancel-before-publication";
    let mut candidate = job(duplicate_cancelled, 4);
    candidate.kind = JobKind::FindDuplicates;
    store.create_scoped(&candidate, "queue-root").await?;
    store
        .set_status(duplicate_cancelled, JobStatus::Running, None)
        .await?;
    assert!(
        store
            .cancel_confirmed(duplicate_cancelled, &cancel)
            .await?
            .is_some()
    );
    store
        .publish_duplicate_groups(duplicate_cancelled, &[duplicate])
        .await?;
    assert_eq!(
        store.snapshot(duplicate_cancelled).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(
        store
            .duplicate_groups(duplicate_cancelled, None, 0, 10)
            .await?
            .is_empty()
    );
    Ok(())
}

impl Fixture {
    async fn stored_identity(&mut self, job: &str, path: &str) -> Result<Option<FileIdentity>> {
        use musicdrawer::infrastructure::filesystem::FileObservation;

        let saved: Option<String> = with_fixture_transaction!(self, tx, {
            sqlx::query_scalar(
                "SELECT identity FROM job_path_identities
                 WHERE job_id = $1 AND path = $2 AND identity IS NOT NULL",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?
        });
        Ok(saved
            .as_deref()
            .map(serde_json::from_str::<FileObservation>)
            .transpose()?
            .map(|observation| observation.identity))
    }

    async fn removal(&mut self, root: &str, path: &str) -> Result<Option<(String, String)>> {
        Ok(with_fixture_transaction!(self, tx, {
            sqlx::query_as(
                "SELECT job_id, file_id FROM own_removals WHERE root_key = $1 AND path = $2",
            )
            .bind(root)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?
        }))
    }

    async fn move_receipt(
        &mut self,
        root: &str,
        source: &str,
        identity: &FileIdentity,
    ) -> Result<Option<(String, String, Option<String>)>> {
        Ok(with_fixture_transaction!(self, tx, {
            sqlx::query_as(
                "SELECT job_id, actual_path, output_observation FROM job_move_receipts
                 WHERE root_key = $1 AND source_key = $2 AND old_path = $3 AND identity = $4",
            )
            .bind(root)
            .bind(blake3::hash(source.as_bytes()).to_hex().to_string())
            .bind(source)
            .bind(serde_json::to_string(identity)?)
            .fetch_optional(&mut *tx)
            .await?
        }))
    }
}

async fn file_retry_contract(url: &str, store: &Store) -> Result<()> {
    use task_engine::{Failure, FailureKind, RetryClass};

    let root = "file-retry-root";
    let mut scan = job("file-retry-scan", 1);
    scan.kind = JobKind::Scan;
    store.create_scoped(&scan, root).await?;
    store.set_status(&scan.id, JobStatus::Running, None).await?;
    let failure = Failure {
        kind: FailureKind::Retry(RetryClass::FileChanged),
        detail: "file changed while reading".into(),
    };
    let stage = "library_scan";
    let path = "changing.flac";
    let before = jiff::Timestamp::now().as_millisecond();
    let at = store
        .retry_file(&scan.id, stage, path, &failure)
        .await?
        .expect("first read change schedules a retry");
    assert!((before + 1_000..=jiff::Timestamp::now().as_millisecond() + 1_100).contains(&at));

    let reopened = Store::connect(url).await?;
    reopened.recover_queue(root, before).await?;
    assert_eq!(
        reopened.file_retry_at(&scan.id, stage, path).await?,
        Some(at)
    );
    assert_eq!(
        reopened.file_retry_at(&scan.id, "execute", path).await?,
        None
    );
    assert_eq!(
        reopened.snapshot(&scan.id).await?.unwrap().status,
        JobStatus::Queued
    );
    reopened
        .cancel_confirmed(&scan.id, &Default::default())
        .await?;
    assert_eq!(reopened.file_retry_at(&scan.id, stage, path).await?, None);
    Ok(())
}

async fn move_receipt_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let music = directory.path().canonicalize()?;
    let original = music.join("original.flac");
    let actual = music.join("actual.flac");
    let root = "root-without-configured-sources";
    let waiting = "move-receipt-consumer";
    store.create_scoped(&job(waiting, 1), root).await?;
    std::fs::write(&original, b"original file")?;
    let observed = observe_identity(&music, "original.flac")?;
    let identity = &observed.identity;
    assert_eq!(
        fixture.stored_identity(waiting, "original.flac").await?,
        None
    );
    let saved = store
        .bind_file_observation(waiting, "original.flac", &observed)
        .await?
        .context("missing input binding")?;
    assert_eq!(&saved.identity, identity);
    assert_eq!(saved.birth, observed.birth);
    store
        .observe_file(
            root,
            &InventoryObservation {
                path: "original.flac".into(),
                expected: None,
                change: ObservationChange::Read {
                    identity: "verified-audio".into(),
                    version: "original-version".into(),
                    media: Media::default(),
                },
            },
        )
        .await?;
    let prior = store
        .inventory_path(root, "original.flac")
        .await?
        .context("missing source record")?;
    std::fs::rename(&original, &actual)?;
    assert_eq!(&observe_identity(&music, "actual.flac")?.identity, identity);
    std::fs::write(&original, b"new occupant")?;
    let replacement = observe_identity(&music, "original.flac")?;

    let id = "move-receipt";
    store.create_scoped(&job(id, 1), root).await?;
    store
        .save_intent(id, "original.flac", "physical move checkpoint")
        .await?;
    let result = JobItem {
        actual_path: "actual.flac".into(),
        status: ItemStatus::Updated,
        reason: None,
        missing: Vec::new(),
        ..item("original.flac")
    };
    let movement = InventoryObservation {
        path: result.actual_path.clone(),
        expected: None,
        change: ObservationChange::Move {
            source: result.path.clone(),
            prior: prior.clone(),
            identity: prior.identity.clone(),
            version: "moved-version".into(),
            media: Media::default(),
        },
    };
    let source = (result.path.as_str(), identity);
    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER hold_move BEFORE DELETE ON file_intents
             WHEN OLD.job_id = 'move-receipt' BEGIN SELECT RAISE(ABORT, 'move blocked'); END;",
            "DROP TRIGGER hold_move",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION hold_move() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'move blocked'; END; $$;
             CREATE TRIGGER hold_move BEFORE DELETE ON file_intents
             FOR EACH ROW WHEN (OLD.job_id = 'move-receipt') EXECUTE FUNCTION hold_move();",
            "DROP TRIGGER hold_move ON file_intents; DROP FUNCTION hold_move()",
        ),
    };
    fixture.execute(block).await?;
    let blocked = store
        .complete_inventory_move(id, &result, source, None, Some(&movement), false)
        .await;
    fixture.execute(unblock).await?;
    assert!(format!("{:#}", blocked.unwrap_err()).contains("move blocked"));
    assert!(store.job_file_moves(id).await?.is_empty());
    assert!(
        fixture
            .move_receipt(root, &result.path, identity)
            .await?
            .is_none()
    );
    assert!(store.file_intent(id, &result.path).await?.is_some());
    assert!(store.items(id, 0, 1, None).await?.is_empty());
    assert_eq!(
        store.inventory_path(root, &result.path).await?.as_ref(),
        Some(&prior)
    );
    assert!(
        store
            .inventory_path(root, &result.actual_path)
            .await?
            .is_none()
    );
    assert!(
        store
            .job_inventory_input(waiting, &result.path)
            .await?
            .is_none()
    );
    assert_eq!(fixture.removal(root, &result.path).await?, None);

    store
        .complete_inventory_move(id, &result, source, None, Some(&movement), true)
        .await?;
    assert!(store.file_intent(id, "original.flac").await?.is_some());
    let reopened = Store::connect(url).await?;
    assert_eq!(
        fixture.removal(root, &result.path).await?,
        Some((id.into(), prior.id.clone()))
    );
    assert_eq!(fixture.removal("another-root", &result.path).await?, None);
    // After a lost acknowledgement the caller verifies the already published target.
    let published = reopened
        .inventory_path(root, &result.actual_path)
        .await?
        .unwrap();
    let reread = InventoryObservation {
        path: result.actual_path.clone(),
        change: ObservationChange::Read {
            identity: published.identity.clone(),
            version: published.version.clone(),
            media: Media::default(),
        },
        expected: Some(published.clone()),
    };
    reopened
        .complete_inventory_move(id, &result, source, None, Some(&reread), true)
        .await?;
    assert_eq!(
        store.inventory_path(root, &result.actual_path).await?,
        Some(published)
    );
    assert_eq!(store.job_file_moves(id).await?.len(), 1);
    assert_eq!(store.snapshot(id).await?.unwrap().updated, 1);
    let target = reopened
        .job_inventory_input(waiting, "original.flac")
        .await?
        .context("pending input lost its file ID after the move")?;
    assert_eq!(
        (target.file.id, target.file.version),
        (prior.id.clone(), String::new())
    );
    let expected = fixture
        .stored_identity(waiting, "original.flac")
        .await?
        .unwrap();
    assert_eq!(&expected, identity);
    assert_ne!(expected, replacement.identity);
    let saved = reopened
        .bind_file_observation(waiting, "original.flac", &replacement)
        .await?
        .context("lost input binding after reopen")?;
    assert_eq!(saved.identity, expected);
    assert_eq!(saved.birth, observed.birth);
    assert_eq!(
        fixture.stored_identity(waiting, "Original.flac").await?,
        None
    );
    assert_eq!(fixture.stored_identity(id, "original.flac").await?, None);
    let (first, second) = tokio::join!(
        store.bind_file_observation(waiting, "race.flac", &observed),
        reopened.bind_file_observation(waiting, "race.flac", &replacement)
    );
    let winner = first?.context("missing winning binding")?;
    let replay = second?.context("missing binding on replay")?;
    assert_eq!(winner.identity, replay.identity);
    assert_eq!(winner.birth, replay.birth);
    assert_eq!(
        fixture.stored_identity(waiting, "race.flac").await?,
        Some(winner.identity)
    );
    let (owner, path, replacement_receipt) = fixture
        .move_receipt(root, "original.flac", &expected)
        .await?
        .context("missing move receipt")?;
    assert_eq!(owner, id);
    assert_eq!(path, "actual.flac");
    assert!(replacement_receipt.is_none());
    for (root, path, identity) in [
        (root, "original.flac", &replacement.identity),
        (root, "Original.flac", identity),
        ("another-root", "original.flac", identity),
    ] {
        assert!(fixture.move_receipt(root, path, identity).await?.is_none());
    }
    for (owner, input, from, physical) in [
        (waiting, "original.flac", "original.flac", identity),
        (id, "other.flac", "original.flac", identity),
        (id, "original.flac", "other.flac", identity),
        (id, "original.flac", "original.flac", &replacement.identity),
    ] {
        let conflict = JobItem {
            path: input.into(),
            ..result.clone()
        };
        assert!(
            reopened
                .complete_inventory_move(owner, &conflict, (from, physical), None, None, false)
                .await
                .is_err()
        );
    }
    assert!(store.job_file_moves(waiting).await?.is_empty());
    assert!(store.items(waiting, 0, 1, None).await?.is_empty());
    assert!(store.file_intent(id, &result.path).await?.is_some());
    assert_eq!(
        store.job_file_moves(id).await?,
        [(
            result.path.clone(),
            result.path.clone(),
            result.actual_path.clone(),
            identity.clone()
        )]
    );
    reopened
        .complete_inventory_move(
            id,
            &result,
            ("original.flac", identity),
            Some("version"),
            None,
            false,
        )
        .await?;
    assert_eq!(store.file_intent(id, "original.flac").await?, None);
    let rows = store.items(id, 0, 1, None).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, result.path);
    assert_eq!(rows[0].actual_path, result.actual_path);
    assert_eq!(rows[0].status, result.status);

    // An unrelated new occupant and its later disappearance are not our removal.
    store
        .observe_file(
            root,
            &InventoryObservation {
                path: result.path.clone(),
                expected: None,
                change: ObservationChange::Read {
                    identity: "new-occupant".into(),
                    version: "new-version".into(),
                    media: Media::default(),
                },
            },
        )
        .await?;
    assert_eq!(fixture.removal(root, &result.path).await?, None);
    store
        .observe_file(
            root,
            &InventoryObservation {
                path: result.path.clone(),
                expected: store.inventory_path(root, &result.path).await?,
                change: ObservationChange::Missing,
            },
        )
        .await?;
    assert_eq!(fixture.removal(root, &result.path).await?, None);
    assert!(
        fixture
            .move_receipt(root, &result.path, identity)
            .await?
            .is_some()
    );

    let other = "move-other-root";
    store.create_scoped(&job(other, 1), "another-root").await?;
    store
        .complete_inventory_move(other, &result, source, None, None, false)
        .await?;
    fixture
        .execute("DELETE FROM jobs WHERE id = 'move-receipt'")
        .await?;
    assert!(reopened.job_file_moves(id).await?.is_empty());
    assert!(
        fixture
            .move_receipt(root, &result.path, identity)
            .await?
            .is_none()
    );
    assert!(
        fixture
            .move_receipt("another-root", &result.path, identity)
            .await?
            .is_some()
    );
    assert_eq!(reopened.job_file_moves(other).await?.len(), 1);
    assert_eq!(
        reopened
            .job_inventory_input(waiting, &result.path)
            .await?
            .unwrap()
            .file
            .id,
        prior.id
    );

    // Returning to a previous source retires its lookup, not its job history.
    let root = "another-root";
    for (owner, from, to) in [
        ("move-next", "actual.flac", "third.flac"),
        ("move-return", "third.flac", "original.flac"),
        ("move-again", "original.flac", "last.flac"),
    ] {
        let next = JobItem {
            path: from.into(),
            actual_path: to.into(),
            ..result.clone()
        };
        store.create_scoped(&job(owner, 1), root).await?;
        store
            .complete_inventory_move(owner, &next, (from, identity), None, None, false)
            .await?;
        if owner == "move-next" {
            reopened
                .complete_inventory_move(other, &result, source, None, None, false)
                .await?;
            assert_eq!(
                fixture.move_receipt(root, from, identity).await?.unwrap().1,
                to
            );
        }
    }
    assert!(
        store
            .complete_inventory_move(other, &result, source, None, None, false)
            .await
            .is_err()
    );
    assert_eq!(store.job_file_moves(other).await?[0].2, "actual.flac");
    assert_eq!(
        fixture
            .move_receipt(root, &result.path, identity)
            .await?
            .unwrap()
            .1,
        "last.flac"
    );
    Ok(())
}

struct ReportOutcome(task_engine::Attempt);

impl task_engine::Executor for ReportOutcome {
    async fn execute(&self, _: &task_engine::Claim) -> task_engine::Attempt {
        self.0.clone()
    }

    async fn verify(
        &self,
        _: &task_engine::Claim,
        _: &task_engine::Failure,
    ) -> task_engine::Verification {
        unreachable!("the fixture already provides the attempt's effect classification")
    }
}

async fn dispatch_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    use task_engine::{
        Attempt, Effects, Engine, Failure, FailureKind, MemoryStore, RetryClass, Status,
        SystemClock, Terminal, Work, WorkId,
    };

    let root = "dispatch-contract";
    let id = "dispatch-retry";
    let other = "dispatch-independent";
    let slots = NonZeroUsize::MIN;
    store.create_scoped(&job(id, 0), root).await?;
    store.create_scoped(&job(other, 0), root).await?;
    let entries = store.admission_queue().await?;
    let position = |id| {
        entries
            .iter()
            .find(|entry| entry.job.id == id)
            .unwrap()
            .position
    };
    let reopened = Store::connect(url).await?;
    let (one, two) = tokio::try_join!(
        Box::pin(store.claim_task(id, position(id), root, 100, slots)),
        Box::pin(reopened.claim_task(id, position(id), root, 100, slots)),
    )?;
    let claim = match (one, two) {
        (Dispatch::Claimed(claim), Dispatch::Idle { next_wake_at: None })
        | (Dispatch::Idle { next_wake_at: None }, Dispatch::Claimed(claim)) => claim,
        result => anyhow::bail!("expected exactly one durable claim, got {result:?}"),
    };
    assert_eq!(
        claim.id(),
        &WorkId {
            run: id.into(),
            step: id.into(),
            stage: "run".into(),
            item: id.into()
        }
    );
    assert_eq!(claim.input_version(), id);
    assert_eq!(claim.generation(), 1);
    assert!(!claim.is_retry());
    assert!(matches!(
        reopened
            .claim_task(other, position(other), root, 100, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));

    let engine = Engine::new(MemoryStore::default(), SystemClock, slots);
    let retry = |class| {
        ReportOutcome(Attempt::Failed {
            failure: Failure {
                kind: FailureKind::Retry(class),
                detail: "transient fixture error".into(),
            },
            effects: Effects::None,
        })
    };
    let db_error = retry(RetryClass::DatabaseConnection);
    let report = engine.execute(claim, &db_error).await;
    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER dispatch_wait_rollback BEFORE UPDATE ON task_work
             WHEN NEW.job_id = 'dispatch-retry' AND NEW.state = 'waiting' BEGIN
                 SELECT RAISE(ABORT, 'dispatch wait rollback');
             END;",
            "DROP TRIGGER dispatch_wait_rollback",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION dispatch_wait_rollback() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'dispatch wait rollback'; END;
             $$;
             CREATE TRIGGER dispatch_wait_rollback BEFORE UPDATE ON task_work
             FOR EACH ROW WHEN (NEW.job_id = 'dispatch-retry' AND NEW.state = 'waiting')
             EXECUTE FUNCTION dispatch_wait_rollback();",
            "DROP TRIGGER dispatch_wait_rollback ON task_work;
             DROP FUNCTION dispatch_wait_rollback()",
        ),
    };
    fixture.execute(block).await?;
    let failed = store.complete_task(&report, 200, 25).await;
    fixture.execute(unblock).await?;
    assert!(format!("{:#}", failed.unwrap_err()).contains("dispatch wait rollback"));
    assert!(store.snapshot(id).await?.unwrap().failure.is_none());
    let open: i64 = with_fixture_transaction!(fixture, tx, {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_attempts WHERE job_id = $1 AND ended_at IS NULL",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
    });
    assert_eq!(open, 1);
    assert!(matches!(
        reopened
            .claim_task(other, position(other), root, 200, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));

    assert!(store.complete_task(&report, 200, 25).await?);
    // Losing a successful acknowledgement must leave the original deadline and budget.
    assert!(!reopened.complete_task(&report, 900, 99).await?);
    reopened.recover_queue(root, 1_000).await?;
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    let not_before = 2_225;
    for now in [1_000, not_before - 1] {
        assert!(matches!(
            reopened.claim_task(id, position(id), root, now, slots).await?,
            Dispatch::Idle { next_wake_at: Some(at) } if at == not_before
        ));
    }

    let Dispatch::Claimed(independent) = reopened
        .claim_task(other, position(other), root, 1_000, slots)
        .await?
    else {
        anyhow::bail!("retry backoff did not release its slot");
    };
    let independent = engine
        .execute(independent, &ReportOutcome(Attempt::Succeeded))
        .await;
    assert!(store.complete_task(&independent, 1_010, 0).await?);
    assert_eq!(
        store.snapshot(other).await?.unwrap().status,
        JobStatus::Completed
    );

    let Dispatch::Claimed(claim) = reopened
        .claim_task(id, position(id), root, not_before, slots)
        .await?
    else {
        anyhow::bail!("retry was not claimable at its deadline");
    };
    assert!(claim.is_retry());
    assert_eq!(claim.generation(), 2);
    let abandoned = engine.execute(claim, &retry(RetryClass::FileIo)).await;
    reopened.recover_queue(root, not_before + 1).await?;
    assert!(!store.complete_task(&abandoned, not_before + 2, 0).await?);
    let Dispatch::Claimed(reclaimed) = store
        .claim_task(id, position(id), root, not_before + 2, slots)
        .await?
    else {
        anyhow::bail!("safe abandoned claim was not requeued");
    };
    assert_eq!(reclaimed.generation(), 3);
    assert!(!reclaimed.is_retry());
    let expected = item("dispatch-receipt.flac");
    store.put_item(id, &expected).await?;
    store.set_status(id, JobStatus::Completed, None).await?;
    let lost = engine.execute(reclaimed, &db_error).await;
    assert!(reopened.complete_task(&lost, not_before + 3, 0).await?);
    assert!(!store.complete_task(&lost, not_before + 4, 0).await?);
    let payload: String = with_fixture_transaction!(fixture, tx, {
        sqlx::query_scalar("SELECT payload FROM task_work WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
    });
    let work: Work = serde_json::from_str(&payload)?;
    assert_eq!(work.status(), &Status::Finished(Terminal::Succeeded));
    assert_eq!(work.retry_budget().total(), 1);
    assert_eq!(work.last_retry().unwrap().not_before, not_before);
    assert_eq!(store.items(id, 0, 10, None).await?, [expected]);
    let reasons: Vec<_> = store
        .job_attempts(id)
        .await?
        .into_iter()
        .map(|a| a.reason)
        .collect();
    assert_eq!(reasons, ["initial", "task_retry", "service_restarted"]);

    // A process can be lost between the business commit and its engine report.
    let compacted = "dispatch-receipt-on-startup";
    store.create_scoped(&job(compacted, 0), root).await?;
    let position = store
        .admission_queue()
        .await?
        .into_iter()
        .find(|entry| entry.job.id == compacted)
        .unwrap()
        .position;
    let Dispatch::Claimed(claim) = store
        .claim_task(compacted, position, root, 4_000, slots)
        .await?
    else {
        anyhow::bail!("no claim for the job with a committed receipt");
    };
    store
        .set_status(compacted, JobStatus::Completed, None)
        .await?;
    let report = engine.execute(claim, &db_error).await;
    reopened.recover_queue(root, 5_000).await?;
    assert!(!reopened.complete_task(&report, 5_001, 0).await?);
    let running: i64 = with_fixture_transaction!(fixture, tx, {
        sqlx::query_scalar("SELECT COUNT(*) FROM task_work WHERE job_id = $1 AND state = 'running'")
            .bind(compacted)
            .fetch_one(&mut *tx)
            .await?
    });
    assert_eq!(running, 0);
    assert_eq!(store.job_attempts(compacted).await?.len(), 1);
    assert_eq!(
        store.snapshot(compacted).await?.unwrap().status,
        JobStatus::Completed
    );
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'dispatch-contract'")
        .await?;
    Ok(())
}

async fn dispatch_reconciliation_contract(
    url: &str,
    store: &Store,
    fixture: &mut Fixture,
) -> Result<()> {
    use musicdrawer::domain::jobs::{CancelJob, CancelPreview, CancelScope};
    use task_engine::{
        Attempt, Engine, MemoryStore, ResourceReason, ResourceWait, SystemClock, Wake,
    };

    let root = "dispatch-contract";
    let slots = NonZeroUsize::MIN;
    let reopened = Store::connect(url).await?;
    let engine = Engine::new(MemoryStore::default(), SystemClock, slots);
    let draining = "dispatch-reconciling-after-cancel";
    store.create_scoped(&job(draining, 0), root).await?;
    let position = reopened
        .admission_queue()
        .await?
        .into_iter()
        .find(|entry| entry.job.id == draining)
        .unwrap()
        .position;
    let Dispatch::Claimed(claim) = store
        .claim_task(draining, position, root, 5_100, slots)
        .await?
    else {
        anyhow::bail!("no claim for the job with pending publication");
    };
    let path = "pending.flac";
    store
        .save_intent(draining, path, "saved publication")
        .await?;
    store
        .mark_file_inventory_scope(draining, path, path, "output.flac")
        .await?;
    let request = CancelJob {
        scope: CancelScope::Run,
        confirmation: Some(CancelPreview {
            scope: CancelScope::Run,
            step_id: draining.into(),
            attempt: Some(1),
            recovery: store.recovery_capability(draining).await?,
        }),
    };
    assert!(store.cancel_confirmed(draining, &request).await?.is_some());
    let deadline = 6_000;
    let outcome = ReportOutcome(Attempt::Reconcile(ResourceWait {
        reason: ResourceReason::Contention("receipt not yet available".into()),
        wake: Wake::At(deadline),
    }));
    let report = engine.execute(claim, &outcome).await;
    assert!(store.complete_task(&report, 5_200, 0).await?);
    assert!(
        reopened
            .cancel_confirmed(draining, &request)
            .await?
            .is_some()
    );
    reopened.recover_queue(root, 5_300).await?;
    assert!(reopened.cancel_requested(draining).await?);
    assert_eq!(
        reopened.snapshot(draining).await?.unwrap().status,
        JobStatus::Running
    );
    assert_eq!(
        reopened.file_intent(draining, path).await?.as_deref(),
        Some("saved publication")
    );
    assert!(matches!(
        reopened.claim_task(draining, position, root, deadline - 1, slots).await?,
        Dispatch::Idle { next_wake_at: Some(at) } if at == deadline
    ));
    let Dispatch::Claimed(claim) = reopened
        .claim_task(draining, position, root, deadline, slots)
        .await?
    else {
        anyhow::bail!("confirmed cancellation did not reclaim its publication");
    };
    assert_eq!(claim.generation(), 2);
    assert!(!claim.is_retry());
    let receipt = item(path);
    reopened.complete_intent(draining, &receipt).await?;
    let report = engine
        .execute(claim, &ReportOutcome(Attempt::Cancelled))
        .await;
    assert!(store.complete_task(&report, deadline + 1, 0).await?);
    assert_eq!(
        store.snapshot(draining).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(store.items(draining, 0, 10, None).await?, [receipt]);
    assert_eq!(store.file_intent(draining, path).await?, None);

    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'dispatch-contract'")
        .await?;
    Ok(())
}

async fn mutation_dispatch_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    use task_engine::{Failure, FailureKind, Report, ResourceReason, ResourceWait, Wake};

    let root = "mutation-dispatch-contract";
    let mut scan = job("mutation-scan", 0);
    scan.kind = JobKind::FindDuplicates;
    scan.duplicates = Some(DuplicateOptions {
        include_weak: false,
    });
    store.create_scoped(&scan, root).await?;
    store.set_status(&scan.id, JobStatus::Running, None).await?;
    let (group, evidence) = duplicate_group("mutation-group", &[DuplicateEvidence::IdenticalFile]);
    store
        .publish_duplicate_groups(&scan.id, &[(group.clone(), evidence.clone())])
        .await?;

    let operation = "mutation-operation";
    let unrelated = job("mutation-independent", 0);
    let paths = group
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    assert!(
        store
            .enqueue_deletion(operation, root, &scan.id, &group.id, &paths, "{}")
            .await?
    );
    store.create_scoped(&unrelated, root).await?;
    let queue = store.admission_queue().await?;
    let position = queue
        .iter()
        .find(|entry| entry.deletion.as_deref() == Some(operation))
        .context("confirmed deletion did not enter the queue")?
        .position;
    let other = queue
        .iter()
        .find(|entry| entry.job.id == unrelated.id)
        .context("independent job did not enter the queue")?
        .position;
    let slots = NonZeroUsize::MIN;
    let reopened = Store::connect(url).await?;
    let (first, second) = tokio::try_join!(
        Box::pin(store.claim_task(operation, position, root, 100, slots)),
        Box::pin(reopened.claim_task(operation, position, root, 100, slots)),
    )?;
    let claim = match (first, second) {
        (Dispatch::Claimed(claim), Dispatch::Idle { next_wake_at: None })
        | (Dispatch::Idle { next_wake_at: None }, Dispatch::Claimed(claim)) => claim,
        other => anyhow::bail!("expected one deletion claim, got {other:?}"),
    };
    assert_eq!(claim.id().step, operation);
    assert_eq!(claim.id().stage, "duplicate_delete");
    assert!(matches!(
        reopened
            .claim_task(&unrelated.id, other, root, 101, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));

    let waiting = Report::resource_wait(
        claim,
        ResourceWait {
            reason: ResourceReason::Contention("fixture file lock".into()),
            wake: Wake::At(400),
        },
    );
    assert!(store.complete_task(&waiting, 101, 0).await?);
    assert!(!reopened.complete_task(&waiting, 200, 0).await?);
    reopened.recover_queue(root, 200).await?;
    assert!(matches!(
        reopened
            .claim_task(operation, position, root, 399, slots)
            .await?,
        Dispatch::Idle {
            next_wake_at: Some(400)
        }
    ));
    let Dispatch::Claimed(other_claim) = reopened
        .claim_task(&unrelated.id, other, root, 399, slots)
        .await?
    else {
        anyhow::bail!("a parked deletion retained its execution slot");
    };
    reopened
        .interrupt_task(
            other_claim.id(),
            other_claim.generation(),
            "fixture complete",
        )
        .await?;

    let Dispatch::Claimed(claim) = reopened
        .claim_task(operation, position, root, 400, slots)
        .await?
    else {
        anyhow::bail!("deletion was not ready at the saved wake time");
    };
    assert_eq!(claim.generation(), 2);
    let conflict = Failure {
        kind: FailureKind::Permanent,
        detail: "fixture confirmation changed before publication".into(),
    };
    let stale = Report::verified_failure(claim, conflict.clone());
    reopened.recover_queue(root, 401).await?;
    assert!(!store.complete_task(&stale, 401, 0).await?);
    let Dispatch::Claimed(recovery) = store
        .claim_task(operation, position, root, 401, slots)
        .await?
    else {
        anyhow::bail!("abandoned deletion claim was not recovered");
    };
    assert_eq!(recovery.generation(), 3);
    assert!(
        store
            .complete_task(&Report::verified_failure(recovery, conflict), 402, 0)
            .await?
    );
    assert!(
        !store
            .admission_queue()
            .await?
            .iter()
            .any(|entry| { entry.deletion.as_deref() == Some(operation) })
    );
    assert_eq!(
        store.duplicate_group(&scan.id, &group.id).await?,
        Some((group.clone(), evidence.clone()))
    );

    // Lose the worker after its business commit and before the engine report.
    let committed = "mutation-committed-before-recovery";
    assert!(
        store
            .enqueue_deletion(committed, root, &scan.id, &group.id, &paths, "{}")
            .await?
    );
    let position = store
        .admission_queue()
        .await?
        .into_iter()
        .find(|entry| entry.deletion.as_deref() == Some(committed))
        .context("missing confirmed deletion")?
        .position;
    let Dispatch::Claimed(claim) = store
        .claim_task(committed, position, root, 403, slots)
        .await?
    else {
        anyhow::bail!("confirmed deletion could not claim its slot");
    };
    let mut removed = group;
    removed.state = DuplicateState::Deleting;
    assert!(
        store
            .begin_duplicate_deletion(committed, &scan.id, &removed, "synthetic checkpoint")
            .await?
    );
    removed.state = DuplicateState::Resolved;
    removed.deleted.push(paths[1].clone());
    if let Fixture::Postgres(conn) = fixture {
        use std::time::Duration;

        // A one-connection transaction pool must remain available to recovery
        // while the external publisher holds its row lock in PostgreSQL.
        let mut external_connection;
        let conn = match env::var("MUSICDRAWER_TEST_POSTGRES_PUBLICATION_URL")
            .ok()
            .filter(|url| !url.is_empty())
        {
            Some(url) => {
                let options = url.parse::<PgConnectOptions>()?.extra_float_digits(None);
                external_connection = PgConnection::connect_with(&options)
                    .await
                    .context("connecting the external duplicate publisher")?;
                &mut external_connection
            }
            None => conn,
        };
        // Hold the synthetic final write open. Recovery must lock the group
        // while its visible version still has a pending action.
        let mut publication = conn.begin().await?;
        let staged = sqlx::query(
            "UPDATE duplicate_groups SET action = NULL, state = 'resolved',
                    completed_operation = $3, group_json = $4
             WHERE job_id = $1 AND group_id = $2 AND action IS NOT NULL",
        )
        .bind(&scan.id)
        .bind(&removed.id)
        .bind(committed)
        .bind(serde_json::to_string(&removed)?)
        .execute(&mut *publication)
        .await?;
        assert_eq!(staged.rows_affected(), 1);

        let take_over = reopened.recover_queue(root, 404);
        tokio::pin!(take_over);
        let row_lock_wait = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (
                        SELECT 1 FROM pg_locks holder JOIN pg_locks waiter
                          ON waiter.transactionid = holder.transactionid
                        WHERE holder.locktype = 'transactionid' AND holder.granted
                          AND holder.pid = pg_backend_pid() AND NOT waiter.granted
                    )",
                )
                .fetch_one(&mut *publication)
                .await?;
                if waiting {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            result = &mut take_over => {
                result?;
                anyhow::bail!("takeover returned while the duplicate result was uncommitted");
            }
            result = tokio::time::timeout(Duration::from_secs(5), row_lock_wait) => {
                result.context("takeover did not wait for the duplicate publication")??;
            }
        }
        publication.commit().await?;
        take_over.await?;
    } else {
        store
            .finish_duplicate_action(committed, &scan.id, &removed, &[])
            .await?;
    }
    let receipt = store.items(&scan.id, 0, 10, None).await?;
    let report = Report::verified_failure(
        claim,
        Failure {
            kind: FailureKind::Retry(task_engine::RetryClass::DatabaseConnection),
            detail: "commit acknowledgement lost".into(),
        },
    );
    for now in [404, 405] {
        reopened.recover_queue(root, now).await?;
        assert!(!reopened.complete_task(&report, now, 0).await?);
        assert!(matches!(
            reopened
                .claim_task(committed, position, root, now, slots)
                .await?,
            Dispatch::Idle { next_wake_at: None }
        ));
        assert_eq!(
            reopened.duplicate_group(&scan.id, &removed.id).await?,
            Some((removed.clone(), evidence.clone()))
        );
        assert_eq!(reopened.items(&scan.id, 0, 10, None).await?, receipt);
    }
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'mutation-dispatch-contract'")
        .await?;
    Ok(())
}

async fn dispatch_exhaustion_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use task_engine::{
        Attempt, Effects, Engine, Failure, FailureKind, MemoryStore, RetryClass, Status,
        SystemClock, Terminal, Work,
    };

    let id = "dispatch-exhaustion";
    let root = "dispatch-contract";
    let slots = NonZeroUsize::MIN;
    let engine = Engine::new(MemoryStore::default(), SystemClock, slots);
    let failure = Failure {
        kind: FailureKind::Retry(RetryClass::DatabaseDeadlock),
        detail: "database did not confirm a write".into(),
    };
    let attempt = ReportOutcome(Attempt::Failed {
        failure: failure.clone(),
        effects: Effects::None,
    });
    store.create_scoped(&job(id, 0), root).await?;
    let position = store
        .admission_queue()
        .await?
        .into_iter()
        .find(|entry| entry.job.id == id)
        .unwrap()
        .position;
    store
        .save_intent(id, "pending.flac", "retained checkpoint")
        .await?;
    store
        .mark_file_inventory_scope(id, "pending.flac", "pending.flac", "output.flac")
        .await?;

    let mut now = 0;
    for delay in [100, 300, 1_000, 0] {
        let Dispatch::Claimed(claim) = store.claim_task(id, position, root, now, slots).await?
        else {
            anyhow::bail!("expected deadlock attempt at {now}");
        };
        let report = engine.execute(claim, &attempt).await;
        assert!(store.complete_task(&report, now, 0).await?);
        now += delay;
    }
    assert_eq!(
        store.snapshot(id).await?.unwrap().status,
        JobStatus::Interrupted
    );
    assert_eq!(
        store.file_intent(id, "pending.flac").await?.as_deref(),
        Some("retained checkpoint")
    );
    let payload: String = with_fixture_transaction!(fixture, tx, {
        sqlx::query_scalar("SELECT payload FROM task_work WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
    });
    let work: Work = serde_json::from_str(&payload)?;
    assert!(matches!(
        work.status(),
        Status::Finished(Terminal::NeedsReview { failure: saved, .. }) if saved == &failure
    ));
    assert_eq!(work.retry_budget().total(), 3);
    store.recover_queue(root, now + 100_000).await?;
    let recovered: String = with_fixture_transaction!(fixture, tx, {
        sqlx::query_scalar("SELECT payload FROM task_work WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
    });
    assert_eq!(recovered, payload);
    assert!(matches!(
        store
            .claim_task(id, position, root, now + 100_000, slots)
            .await?,
        Dispatch::Idle { next_wake_at: None }
    ));
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'dispatch-contract'")
        .await?;
    Ok(())
}

async fn statistics_rollback_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use musicdrawer::application::telemetry::Telemetry;

    let running = "statistics-rollback-running";
    let queued = "statistics-rollback-queued";
    let duplicate = "statistics-rollback-duplicates";
    let mut scan = job(duplicate, 0);
    scan.kind = JobKind::FindDuplicates;
    let root = "statistics-rollback-root";
    store.create_scoped(&job(running, 0), root).await?;
    store.create_scoped(&job(queued, 0), root).await?;
    store.create_scoped(&scan, root).await?;
    store.set_status(running, JobStatus::Running, None).await?;
    store
        .set_status(duplicate, JobStatus::Running, None)
        .await?;
    let group = duplicate_group(
        "statistics-rollback-group",
        &[DuplicateEvidence::IdenticalFile],
    );
    let groups = std::slice::from_ref(&group);
    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_statistics_finish BEFORE INSERT ON job_statistics
             WHEN NEW.finished_at IS NOT NULL BEGIN
                 SELECT RAISE(ABORT, 'statistics finish blocked');
             END;",
            "DROP TRIGGER block_statistics_finish",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_statistics_finish() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'statistics finish blocked'; END;
             $$;
             CREATE TRIGGER block_statistics_finish BEFORE INSERT ON job_statistics
             FOR EACH ROW WHEN (NEW.finished_at IS NOT NULL) EXECUTE FUNCTION block_statistics_finish();",
            "DROP TRIGGER block_statistics_finish ON job_statistics;
             DROP FUNCTION block_statistics_finish()",
        ),
    };
    fixture.execute(block).await?;
    let outcomes = [
        store
            .set_status(running, JobStatus::Failed, Some("probe"))
            .await,
        store
            .cancel_confirmed(queued, &Default::default())
            .await
            .map(|_| ()),
        store.publish_duplicate_groups(duplicate, groups).await,
    ];
    fixture.execute(unblock).await?;
    for outcome in outcomes {
        let error = outcome.expect_err("a failed stats write must roll back the job change");
        assert!(format!("{error:#}").contains("statistics finish blocked"));
    }
    let metrics = Telemetry::new(store.clone());
    for (id, status) in [
        (running, JobStatus::Running),
        (queued, JobStatus::Queued),
        (duplicate, JobStatus::Running),
    ] {
        assert_eq!(store.snapshot(id).await?.unwrap().status, status);
        assert_eq!(metrics.snapshot(id).await?.unwrap().finished_at, None);
    }
    assert!(!store.cancel_requested(queued).await?);
    assert_eq!(store.duplicate_group(duplicate, &group.0.id).await?, None);

    store
        .set_status(running, JobStatus::Failed, Some("probe"))
        .await?;
    assert!(
        store
            .cancel_confirmed(queued, &Default::default())
            .await?
            .is_some()
    );
    store.publish_duplicate_groups(duplicate, groups).await?;
    for id in [running, queued, duplicate] {
        assert!(metrics.snapshot(id).await?.unwrap().finished_at.is_some());
    }
    assert_eq!(
        store.duplicate_group(duplicate, &group.0.id).await?,
        Some(group)
    );
    Ok(())
}

fn source(id: &str, root_key: &str, directory: &str) -> Source {
    Source {
        id: id.into(),
        config: SourceConfig {
            directory: directory.into(),
            ..Default::default()
        },
        root_key: root_key.into(),
        revision: 1,
    }
}

fn candidate(path: &str, version: &str) -> (String, String) {
    (path.into(), version.into())
}

async fn link_repair_contract(url: &str, store: &Store) -> Result<()> {
    let watched = source("repair-source", "repair-root", "Albums");
    let root = &watched.root_key;
    assert!(store.create_folder_automation(&watched).await?);
    let earlier = job("repair-a'一", 700);
    let later = job("repair-b", 701);
    let other = job("repair-0", 702);
    store.create_scoped(&earlier, root).await?;
    store.create_scoped(&later, root).await?;
    store.create_scoped(&other, "other-repair-root").await?;

    let mut pending = JobItem::failed("inbox/a.flac".into(), "album_link_pending");
    pending.actual_path = "Albums/a.flac".into();
    let second = JobItem::failed("inbox/é.flac".into(), "album_link_pending");
    for (job, item, payload, version) in [
        (&earlier, &pending, "first payload", Some("published")),
        (&earlier, &second, "second payload", None),
        (&later, &pending, "later job payload", None),
        (&other, &pending, "other root payload", None),
    ] {
        store.save_intent(&job.id, &item.path, payload).await?;
        store
            .put_item_observed_retaining_intent(&job.id, item, version)
            .await?;
    }
    let mismatch = JobItem {
        path: "inbox/without-intent.flac".into(),
        actual_path: "inbox/without-item.flac".into(),
        ..pending.clone()
    };
    store.put_item(&earlier.id, &mismatch).await?;
    store
        .save_intent(&earlier.id, &mismatch.actual_path, "unrelated intent")
        .await?;
    let failed = JobItem::failed("inbox/z.flac".into(), "album_link_failed");
    store
        .save_intent(&earlier.id, &failed.path, "different failure")
        .await?;
    store.put_item(&earlier.id, &failed).await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.next_link_repair(root, None).await?, None);
    assert_eq!(
        reopened.next_intent(&earlier.id, None).await?,
        Some((pending.path.clone(), "first payload".into()))
    );
    assert_eq!(
        reopened.items(&earlier.id, 0, 1, None).await?,
        [pending.clone()]
    );

    store
        .set_status(&earlier.id, JobStatus::Completed, None)
        .await?;
    store
        .set_status(&later.id, JobStatus::Cancelled, None)
        .await?;
    store
        .set_status(&other.id, JobStatus::Completed, None)
        .await?;

    let mut after = None;
    for (job, path, payload) in [
        (&earlier, &pending.path, "first payload"),
        (&earlier, &second.path, "second payload"),
        (&later, &pending.path, "later job payload"),
    ] {
        assert_eq!(
            reopened.next_link_repair(root, after).await?,
            Some((job.id.clone(), path.clone(), payload.into()))
        );
        after = Some((job.id.as_str(), path.as_str()));
    }
    assert_eq!(reopened.next_link_repair(root, after).await?, None);

    let repaired = JobItem {
        status: ItemStatus::Updated,
        reason: None,
        links: vec!["Highlights/a.flac".into()],
        ..pending
    };
    let before = store.snapshot(&earlier.id).await?.unwrap();
    reopened
        .complete_intent_observed(&earlier.id, &repaired, Some("published"))
        .await?;
    assert_eq!(store.items(&earlier.id, 0, 1, None).await?, [repaired]);
    assert_eq!(
        store.next_intent(&earlier.id, None).await?,
        Some((mismatch.actual_path, "unrelated intent".into()))
    );
    let after = store.snapshot(&earlier.id).await?.unwrap();
    assert_eq!(
        (after.failed, after.updated),
        (before.failed - 1, before.updated + 1)
    );
    assert_eq!(
        store.next_link_repair(root, None).await?,
        Some((earlier.id, second.path, "second payload".into()))
    );
    Ok(())
}

async fn archive_output_contract(url: &str, store: &Store) -> Result<()> {
    let root = "archive-output-root";
    let first = ArchiveOutputRecord {
        source: "Inbox/same.wav".into(),
        proposed: "Collection/same.wav".into(),
        target: "Collection/same (2).wav".into(),
        proof: r#"{"inode":12}"#.into(),
    };
    let second = ArchiveOutputRecord {
        target: "Collection/same (3).wav".into(),
        proof: r#"{"inode":13}"#.into(),
        ..first.clone()
    };
    assert!(store.archive_output(root, &first.target).await?.is_none());
    assert!(store.save_archive_output(root, &second, None).await?);
    assert!(store.save_archive_output(root, &first, None).await?);
    assert!(store.save_archive_output(root, &first, None).await?);
    assert!(
        !store
            .save_archive_output(root, &first, Some(&second))
            .await?
    );
    assert_eq!(
        store.archive_output(root, &first.target).await?,
        Some(first.clone())
    );
    assert_eq!(
        store
            .archive_outputs(root, &first.source, &first.proposed)
            .await?,
        [first.clone(), second.clone()]
    );
    let page = store.archive_output_page(root, None, 1).await?;
    assert_eq!(page.len(), 1);
    let next = store
        .archive_output_page(root, Some(&page[0].target), 1)
        .await?;
    assert_eq!(next.len(), 1);
    assert!(
        matches!((&page[0], &next[0]), (a, b) if (a == &first && b == &second) || (a == &second && b == &first))
    );
    assert!(
        store
            .archive_output_page(root, Some(&next[0].target), 1)
            .await?
            .is_empty()
    );
    assert!(store.archive_output_page(root, None, 0).await?.is_empty());
    let deep = |prefix: &str| {
        (0..55)
            .map(|index| blake3::hash(format!("{prefix}{index}").as_bytes()).to_string())
            .collect::<Vec<_>>()
            .join("/")
    };
    let long = ArchiveOutputRecord {
        source: deep("source"),
        target: deep("target"),
        proposed: deep("proposed"),
        proof: first.proof.clone(),
    };
    assert!(store.save_archive_output(root, &long, None).await?);
    assert_eq!(
        store
            .archive_outputs(root, &long.source, &long.proposed)
            .await?,
        std::slice::from_ref(&long)
    );
    assert!(store.forget_archive_output(root, &long).await?);

    let reopened = Store::connect(url).await?;
    assert!(
        reopened
            .archive_output("foreign-root", &first.target)
            .await?
            .is_none()
    );
    assert!(
        reopened
            .save_archive_output("foreign-root", &first, None)
            .await?
    );
    assert!(
        reopened
            .archive_output_page("missing-root", None, 10)
            .await?
            .is_empty()
    );

    let proposed = ArchiveOutputRecord {
        proposed: "Collection/new.wav".into(),
        ..first.clone()
    };
    let source = ArchiveOutputRecord {
        source: "Inbox/new.wav".into(),
        ..first.clone()
    };
    let replaced = ArchiveOutputRecord {
        proof: r#"{"inode":22}"#.into(),
        ..first.clone()
    };
    for stale in [&proposed, &source, &replaced] {
        assert!(!store.save_archive_output(root, stale, None).await?);
        assert!(
            !store
                .save_archive_output(root, &replaced, Some(stale))
                .await?
        );
        assert!(!store.forget_archive_output(root, stale).await?);
    }

    let (updated_proposed, updated_source) = tokio::join!(
        store.save_archive_output(root, &proposed, Some(&first)),
        reopened.save_archive_output(root, &source, Some(&first)),
    );
    let (updated_proposed, updated_source) = (updated_proposed?, updated_source?);
    assert_ne!(updated_proposed, updated_source);
    let winner = if updated_proposed { proposed } else { source };
    assert_eq!(
        reopened.archive_output(root, &first.target).await?,
        Some(winner.clone())
    );
    assert!(
        store
            .save_archive_output(root, &winner, Some(&first))
            .await?
    );
    assert_eq!(
        reopened
            .archive_outputs(root, &first.source, &first.proposed)
            .await?,
        std::slice::from_ref(&second)
    );
    assert!(!store.forget_archive_output(root, &first).await?);
    assert!(store.forget_archive_output(root, &winner).await?);
    assert!(!store.forget_archive_output(root, &winner).await?);
    assert!(
        !store
            .save_archive_output(root, &winner, Some(&first))
            .await?
    );
    assert_eq!(
        reopened
            .archive_output("foreign-root", &first.target)
            .await?,
        Some(first)
    );
    assert_eq!(
        reopened.archive_output_page(root, None, 10).await?,
        [second]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_contract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let pg_url = env::var("MUSICDRAWER_TEST_POSTGRES_URL").ok();
    let sqlite_url = format!("sqlite://{}?mode=rwc", tmp.path().join("jobs.db").display());
    let url = pg_url.as_deref().unwrap_or(&sqlite_url);
    let mut fixture = match pg_url {
        Some(_) => {
            // Keep fixture DDL on the same URL as the app, including for PgBouncer.
            let options = url.parse::<PgConnectOptions>()?.extra_float_digits(None);
            Fixture::Postgres(PgConnection::connect_with(&options).await?)
        }
        None => Fixture::Sqlite(SqliteConnection::connect(url).await?),
    };
    let store = initialization_contract(url, &mut fixture).await?;
    archive_checkpoints::contract(&mut fixture).await?;
    archive_output_contract(url, &store).await?;
    source_cache::contract(url, &store, &mut fixture).await?;
    // The two retired files from the cache contract have no history. Their
    // former provider associations must not keep either tombstone alive.
    assert_eq!(store.prune_inventory(10).await?, 2);
    if let Fixture::Sqlite(conn) = &mut fixture {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(conn)
            .await?;
        assert_eq!(mode, "wal");
    }
    let mut unrelated = job("unrelated-job", -1);
    unrelated.status = JobStatus::Completed;
    unrelated.run_status = unrelated.status.into();
    store.create_scoped(&unrelated, "unrelated-root").await?;
    admission_contract(url, &store, &mut fixture).await?;
    Box::pin(dispatch_contract(url, &store, &mut fixture)).await?;
    Box::pin(dispatch_reconciliation_contract(url, &store, &mut fixture)).await?;
    Box::pin(dispatch_exhaustion_contract(&store, &mut fixture)).await?;
    Box::pin(mutation_dispatch_contract(url, &store, &mut fixture)).await?;
    tag_contract(url, &store, &mut fixture).await?;
    refinement_contract(url, &store, &mut fixture).await?;
    track_rule_archive_contract(url, &store).await?;
    music_archive_contract(url, &store, &mut fixture).await?;
    duplicate_contract(url, &store, &mut fixture).await?;
    managed_links_contract(url, &store).await?;
    verified_album_directory_contract(url, &store).await?;
    item_contract(url, &store, &mut fixture).await?;
    inventory_contract(&store, &mut fixture).await?;
    job_outcome_contract(&store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    link_repair_contract(url, &store).await?;
    queue_contract(url, &store).await?;
    Box::pin(file_retry_contract(url, &store)).await?;
    move_receipt_contract(url, &store, &mut fixture).await?;
    statistics_rollback_contract(&store, &mut fixture).await?;
    statistics::contract(url, &store).await?;
    job_failure_contract(url, &store).await?;
    album_work_contract(url, &store, &mut fixture).await?;
    album_result_contract(&store).await?;
    archive_scope::contract(url, &store, &mut fixture).await?;
    automation::contract(url, &store, &mut fixture).await?;

    if matches!(fixture, Fixture::Postgres(_)) {
        Box::pin(manual_job_configuration_contract(url, &store, &mut fixture)).await?;
    }
    Box::pin(parked_task_slots_contract(&store, &mut fixture, tmp.path())).await?;
    missing_tags_contract(&store).await?;
    Ok(())
}

async fn parked_task_slots_contract(
    store: &Store,
    fixture: &mut Fixture,
    directory: &std::path::Path,
) -> Result<()> {
    use console_fixture::{Console, until, write_wav};
    use musicdrawer::{
        application::Application,
        domain::{jobs::RunState, stats::JobStatistics},
        infrastructure::providers::Providers,
    };
    use rustix::fs::{FlockOperation, flock};
    use serde_json::json;

    let root = directory.canonicalize()?.join("music");
    write_wav(&root.join("Unrelated/scan.wav"), Some("Independent"), None)?;
    const OFFLINE: &str = "http://127.0.0.1:0";
    let app = Application::start(
        root.clone(),
        store.clone(),
        Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
    );
    let console = Console::from_app(app.clone(), directory.join("web"));
    let outcome = async {
        let mut archives = Vec::new();
        for number in 0..4 {
            let source = format!("Archive{number}");
            let path = format!("{source}/held.wav");
            write_wav(&root.join(&path), Some("Archived"), None)?;
            let lock = std::fs::File::options().read(true).write(true).open(root.join(&path))?;
            flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
            let job = console.submit(json!({
                "kind":"archive_music", "directory":source,
                "archive_music":{"tracks":{"filename_template":"{title}", "include_album_tracks":true}}
            })).await?;
            archives.push((job, path, lock));
        }
        let stats = |id: String| {
            let console = &console;
            async move { console.get::<JobStatistics>(&format!("/api/jobs/{id}/stats")).await }
        };
        let mut tokens = std::collections::HashSet::new();
        for (job, path, _) in &archives {
            until("archive fully waiting on its only file", || async {
                let snapshot = console.job(&job.id).await?;
                anyhow::ensure!(
                    !snapshot.run_status.state.is_terminal(),
                    "archive ended before waiting on its lock: {snapshot:?}",
                );
                let stats = stats(job.id.clone()).await?;
                Ok((snapshot.run_status.state == RunState::Waiting
                    && stats.file_waiting.paths == [path.as_str()])
                    .then_some(()))
            }).await?;
            with_fixture!(fixture, conn, {
                let mut tx = conn.begin().await?;
                let token: String = sqlx::query_scalar(
                    "SELECT claim_token FROM task_work WHERE step_id = $1 AND run_id = $1 AND state = 'running'",
                )
                .bind(&job.id)
                .fetch_one(&mut *tx)
                .await?;
                assert!(tokens.insert(uuid::Uuid::parse_str(&token)?));
                tx.commit().await?;
            });
        }

        let scan = console.submit(json!({"kind":"scan", "directory":"Unrelated"})).await?;
        let finished = tokio::time::timeout(std::time::Duration::from_secs(12), console.finished(&scan, JobStatus::Completed)).await??;
        assert_eq!(finished.updated, 1);
        let mut jobs = Vec::new();
        for (job, path, lock) in archives {
            assert_eq!(stats(job.id.clone()).await?.file_waiting.paths, [path.as_str()]);
            assert!(root.join(path).is_file());
            assert!(console.items(&job, &[]).await?.is_empty());
            jobs.push(job);
            drop(lock);
        }
        for job in jobs {
            assert_eq!(console.finished(&job, JobStatus::Completed).await?.updated, 1);
            assert_eq!(store.job_attempts(&job.id).await?.len(), 1);
        }
        anyhow::Ok(())
    }.await;
    app.shutdown().await;
    outcome
}

#[tokio::test]
async fn sqlite_manual_job_configuration_contract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("jobs.db").display());
    let store = Store::connect(&url).await?;
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    Box::pin(manual_job_configuration_contract(
        &url,
        &store,
        &mut fixture,
    ))
    .await
}

async fn manual_job_configuration_contract(
    url: &str,
    store: &Store,
    fixture: &mut Fixture,
) -> Result<()> {
    const ROOT: &str = "manual-config-root";
    const OTHER_ROOT: &str = "other-manual-config-root";
    let tag_config = |job: &Job| {
        Some(ManualJobConfig::Tag {
            tagging: job.tagging.clone(),
        })
    };
    let read_tag = |directory: &'static str| store.manual_job_config(ROOT, JobKind::Tag, directory);
    let mut a = job("manual-config-a", 40);
    a.directory = "A".into();
    a.tagging.catalogs = vec![Catalog::Netease, Catalog::Musicbrainz];
    a.tagging.match_mode = MatchMode::Relaxed;
    assert!(read_tag("A").await?.is_none());
    store.create_scoped_with_preferences(&a, ROOT, true).await?;
    assert_eq!(read_tag("AB").await?, tag_config(&a));

    let mut at_root = job("manual-config-at-root", 30);
    at_root.directory.clear();
    at_root.tagging.fields = vec![TagField::Artist];
    store
        .create_scoped_with_preferences(&at_root, ROOT, true)
        .await?;

    let mut selected = job("manual-config-selection", 25);
    selected.directory.clear();
    selected.tagging.fields = vec![TagField::Date];
    let mut file_ids = Vec::new();
    for path in ["A/Group/Disc 1/one.flac", "A/Group/Disc 2/two.flac"] {
        let observation = read_observation(path, None, path, "initial", Media::default());
        file_ids.push(published_id(store.observe_file(ROOT, &observation).await?));
    }
    store
        .create_inventory_job_with_preferences(&selected, ROOT, &file_ids, true)
        .await?;

    let mut ab = job("manual-config-ab", 20);
    ab.directory = "AB".into();
    ab.tagging.prefer_cache = false;
    store
        .create_scoped_with_preferences(&ab, ROOT, true)
        .await?;
    assert_eq!(read_tag("").await?, tag_config(&at_root));
    assert_eq!(read_tag("A").await?, tag_config(&a));
    assert_eq!(read_tag("AB").await?, tag_config(&ab));
    assert_eq!(read_tag("A/Group").await?, tag_config(&selected));
    assert_eq!(read_tag("A/Other").await?, tag_config(&ab));

    let skipped = Job {
        id: "manual-config-opt-out".into(),
        tagging: TaggingOptions::default(),
        ..a.clone()
    };
    store
        .create_scoped_with_preferences(&skipped, ROOT, false)
        .await?;
    assert_eq!(
        store.get(&skipped.id).await?.unwrap().tagging,
        skipped.tagging
    );
    let automatic = Job {
        id: "manual-config-automatic".into(),
        directory: "AB".into(),
        trigger: JobTrigger::Automatic,
        ..skipped.clone()
    };
    store
        .create_scoped_with_preferences(&automatic, ROOT, true)
        .await?;
    assert_eq!(read_tag("A").await?, tag_config(&a));
    assert_eq!(read_tag("AB").await?, tag_config(&ab));
    assert_eq!(read_tag("Fresh").await?, tag_config(&ab));

    let archive_music: MusicArchiveOptions = serde_json::from_value(serde_json::json!({
        "albums": {
            "directory_template": "{album} ({date})",
            "custom_directory": true,
            "fallback_directory": "{album}",
            "filename_template": "{track} - {title}",
            "custom_filename": true,
            "lookup_release_date": false,
            "catalogs": [],
            "prefer_cache": false
        },
        "tracks": {
            "destination": "Library",
            "directory_template": "Singles/{artist}",
            "fallback_directory": "Singles",
            "filename_template": "Loose {title}"
        },
        "update_cue": false
    }))?;
    let cleanup_scan = CleanupOptions::default();
    let configs = [
        (
            "archive",
            ManualJobConfig::ArchiveMusic {
                archive_music: Box::new(archive_music.clone()),
            },
        ),
        (
            "duplicates",
            ManualJobConfig::FindDuplicates {
                duplicates: DuplicateOptions { include_weak: true },
            },
        ),
        (
            "cleanup",
            ManualJobConfig::CleanupScan {
                cleanup_scan: cleanup_scan.clone(),
            },
        ),
        ("scan", ManualJobConfig::Scan),
    ];
    let direct_scan = Job {
        kind: JobKind::Scan,
        ..job("manual-config-direct-scan", 10)
    };
    store.create_scoped(&direct_scan, ROOT).await?;
    assert!(
        store
            .manual_job_config(ROOT, JobKind::Scan, "A")
            .await?
            .is_none()
    );
    for (name, config) in &configs {
        let mut submitted = job(&format!("manual-config-{name}"), 10);
        submitted.directory = "A".into();
        submitted.kind = config.kind();
        match config {
            ManualJobConfig::ArchiveMusic { .. } => {
                submitted.archive_music = Some(archive_music.clone())
            }
            ManualJobConfig::FindDuplicates { duplicates } => {
                submitted.duplicates = Some(duplicates.clone())
            }
            ManualJobConfig::CleanupScan { .. } => {
                submitted.cleanup_scan = Some(cleanup_scan.clone())
            }
            _ => {}
        }
        store
            .create_scoped_with_preferences(&submitted, ROOT, true)
            .await?;
    }
    for (_, config) in &configs {
        assert_eq!(
            store
                .manual_job_config(ROOT, config.kind(), "A")
                .await?
                .as_ref(),
            Some(config)
        );
        assert!(
            store
                .manual_job_config(OTHER_ROOT, config.kind(), "A")
                .await?
                .is_none()
        );
    }
    assert!(
        store
            .manual_job_config(OTHER_ROOT, JobKind::Tag, "A")
            .await?
            .is_none()
    );
    let mut other_root = Job {
        id: "manual-config-other-root".into(),
        directory: "A".into(),
        ..ab.clone()
    };
    other_root.tagging.fields = vec![TagField::Track];
    store
        .create_scoped_with_preferences(&other_root, OTHER_ROOT, true)
        .await?;
    assert_eq!(
        store
            .manual_job_config(OTHER_ROOT, JobKind::Tag, "Fresh")
            .await?,
        tag_config(&other_root)
    );
    assert_eq!(read_tag("A").await?, tag_config(&a));
    assert_eq!(read_tag("Fresh").await?, tag_config(&ab));

    // Fail the preference write after the job and its queue entry were inserted.
    fixture
        .execute(
            "CREATE UNIQUE INDEX manual_config_fixture_duplicate ON manual_job_configs (config)
         WHERE root_key = 'manual-config-root' AND kind = 'tag' AND directory IN ('A', 'Rollback')",
        )
        .await?;
    let rejected = Job {
        id: "manual-config-rollback".into(),
        directory: "Rollback".into(),
        ..a.clone()
    };
    let position = fixture.queue_position().await?;
    let error = store
        .create_scoped_with_preferences(&rejected, ROOT, true)
        .await
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .is_some_and(|error| error.is_unique_violation()),
        "{error:#}"
    );
    assert_eq!(fixture.queue_position().await?, position);
    assert!(store.get(&rejected.id).await?.is_none());
    assert_eq!(read_tag("Rollback").await?, tag_config(&ab));
    fixture
        .execute("DROP INDEX manual_config_fixture_duplicate")
        .await?;

    store
        .create_scoped_with_preferences(&rejected, ROOT, true)
        .await?;
    assert_eq!(fixture.queue_position().await?, position + 1);
    assert_eq!(read_tag("Fresh").await?, tag_config(&rejected));
    let duplicate_request = Job {
        tagging: ab.tagging.clone(),
        ..rejected.clone()
    };
    assert!(
        store
            .create_scoped_with_preferences(&duplicate_request, ROOT, true)
            .await
            .is_err()
    );
    assert_eq!(fixture.queue_position().await?, position + 1);
    assert_eq!(read_tag("Rollback").await?, tag_config(&rejected));

    let second_store = Store::connect(url).await?;
    let mut one = job("manual-config-parallel-one", 3);
    one.directory = "Parallel".into();
    one.tagging.fields = vec![TagField::Title];
    let mut two = job("manual-config-parallel-two", 2);
    two.directory.clone_from(&one.directory);
    two.tagging.fields = vec![TagField::Artist];
    let mut three = job("manual-config-parallel-three", 1);
    three.directory = "Parallel B".into();
    three.tagging.fields = vec![TagField::Album];
    const PARALLEL_ROOT: &str = "parallel-manual-config-root";
    tokio::try_join!(
        store.create_scoped_with_preferences(&one, PARALLEL_ROOT, true),
        second_store.create_scoped_with_preferences(&two, PARALLEL_ROOT, true),
        store.create_scoped_with_preferences(&three, PARALLEL_ROOT, true),
    )?;
    let queue = store.admission_queue().await?;
    for (exact, directory) in [(true, "Parallel"), (true, "Parallel B"), (false, "New")] {
        let last = queue
            .iter()
            .filter(|entry| {
                entry.root_key == PARALLEL_ROOT && (!exact || entry.job.directory == directory)
            })
            .max_by_key(|entry| entry.position)
            .unwrap();
        assert_eq!(
            store
                .manual_job_config(PARALLEL_ROOT, JobKind::Tag, directory)
                .await?,
            tag_config(&last.job)
        );
    }

    // A queued job's eventual failure and history deletion cannot erase the memory.
    store
        .set_status(&rejected.id, JobStatus::Failed, Some("fixture failure"))
        .await?;
    fixture
        .execute("DELETE FROM jobs WHERE root_key = 'manual-config-root'")
        .await?;
    let reopened = Store::connect(url).await?;
    assert!(reopened.get(&a.id).await?.is_none());
    assert_eq!(
        reopened.manual_job_config(ROOT, JobKind::Tag, "").await?,
        tag_config(&at_root)
    );
    assert_eq!(
        reopened.manual_job_config(ROOT, JobKind::Tag, "AB").await?,
        tag_config(&ab)
    );
    assert_eq!(
        reopened
            .manual_job_config(ROOT, JobKind::Tag, "Fresh")
            .await?,
        tag_config(&rejected)
    );
    for (_, config) in configs {
        assert_eq!(
            reopened.manual_job_config(ROOT, config.kind(), "A").await?,
            Some(config)
        );
    }
    Ok(())
}

async fn album_work_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let root = "album-work-root";
    let kind = "archive_merge";
    let first_source = "Incoming/Album";
    let first_target = "Archive/Album";
    let id = "album-work-original-job";
    store.create_scoped(&job(id, 1), root).await?;

    // A competing folder must leave the original pre-move evidence available.
    assert!(
        store
            .save_album_work(
                root,
                "group_inputs",
                first_source,
                "Archive",
                None,
                "original"
            )
            .await?
    );
    assert!(
        store
            .save_album_work(
                root,
                "music_companions",
                first_source,
                first_target,
                None,
                "other"
            )
            .await?
    );
    assert!(
        !store
            .promote_group_inputs(
                root,
                first_source,
                "Archive",
                "original",
                first_target,
                "pending"
            )
            .await?
    );
    assert_eq!(
        store
            .album_work(root, "group_inputs", first_source, "Archive")
            .await?
            .as_deref(),
        Some("original")
    );
    assert!(
        store
            .finish_album_work(
                root,
                "music_companions",
                first_source,
                first_target,
                "other"
            )
            .await?
    );
    assert!(
        !store
            .promote_group_inputs(
                root,
                first_source,
                "Archive",
                "stale",
                first_target,
                "pending"
            )
            .await?
    );
    assert!(
        store
            .promote_group_inputs(
                root,
                first_source,
                "Archive",
                "original",
                first_target,
                "pending"
            )
            .await?
    );
    assert!(
        store
            .album_work(root, "group_inputs", first_source, "Archive")
            .await?
            .is_none()
    );
    assert!(
        store
            .finish_album_work(
                root,
                "music_companions",
                first_source,
                first_target,
                "pending"
            )
            .await?
    );

    let (first, second) = tokio::join!(
        store.save_album_work(root, kind, first_source, first_target, None, "a"),
        store.save_album_work(root, kind, first_source, first_target, None, "b"),
    );
    let (first, second) = (first?, second?);
    assert_ne!(first, second);
    let previous = if first { "a" } else { "b" };
    let other = if first { "b" } else { "a" };
    assert!(
        !store
            .save_album_work(root, kind, first_source, first_target, Some(other), "lost")
            .await?
    );
    let (first, second) = tokio::join!(
        store.save_album_work(root, kind, first_source, first_target, Some(previous), "c"),
        store.save_album_work(root, kind, first_source, first_target, Some(previous), "d"),
    );
    let (first, second) = (first?, second?);
    assert_ne!(first, second);
    let checkpoint = if first { "c" } else { "d" };
    assert!(
        !store
            .finish_album_work(root, kind, first_source, first_target, previous)
            .await?
    );
    assert!(
        store
            .save_album_work(
                root,
                kind,
                first_source,
                "Archive/Album (2)",
                None,
                "second target"
            )
            .await?
    );
    assert!(
        store
            .save_album_work(
                root,
                kind,
                "More/Album",
                first_target,
                None,
                "second source"
            )
            .await?
    );
    assert!(
        store
            .save_album_work(
                root,
                "other kind",
                first_source,
                first_target,
                None,
                "isolated kind"
            )
            .await?
    );
    assert!(
        store
            .save_album_work(
                "other root",
                kind,
                first_source,
                first_target,
                None,
                "isolated root"
            )
            .await?
    );
    let long = "long-component/".repeat(211) + "Album";
    assert!(
        store
            .save_album_work(root, "long paths", &long, &long, None, "long")
            .await?
    );
    assert_eq!(
        store
            .album_work(root, "long paths", &long, &long)
            .await?
            .as_deref(),
        Some("long")
    );

    let music = tempfile::tempdir()?;
    std::fs::write(
        music.path().join("input.wav"),
        b"synthetic identity fixture",
    )?;
    let identity = observe_identity(&music.path().canonicalize()?, "input.wav")?.identity;
    let original = "Before/old.wav";
    let source = "Through/input.wav";
    let target = "After/renamed.wav";
    assert!(!store.has_job_sidecars(id, "").await?);
    assert!(store.save_job_sidecars(id, "", "[]").await?);
    assert!(store.save_job_sidecars(id, "Through", "[cue]").await?);
    assert!(
        !store
            .save_job_sidecars(id, "Through", "replacement snapshot")
            .await?
    );
    assert!(store.has_job_sidecars(id, "Through").await?);
    assert!(!store.has_job_sidecars(id, "through").await?);
    assert!(
        store
            .save_job_sidecar_checkpoint(id, "Through", None, "staged")
            .await?
    );
    assert!(
        !store
            .save_job_sidecar_checkpoint(id, "Through", None, "lost")
            .await?
    );
    assert!(
        store
            .save_job_sidecar_checkpoint(id, "Through", Some("staged"), "published")
            .await?
    );
    assert!(
        !store
            .save_job_sidecar_checkpoint(id, "unseen", None, "lost")
            .await?
    );

    let moved = JobItem {
        actual_path: target.into(),
        status: ItemStatus::Updated,
        reason: None,
        missing: Vec::new(),
        ..item(original)
    };
    store.save_intent(id, original, "body").await?;
    store
        .complete_inventory_move(id, &moved, (source, &identity), None, None, true)
        .await?;
    let wrong_move = JobItem {
        actual_path: "After/different.wav".into(),
        ..moved.clone()
    };
    assert!(
        store
            .complete_inventory_move(id, &wrong_move, (source, &identity), None, None, false)
            .await
            .is_err()
    );
    assert_eq!(
        store.items(id, 0, 1, None).await?,
        std::slice::from_ref(&moved)
    );
    let (owner, receipt_target, replacement) = fixture
        .move_receipt(root, source, &identity)
        .await?
        .unwrap();
    assert_eq!(owner, id);
    assert_eq!(receipt_target, target);
    assert!(replacement.is_none());
    assert_eq!(
        store.file_intent(id, original).await?.as_deref(),
        Some("body")
    );

    let reopened = Store::connect(url).await?;
    assert_eq!(
        reopened.job_file_moves(id).await?,
        [(
            original.into(),
            source.into(),
            target.into(),
            identity.clone()
        )]
    );
    reopened
        .complete_inventory_move(id, &moved, (source, &identity), None, None, false)
        .await?;
    assert_eq!(
        reopened.job_sidecars(id, "Through").await?,
        Some(("[cue]".into(), Some("published".into())))
    );
    assert_eq!(
        reopened.next_job_sidecars(id, None).await?,
        Some(("".into(), "[]".into(), None))
    );
    assert_eq!(
        reopened.next_job_sidecars(id, Some("")).await?.unwrap().0,
        "Through"
    );
    assert_eq!(reopened.next_job_sidecars(id, Some("Through")).await?, None);

    fixture
        .execute("DELETE FROM jobs WHERE id = 'album-work-original-job'")
        .await?;
    assert!(reopened.job_file_moves(id).await?.is_empty());
    assert!(reopened.next_job_sidecars(id, None).await?.is_none());
    let mut after = None;
    for (source, target, payload) in [
        (first_source, first_target, checkpoint),
        (first_source, "Archive/Album (2)", "second target"),
        ("More/Album", first_target, "second source"),
    ] {
        assert_eq!(
            reopened.next_album_work(root, kind, after).await?,
            Some((source.into(), target.into(), payload.into()))
        );
        assert!(
            reopened
                .finish_album_work(root, kind, source, target, payload)
                .await?
        );
        after = Some((source, target));
    }
    assert_eq!(reopened.next_album_work(root, kind, after).await?, None);
    assert!(
        !reopened
            .finish_album_work(root, kind, first_source, first_target, checkpoint)
            .await?
    );
    assert_eq!(
        reopened
            .album_work(root, "other kind", first_source, first_target)
            .await?
            .as_deref(),
        Some("isolated kind")
    );
    assert_eq!(
        reopened
            .album_work("other root", kind, first_source, first_target)
            .await?
            .as_deref(),
        Some("isolated root")
    );
    Ok(())
}

async fn album_result_contract(store: &Store) -> Result<()> {
    use ItemStatus::{Failed, Skipped, Updated};

    let root = "album-result-root";
    let id = "album-result-job";
    let archive = Job {
        kind: JobKind::ArchiveMusic,
        archive_music: Some(MusicArchiveOptions::default()),
        ..job(id, 1)
    };
    store.create_scoped(&archive, root).await?;
    let mut expected_ids = Vec::new();
    let attachment = AttachmentResult {
        source: "Album/cover.jpg".into(),
        target: "Archive/cover.jpg".into(),
        action: AttachmentAction::Failed,
        message: Some("album attachment permission denied".into()),
    };
    for (path, status, reason) in [
        ("Album/a.wav", Updated, Some("album_collision_kept")),
        ("Album/b.wav", Failed, Some("archive_failed")),
        ("Album/c.wav", Skipped, Some("source_changed")),
    ] {
        let file_id = published_id(
            store
                .observe_file(
                    root,
                    &read_observation(path, None, path, "version", Media::default()),
                )
                .await?,
        );
        expected_ids.push(file_id.clone());
        let result = JobItem {
            status,
            reason: reason.map(str::to_owned),
            missing: Vec::new(),
            details: Some(Box::new(JobFileDetails {
                merged: status == Updated,
                collision_kept: true,
                ..Default::default()
            })),
            ..item(path)
        };
        store.put_file_item(id, Some(&file_id), &result).await?;
        store
            .add_job_attachments(id, path, std::slice::from_ref(&attachment), true)
            .await?;
        let revision = store.snapshot(id).await?.unwrap().revision;
        store
            .add_job_attachments(id, path, std::slice::from_ref(&attachment), false)
            .await?;
        assert_eq!(store.snapshot(id).await?.unwrap().revision, revision);
        store.put_file_item(id, Some(&file_id), &result).await?;
        assert_eq!(store.snapshot(id).await?.unwrap().revision, revision);
    }
    let counts = store.reason_counts(id).await?;
    assert_eq!(counts["album_merged"], 1);
    let merged = FileFilter {
        reason: Some("album_merged".into()),
        ..FileFilter::default()
    };
    let merged_rows = store.job_files(root, id, &merged, 0, 10).await?;
    assert_eq!(merged_rows.len(), 1);
    assert_eq!(merged_rows[0].result.status, Updated);
    assert_eq!(
        store.matching_file_ids(root, Some(id), &merged).await?,
        expected_ids[..1]
    );
    for reason in ["album_collision_kept", "album_partial"] {
        assert_eq!(counts[reason], 3);
        assert_eq!(store.items(id, 0, 10, Some(reason)).await?.len(), 3);
        let mut filter = FileFilter {
            reason: Some(reason.into()),
            ..FileFilter::default()
        };
        assert_eq!(
            store.matching_file_ids(root, Some(id), &filter).await?,
            expected_ids
        );
        for status in [Updated, Failed, Skipped] {
            filter.status = Some(status);
            let files = store.job_files(root, id, &filter, 0, 1).await?;
            assert_eq!(files.len(), 1);
            let file = &files[0];
            assert_eq!(file.result.status, status);
            assert!(
                file.result.reason.as_deref() == Some(reason)
                    || file
                        .result
                        .other_reasons
                        .iter()
                        .any(|entry| entry == reason)
            );
            let details = store.job_file_details(root, id, &file.id).await?.unwrap();
            assert!(details.partial_album);
            assert_eq!(
                details.attachments.as_slice(),
                std::slice::from_ref(&attachment)
            );
        }
    }
    store.set_status(id, JobStatus::Completed, None).await?;
    Ok(())
}

async fn job_failure_contract(url: &str, store: &Store) -> Result<()> {
    let failed = job("diagnostics-failed", 5);
    let cancelled = job("diagnostics-cancelled", 6);
    for job in [&failed, &cancelled] {
        store.create_scoped(job, "failure-root").await?;
        store.set_status(&job.id, JobStatus::Running, None).await?;
    }
    let cause = FileError {
        stage: FileErrorStage::Discover,
        message: "The input directory cannot be opened".into(),
    };
    assert!(
        store
            .cancel_confirmed(&cancelled.id, &Default::default())
            .await?
            .is_some()
    );
    store
        .fail_job(&cancelled.id, "directory_unavailable", &cause)
        .await?;
    store
        .fail_job(&failed.id, "directory_unavailable", &cause)
        .await?;
    store
        .fail_job(
            &failed.id,
            "unexpected_retry",
            &FileError {
                stage: FileErrorStage::Run,
                message: "Different error".into(),
            },
        )
        .await?;
    let reopened = Store::connect(url).await?;
    let failure = reopened.snapshot(&failed.id).await?.unwrap();
    assert_eq!(failure.status, JobStatus::Failed);
    assert_eq!(failure.reason.as_deref(), Some("directory_unavailable"));
    assert_eq!(failure.failure, Some(cause));
    assert_eq!(reopened.get(&failed.id).await?, Some(failure));
    let cancelled = reopened.snapshot(&cancelled.id).await?.unwrap();
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.failure.is_none());
    Ok(())
}

#[tokio::test]
async fn sqlite_automation_plan_storage() -> Result<()> {
    let fresh = Store::connect("sqlite::memory:").await?;
    assert!(fresh.task_rules().await?.is_empty());
    assert!(fresh.task_rule_references("unknown").await?.is_empty());

    let tmp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("rules.db").display()
    );
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    automation::contract(&url, &store, &mut fixture).await
}

#[tokio::test]
async fn sqlite_archive_output_registry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("outputs.db").display()
    );
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    archive_output_contract(&url, &store).await
}

#[tokio::test]
async fn sqlite_archive_scope_registry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("scope.db").display()
    );
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    archive_scope::contract(&url, &store, &mut fixture).await
}

#[tokio::test]
async fn sqlite_album_directory_confirmation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("albums.db").display()
    );
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    verified_album_directory_contract(&url, &store).await
}

#[tokio::test]
async fn sqlite_source_cache_contract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("cache.db").display()
    );
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    source_cache::contract(&url, &store, &mut fixture).await
}

#[tokio::test]
async fn sqlite_album_work_recovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("work.db").display());
    let mut fixture = Fixture::Sqlite(SqliteConnection::connect(&url).await?);
    let store = initialization_contract(&url, &mut fixture).await?;
    album_work_contract(&url, &store, &mut fixture).await?;
    album_result_contract(&store).await
}

#[tokio::test]
async fn sqlite_default_creation_and_memory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!("sqlite://{}", tmp.path().join("new.db").display());
    for url in [url.as_str(), "sqlite::memory:"] {
        let store = Store::connect(url).await?;
        store.create_scoped(&job("job", 1), "root").await?;
        assert_eq!(store.get("job").await?.unwrap().id, "job");
        assert!(
            store
                .save_album_work("root", "merge", "source", "target", None, "checkpoint")
                .await?
        );
        assert_eq!(
            store
                .album_work("root", "merge", "source", "target")
                .await?
                .as_deref(),
            Some("checkpoint")
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_startup_omits_extra_float_digits() -> Result<()> {
    use std::time::Duration;

    use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!(
        "postgres://fixture@{}/musicdrawer?sslmode=disable&application_name=storage-test",
        listener.local_addr()?
    );
    let client = tokio::spawn(async move { Store::connect(&url).await });
    let packet = timeout(Duration::from_secs(5), async {
        let (mut stream, _) = listener.accept().await?;
        let length = stream.read_u32().await?;
        assert!((9..4096).contains(&length));
        let protocol = stream.read_u32().await?;
        assert_eq!(protocol, 0x0003_0000);
        let mut params = vec![0; (length - 8) as usize];
        stream.read_exact(&mut params).await?;
        std::io::Result::Ok(params)
    })
    .await;
    client.abort();
    assert!(matches!(client.await, Err(err) if err.is_cancelled()));

    let packet = packet??;
    let params = std::str::from_utf8(&packet)?
        .strip_suffix("\0\0")
        .context("expected a terminated startup parameter list")?
        .split('\0')
        .collect::<Vec<_>>();
    assert_eq!(params.len() % 2, 0);
    let params = params
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[key, value]| (key, value))
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(params.get("user"), Some(&"fixture"));
    assert_eq!(params.get("database"), Some(&"musicdrawer"));
    assert_eq!(params.get("application_name"), Some(&"storage-test"));
    assert!(!params.contains_key("extra_float_digits"), "{params:?}");
    Ok(())
}
