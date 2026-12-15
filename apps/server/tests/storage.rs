//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        diagnostics::{
            AttachmentAction, AttachmentResult, FileError, FileErrorStage, JobFileDetails,
        },
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicateState,
        },
        inventory::{
            FileAvailability, FileFilter, InventoryChange, InventoryObservation, JobOutcome,
            ObservationChange, Publish, TagFilter,
        },
        jobs::{
            ItemStatus, Job, JobItem, JobKind, JobStatus, JobTrigger, RenameOptions, TagSelection,
            WatchBatch,
        },
        media::Media,
        organization::{
            ArchiveAlbumsOptions, ArchiveOptions, AttachmentPolicy, GroupAlbumsOptions, ReleaseMode,
        },
        refinement::Catalog,
        sources::{
            DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, SourceRule,
            SourceRunMode, Trigger,
        },
        tagging::{MatchMode, TagField, TaggingOptions},
    },
    infrastructure::{
        filesystem::observe_identity,
        storage::{
            AlbumDirectory, ArchiveOutputRecord, InventorySelectionChanged, ManagedLink, Store,
        },
    },
};
use sqlx::{Connection, PgConnection, SqliteConnection, postgres::PgConnectOptions};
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

#[path = "storage_source_cache/contract.rs"]
mod source_cache;

impl Fixture {
    async fn execute(&mut self, script: &'static str) -> Result<()> {
        with_fixture!(self, conn, {
            sqlx::raw_sql(script).execute(conn).await?;
        });
        Ok(())
    }
}

fn job(id: &str, created_at: i64) -> Job {
    Job {
        id: id.into(),
        created_at,
        kind: JobKind::Rename,
        directory: "live/现场".into(),
        options: RenameOptions::default(),
        tagging: TaggingOptions::default(),
        selection: None,
        selected_count: None,
        archive: None,
        group_albums: None,
        archive_albums: None,
        archive_music: None,
        duplicates: None,
        origin: None,
        trigger: JobTrigger::Manual,
        trigger_count: 1,
        watch_batch: None,
        can_resume: false,
        revision: 0,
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
             CREATE TABLE jobs (old_shape TEXT NOT NULL);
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
        let original: String = sqlx::query_scalar("SELECT old_shape FROM jobs")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(original, "original job");
        tx.commit().await?;
    });
    fixture.execute("DROP TABLE jobs").await?;

    let script = match fixture {
        Fixture::Sqlite(_) => include_str!("../migrations/sqlite/0001_initial.sql"),
        Fixture::Postgres(_) => include_str!("../migrations/postgres/0001_initial.sql"),
    };
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        // A failure after the entire real DDL leaves no partially created schema.
        sqlx::raw_sql(script).execute(&mut *tx).await?;
        assert!(
            sqlx::raw_sql("CREATE TABLE jobs (obstruction TEXT)")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    fixture.execute(script).await?;
    fixture
        .execute(
            "INSERT INTO album_directories (root_key, destination, release_key, directory, normalized_path)
             VALUES ('verified-album-root', 'Legacy', 'release-a', 'Legacy/现场', 'legacy/现场')",
        )
        .await?;
    fixture
        .execute("CREATE INDEX album_directories_by_title ON unrelated_table (probe)")
        .await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("a conflicting title index should abort the album metadata upgrade")?;
    assert!(format!("{rejected:#}").contains("adding album directory metadata"));
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        assert!(
            sqlx::query("SELECT revision FROM album_directories")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
        let mut tx = conn.begin().await?;
        assert!(
            sqlx::query("SELECT payload FROM album_work")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    fixture
        .execute("DROP INDEX album_directories_by_title")
        .await?;
    fixture
        .execute("CREATE TABLE source_links (old_shape TEXT NOT NULL)")
        .await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("a conflicting source links table should abort the source cache upgrade")?;
    assert!(format!("{rejected:#}").contains("initializing source cache and bindings"));
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        assert!(
            sqlx::query("SELECT payload FROM source_cache")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    fixture.execute("DROP TABLE source_links").await?;
    fixture
        .execute(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status)
             VALUES ('legacy-observability', 'archive_albums', 'Album', '{}', 1, 'running'),
                    ('finished-observability', 'tag', 'Album', '{}', 1, 'completed');
             UPDATE jobs SET selection = '{\"mode\":\"paths\",\"paths\":[\"a.wav\",\"b.wav\"]}'
             WHERE id = 'finished-observability';
             INSERT INTO job_statistics (job_id, started_at, finished_at)
             VALUES ('legacy-observability', 10, NULL), ('finished-observability', 10, 50);
             INSERT INTO job_provider_statistics (job_id, provider, requests, request_ms)
             VALUES ('legacy-observability', 'musicbrainz', 3, 120);
             CREATE INDEX job_processed_albums ON unrelated_table (probe)",
        )
        .await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("a conflicting relation should abort the job observability upgrade")?;
    assert!(format!("{rejected:#}").contains("adding job observability statistics"));
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        assert!(
            sqlx::query("SELECT usage_complete FROM jobs")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
        let mut tx = conn.begin().await?;
        assert!(
            sqlx::query("SELECT requests_started FROM job_provider_statistics")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    fixture.execute("DROP INDEX job_processed_albums").await?;
    let (obstruct, restore) = match fixture {
        Fixture::Sqlite(_) => (
            "ALTER TABLE jobs ADD COLUMN archive_kind TEXT",
            "ALTER TABLE jobs DROP COLUMN archive_kind",
        ),
        Fixture::Postgres(_) => (
            "ALTER TABLE jobs RENAME CONSTRAINT jobs_kind_check TO original_kind_check",
            "ALTER TABLE jobs RENAME CONSTRAINT original_kind_check TO jobs_kind_check",
        ),
    };
    fixture.execute(obstruct).await?;
    let rejected = Store::connect(url)
        .await
        .err()
        .context("the music archive migration must roll back on a schema conflict")?;
    assert!(format!("{rejected:#}").contains("enabling music archive jobs"));
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let previous: (String, i64) = sqlx::query_as(
            "SELECT j.kind, s.requests FROM jobs j JOIN job_provider_statistics s ON s.job_id = j.id
             WHERE j.id = 'legacy-observability'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(previous, ("archive_albums".into(), 3));
        assert!(
            sqlx::query("SELECT usage_complete FROM jobs")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    fixture.execute(restore).await?;
    let store = competing_starters(url).await?;
    let metrics = musicdrawer::application::telemetry::Telemetry::new(store.clone());
    let legacy = metrics.snapshot("legacy-observability").await?.unwrap();
    assert!(!legacy.usage_complete);
    assert_eq!(legacy.started_at, Some(10));
    assert_eq!(legacy.queued_ms, Some(9));
    assert!(legacy.duration_ms.is_some_and(|duration| duration > 0));
    let finished = metrics.snapshot("finished-observability").await?.unwrap();
    assert_eq!(
        (finished.queued_ms, finished.duration_ms),
        (Some(9), Some(40))
    );
    assert_eq!(legacy.processed_albums, Some(0));
    assert_eq!(legacy.network_requests, 3);
    assert_eq!(legacy.providers[0].average_request_ms, Some(40.0));
    assert_eq!(
        (
            legacy.cache_hits,
            legacy.shared_requests,
            legacy.associations
        ),
        (0, 0, 0)
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let requests_started: i64 = sqlx::query_scalar(
            "SELECT requests_started FROM job_provider_statistics
             WHERE job_id = 'legacy-observability'",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(requests_started, 3);
        let counts: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT id, selected_count FROM jobs ORDER BY id")
                .fetch_all(&mut *tx)
                .await?;
        assert_eq!(
            counts,
            [
                ("finished-observability".into(), Some(2)),
                ("legacy-observability".into(), None),
            ]
        );
        tx.commit().await?;
    });
    fixture
        .execute("DELETE FROM jobs WHERE id IN ('legacy-observability', 'finished-observability')")
        .await?;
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
    assert_eq!(entries[0].root_key.as_deref(), Some(root));
    assert!(entries[0].paths.is_none());
    assert!(entries[0].position < entries[1].position);
    let position = entries[0].position;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.admission_queue().await?[0].position, position);
    assert_eq!(
        reopened.pending_ids().await?,
        [first.id.as_str(), &second.id]
    );
    assert!(!store.claim_dispatch(&first.id, entries[1].position).await?);
    let telemetry = Telemetry::new(store.clone());
    assert!(
        telemetry
            .snapshot(&first.id)
            .await?
            .unwrap()
            .started_at
            .is_none()
    );
    assert!(store.claim_dispatch(&first.id, position).await?);
    let started = telemetry.snapshot(&first.id).await?.unwrap().started_at;
    assert!(started.is_some());
    assert!(reopened.claim_dispatch(&first.id, position).await?);
    assert_eq!(
        telemetry.snapshot(&first.id).await?.unwrap().started_at,
        started
    );
    assert!(store.request_cancel(&second.id).await?);
    assert!(
        !reopened
            .claim_dispatch(&second.id, entries[1].position)
            .await?
    );
    assert_eq!(store.admission_queue().await?.len(), 1);
    store
        .set_status(&first.id, JobStatus::Completed, None)
        .await?;
    assert!(!store.claim_dispatch(&first.id, position).await?);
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
        store.pending_ids().await?,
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
    assert_eq!(reopened.pending_ids().await?, [id]);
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
                false
            )
            .await
            .is_err()
    );
    assert_eq!(store.get(id).await?, None);
    assert_eq!(store.refinement_input(id, &edit.0).await?, None);
    assert_eq!(
        store
            .accept_refinement(confirmation, root, &refine, &frozen, patch, 100, false)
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
            .accept_refinement(confirmation, root, &retry, &frozen, patch, 600, false)
            .await?
            .as_deref(),
        Some(id)
    );
    assert!(store.get(&retry.id).await?.is_none());
    let reopened = Store::connect(url).await?;
    assert!(reopened.pending_ids().await?.contains(&refine.id));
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
                .accept_refinement(&token, root, &one, &frozen[..1], patch, 100, single)
                .await?,
            Some(one.id.clone())
        );
        let entry = reopened.admission_queue().await?.pop().unwrap();
        assert_eq!(entry.single_edit, single);
        assert_eq!(entry.job.selected_count, Some(1));
        assert_eq!(entry.paths.unwrap(), [edit.0.as_str()]);
        assert!(store.request_cancel(&one.id).await?);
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
        artist: Some("A".into()),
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
            .record_scan_observation(root, &scan.id, &first, &item(path), Some("event-one"))
            .await
            .is_err()
    );
    assert_eq!(store.inventory_revision(root).await?, 0);
    assert_eq!(store.job_revision(&scan.id).await?, 0);
    assert!(store.inventory_path(root, path).await?.is_none());
    fixture.execute(unblock).await?;

    let file_id = published_id(
        store
            .record_scan_observation(root, &scan.id, &first, &item(path), Some("event-one"))
            .await?,
    );
    let before = store.inventory_path(root, path).await?.unwrap();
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
        .create_inventory_job(&chosen, root, &[file_id.clone(), file_id.clone()])
        .await?;
    assert_eq!(
        store.get(&chosen.id).await?.unwrap().selection,
        Some(TagSelection::Paths {
            paths: vec![path.into()]
        })
    );
    let frozen = store.job_inventory_inputs(&chosen.id, None, 5).await?;
    assert_eq!(
        store.snapshot(&chosen.id).await?.unwrap().selected_count,
        Some(1)
    );
    assert_eq!(frozen.len(), 1);
    assert_eq!(frozen[0].file.id, before.id);
    assert_eq!(frozen[0].file.revision, 0);
    assert!(frozen[0].file.identity.is_empty());
    assert!(frozen[0].file.version.is_empty());
    assert!(
        store
            .job_inventory_inputs(&chosen.id, Some(path), 1)
            .await?
            .is_empty()
    );
    assert_eq!(
        store.job_inventory_input(&chosen.id, path).await?,
        Some(frozen[0].clone())
    );

    let before_change = store.job_files(root, &scan.id, &filters, 0, 5).await?;
    assert_eq!(before_change.len(), 1);
    assert_eq!(
        before_change[0].result.observation,
        Some(InventoryChange::Discovered)
    );
    assert_eq!(before_change[0].result.outcome, JobOutcome::Discovered);
    let row = &before_change[0].id;
    let revision = store.job_revision(&scan.id).await?;

    let retry = read_observation(
        path,
        Some(before.clone()),
        "physical-1",
        "one",
        media.clone(),
    );
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path), Some("event-one"))
        .await?;
    assert!(store.job_revision(&scan.id).await? > revision);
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
    let same_result = store.job_revision(&scan.id).await?;
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path), Some("event-one"))
        .await?;
    assert_eq!(store.job_revision(&scan.id).await?, same_result);

    let mut changed_reason = item(path);
    changed_reason.reason = Some("read_unchanged".into());
    store
        .record_scan_observation(root, &scan.id, &retry, &changed_reason, Some("event-one"))
        .await?;
    assert!(store.job_revision(&scan.id).await? > same_result);
    assert_eq!(store.snapshot(&scan.id).await?.unwrap().unchanged, 1);
    store
        .record_scan_observation(root, &scan.id, &retry, &item(path), Some("event-one"))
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
            .record_scan_observation(root, &scan.id, &retry, &item(path), None)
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
    let written = published_id(
        store
            .record_observation(root, &writer.id, &write, &item(path), false)
            .await?,
    );
    assert_eq!(written, file_id);
    assert_eq!(
        store
            .record_scan_observation(root, &scan.id, &retry, &item(path), None)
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
                .record_scan_observation(root, &scan.id, &unavailable, &read_failed, None)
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
                .record_scan_observation(root, &scan.id, &move_obs, &moved_item, Some("moved"))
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
            .record_scan_observation(root, &scan.id, &reimport, &item(path), None)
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
            .record_scan_observation(
                root,
                &other_scan.id,
                &replacement,
                &item(out),
                Some("replacement-event"),
            )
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
        .create_inventory_job(&wrong, root, &[file_id.clone(), new_id.clone()])
        .await
        .unwrap_err();
    assert!(err.is::<InventorySelectionChanged>());
    assert!(store.get(&wrong.id).await?.is_none());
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
        ids.push(published_id(
            store
                .record_observation(root, id, &observed, &result, false)
                .await?,
        ));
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

async fn archive_contract(url: &str, store: &Store) -> Result<()> {
    let mut archive = job("archive'一", 75);
    archive.kind = JobKind::ArchiveTracks;
    archive.archive = Some(ArchiveOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{album_artist}/{album}".into(),
        filename_template: Some("{track} - {title}".into()),
        include_album_tracks: true,
        update_cue: false,
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&archive, "archive-root").await?;
    archive.selected_count = Some(2);

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending_ids().await?, [archive.id.as_str()]);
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

async fn group_albums_contract(url: &str, store: &Store) -> Result<()> {
    let mut group = job("group'一", 80);
    group.kind = JobKind::GroupAlbums;
    group.group_albums = Some(GroupAlbumsOptions {
        destination: "Albums/现场's Records".into(),
        release_mode: ReleaseMode::Link,
        additional_directory: Some("Compilations/精选".into()),
        update_cue: false,
        attachment_policy: AttachmentPolicy::KeepAll,
    });
    group.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&group, "group-root").await?;
    group.selected_count = Some(2);

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.pending_ids().await?, [group.id.as_str()]);
    assert_eq!(
        reopened.root_key(&group.id).await?.as_deref(),
        Some("group-root")
    );
    group.selection = None;
    assert_eq!(reopened.snapshot(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.list_job_page(0, 1).await?.first(), Some(&group));
    reopened
        .set_status(&group.id, JobStatus::Completed, None)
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

async fn archive_albums_contract(url: &str, store: &Store) -> Result<()> {
    let root = "album-archive-root";
    let mut archive = job("album-archive'一", 81);
    archive.kind = JobKind::ArchiveAlbums;
    archive.archive_albums = Some(ArchiveAlbumsOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{date}/{album}".into(),
        lookup_release_date: false,
        catalogs: vec![Catalog::Netease, Catalog::Musicbrainz],
        prefer_cache: false,
        match_mode: MatchMode::Relaxed,
        update_cue: false,
        attachment_policy: AttachmentPolicy::KeepAll,
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["root.flac".into(), "Album/CD1/a.flac".into()],
    });
    let id = archive.id.as_str();
    store.create_scoped(&archive, root).await?;
    archive.selected_count = Some(2);
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending_ids().await?, [archive.id.as_str()]);
    archive.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(archive.clone()));
    assert_eq!(reopened.list_job_page(0, 1).await?.first(), Some(&archive));
    assert!(!reopened.archive_inputs_sealed(id).await?);
    assert!(store.seal_archive_inputs("unrelated-job").await.is_err());

    let (left, right) = tokio::join!(
        async {
            store
                .add_archive_inputs(
                    id,
                    &[
                        candidate("Album", "Album/CD2/é.flac"),
                        candidate("", "root.flac"),
                        candidate("Album", "Album/CD1/a.flac"),
                    ],
                )
                .await
        },
        async {
            reopened
                .add_archive_inputs(
                    id,
                    &[
                        candidate("现场'02", "现场'02/現場.flac"),
                        candidate("Album", "Album/CD1/a.flac"),
                    ],
                )
                .await
        },
    );
    left?;
    right?;
    assert_eq!(reopened.next_archive_group(id, None).await?, None);
    assert!(
        reopened
            .save_archive_group_intent(id, "", "unsealed")
            .await
            .is_err()
    );
    store.seal_archive_inputs(id).await?;
    reopened.seal_archive_inputs(id).await?;
    assert!(reopened.archive_inputs_sealed(id).await?);
    assert!(
        store
            .add_archive_inputs(id, &[candidate("new", "new/song.flac")])
            .await
            .is_err()
    );
    assert_eq!(
        reopened.next_archive_group(id, None).await?.as_deref(),
        Some("")
    );
    assert_eq!(
        reopened.next_archive_group(id, Some("")).await?.as_deref(),
        Some("Album")
    );
    assert_eq!(
        reopened
            .next_archive_group(id, Some("Album"))
            .await?
            .as_deref(),
        Some("现场'02")
    );
    assert_eq!(
        reopened.next_archive_group(id, Some("现场'02")).await?,
        None
    );
    assert_eq!(
        reopened.archive_group_paths(id, "Album").await?,
        ["Album/CD1/a.flac", "Album/CD2/é.flac"]
    );
    store
        .save_archive_group_intent(id, "Album", "planned")
        .await?;
    store
        .save_archive_group_intent(id, "Album", "renamed")
        .await?;
    assert!(
        !store
            .inventory_path_pending(root, "Album/CD1/a.flac")
            .await?
    );
    store
        .mark_archive_inventory_scope(id, "Album", "Album", "Library/Album")
        .await?;
    assert!(
        store
            .inventory_path_pending(root, "Album/CD1/a.flac")
            .await?
    );
    assert!(
        store
            .inventory_path_pending(root, "Library/Album/CD2/a.flac")
            .await?
    );
    assert!(
        !store
            .inventory_path_pending(root, "Album Other/a.flac")
            .await?
    );
    store.clear_archive_inventory_scope(id, "Album").await?;
    assert!(
        !store
            .inventory_path_pending(root, "Album/CD1/a.flac")
            .await?
    );
    store
        .mark_archive_inventory_scope(id, "Album", "Album", "Library/Album")
        .await?;
    store
        .save_archive_group_intent(id, "", "root group")
        .await?;
    store
        .save_intent(id, "Album", "distinct alias intent")
        .await?;

    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted
            .archive_group_intent(id, "Album")
            .await?
            .as_deref(),
        Some("renamed")
    );
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    store.set_status(id, JobStatus::Running, None).await?;
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    assert!(store.request_cancel(id).await?);
    store.set_status(id, JobStatus::Cancelled, None).await?;
    assert_eq!(
        restarted.next_archive_repair("other-root", None).await?,
        None
    );
    assert_eq!(
        restarted.next_archive_repair(root, None).await?,
        Some((id.into(), "Album".into(), "renamed".into()))
    );
    assert_eq!(
        restarted.next_archive_repair(root, Some((id, ""))).await?,
        Some((id.into(), "Album".into(), "renamed".into()))
    );
    assert_eq!(
        restarted
            .next_archive_repair(root, Some((id, "Album")))
            .await?,
        None
    );

    let path = "Album/CD1/a.flac";
    let mut pending = JobItem::failed(path.into(), "album_archive_pending");
    pending.actual_path = "Archive/Album/CD1/a.flac".into();
    store.put_item(id, &pending).await?;
    assert!(!restarted.has_final_archive_item(id, path).await?);
    pending.reason = Some("album_link_pending".into());
    store.put_item(id, &pending).await?;
    assert!(restarted.has_final_archive_item(id, path).await?);
    assert!(
        !restarted
            .has_final_archive_item(id, &pending.actual_path)
            .await?
    );
    pending.reason = None;
    pending.status = ItemStatus::Updated;
    store.put_item(id, &pending).await?;
    assert!(restarted.has_final_archive_item(id, path).await?);

    restarted.finish_archive_group(id, "Album").await?;
    restarted.finish_archive_group(id, "Album").await?;
    assert!(store.archive_group_paths(id, "Album").await?.is_empty());
    assert_eq!(store.archive_group_intent(id, "Album").await?, None);
    assert!(
        store
            .save_archive_group_intent(id, "Album", "late")
            .await
            .is_err()
    );
    assert_eq!(
        store.next_intent(id, None).await?,
        Some(("Album".into(), "distinct alias intent".into()))
    );
    assert_eq!(
        restarted.file_intent(id, "Album").await?.as_deref(),
        Some("distinct alias intent")
    );
    assert_eq!(restarted.file_intent(id, "album").await?, None);
    assert_eq!(restarted.file_intent("unrelated-job", "Album").await?, None);
    assert_eq!(store.archive_group_paths(id, "").await?, ["root.flac"]);
    store.finish_archive_group(id, "").await?;
    store.finish_archive_group(id, "现场'02").await?;
    assert_eq!(restarted.next_archive_group(id, None).await?, None);
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    assert!(restarted.archive_inputs_sealed(id).await?);

    let mut raced = archive;
    raced.id = "archive-seal-race".into();
    raced.status = JobStatus::Completed;
    store.create_scoped(&raced, root).await?;
    let (added, sealed) = tokio::join!(
        async {
            store
                .add_archive_inputs(&raced.id, &[candidate("", "raced.flac")])
                .await
        },
        reopened.seal_archive_inputs(&raced.id),
    );
    sealed?;
    assert_eq!(
        restarted
            .next_archive_group(&raced.id, None)
            .await?
            .is_some(),
        added.is_ok()
    );
    Ok(())
}

fn duplicate_group(id: &str, evidence: &[DuplicateEvidence]) -> (DuplicateGroup, String) {
    let files = (0..=evidence.len())
        .map(|index| DuplicateFile {
            scan_lyrics_bytes: None,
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
            recommendation_reason: None,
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
    assert!(reopened.pending_ids().await?.contains(&scan.id));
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
    assert_eq!(done.status, JobStatus::Completed);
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
    assert!(
        store
            .begin_duplicate_action(id, &kept.id, &kept, None)
            .await?
    );
    assert!(
        !store
            .begin_duplicate_action(id, &kept.id, &kept, None)
            .await?
    );
    assert!(
        store
            .save_duplicate_action(id, &kept.id, "late", None)
            .await
            .is_err()
    );
    assert_eq!(
        reopened.duplicate_group(id, &kept.id).await?,
        Some((kept, weak.1))
    );
    assert_eq!(reopened.next_duplicate_action(root, None).await?, None);

    let mut deleting = strict.0;
    deleting.state = DuplicateState::Deleting;
    let (left, right) = tokio::join!(
        store.begin_duplicate_action(id, &deleting.id, &deleting, Some("left")),
        reopened.begin_duplicate_action(id, &deleting.id, &deleting, Some("right")),
    );
    let (left, right) = (left?, right?);
    assert_ne!(left, right);
    let winning_payload = if left { "left" } else { "right" };
    assert_eq!(
        reopened.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), winning_payload.into()))
    );
    let mut progress = deleting.clone();
    progress.deleted.push(first_removed.path.clone());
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
            .save_duplicate_action(id, &deleting.id, "checkpoint", Some(&progress))
            .await
            .is_err()
    );
    assert_eq!(
        reopened.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), winning_payload.into()))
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
        .save_duplicate_action(id, &deleting.id, "checkpoint", Some(&progress))
        .await?;
    store
        .save_duplicate_action(id, &deleting.id, "checkpoint", None)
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
    let mut deleting_mixed = mixed.0;
    deleting_mixed.state = DuplicateState::Deleting;
    assert!(
        store
            .begin_duplicate_action(id, &deleting_mixed.id, &deleting_mixed, Some("mixed"))
            .await?
    );

    let mut another_scan = scan.clone();
    another_scan.id = "duplicates-z".into();
    another_scan.status = JobStatus::Running;
    store.create_scoped(&another_scan, root).await?;
    let repeated_group = duplicate_group(&deleting.id, &[IdenticalFile, IdenticalPcm]);
    store.put_item(&another_scan.id, &last_removed).await?;
    store
        .publish_duplicate_groups(&another_scan.id, &[repeated_group])
        .await?;
    assert!(
        store
            .begin_duplicate_action(&another_scan.id, &deleting.id, &deleting, Some("other job"))
            .await?
    );
    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted.next_duplicate_action("other-root", None).await?,
        None
    );
    assert_eq!(
        restarted.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), "checkpoint".into()))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((id, &deleting.id)))
            .await?,
        Some((id.into(), deleting_mixed.id.clone(), "mixed".into()))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((id, &deleting_mixed.id)))
            .await?,
        Some((
            another_scan.id.clone(),
            deleting.id.clone(),
            "other job".into()
        ))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((&another_scan.id, &deleting.id)))
            .await?,
        None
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
            .finish_duplicate_action(id, &final_group)
            .await
            .is_err()
    );
    assert_eq!(
        restarted.duplicate_group(id, &deleting.id).await?,
        Some((progress, strict.1.clone()))
    );
    assert_eq!(
        restarted.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), "checkpoint".into()))
    );
    assert_eq!(restarted.snapshot(id).await?, Some(checkpoint_snapshot));
    assert_eq!(
        restarted.items(id, 2, 1, None).await?,
        std::slice::from_ref(&last_removed)
    );
    fixture.execute(unblock_items).await?;
    restarted.finish_duplicate_action(id, &final_group).await?;
    restarted.finish_duplicate_action(id, &final_group).await?;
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
    // Historical path-only completion cannot release an unverified alias receipt.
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
        Some((final_group, strict.1))
    );
    assert!(
        store
            .save_duplicate_action(id, &deleting.id, "late", None)
            .await
            .is_err()
    );
    deleting_mixed.state = DuplicateState::Resolved;
    restarted
        .finish_duplicate_action(id, &deleting_mixed)
        .await?;
    assert_eq!(
        store.next_duplicate_action(root, None).await?,
        Some((
            another_scan.id.clone(),
            deleting.id.clone(),
            "other job".into()
        ))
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
    assert_eq!(store.next_duplicate_action(root, None).await?, None);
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
    let legacy = store.album_by_path(root, "legacy/现场").await?.unwrap();
    assert_eq!(
        legacy,
        AlbumDirectory {
            destination: "Legacy".into(),
            release_key: "release-a".into(),
            directory: "Legacy/现场".into(),
            normalized_path: "legacy/现场".into(),
            evidence: None,
            normalized_title: None,
            revision: String::new(),
        }
    );
    assert!(
        store
            .album_candidates(root, "Legacy", "现场")
            .await?
            .is_empty()
    );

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
            .confirm_album_directory(root, &archived, std::slice::from_ref(&legacy))
            .await?
    );
    assert_eq!(
        store.album_by_path(root, "legacy/现场").await?,
        Some(legacy.clone())
    );
    let stale = AlbumDirectory {
        evidence: None,
        ..elsewhere.clone()
    };
    assert!(!store.release_album_directory(root, &stale).await?);
    assert!(
        !store
            .confirm_album_directory(root, &archived, &[legacy.clone(), stale])
            .await?
    );
    assert_eq!(
        store.album_by_path(root, "legacy/现场").await?,
        Some(legacy.clone())
    );

    let observed = [legacy.clone(), elsewhere.clone()];
    assert!(
        store
            .confirm_album_directory(root, &archived, &observed)
            .await?
    );
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.album_by_path(root, "legacy/现场").await?, None);
    assert_eq!(
        reopened
            .album_by_path(root, &elsewhere.normalized_path)
            .await?,
        None
    );
    assert_eq!(
        reopened.album_by_key(root, "Archive", "release-a").await?,
        Some(archived.clone())
    );
    let reimported = verified_mapping("Legacy", "release-a", "Legacy/现场");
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
    assert!(!reopened.release_album_directory(root, &legacy).await?);
    assert_eq!(
        reopened.album_by_path(root, "legacy/现场").await?,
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
    assert_eq!(store.pending_ids().await?, [id.as_str()]);
    store
        .set_status(id, JobStatus::Running, Some("resuming"))
        .await?;
    assert_eq!(store.pending_ids().await?, [id.as_str()]);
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
    assert!(store.pending_ids().await?.is_empty());
    assert_eq!(store.get(id).await?.unwrap().reason, None);
    Ok(())
}

async fn concurrency_contract(store: &Store) -> Result<()> {
    let mut shared = job("parallel", 200);
    shared.kind = JobKind::Scan;
    store.create(&shared).await?;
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
        store.create(&recent).await?;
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
    assert_eq!(store.pending_ids().await?, [shared.id]);
    Ok(())
}

async fn queue_contract(url: &str, store: &Store) -> Result<()> {
    let queued = "queue-idle";
    assert!(!store.request_cancel("missing-queue-job").await?);
    assert!(!store.cancel_requested("missing-queue-job").await?);
    store.create(&job(queued, 1)).await?;
    store
        .defer_file(queued, "waiting.flac", "grace_period", 1)
        .await?;
    assert!(store.request_cancel(queued).await?);
    assert!(store.request_cancel(queued).await?);
    store.set_status(queued, JobStatus::Running, None).await?;
    assert_eq!(
        store.snapshot(queued).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(!store.pending_ids().await?.iter().any(|id| id == queued));
    assert_eq!(store.earliest_deferred(queued).await?, None);

    let start_race = "queue-start-cas";
    store.create(&job(start_race, 2)).await?;
    let (requested, started) = tokio::join!(
        store.request_cancel(start_race),
        store.set_status(start_race, JobStatus::Running, None)
    );
    assert!(requested?);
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
    assert!(store.request_cancel(planned).await?);
    assert!(!store.claim_dispatch(planned, waiting.position).await?);
    assert_eq!(
        store.snapshot(planned).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        store.file_intent(planned, "held.flac").await?.as_deref(),
        Some("unpublished")
    );
    assert!(!store.pending_ids().await?.iter().any(|id| id == planned));

    let running = "queue-with-checkpoint";
    store.create_scoped(&job(running, 2), "queue-root").await?;
    store
        .save_intent(running, "held.flac", "durable write")
        .await?;
    store
        .mark_file_inventory_scope(running, "held.flac", "held.flac", "out.flac")
        .await?;
    assert!(store.request_cancel(running).await?);
    assert_eq!(
        store.snapshot(running).await?.unwrap().status,
        JobStatus::Queued
    );
    let pending = store.admission_queue().await?;
    let saved = pending
        .iter()
        .find(|entry| entry.job.id == running)
        .unwrap();
    assert!(store.claim_dispatch(running, saved.position).await?);
    assert!(
        store
            .inventory_path_pending("queue-root", "out.flac")
            .await?
    );
    for delay in [45_000, 60_000, 60_000] {
        let before = jiff::Timestamp::now().as_millisecond();
        store
            .defer_file(running, "held.flac", "file_busy", 45_000)
            .await?;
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
        .defer_file(running, "a.flac", "grace_period", 0)
        .await?;
    store
        .defer_file(running, "b.flac", "waiting_for_tags", 0)
        .await?;
    store
        .defer_file(running, "z.flac", "grace_period", 0)
        .await?;
    let reopened = Store::connect(url).await?;
    let now = jiff::Timestamp::now().as_millisecond();
    assert!(reopened.cancel_requested(running).await?);
    assert!(reopened.deferred_file(running, "a.flac").await?);
    assert!(!reopened.deferred_file(running, "A.flac").await?);
    assert_eq!(
        reopened.next_deferred(running, None, now, 1).await?,
        ["a.flac"]
    );
    assert_eq!(
        reopened
            .next_deferred(running, Some("a.flac"), now, 2)
            .await?,
        ["b.flac", "z.flac"]
    );
    reopened
        .save_intent(running, "a.flac", "acknowledge this write")
        .await?;
    reopened.complete_intent(running, &item("a.flac")).await?;
    assert_eq!(reopened.file_intent(running, "a.flac").await?, None);
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened
        .defer_file(running, "a.flac", "file_busy", 1)
        .await?;
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened.clear_deferred(running, "b.flac").await?;
    assert_eq!(
        reopened.next_deferred(running, None, now, 3).await?,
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
        store.create(&candidate).await?;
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
        let (accepted, finished) = tokio::join!(reopened.request_cancel(id), finish);
        finished?;
        let accepted = accepted?;
        let status = store.snapshot(id).await?.unwrap().status;
        assert_eq!(
            status,
            if accepted {
                JobStatus::Cancelled
            } else {
                JobStatus::Completed
            }
        );
        assert_eq!(store.request_cancel(id).await?, accepted);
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
    store.create(&candidate).await?;
    store
        .set_status(duplicate_cancelled, JobStatus::Running, None)
        .await?;
    assert!(store.request_cancel(duplicate_cancelled).await?);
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

async fn move_receipt_contract(url: &str, store: &Store) -> Result<()> {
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
        store.bound_file_identity(waiting, "original.flac").await?,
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
    store
        .complete_inventory_move(
            id,
            &result,
            ("original.flac", identity),
            None,
            Some(&InventoryObservation {
                path: "actual.flac".into(),
                expected: None,
                change: ObservationChange::Move {
                    source: "original.flac".into(),
                    prior: prior.clone(),
                    identity: prior.identity.clone(),
                    version: "moved-version".into(),
                    media: Media::default(),
                },
            }),
            true,
        )
        .await?;
    assert!(store.file_intent(id, "original.flac").await?.is_some());
    let reopened = Store::connect(url).await?;
    let target = reopened
        .job_inventory_input(waiting, "original.flac")
        .await?
        .context("pending input lost its file ID after the move")?;
    assert_eq!(
        (target.file.id, target.file.version),
        (prior.id, String::new())
    );
    let expected = reopened
        .bound_file_identity(waiting, "original.flac")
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
        reopened
            .bound_file_identity(waiting, "Original.flac")
            .await?,
        None
    );
    assert_eq!(
        reopened.bound_file_identity(id, "original.flac").await?,
        None
    );
    let (first, second) = tokio::join!(
        store.bind_file_observation(waiting, "race.flac", &observed),
        reopened.bind_file_observation(waiting, "race.flac", &replacement)
    );
    let winner = first?.context("missing winning binding")?;
    let replay = second?.context("missing binding on replay")?;
    assert_eq!(winner.identity, replay.identity);
    assert_eq!(winner.birth, replay.birth);
    assert_eq!(
        reopened.bound_file_identity(waiting, "race.flac").await?,
        Some(winner.identity)
    );
    let (path, replacement_receipt) = reopened
        .file_transition(root, "original.flac", &expected)
        .await?
        .context("missing move receipt")?;
    assert_eq!(path, "actual.flac");
    assert!(replacement_receipt.is_none());
    for (root, path, identity) in [
        (root, "original.flac", &replacement.identity),
        (root, "Original.flac", identity),
        ("another-root", "original.flac", identity),
    ] {
        assert!(
            reopened
                .file_transition(root, path, identity)
                .await?
                .is_none()
        );
    }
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
    assert!(!store.is_own_output(root, "actual.flac", "version").await?);
    Ok(())
}

async fn statistics_rollback_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use musicdrawer::application::telemetry::Telemetry;

    let running = "statistics-rollback-running";
    let queued = "statistics-rollback-queued";
    let duplicate = "statistics-rollback-duplicates";
    let mut scan = job(duplicate, 0);
    scan.kind = JobKind::FindDuplicates;
    store.create(&job(running, 0)).await?;
    store.create(&job(queued, 0)).await?;
    store.create(&scan).await?;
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
        store.request_cancel(queued).await.map(|_| ()),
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
    assert!(store.request_cancel(queued).await?);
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

async fn archive_statistics_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use musicdrawer::application::telemetry::Telemetry;

    let mut archive = job("archive-observability", 0);
    archive.kind = JobKind::ArchiveAlbums;
    let id = archive.id.as_str();
    store.create(&archive).await?;
    store
        .add_archive_inputs(
            id,
            &[
                ("Current".into(), "Original/track.flac".into()),
                ("Current".into(), "Original/peer.flac".into()),
                ("No claims".into(), "No claims/track.flac".into()),
                ("Pending".into(), "Pending/track.flac".into()),
                ("Cycle".into(), "Cycle/track.flac".into()),
                ("".into(), "root.flac".into()),
            ],
        )
        .await?;
    store.seal_archive_inputs(id).await?;
    store
        .save_archive_group_intent(id, "Current", "saved")
        .await?;
    for original in ["Original/track.flac", "Original/peer.flac"] {
        let mut moved = item(original);
        moved.actual_path = original.replace("Original", "Archived");
        moved.status = ItemStatus::Updated;
        moved.reason = None;
        moved.missing.clear();
        store.put_item(id, &moved).await?;
    }

    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_archive_retirement BEFORE DELETE ON archive_album_groups
             WHEN OLD.job_id = 'archive-observability'
             BEGIN SELECT RAISE(ABORT, 'archive retirement blocked'); END;",
            "DROP TRIGGER block_archive_retirement",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_archive_retirement() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'archive retirement blocked'; END;
             $$;
             CREATE TRIGGER block_archive_retirement BEFORE DELETE ON archive_album_groups
             FOR EACH ROW WHEN (OLD.job_id = 'archive-observability')
             EXECUTE FUNCTION block_archive_retirement();",
            "DROP TRIGGER block_archive_retirement ON archive_album_groups;
             DROP FUNCTION block_archive_retirement()",
        ),
    };
    let metrics = Telemetry::new(store.clone());
    fixture.execute(block).await?;
    let retired = store.finish_archive_group(id, "Current").await;
    fixture.execute(unblock).await?;
    assert!(format!("{:#}", retired.unwrap_err()).contains("archive retirement blocked"));
    assert_eq!(
        metrics.snapshot(id).await?.unwrap().processed_albums,
        Some(0)
    );
    assert_eq!(
        store.archive_group_intent(id, "Current").await?.as_deref(),
        Some("saved")
    );

    tokio::try_join!(
        store.finish_archive_group(id, "Current"),
        store.finish_archive_group(id, "Current"),
    )?;
    store.finish_archive_group(id, "No claims").await?;
    store
        .put_item(
            id,
            &JobItem::failed("Pending/track.flac".into(), "album_archive_pending"),
        )
        .await?;
    store.finish_archive_group(id, "Pending").await?;
    let mut cycle = item("Cycle/track.flac");
    cycle.reason = Some("album_dependency_cycle".into());
    store.put_item(id, &cycle).await?;
    store.finish_archive_group(id, "Cycle").await?;
    store.put_item(id, &item("root.flac")).await?;
    store.finish_archive_group(id, "").await?;
    let stats = metrics.snapshot(id).await?.unwrap();
    assert!(stats.usage_complete);
    assert_eq!(stats.processed_albums, Some(2));
    assert_eq!(stats.processed_files, 5);
    assert_eq!(stats.totals.missing_tags, 2);
    Ok(())
}

fn source(id: &str, root_key: &str, directory: &str) -> Source {
    Source {
        id: id.into(),
        config: SourceConfig {
            directory: directory.into(),
            watch: true,
            actions: vec![SourceRule {
                action: SourceAction::Rename {
                    options: RenameOptions::default(),
                },
                enabled: true,
                schedules: vec![DailySchedule {
                    time: "07:30".into(),
                    timezone: "Asia/Shanghai".into(),
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        root_key: root_key.into(),
        revision: 1,
    }
}

fn source_job(id: &str, source: &Source, trigger: Trigger) -> Job {
    let mut queued = job(id, 500);
    queued.kind = JobKind::Scan;
    queued.directory = source.config.directory.clone();
    queued.origin = Some(JobOrigin {
        source_id: source.id.clone(),
        trigger,
        batch_id: (trigger == Trigger::Watch).then(|| id.into()),
    });
    if trigger == Trigger::Watch {
        queued.trigger = JobTrigger::Watch;
        queued.status = JobStatus::WaitingForWrites;
        queued.watch_batch = Some(WatchBatch {
            first_event_at: 0,
            last_event_at: 0,
            file_count: 0,
        });
    }
    queued
}

fn candidate(path: &str, version: &str) -> (String, String) {
    (path.into(), version.into())
}

async fn source_queue_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let mut original = source("original", "library", "incoming/现场");
    original.config.watch = false;
    let independent = source("independent", "another-library", "incoming/现场");
    let duplicate = source("duplicate", "library", "incoming/现场");
    let reopened = Store::connect(url).await?;
    assert!(store.create_folder_automation(&original).await?);
    assert!(!reopened.create_folder_automation(&duplicate).await?);
    assert!(store.create_folder_automation(&independent).await?);
    assert_eq!(store.sources_for_root("library").await?, [original.clone()]);

    let first = source("folder-race-a", "folder-race", "Inbox");
    let second = source("folder-race-b", "folder-race", "Inbox");
    let (left, right) = tokio::try_join!(
        store.create_folder_automation(&first),
        reopened.create_folder_automation(&second)
    )?;
    assert_ne!(left, right);
    assert_eq!(
        reopened.sources_for_root("folder-race").await?,
        [if left { first } else { second }]
    );

    let id = "first-watch";
    let same_path = "incoming/现场/a.flac";
    let queued = source_job(id, &original, Trigger::Watch);
    assert!(
        store
            .collect_watch_batch(&original, &queued, &[(same_path.into(), true)], 0, 0)
            .await?
            .is_none()
    );

    let stale = original.clone();
    original.config.watch = true;
    original.config.actions = vec![SourceRule {
        action: SourceAction::Scan,
        enabled: true,
        ..Default::default()
    }];
    assert!(store.update_source(&original).await?);
    assert!(!store.update_source(&stale).await?);
    original.revision += 1;
    assert_eq!(reopened.source(&original.id).await?, Some(original.clone()));

    let paths = [
        (same_path.into(), true),
        ("incoming/现场/album".into(), false),
    ];
    let legacy = source_job("legacy-watch", &original, Trigger::Watch);
    assert_eq!(
        store
            .collect_watch_batch(&original, &legacy, &paths, -1, -1)
            .await?,
        Some(legacy.id.clone())
    );
    fixture
        .execute(
            "UPDATE source_runs SET settings = NULL WHERE job_id = 'legacy-watch';
         DELETE FROM queue_entries WHERE job_id = 'legacy-watch'",
        )
        .await?;
    let upgraded = Store::connect(url).await?;
    assert_eq!(
        upgraded
            .collect_watch_batch(&original, &queued, &paths, 0, 4_000)
            .await?
            .as_deref(),
        Some(id)
    );
    let retained = upgraded.snapshot(&legacy.id).await?.unwrap();
    assert_eq!(retained.trigger_count, 1);
    assert_eq!(retained.status, JobStatus::WaitingForWrites);
    assert_eq!(retained.watch_batch.unwrap().last_event_at, 4_000);
    assert!(store.request_cancel(&legacy.id).await?);
    let subsequent = source_job("after-edit", &original, Trigger::Watch);
    assert_eq!(
        reopened
            .collect_watch_batch(&original, &subsequent, &paths, 8_000, 12_000)
            .await?
            .as_deref(),
        Some(id)
    );
    assert_eq!(
        store.watch_batch_paths(id).await?,
        [same_path, "incoming/现场/album"]
    );
    let snapshot = reopened.snapshot(id).await?.unwrap();
    assert_eq!(snapshot.status, JobStatus::WaitingForWrites);
    assert_eq!(snapshot.trigger_count, 2);
    assert_eq!(
        snapshot.watch_batch,
        Some(WatchBatch {
            first_event_at: 0,
            last_event_at: 12_000,
            file_count: 1
        })
    );
    assert_eq!(snapshot.origin, queued.origin);
    assert!(reopened.get(&subsequent.id).await?.is_none());
    assert!(store.seal_watch_batch(&original, id).await?);
    assert!(!store.seal_watch_batch(&original, id).await?);
    assert_eq!(store.snapshot(id).await?.unwrap().status, JobStatus::Queued);
    let mut wrong_root = original.clone();
    wrong_root.root_key = "other".into();
    for invalid in [&stale, &wrong_root] {
        assert!(
            store
                .collect_watch_batch(invalid, &subsequent, &paths, 13_000, 13_000)
                .await?
                .is_none()
        );
        let manual = source_job("invalid-source", invalid, Trigger::Manual);
        assert!(
            !store
                .start_automation(invalid, &manual, SourceRunMode::Incremental)
                .await?
        );
    }
    assert_eq!(
        store
            .collect_watch_batch(&original, &subsequent, &paths, 13_000, 13_000)
            .await?
            .as_deref(),
        Some(id)
    );
    let merged = reopened.get(id).await?.unwrap();
    assert_eq!(merged.status, JobStatus::WaitingForWrites);
    assert_eq!(merged.trigger_count, 3);
    let entries = reopened.admission_queue().await?;
    let active = entries.iter().find(|entry| entry.job.id == id).unwrap();
    assert_eq!(active.job.trigger_count, 3);
    assert!(active.paths.is_none());
    assert!(!store.claim_dispatch(id, active.position).await?);

    let sibling = Job {
        directory: "incoming/现场精选".into(),
        ..job("watch-sibling", 1)
    };
    store.create_scoped(&sibling, &original.root_key).await?;
    assert_eq!(
        store
            .collect_watch_batch(&original, &subsequent, &paths, 14_000, 14_000)
            .await?
            .as_deref(),
        Some(id)
    );
    let barrier = Job {
        directory: "incoming".into(),
        ..job("watch-barrier", 1)
    };
    store.create_scoped(&barrier, &original.root_key).await?;
    assert!(store.request_cancel(&barrier.id).await?);
    fixture
        .execute("DELETE FROM jobs WHERE id = 'watch-barrier'")
        .await?;
    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted
            .collect_watch_batch(&original, &subsequent, &paths, 15_000, 15_000)
            .await?,
        Some(subsequent.id.clone())
    );
    let old = restarted.snapshot(id).await?.unwrap();
    assert_eq!(old.watch_batch.unwrap().last_event_at, 15_000);
    assert_eq!(old.trigger_count, 4);
    assert!(store.seal_watch_batch(&original, &subsequent.id).await?);
    let entries = restarted.admission_queue().await?;
    let later = entries
        .iter()
        .find(|entry| entry.job.id == subsequent.id)
        .unwrap();
    assert!(later.position > active.position);
    let race = source_job("race-watch", &original, Trigger::Watch);
    let (claimed, collected) = tokio::try_join!(
        store.claim_dispatch(&subsequent.id, later.position),
        restarted.collect_watch_batch(&original, &race, &paths, 16_000, 16_000)
    )?;
    let current = store.snapshot(&subsequent.id).await?.unwrap();
    if claimed {
        assert_eq!(collected, Some(race.id));
        assert_eq!(current.status, JobStatus::Running);
        assert_eq!(current.trigger_count, 1);
    } else {
        assert_eq!(collected, Some(subsequent.id));
        assert_eq!(current.status, JobStatus::WaitingForWrites);
        assert_eq!(current.trigger_count, 2);
    }

    let mut linked = source("watch-links", "alias-root", "Alias");
    linked.config.actions = original.config.actions;
    assert!(store.create_folder_automation(&linked).await?);
    let alias = ManagedLink {
        link_path: "Alias/song.flac".into(),
        target_path: "Music/Collection/song.flac".into(),
        receipt: "receipt".into(),
    };
    assert!(
        store
            .save_managed_link(&linked.root_key, &alias, None)
            .await?
    );
    let events = [(alias.link_path.clone(), true)];
    let before = source_job("before-retarget", &linked, Trigger::Watch);
    let tagged = source_job("after-tag-exchange", &linked, Trigger::Watch);
    let after = source_job("after-retarget", &linked, Trigger::Watch);
    assert_eq!(
        store
            .collect_watch_batch(&linked, &before, &events, 1, 1)
            .await?,
        Some(before.id.clone())
    );
    let mut worker = Job {
        kind: JobKind::Tag,
        directory: "Music".into(),
        ..job("alias-tag", 2)
    };
    store.create_scoped(&worker, &linked.root_key).await?;
    // A tag exchange refreshes the alias receipt, so it is a barrier for
    // the watched alias just like a rename, even when its text is unchanged.
    assert_eq!(
        store
            .collect_watch_batch(&linked, &tagged, &events, 3, 3)
            .await?,
        Some(tagged.id)
    );
    worker.id = "alias-rename".into();
    worker.kind = JobKind::Rename;
    store.create_scoped(&worker, &linked.root_key).await?;
    assert_eq!(
        store
            .collect_watch_batch(&linked, &after, &events, 4, 4)
            .await?,
        Some(after.id)
    );
    Ok(())
}

async fn source_scan_contract(url: &str, store: &Store) -> Result<()> {
    let mut source = source("paged", "library", "");
    assert!(store.create_folder_automation(&source).await?);
    let scan = source_job("paged-scan", &source, Trigger::Manual);
    assert!(
        store
            .start_automation(&source, &scan, SourceRunMode::Incremental)
            .await?
    );
    assert_eq!(store.get(&scan.id).await?, Some(scan.clone()));

    let contested = [candidate("contested.flac", "v1")];
    let contender = Store::connect(url).await?;
    let (a, b) = tokio::try_join!(
        contender.claim_source_page(&scan, "library", &contested),
        store.claim_source_page(&scan, "library", &contested)
    )?;
    assert_eq!(a, ["contested.flac"]);
    assert_eq!(b, a);
    // The job retains its submitted options after an edit, and can still claim pages.
    source.config.actions[0].action = SourceAction::Scan;
    assert!(store.update_source(&source).await?);
    assert_eq!(store.get(&scan.id).await?, Some(scan.clone()));
    if store
        .source_version(&scan.id, "contested.flac")
        .await?
        .is_some()
    {
        store.put_item(&scan.id, &item("contested.flac")).await?;
    }
    let page = [candidate("z.flac", "Z"), candidate("a.flac", "A")];
    assert!(
        store
            .claim_source_page(&scan, "wrong-root", &page)
            .await?
            .is_empty()
    );
    let mut never_queued = scan.clone();
    never_queued.id = "never-queued".into();
    assert!(
        store
            .claim_source_page(&never_queued, "library", &page)
            .await?
            .is_empty()
    );
    assert_eq!(
        store.claim_source_page(&scan, "library", &page).await?,
        ["a.flac", "z.flac"]
    );
    store
        .put_item(&scan.id, &item("already-terminal.flac"))
        .await?;
    assert!(
        store
            .claim_source_page(&scan, "library", &[candidate("already-terminal.flac", "T")])
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .source_version(&scan.id, "already-terminal.flac")
            .await?,
        None
    );
    assert_eq!(
        store
            .claim_source_page(&scan, "library", &[candidate("b.flac", "B")])
            .await?,
        ["b.flac"]
    );
    let mut moved = item("a.flac");
    moved.actual_path = "z.flac".into();
    store.put_item(&scan.id, &moved).await?;
    let reopened = Store::connect(url).await?;
    assert!(reopened.has_input_item(&scan.id, "a.flac").await?);
    assert!(!reopened.has_input_item(&scan.id, "z.flac").await?);
    assert_eq!(
        reopened.unprocessed_source_paths(&scan.id, None, 1).await?,
        ["b.flac"]
    );
    assert_eq!(
        reopened
            .unprocessed_source_paths(&scan.id, Some("b.flac"), 1)
            .await?,
        ["z.flac"]
    );
    assert!(
        reopened
            .unprocessed_source_paths(&scan.id, Some("z.flac"), 1)
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened.claim_source_page(&scan, "library", &page).await?,
        ["z.flac"]
    );
    assert!(
        reopened
            .claim_source_page(&scan, "library", &[candidate("z.flac", "changed")])
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened
            .source_version(&scan.id, "z.flac")
            .await?
            .as_deref(),
        Some("Z")
    );

    store.seal_automation(&scan.id).await?;
    assert!(store.delete_source(&source.id).await?);
    assert!(!store.delete_source(&source.id).await?);
    assert!(reopened.source(&source.id).await?.is_none());
    assert_eq!(
        reopened
            .claim_source_page(
                &scan,
                "library",
                &[candidate("z.flac", "Z"), candidate("new.flac", "N")]
            )
            .await?,
        ["z.flac"]
    );
    assert_eq!(reopened.get(&scan.id).await?.unwrap().origin, scan.origin);
    assert_eq!(reopened.source_version(&scan.id, "new.flac").await?, None);
    source.revision = 1;
    assert!(store.create_folder_automation(&source).await?);
    let reset = source_job("recreated-source", &source, Trigger::Watch);
    assert_eq!(
        reopened
            .collect_watch_batch(&source, &reset, &[(page[0].0.clone(), true)], 1, 1)
            .await?
            .as_deref(),
        Some(reset.id.as_str())
    );
    Ok(())
}

async fn own_output_contract(url: &str, store: &Store) -> Result<()> {
    let target = source("target", "output-root", "target/现场%_");
    let other_root = source("different-root", "other-output-root", "");
    assert!(store.create_folder_automation(&target).await?);
    assert!(store.create_folder_automation(&other_root).await?);
    let mover = job("output-origin", 600);
    store.create_scoped(&mover, &target.root_key).await?;
    let input = "elsewhere/source.flac";
    let output = "target/现场%_/out.flac";
    let mut moved = item(input);
    moved.actual_path = output.into();
    // A failed item can still have a verified move output.
    moved.status = ItemStatus::Failed;
    store.save_intent(&mover.id, input, "active").await?;
    store
        .complete_intent_observed(&mover.id, &moved, Some("recorded"))
        .await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.next_intent(&mover.id, None).await?, None);
    assert_eq!(reopened.items(&mover.id, 0, 10, None).await?, [moved]);
    assert!(
        reopened
            .is_own_output(&target.root_key, output, "recorded")
            .await?
    );
    assert!(
        !reopened
            .is_own_output(&target.root_key, input, "recorded")
            .await?
    );
    assert!(
        !reopened
            .is_own_output(&other_root.root_key, output, "recorded")
            .await?
    );
    for outside in [
        "target/现场%_X/wrong.flac",
        "target/现场XY/wrong.flac",
        "target/现场%_",
    ] {
        let mut move_out = item(outside);
        move_out.status = ItemStatus::Updated;
        store
            .complete_intent_observed(&mover.id, &move_out, Some("outside"))
            .await?;
        assert!(
            !reopened
                .is_own_output(&target.root_key, outside, "outside")
                .await?
        );
    }
    let old = job("unscoped-output", 601);
    store.create(&old).await?;
    store
        .complete_intent_observed(&old.id, &item(output), Some("unscoped"))
        .await?;
    assert!(
        !reopened
            .is_own_output(&target.root_key, output, "unscoped")
            .await?
    );

    let root_level = "root-level.flac";
    let root_job = job("root-output", 602);
    store.create_scoped(&root_job, &other_root.root_key).await?;
    let mut updated = item(root_level);
    updated.status = ItemStatus::Updated;
    store
        .complete_intent_observed(&root_job.id, &updated, Some("root"))
        .await?;
    assert!(
        reopened
            .is_own_output(&other_root.root_key, root_level, "root")
            .await?
    );
    Ok(())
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
    assert!(
        reopened
            .is_own_output(root, &pending.actual_path, "published")
            .await?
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
    store.create(&unrelated).await?;
    admission_contract(url, &store, &mut fixture).await?;
    tag_contract(url, &store, &mut fixture).await?;
    refinement_contract(url, &store, &mut fixture).await?;
    archive_contract(url, &store).await?;
    group_albums_contract(url, &store).await?;
    music_archive_contract(url, &store, &mut fixture).await?;
    archive_albums_contract(url, &store).await?;
    duplicate_contract(url, &store, &mut fixture).await?;
    managed_links_contract(url, &store).await?;
    verified_album_directory_contract(url, &store).await?;
    item_contract(url, &store, &mut fixture).await?;
    inventory_contract(&store, &mut fixture).await?;
    job_outcome_contract(&store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    source_queue_contract(url, &store, &mut fixture).await?;
    source_scan_contract(url, &store).await?;
    own_output_contract(url, &store).await?;
    link_repair_contract(url, &store).await?;
    queue_contract(url, &store).await?;
    move_receipt_contract(url, &store).await?;
    archive_statistics_contract(&store, &mut fixture).await?;
    statistics_rollback_contract(&store, &mut fixture).await?;
    statistics::contract(url, &store).await?;
    job_failure_contract(url, &store).await?;
    album_work_contract(url, &store, &mut fixture).await?;
    album_result_contract(&store).await?;
    matching_preferences_contract(&store).await?;
    Ok(())
}

async fn matching_preferences_contract(store: &Store) -> Result<()> {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use musicdrawer::{
        application::Application, http::router, infrastructure::providers::Providers,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    async fn request(
        app: &Router,
        method: &str,
        path: &str,
        body: Value,
        status: StatusCode,
    ) -> Result<Value> {
        let reply = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let actual = reply.status();
        let result: Value =
            serde_json::from_slice(&to_bytes(reply.into_body(), 1024 * 1024).await?)?;
        assert_eq!(actual, status, "{result}");
        Ok(result)
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    std::fs::create_dir(root.join("Inbox"))?;
    std::fs::create_dir(root.join("Library"))?;
    let endpoint = "http://127.0.0.1:1";
    let app = router(
        Application::start(
            root.clone(),
            store.clone(),
            Providers::with_endpoints(endpoint, endpoint, endpoint)?,
        ),
        root.join("web"),
    );
    let tagging = request(&app, "POST", "/api/jobs", json!({"kind":"tag", "directory":"Inbox",
        "remember_sources":true, "tagging":{"catalogs":["musicbrainz"],"fields":["title"],"match_mode":"relaxed"}
    }), StatusCode::ACCEPTED).await?;
    let archive = request(&app, "POST", "/api/jobs", json!({"kind":"archive_albums", "directory":"Inbox",
        "archive_albums":{"destination":"Library", "directory_template":"{album_artist}/{album}"}
    }), StatusCode::ACCEPTED).await?;
    assert_eq!(tagging["tagging"]["match_mode"], "relaxed");
    assert_eq!(archive["archive_albums"]["match_mode"], "strict");
    assert_eq!(
        request(
            &app,
            "GET",
            "/api/tagging/preferences",
            Value::Null,
            StatusCode::OK
        )
        .await?,
        json!({"catalogs":["musicbrainz"], "match_mode":"relaxed"})
    );
    assert_eq!(
        request(
            &app,
            "GET",
            "/api/archive/preferences",
            Value::Null,
            StatusCode::OK
        )
        .await?,
        json!({"album_directory_template":null, "track_directory_template":null,
            "track_filename_template":null, "match_mode":"strict"})
    );
    let music = json!({
        "kind":"archive_music", "directory":"Inbox", "remember_sources":true,
        "remember_album_directory_template":true, "remember_album_filename_template":true,
        "remember_track_directory_template":true, "remember_track_filename_template":true,
        "archive_music":{
            "albums":{
                "destination":"Library", "custom_directory":true,
                "directory_template":"{album} ({date})", "fallback_directory":"{album}",
                "custom_filename":true, "filename_template":"{track} - {title}",
                "skip_missing_filename":true, "catalogs":["netease","musicbrainz"],
                "match_mode":"relaxed", "prefer_cache":false
            },
            "tracks":{
                "destination":"", "directory_template":"Singles/{artist}", "fallback_directory":"Singles",
                "filename_template":"Loose {title}", "include_album_tracks":true
            }
        }
    });
    let saved = request(
        &app,
        "POST",
        "/api/jobs",
        music.clone(),
        StatusCode::ACCEPTED,
    )
    .await?;
    let options = &saved["archive_music"];
    assert_eq!(saved.get("selected_count"), Some(&Value::Null));
    assert_eq!(options["tracks"]["include_album_tracks"], false);
    assert_eq!(options["albums"]["prefer_cache"], false);
    assert_eq!(
        request(
            &app,
            "GET",
            &format!("/api/jobs/{}", saved["id"].as_str().unwrap()),
            Value::Null,
            StatusCode::OK
        )
        .await?["archive_music"],
        *options
    );
    let remembered = json!({
        "album_directory_template":"{album} ({date})", "album_custom_directory":true,
        "album_fallback_directory":"{album}", "album_filename_template":"{track} - {title}",
        "album_custom_filename":true, "album_skip_missing_filename":true,
        "track_directory_template":"Singles/{artist}", "track_custom_directory":true,
        "track_fallback_directory":"Singles", "track_filename_template":"Loose {title}",
        "track_custom_filename":true, "track_skip_missing_filename":false, "match_mode":"relaxed"
    });
    let preferences = || {
        request(
            &app,
            "GET",
            "/api/archive/preferences",
            Value::Null,
            StatusCode::OK,
        )
    };
    assert_eq!(preferences().await?, remembered);
    for invalid in [
        json!({"kind":"archive_music","archive_music":{}}),
        json!({"kind":"archive_music","archive_music":{"tracks":{"destination":"Missing"}}}),
        json!({"kind":"archive_music","archive_music":{"albums":{"destination":"Library","additional_directory":"Missing"}}}),
        json!({"kind":"archive_music","archive_music":{"albums":{"destination":"../outside"}}}),
        json!({"kind":"archive_music","archive_music":{"albums":{"destination":"","catalogs":[]}}}),
        json!({"kind":"archive_music","archive_music":{"albums":{"destination":"","catalogs":["musicbrainz","musicbrainz"]}}}),
        json!({"kind":"archive_music","archive_music":{"tracks":{}},"remember_album_directory_template":false}),
        json!({"kind":"archive_music","archive_music":{"tracks":{}},"remember_track_filename_template":true}),
        json!({"kind":"archive_music","archive_music":{"albums":{"destination":null}},"remember_sources":true}),
        json!({"kind":"rename","archive_music":{"tracks":{}}}),
    ] {
        request(&app, "POST", "/api/jobs", invalid, StatusCode::BAD_REQUEST).await?;
    }
    let mut action = json!({"kind":"archive_music","archive_music":music["archive_music"]});
    action["archive_music"]["albums"]["match_mode"] = "strict".into();
    action["archive_music"]["albums"]["catalogs"] = json!(["musicbrainz"]);
    let source = request(
        &app,
        "POST",
        "/api/sources",
        json!({
            "directory":"Inbox","actions":[{"action":action,"on_discovery":true}]
        }),
        StatusCode::CREATED,
    )
    .await?;
    let automated = request(
        &app,
        "POST",
        &format!(
            "/api/sources/{}/run/archive_music",
            source["id"].as_str().unwrap()
        ),
        Value::Null,
        StatusCode::ACCEPTED,
    )
    .await?;
    assert_eq!(
        automated["archive_music"],
        source["config"]["actions"][0]["action"]["archive_music"]
    );
    assert_eq!(
        automated["archive_music"]["tracks"]["include_album_tracks"],
        false
    );
    assert_eq!(preferences().await?, remembered);
    assert_eq!(
        store.remembered_tagging_catalogs().await?,
        Some(vec![Catalog::Netease, Catalog::Musicbrainz])
    );
    let offline = request(
        &app,
        "POST",
        "/api/jobs",
        json!({
            "kind":"archive_music","directory":"Inbox",
            "archive_music":{"albums":{"destination":null,"filename_template":"{title}",
                "additional_directory":"DoesNotExist","catalogs":[],"merge_albums":true}},
            "remember_album_filename_template":false
        }),
        StatusCode::ACCEPTED,
    )
    .await?;
    let rule = &offline["archive_music"]["albums"];
    assert_eq!(rule["lookup_release_date"], false);
    assert_eq!(rule["merge_albums"], false);
    assert!(rule["additional_directory"].is_null());
    let mut expected = remembered;
    for key in [
        "album_filename_template",
        "album_custom_filename",
        "album_skip_missing_filename",
    ] {
        expected.as_object_mut().unwrap().remove(key);
    }
    assert_eq!(preferences().await?, expected);
    let root_key = store
        .root_key(saved["id"].as_str().unwrap())
        .await?
        .unwrap();
    let mut selected = Vec::new();
    for path in ["Inbox/one.wav", "Inbox/two.wav"] {
        selected.push(published_id(
            store
                .observe_file(
                    &root_key,
                    &read_observation(path, None, path, "initial", Media::default()),
                )
                .await?,
        ));
    }
    let mut explicit = music;
    explicit["selection"] = json!({"mode":"files", "ids":selected});
    let accepted = request(&app, "POST", "/api/jobs", explicit, StatusCode::ACCEPTED).await?;
    assert_eq!(accepted["selected_count"], 2);
    let id = accepted["id"].as_str().unwrap();
    let detail = request(
        &app,
        "GET",
        &format!("/api/jobs/{id}"),
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(detail["selected_count"], 2);
    assert!(detail.get("selection").is_none());
    let history = request(&app, "GET", "/api/jobs", Value::Null, StatusCode::OK).await?;
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == id && job["selected_count"] == 2)
    );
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
                "group_albums",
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
            .finish_album_work(root, "group_albums", first_source, first_target, "other")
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
            .finish_album_work(root, "group_albums", first_source, first_target, "pending")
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
    let (receipt_target, replacement) = store
        .file_transition(root, source, &identity)
        .await?
        .unwrap();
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
        kind: JobKind::ArchiveAlbums,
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
        let revision = store.job_revision(id).await?;
        store
            .add_job_attachments(id, path, std::slice::from_ref(&attachment), false)
            .await?;
        assert_eq!(store.job_revision(id).await?, revision);
        store.put_file_item(id, Some(&file_id), &result).await?;
        assert_eq!(store.job_revision(id).await?, revision);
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
        store.create(job).await?;
        store.set_status(&job.id, JobStatus::Running, None).await?;
    }
    let cause = FileError {
        stage: FileErrorStage::Discover,
        message: "The input directory cannot be opened".into(),
    };
    assert!(store.request_cancel(&cancelled.id).await?);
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
async fn sqlite_album_directory_upgrade_and_confirmation() -> Result<()> {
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
async fn sqlite_source_cache_upgrade_and_contract() -> Result<()> {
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
async fn sqlite_album_work_upgrade_and_recovery() -> Result<()> {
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
        store.create(&job("job", 1)).await?;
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
