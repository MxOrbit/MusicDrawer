//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::storage::Store,
};
use sqlx::{AnyConnection, Connection};
use tokio::{sync::Barrier, task::JoinSet};

fn job(id: &str, created_at: i64) -> Job {
    Job {
        id: id.into(),
        created_at,
        kind: JobKind::Rename,
        directory: "live/现场".into(),
        options: RenameOptions::default(),
        tagging: TaggingOptions::default(),
        selection: None,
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

async fn migration_contract(url: &str, fixture: &mut AnyConnection, pg: bool) -> Result<Store> {
    // A collision in v2 must roll back all of v1 and migration history too.
    sqlx::raw_sql("CREATE TABLE file_intents (obstruction TEXT)")
        .execute(&mut *fixture)
        .await?;
    let err = Store::connect(url).await.err().context("v2 should fail")?;
    assert!(
        format!("{err:#}").contains("applying migration 2"),
        "{err:#}"
    );
    sqlx::raw_sql(
        "CREATE TABLE musicdrawer_migrations (probe TEXT);
         CREATE TABLE jobs (probe TEXT);
         DROP TABLE jobs;
         DROP TABLE musicdrawer_migrations;
         DROP TABLE file_intents",
    )
    .execute(&mut *fixture)
    .await?;
    let store = competing_starters(url).await?;
    assert!(store.list().await?.is_empty());
    drop(store);

    let (v1, v2, obstruct_v3, unblock_v3) = if pg {
        (
            include_str!("../migrations/postgres/0001_jobs.sql"),
            include_str!("../migrations/postgres/0002_file_intents.sql"),
            "ALTER TABLE jobs ADD COLUMN selection TEXT",
            "ALTER TABLE jobs DROP COLUMN selection",
        )
    } else {
        (
            include_str!("../migrations/sqlite/0001_jobs.sql"),
            include_str!("../migrations/sqlite/0002_file_intents.sql"),
            "DROP INDEX jobs_pending; CREATE INDEX jobs_pending ON job_items (path)",
            "DROP INDEX jobs_pending;
             CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running')",
        )
    };

    // Install the original scripts and checksums to build a genuine v2 database.
    let mut tx = fixture.begin().await?;
    sqlx::raw_sql(
        "DROP TABLE file_intents;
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
        sqlx::raw_sql(script).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO musicdrawer_migrations (version, checksum) VALUES ($1, $2)")
            .bind(version)
            .bind(blake3::hash(script.as_bytes()).to_hex().to_string())
            .execute(&mut *tx)
            .await?;
    }

    let mut legacy = job("legacy", -1);
    legacy.status = JobStatus::Running;
    legacy.reason = Some("resuming".into());
    let legacy_item = item("legacy.flac");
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

    // Fail late enough to roll back a change to the jobs kind constraint.
    sqlx::raw_sql(obstruct_v3).execute(&mut *fixture).await?;
    let err = Store::connect(url).await.err().context("v3 should fail")?;
    assert!(
        format!("{err:#}").contains("applying migration 3"),
        "{err:#}"
    );
    let mut tx = fixture.begin().await?;
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM musicdrawer_migrations")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(version, 2);
    assert!(
        sqlx::raw_sql("UPDATE jobs SET kind = 'tag' WHERE id = 'legacy'")
            .execute(&mut *fixture)
            .await
            .is_err()
    );
    sqlx::raw_sql(unblock_v3).execute(&mut *fixture).await?;

    let store = competing_starters(url).await?;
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

async fn tag_contract(url: &str, store: &Store, fixture: &mut AnyConnection) -> Result<()> {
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

    sqlx::raw_sql("DELETE FROM jobs WHERE kind = 'tag'")
        .execute(&mut *fixture)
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

async fn item_contract(url: &str, store: &Store, fixture: &mut AnyConnection) -> Result<()> {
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
    sqlx::raw_sql(
        "CREATE TABLE hold_intent (job_id TEXT, path TEXT,
             FOREIGN KEY (job_id, path) REFERENCES file_intents (job_id, path));
         INSERT INTO hold_intent SELECT job_id, path FROM file_intents",
    )
    .execute(&mut *fixture)
    .await?;
    assert!(reopened.complete_intent(id, &moved).await.is_err());
    assert_eq!(reopened.items(id, 0, 1, None).await?, vec![first]);
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);
    assert_eq!(reopened.get(id).await?.unwrap().updated, 0);
    sqlx::raw_sql("DROP TABLE hold_intent")
        .execute(&mut *fixture)
        .await?;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_contract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let pg_url = env::var("MUSICDRAWER_TEST_POSTGRES_URL").ok();
    let sqlite_url = format!("sqlite://{}?mode=rwc", tmp.path().join("jobs.db").display());
    let url = pg_url.as_deref().unwrap_or(&sqlite_url);
    sqlx::any::install_default_drivers();
    let mut fixture = AnyConnection::connect(url).await?;
    let store = migration_contract(url, &mut fixture, pg_url.is_some()).await?;
    if pg_url.is_none() {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut fixture)
            .await?;
        assert_eq!(mode, "wal");
    }
    tag_contract(url, &store, &mut fixture).await?;
    item_contract(url, &store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    sqlx::raw_sql("UPDATE musicdrawer_migrations SET checksum = 'tampered' WHERE version = 1")
        .execute(&mut fixture)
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
