//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        organization::ArchiveOptions,
        sources::{DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, Trigger},
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::storage::Store,
};
use sqlx::{
    Connection, Database, Encode, Executor, IntoArguments, PgConnection, SqliteConnection,
    Transaction, Type, postgres::PgConnectOptions,
};
use tokio::{sync::Barrier, task::JoinSet};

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
        archive: None,
        origin: None,
        status: JobStatus::Queued,
        reason: None,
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
        media: Some(Media {
            album: Some("现场'录音".into()),
            has_cover: true,
            ..Default::default()
        }),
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

async fn install_migration<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    version: i64,
    script: &'static str,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
{
    sqlx::raw_sql(script).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO musicdrawer_migrations (version, checksum) VALUES ($1, $2)")
        .bind(version)
        .bind(blake3::hash(script.as_bytes()).to_hex().to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn assert_migration_rollback(
    url: &str,
    fixture: &mut Fixture,
    version: i64,
    rejected_kind: &str,
) -> Result<()> {
    let err = Store::connect(url)
        .await
        .err()
        .context("obstructed migration should fail")?;
    assert!(
        format!("{err:#}").contains(&format!("applying migration {version}")),
        "{err:#}"
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM musicdrawer_migrations")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(applied, version - 1);
        assert!(
            sqlx::query("UPDATE jobs SET kind = $1 WHERE id = 'legacy'")
                .bind(rejected_kind)
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
    });
    Ok(())
}

async fn migration_contract(url: &str, fixture: &mut Fixture, pg: bool) -> Result<Store> {
    // A collision in v2 must roll back all of v1 and migration history too.
    fixture
        .execute("CREATE TABLE file_intents (obstruction TEXT)")
        .await?;
    let err = Store::connect(url).await.err().context("v2 should fail")?;
    assert!(
        format!("{err:#}").contains("applying migration 2"),
        "{err:#}"
    );
    fixture
        .execute(
            "CREATE TABLE musicdrawer_migrations (probe TEXT);
         CREATE TABLE jobs (probe TEXT);
         DROP TABLE jobs;
         DROP TABLE musicdrawer_migrations;
         DROP TABLE file_intents",
        )
        .await?;
    let store = competing_starters(url).await?;
    assert!(store.list().await?.is_empty());
    drop(store);

    let obstruction = "DROP INDEX jobs_pending; CREATE INDEX jobs_pending ON job_items (path)";
    let unblock = "DROP INDEX jobs_pending;
                   CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running')";
    let (v1, v2, v3, obstruct_v3, unblock_v3, obstruct_v4, unblock_v4) = if pg {
        (
            include_str!("../migrations/postgres/0001_jobs.sql"),
            include_str!("../migrations/postgres/0002_file_intents.sql"),
            include_str!("../migrations/postgres/0003_tag_jobs.sql"),
            "ALTER TABLE jobs ADD COLUMN selection TEXT",
            "ALTER TABLE jobs DROP COLUMN selection",
            "ALTER TABLE jobs ADD COLUMN archive TEXT",
            "ALTER TABLE jobs DROP COLUMN archive",
        )
    } else {
        (
            include_str!("../migrations/sqlite/0001_jobs.sql"),
            include_str!("../migrations/sqlite/0002_file_intents.sql"),
            include_str!("../migrations/sqlite/0003_tag_jobs.sql"),
            obstruction,
            unblock,
            obstruction,
            unblock,
        )
    };

    // Install the original scripts and checksums to build a genuine v2 database.
    let mut legacy = job("legacy", -1);
    legacy.status = JobStatus::Running;
    legacy.reason = Some("resuming".into());
    let legacy_item = item("legacy.flac");
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "DROP TABLE file_intents;
             DROP TABLE source_claims;
             DROP TABLE source_seen;
             DROP TABLE own_outputs;
             DROP TABLE sources;
             DROP TABLE job_items;
             DROP TABLE jobs;
             DELETE FROM musicdrawer_migrations",
        )
        .execute(&mut *tx)
        .await?;
        if pg {
            sqlx::raw_sql("DROP FUNCTION update_job_counts()")
                .execute(&mut *tx)
                .await?;
        }
        for (version, script) in [(1_i64, v1), (2, v2)] {
            install_migration(&mut tx, version, script).await?;
        }

        sqlx::query(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, reason, root_key)
             VALUES ($1, 'rename', $2, $3, $4, 'running', $5, 'legacy-root')",
        )
        .bind(&legacy.id)
        .bind(&legacy.directory)
        .bind(serde_json::to_string(&legacy.options)?)
        .bind(legacy.created_at)
        .bind(legacy.reason.as_deref())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO job_items (job_id, path, actual_path, status, reason, missing, media)
             VALUES ($1, $2, $3, 'skipped', $4, $5, $6)",
        )
        .bind(&legacy.id)
        .bind(&legacy_item.path)
        .bind(&legacy_item.actual_path)
        .bind(legacy_item.reason.as_deref())
        .bind(serde_json::to_string(&legacy_item.missing)?)
        .bind(serde_json::to_string(legacy_item.media.as_ref().unwrap())?)
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(
            "INSERT INTO file_intents (job_id, path, payload) VALUES ('legacy', 'legacy.flac', 'active')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });

    // Fail late enough to roll back a change to the jobs kind constraint.
    fixture.execute(obstruct_v3).await?;
    assert_migration_rollback(url, fixture, 3, "tag").await?;
    fixture.execute(unblock_v3).await?;

    // Build a populated v3 fixture with both pre-v3 data and tag job inputs.
    let mut tagged = job("legacy-tag", -2);
    tagged.kind = JobKind::Tag;
    tagged.status = JobStatus::Completed;
    tagged.tagging = TaggingOptions {
        match_mode: MatchMode::Relaxed,
        overwrite: true,
    };
    tagged.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into()],
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = OFF").await?;
    }
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 3, v3).await?;
        sqlx::query(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, tagging, selection)
             VALUES ($1, 'tag', $2, $3, $4, 'completed', $5, $6)",
        )
        .bind(&tagged.id)
        .bind(&tagged.directory)
        .bind(serde_json::to_string(&tagged.options)?)
        .bind(tagged.created_at)
        .bind(serde_json::to_string(&tagged.tagging)?)
        .bind(serde_json::to_string(&tagged.selection)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = ON").await?;
    }

    fixture.execute(obstruct_v4).await?;
    assert_migration_rollback(url, fixture, 4, "archive_tracks").await?;
    fixture.execute(unblock_v4).await?;

    let v4 = if pg {
        include_str!("../migrations/postgres/0004_archive_tracks.sql")
    } else {
        include_str!("../migrations/sqlite/0004_archive_tracks.sql")
    };
    if !pg {
        fixture.execute("PRAGMA foreign_keys = OFF").await?;
    }
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 4, v4).await?;
        tx.commit().await?;
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = ON").await?;
    }
    fixture
        .execute("CREATE TABLE own_outputs (obstruction TEXT)")
        .await?;
    let err = Store::connect(url).await.err().context("v5 should fail")?;
    assert!(
        format!("{err:#}").contains("applying migration 5"),
        "{err:#}"
    );
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM musicdrawer_migrations")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(applied, 4);
        sqlx::raw_sql(
            "ALTER TABLE jobs ADD COLUMN origin TEXT;
             CREATE TABLE sources (probe TEXT);
             CREATE TABLE source_seen (probe TEXT);
             CREATE TABLE source_claims (probe TEXT)",
        )
        .execute(&mut *tx)
        .await?;
        tx.rollback().await?;
    });
    fixture.execute("DROP TABLE own_outputs").await?;

    let store = competing_starters(url).await?;
    assert_eq!(store.get(&tagged.id).await?, Some(tagged));
    assert_eq!(
        store.root_key("legacy").await?.as_deref(),
        Some("legacy-root")
    );
    legacy.skipped = 1;
    legacy.missing_tags = 1;
    assert_eq!(store.get("legacy").await?, Some(legacy));
    assert_eq!(
        store.items("legacy", 0, 1, Some("missing_tags")).await?,
        vec![legacy_item.clone()]
    );
    assert_eq!(
        store.next_intent("legacy", None).await?,
        Some((legacy_item.path.clone(), "active".into()))
    );

    let mut recovered = legacy_item;
    recovered.status = ItemStatus::Updated;
    recovered.reason = None;
    recovered.missing.clear();
    store.complete_intent("legacy", &recovered).await?;
    assert_eq!(store.next_intent("legacy", None).await?, None);
    let after_recovery = store.get("legacy").await?.unwrap();
    assert_eq!(
        (
            after_recovery.updated,
            after_recovery.skipped,
            after_recovery.missing_tags
        ),
        (1, 0, 0)
    );
    store
        .set_status("legacy", JobStatus::Completed, None)
        .await?;
    Ok(store)
}

async fn tag_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let id = "tag-paths";
    let mut by_path = job(id, 50);
    by_path.kind = JobKind::Tag;
    by_path.tagging = TaggingOptions {
        match_mode: MatchMode::Relaxed,
        overwrite: true,
    };
    by_path.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&by_path, "tag-root").await?;
    let mut by_missing = job("tag-missing", 49);
    by_missing.kind = JobKind::Tag;
    by_missing.selection = Some(TagSelection::MissingTags {
        job_id: "legacy".into(),
    });
    store.create(&by_missing).await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(by_path.clone()));
    assert_eq!(
        reopened.pending().await?,
        vec![by_missing.clone(), by_path.clone()]
    );
    by_path.selection = None;
    by_missing.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(by_path.clone()));
    assert_eq!(reopened.snapshot("absent").await?, None);
    let recent = reopened.list().await?;
    assert_eq!(recent[..2], [by_path, by_missing]);

    assert_eq!(reopened.root_key(id).await?.as_deref(), Some("tag-root"));
    store.put_item(id, &item("early.flac")).await?;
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

async fn archive_contract(url: &str, store: &Store) -> Result<()> {
    let mut archive = job("archive'一", 75);
    archive.kind = JobKind::ArchiveTracks;
    archive.archive = Some(ArchiveOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{album_artist}/{album}".into(),
        filename_template: Some("{track} - {title}".into()),
        include_album_tracks: true,
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&archive, "archive-root").await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending().await?, vec![archive.clone()]);
    assert_eq!(
        reopened.root_key(&archive.id).await?.as_deref(),
        Some("archive-root")
    );
    archive.selection = None;
    assert_eq!(reopened.snapshot(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&archive));
    reopened
        .set_status(&archive.id, JobStatus::Completed, None)
        .await?;
    Ok(())
}

async fn item_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let j = job("job'一", 100);
    let id = &j.id;
    store.create_scoped(&j, "device:inode:现场").await?;
    assert!(store.create_scoped(&j, "replacement").await.is_err());
    assert_eq!(
        store.root_key(id).await?.as_deref(),
        Some("device:inode:现场")
    );
    assert_eq!(store.get(id).await?, Some(j.clone()));
    assert_eq!(store.get("absent").await?, None);
    assert!(
        store
            .set_status("absent", JobStatus::Failed, None)
            .await
            .is_err()
    );
    assert_eq!(store.pending().await?.as_slice(), std::slice::from_ref(&j));
    // The source query uses $2 and $3 before $1.
    store
        .set_status(id, JobStatus::Running, Some("resuming"))
        .await?;
    let running = store.pending().await?;
    assert_eq!(running[0].status, JobStatus::Running);
    assert_eq!(running[0].reason.as_deref(), Some("resuming"));

    let first = item("a'一.flac");
    let mut next = item("c.flac");
    let after = item("é.flac");
    for result in [&after, &next, &first] {
        store.put_item(id, result).await?;
    }
    assert_eq!(store.items(id, 0, 0, None).await?, vec![]);
    assert_eq!(
        store.items(id, 1, 1, Some("missing_tags")).await?,
        vec![next.clone()]
    );
    assert_eq!(store.items(id, 0, 2, Some("other")).await?, vec![]);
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
    assert!(reopened.complete_intent(id, &moved).await.is_err());
    assert_eq!(reopened.items(id, 0, 1, None).await?, vec![first]);
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);
    assert_eq!(reopened.get(id).await?.unwrap().updated, 0);
    fixture.execute("DROP TABLE hold_intent").await?;
    for _ in 0..2 {
        reopened.complete_intent(id, &moved).await?;
    }
    assert_eq!(store.next_intent(id, None).await?, None);
    assert!(store.has_item(id, &moved.path).await?);
    assert!(store.has_item(id, &moved.actual_path).await?);
    assert!(!store.has_item("legacy", &moved.actual_path).await?);
    assert_eq!(
        store.items(id, 1, 2, None).await?,
        vec![next, after.clone()]
    );
    assert_eq!(
        store.items(id, 0, 10, Some("missing_tags")).await?,
        vec![after]
    );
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
    assert!(store.pending().await?.is_empty());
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
                assert!(store.has_item("parallel", &output.path).await?);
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
        let recent = job(&format!("recent-{n:03}"), 201 + n / 2);
        store.create(&recent).await?;
    }
    let list = store.list().await?;
    assert_eq!(list.len(), 100);
    assert_eq!(list[0].id, "recent-100");
    assert_eq!(list[99].id, "recent-001");
    let pending = store.pending().await?;
    assert_eq!(pending.len(), 102);
    assert_eq!(pending[0].id, shared.id);
    assert_eq!(pending[101].id, list[0].id);
    Ok(())
}

fn source(id: &str, root_key: &str, directory: &str) -> Source {
    Source {
        id: id.into(),
        config: SourceConfig {
            directory: directory.into(),
            watch: true,
            schedule: Some(DailySchedule {
                time: "07:30".into(),
                timezone: "Asia/Shanghai".into(),
                enabled: true,
            }),
            action: SourceAction::Rename {
                options: RenameOptions::default(),
            },
        },
        root_key: root_key.into(),
        revision: 1,
    }
}

fn source_job(id: &str, source: &Source, trigger: Trigger) -> Job {
    let mut queued = job(id, 500);
    queued.directory = source.config.directory.clone();
    queued.origin = Some(JobOrigin {
        source_id: source.id.clone(),
        trigger,
    });
    queued
}

fn candidate(path: &str, version: &str) -> (String, String) {
    (path.into(), version.into())
}

async fn source_queue_contract(url: &str, store: &Store) -> Result<()> {
    let mut original = source("original", "library", "incoming/现场");
    let independent = source("independent", "library", "incoming/现场");
    store.create_source(&original).await?;
    store.create_source(&independent).await?;
    assert_eq!(
        store.sources().await?,
        [independent.clone(), original.clone()]
    );

    let id = "first-watch";
    let same_path = "incoming/现场/a.flac";
    let inputs = [candidate(same_path, "old"), candidate(same_path, "v1")];
    let queued = source_job(id, &original, Trigger::Watch);
    let saved = store
        .enqueue_source(&original, &queued, &inputs, false)
        .await?
        .unwrap();
    assert_eq!(
        saved.selection,
        Some(TagSelection::Paths {
            paths: vec![same_path.into()]
        })
    );
    assert_eq!(store.root_key(id).await?.as_deref(), Some("library"));

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(saved.clone()));
    assert_eq!(reopened.snapshot(id).await?.unwrap().origin, saved.origin);
    assert_eq!(
        reopened
            .list()
            .await?
            .into_iter()
            .find(|job| job.id == id)
            .unwrap()
            .origin,
        saved.origin
    );
    assert_eq!(
        reopened.source_version(id, same_path).await?.as_deref(),
        Some("v1")
    );

    let stale = original.clone();
    original.config.watch = false;
    original.config.schedule = None;
    original.config.action = SourceAction::Scan;
    assert!(store.update_source(&original).await?);
    assert!(!store.update_source(&stale).await?);
    original.revision += 1;
    assert_eq!(reopened.source(&original.id).await?, Some(original.clone()));

    let post_edit = source_job("after-edit", &original, Trigger::Watch);
    assert!(
        store
            .enqueue_source(&original, &post_edit, &inputs, false)
            .await?
            .is_none()
    );
    let v2 = [candidate(same_path, "v2")];
    assert!(
        store
            .enqueue_source(&stale, &post_edit, &v2, true)
            .await?
            .is_none()
    );
    assert!(!store.start_source_scan(&stale, &post_edit).await?);
    let mut wrong_root = original.clone();
    wrong_root.root_key = "other".into();
    assert!(
        store
            .enqueue_source(&wrong_root, &post_edit, &v2, true)
            .await?
            .is_none()
    );
    assert!(!store.start_source_scan(&wrong_root, &post_edit).await?);

    // A duplicate job ID fails after updating seen. Retrying with a fresh ID still claims v2.
    assert!(
        store
            .enqueue_source(&original, &queued, &v2, false)
            .await
            .is_err()
    );
    assert!(
        store
            .enqueue_source(&original, &post_edit, &v2, false)
            .await?
            .is_some()
    );
    assert_eq!(
        store.source_version(id, same_path).await?.as_deref(),
        Some("v1")
    );
    assert_eq!(
        store
            .source_version(&post_edit.id, same_path)
            .await?
            .as_deref(),
        Some("v2")
    );

    let alternate = source_job("independent-watch", &independent, Trigger::Watch);
    assert!(
        store
            .enqueue_source(&independent, &alternate, &v2, false)
            .await?
            .is_some()
    );
    let empty = source_job("empty-watch", &original, Trigger::Watch);
    assert_eq!(
        store
            .enqueue_source(&original, &empty, &v2, true)
            .await?
            .unwrap()
            .selection,
        Some(TagSelection::Paths { paths: vec![] })
    );
    Ok(())
}

async fn source_scan_contract(url: &str, store: &Store) -> Result<()> {
    let mut source = source("paged", "library", "");
    store.create_source(&source).await?;
    let scan = source_job("paged-scan", &source, Trigger::Schedule);
    assert!(store.start_source_scan(&source, &scan).await?);
    assert_eq!(store.get(&scan.id).await?, Some(scan.clone()));

    let watch = source_job("paged-watch", &source, Trigger::Watch);
    let contested = [candidate("contested.flac", "v1")];
    let (watch_claim, scan_claim) = tokio::join!(
        store.enqueue_source(&source, &watch, &contested, false),
        store.claim_source_page(&scan, "library", &contested)
    );
    assert_eq!(watch_claim?.is_some(), scan_claim?.is_empty());
    // The job retains its submitted options after an edit, and can still claim pages.
    source.config.action = SourceAction::Scan;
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
    assert!(reopened.has_source_item(&scan.id, "a.flac").await?);
    assert!(reopened.has_item(&scan.id, "z.flac").await?);
    assert!(!reopened.has_source_item(&scan.id, "z.flac").await?);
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
    store.create_source(&source).await?;
    let reset = source_job("recreated-source", &source, Trigger::Watch);
    assert!(
        reopened
            .enqueue_source(&source, &reset, &page, false)
            .await?
            .is_some()
    );
    Ok(())
}

async fn own_output_contract(url: &str, store: &Store) -> Result<()> {
    let target = source("target", "output-root", "target/现场%_");
    let other_root = source("different-root", "other-output-root", "");
    store.create_source(&target).await?;
    store.create_source(&other_root).await?;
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
    let notification = source_job("output-notification", &target, Trigger::Watch);
    assert!(
        reopened
            .enqueue_source(
                &target,
                &notification,
                &[candidate(output, "recorded")],
                false
            )
            .await?
            .is_none()
    );
    assert!(
        reopened
            .enqueue_source(
                &target,
                &notification,
                &[candidate(output, "external-edit")],
                false
            )
            .await?
            .is_some()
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
    let scan = source_job("output-scan", &other_root, Trigger::Manual);
    assert!(store.start_source_scan(&other_root, &scan).await?);
    assert!(
        store
            .claim_source_page(
                &scan,
                &other_root.root_key,
                &[candidate(root_level, "root")]
            )
            .await?
            .is_empty()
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
    let store = migration_contract(url, &mut fixture, pg_url.is_some()).await?;
    if let Fixture::Sqlite(conn) = &mut fixture {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(conn)
            .await?;
        assert_eq!(mode, "wal");
    }
    tag_contract(url, &store, &mut fixture).await?;
    archive_contract(url, &store).await?;
    item_contract(url, &store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    source_queue_contract(url, &store).await?;
    source_scan_contract(url, &store).await?;
    own_output_contract(url, &store).await?;
    fixture
        .execute("UPDATE musicdrawer_migrations SET checksum = 'tampered' WHERE version = 1")
        .await?;
    let err = Store::connect(url)
        .await
        .err()
        .context("changed checksum should fail")?;
    assert!(
        format!("{err:#}").contains("migration history mismatch"),
        "{err:#}"
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_default_creation_and_memory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!("sqlite://{}", tmp.path().join("new.db").display());
    for url in [url.as_str(), "sqlite::memory:"] {
        let store = Store::connect(url).await?;
        store.create(&job("job", 1)).await?;
        assert_eq!(store.get("job").await?.unwrap().id, "job");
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
