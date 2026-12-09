//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        organization::ArchiveOptions,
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
