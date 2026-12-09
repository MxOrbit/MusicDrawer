//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions},
        media::Media,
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

async fn migration_contract(url: &str, fixture: &mut AnyConnection) -> Result<Store> {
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

    // Rebuild the pre-upgrade shape, preserving a real job and item from v1.
    let legacy = job("legacy", -1);
    store.create(&legacy).await?;
    store.put_item(&legacy.id, &item("legacy.flac")).await?;
    drop(store);
    sqlx::raw_sql(
        "DROP TABLE file_intents;
         ALTER TABLE jobs DROP COLUMN root_key;
         DELETE FROM musicdrawer_migrations WHERE version = 2",
    )
    .execute(&mut *fixture)
    .await?;
    let store = competing_starters(url).await?;
    assert_eq!(store.root_key("legacy").await?, None);
    let upgraded = store.get("legacy").await?.unwrap();
    assert_eq!((upgraded.skipped, upgraded.missing_tags), (1, 1));
    assert_eq!(
        store.items("legacy", 0, 1, None).await?,
        vec![item("legacy.flac")]
    );
    store
        .set_status("legacy", JobStatus::Completed, None)
        .await?;
    Ok(store)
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
    let expected_intents = vec![(first.path.clone(), "new'payload".into())];
    assert_eq!(reopened.intents(id).await?, expected_intents);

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
    assert_eq!(reopened.intents(id).await?, expected_intents);
    assert_eq!(reopened.get(id).await?.unwrap().updated, 0);
    sqlx::raw_sql("DROP TABLE hold_intent")
        .execute(&mut *fixture)
        .await?;
    for _ in 0..2 {
        reopened.complete_intent(id, &moved).await?;
    }
    assert!(store.intents(id).await?.is_empty());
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
    let store = migration_contract(url, &mut fixture).await?;
    if pg_url.is_none() {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut fixture)
            .await?;
        assert_eq!(mode, "wal");
    }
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
