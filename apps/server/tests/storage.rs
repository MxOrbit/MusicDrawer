//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicateState,
        },
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        organization::{ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions},
        sources::{DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, Trigger},
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::storage::{ManagedLink, Store},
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
        group_albums: None,
        archive_albums: None,
        duplicates: None,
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
        links: Vec::new(),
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
            "DROP TABLE refinement_inputs;
             DROP TABLE duplicate_groups;
             DROP TABLE archive_album_inputs;
             DROP TABLE archive_album_groups;
             DROP TABLE file_intents;
             DROP TABLE managed_links;
             DROP TABLE album_directories;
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
        catalog: None,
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

    let v5 = if pg {
        include_str!("../migrations/postgres/0005_sources.sql")
    } else {
        include_str!("../migrations/sqlite/0005_sources.sql")
    };
    legacy.origin = Some(JobOrigin {
        source_id: "legacy-source".into(),
        trigger: Trigger::Watch,
    });
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 5, v5).await?;
        sqlx::query("UPDATE jobs SET origin = $1 WHERE id = $2")
            .bind(
                legacy
                    .origin
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
            )
            .bind(&legacy.id)
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(
            "INSERT INTO source_claims (job_id, path, version) VALUES ('legacy', 'claimed.flac', 'v1')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });
    fixture
        .execute("CREATE TABLE album_directories (obstruction TEXT)")
        .await?;
    assert_migration_rollback(url, fixture, 6, "group_albums").await?;
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE jobs ADD COLUMN group_albums TEXT;
             ALTER TABLE job_items ADD COLUMN links TEXT;
             CREATE TABLE managed_links (probe TEXT);
             CREATE INDEX managed_links_target ON managed_links (probe)",
        )
        .execute(&mut *tx)
        .await?;
        tx.rollback().await?;
    });
    fixture.execute("DROP TABLE album_directories").await?;

    let v6 = if pg {
        include_str!("../migrations/postgres/0006_group_albums.sql")
    } else {
        include_str!("../migrations/sqlite/0006_group_albums.sql")
    };
    let mut grouped = job("legacy-group", -3);
    grouped.kind = JobKind::GroupAlbums;
    grouped.status = JobStatus::Completed;
    grouped.group_albums = Some(GroupAlbumsOptions {
        destination: "Albums".into(),
        link_other_releases: true,
        additional_directory: Some("Compilations".into()),
    });
    let legacy_source = source("legacy-source", "legacy-root", "Inbox");
    let mut grouped_item = item("Albums/Live/a.flac");
    grouped_item.status = ItemStatus::Updated;
    grouped_item.reason = None;
    grouped_item.missing.clear();
    grouped_item.links = vec!["Compilations/a.flac".into()];
    grouped.updated = 1;
    if !pg {
        fixture.execute("PRAGMA foreign_keys = OFF").await?;
    }
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 6, v6).await?;
        sqlx::query(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, group_albums)
             VALUES ($1, 'group_albums', $2, $3, $4, 'completed', $5)",
        )
        .bind(&grouped.id)
        .bind(&grouped.directory)
        .bind(serde_json::to_string(&grouped.options)?)
        .bind(grouped.created_at)
        .bind(serde_json::to_string(&grouped.group_albums)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO job_items (job_id, path, actual_path, status, missing, media, links)
             VALUES ($1, $2, $2, 'updated', '[]', $3, $4)",
        )
        .bind(&grouped.id)
        .bind(&grouped_item.path)
        .bind(serde_json::to_string(grouped_item.media.as_ref().unwrap())?)
        .bind(serde_json::to_string(&grouped_item.links)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO sources (id, config, root_key, directory, revision)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&legacy_source.id)
        .bind(serde_json::to_string(&legacy_source.config)?)
        .bind(&legacy_source.root_key)
        .bind(&legacy_source.config.directory)
        .bind(legacy_source.revision)
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(
            "INSERT INTO managed_links VALUES
                ('legacy-root', 'Compilations/a.flac', 'Albums/Live/a.flac', 'legacy receipt');
             INSERT INTO album_directories VALUES
                ('legacy-root', 'Albums', 'release-live', 'Albums/Live', 'albums/live')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = ON").await?;
    }
    fixture
        .execute("CREATE TABLE archive_album_inputs (obstruction TEXT)")
        .await?;
    assert_migration_rollback(url, fixture, 7, "archive_albums").await?;
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE jobs ADD COLUMN archive_albums TEXT;
             ALTER TABLE jobs ADD COLUMN archive_inputs_sealed BIGINT;
             CREATE TABLE archive_album_groups (probe TEXT);
             CREATE INDEX archive_album_repairs ON archive_album_groups (probe)",
        )
        .execute(&mut *tx)
        .await?;
        tx.rollback().await?;
    });
    fixture.execute("DROP TABLE archive_album_inputs").await?;

    let v7 = if pg {
        include_str!("../migrations/postgres/0007_archive_albums.sql")
    } else {
        include_str!("../migrations/sqlite/0007_archive_albums.sql")
    };
    if !pg {
        fixture.execute("PRAGMA foreign_keys = OFF").await?;
    }
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 7, v7).await?;
        sqlx::raw_sql(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, root_key,
                archive_albums, archive_inputs_sealed)
             SELECT 'legacy-archive', 'archive_albums', 'Inbox', options, -4, 'running', root_key,
                '{\"destination\":\"Library\",\"directory_template\":\"{album}\"}', 1
             FROM jobs WHERE id = 'legacy';
             INSERT INTO archive_album_groups VALUES ('legacy-archive', 'Inbox/Record', 'planned');
             INSERT INTO archive_album_inputs VALUES
                ('legacy-archive', 'Inbox/Record', 'Inbox/Record/song.flac');",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = ON").await?;
    }
    fixture
        .execute("CREATE INDEX duplicate_groups_actions ON job_items (job_id)")
        .await?;
    assert_migration_rollback(url, fixture, 8, "find_duplicates").await?;
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE jobs ADD COLUMN duplicates TEXT;
             CREATE TABLE duplicate_groups (probe TEXT)",
        )
        .execute(&mut *tx)
        .await?;
        tx.rollback().await?;
    });
    fixture
        .execute("DROP INDEX duplicate_groups_actions")
        .await?;

    let v8 = if pg {
        include_str!("../migrations/postgres/0008_find_duplicates.sql")
    } else {
        include_str!("../migrations/sqlite/0008_find_duplicates.sql")
    };
    let (legacy_group, legacy_evidence) =
        duplicate_group("legacy-group", &[DuplicateEvidence::IdenticalFile]);
    if !pg {
        fixture.execute("PRAGMA foreign_keys = OFF").await?;
    }
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        install_migration(&mut tx, 8, v8).await?;
        sqlx::raw_sql(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status, root_key, duplicates)
             SELECT 'legacy-duplicates', 'find_duplicates', 'Inbox', options, -5, 'completed', root_key,
                '{\"include_weak\":true}' FROM jobs WHERE id = 'legacy'",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO duplicate_groups (job_id, group_id, state, has_strict, has_weak, group_json, evidence)
             VALUES ('legacy-duplicates', $1, 'open', 1, 0, $2, $3)",
        )
        .bind(&legacy_group.id)
        .bind(serde_json::to_string(&legacy_group)?)
        .bind(&legacy_evidence)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    });
    if !pg {
        fixture.execute("PRAGMA foreign_keys = ON").await?;
    }
    fixture
        .execute("CREATE TABLE refinement_inputs (obstruction TEXT)")
        .await?;
    assert_migration_rollback(url, fixture, 9, "refine").await?;
    fixture.execute("DROP TABLE refinement_inputs").await?;

    let store = competing_starters(url).await?;
    assert_eq!(
        store
            .snapshot("legacy-duplicates")
            .await?
            .unwrap()
            .duplicates,
        Some(DuplicateOptions { include_weak: true })
    );
    assert_eq!(
        store
            .duplicate_group("legacy-duplicates", &legacy_group.id)
            .await?,
        Some((legacy_group, legacy_evidence))
    );
    assert_eq!(
        store.get("legacy-archive").await?.unwrap().archive_albums,
        Some(ArchiveAlbumsOptions {
            destination: "Library".into(),
            directory_template: "{album}".into(),
        })
    );
    assert!(store.archive_inputs_sealed("legacy-archive").await?);
    assert_eq!(
        store
            .archive_group_paths("legacy-archive", "Inbox/Record")
            .await?,
        ["Inbox/Record/song.flac"]
    );
    assert_eq!(
        store
            .archive_group_intent("legacy-archive", "Inbox/Record")
            .await?
            .as_deref(),
        Some("planned")
    );
    store
        .finish_archive_group("legacy-archive", "Inbox/Record")
        .await?;
    store
        .set_status("legacy-archive", JobStatus::Completed, None)
        .await?;
    assert_eq!(store.get(&tagged.id).await?, Some(tagged));
    assert_eq!(store.get(&grouped.id).await?, Some(grouped.clone()));
    assert_eq!(store.items(&grouped.id, 0, 1, None).await?, [grouped_item]);
    assert_eq!(store.source(&legacy_source.id).await?, Some(legacy_source));
    assert!(store.delete_source("legacy-source").await?);
    assert_eq!(
        store
            .managed_link("legacy-root", "Compilations/a.flac")
            .await?
            .unwrap()
            .receipt,
        "legacy receipt"
    );
    assert_eq!(
        store
            .existing_album_directory("legacy-root", "Albums", "release-live")
            .await?
            .as_deref(),
        Some("Albums/Live")
    );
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
    assert_eq!(
        store
            .source_version("legacy", "claimed.flac")
            .await?
            .as_deref(),
        Some("v1")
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
        catalog: Some(musicdrawer::domain::refinement::Catalog::Qqmusic),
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
    assert!(
        store
            .create_refinement(&refine, root, &[edit.clone(), edit.clone()])
            .await
            .is_err()
    );
    assert_eq!(store.get(id).await?, None);
    assert_eq!(store.refinement_input(id, &edit.0).await?, None);

    store.create_refinement(&refine, root, &inputs).await?;
    let reopened = Store::connect(url).await?;
    assert!(reopened.pending().await?.contains(&refine));
    assert_eq!(reopened.root_key(id).await?.as_deref(), Some(root));
    assert_eq!(reopened.refinement_input("legacy", &edit.0).await?, None);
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
    for (path, payload) in &inputs {
        assert_eq!(
            reopened.refinement_input(id, path).await?,
            Some(payload.clone())
        );
    }
    fixture.execute(unblock_cleanup).await?;

    store.set_status(id, JobStatus::Completed, None).await?;
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Completed
    );
    assert_eq!(reopened.refinement_input(id, &edit.0).await?, None);
    for (path, payload) in [&interrupted, &other] {
        assert_eq!(
            reopened.refinement_input(id, path).await?,
            Some(payload.clone())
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
    assert_eq!(store.items(id, 0, 10, None).await?.len(), inputs.len());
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

async fn group_albums_contract(url: &str, store: &Store) -> Result<()> {
    let mut group = job("group'一", 80);
    group.kind = JobKind::GroupAlbums;
    group.group_albums = Some(GroupAlbumsOptions {
        destination: "Albums/现场's Records".into(),
        link_other_releases: true,
        additional_directory: Some("Compilations/精选".into()),
    });
    group.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&group, "group-root").await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.pending().await?, vec![group.clone()]);
    assert_eq!(
        reopened.root_key(&group.id).await?.as_deref(),
        Some("group-root")
    );
    group.selection = None;
    assert_eq!(reopened.snapshot(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&group));
    reopened
        .set_status(&group.id, JobStatus::Completed, None)
        .await?;
    Ok(())
}

async fn archive_albums_contract(url: &str, store: &Store) -> Result<()> {
    let root = "album-archive-root";
    let mut archive = job("album-archive'一", 81);
    archive.kind = JobKind::ArchiveAlbums;
    archive.archive_albums = Some(ArchiveAlbumsOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{date}/{album}".into(),
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["root.flac".into(), "Album/CD1/a.flac".into()],
    });
    let id = archive.id.as_str();
    store.create_scoped(&archive, root).await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending().await?, [archive.clone()]);
    archive.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(archive.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&archive));
    assert!(!reopened.archive_inputs_sealed(id).await?);
    assert!(store.seal_archive_inputs("legacy").await.is_err());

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
    store.set_status(id, JobStatus::Completed, None).await?;
    assert_eq!(
        restarted.next_archive_repair("other-root", None).await?,
        None
    );
    assert_eq!(
        restarted.next_archive_repair(root, None).await?,
        Some((id.into(), "".into(), "root group".into()))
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
    assert_eq!(restarted.file_intent("legacy", "Album").await?, None);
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
            files,
            pairs,
            state: DuplicateState::Open,
            deleted: Vec::new(),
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
    assert_eq!(reopened.get(id).await?, Some(scan.clone()));
    assert!(reopened.pending().await?.contains(&scan));
    let mut snapshot = scan.clone();
    snapshot.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(snapshot.clone()));
    assert!(reopened.list().await?.contains(&snapshot));
    assert!(store.reset_duplicate_scan(id).await.is_err());
    assert!(store.reset_duplicate_scan("legacy").await.is_err());
    assert!(store.publish_duplicate_groups(id, &[]).await.is_err());
    store
        .set_status(id, JobStatus::Running, Some("interrupted"))
        .await?;
    store.put_item(id, &item("partial.flac")).await?;
    assert_eq!(reopened.snapshot(id).await?.unwrap().missing_tags, 1);
    store.reset_duplicate_scan(id).await?;
    assert!(reopened.items(id, 0, 10, None).await?.is_empty());
    snapshot.status = JobStatus::Running;
    assert_eq!(reopened.snapshot(id).await?, Some(snapshot.clone()));

    let strict = duplicate_group("a'strict", &[IdenticalFile, IdenticalPcm]);
    let weak = duplicate_group("b-weak", &[SimilarAudio]);
    let mixed = duplicate_group("現場", &[IdenticalPcm, SimilarAudio]);
    store.put_item(id, &item(&strict.0.files[0].path)).await?;
    let mut first_removed = item(&strict.0.files[1].path);
    first_removed.status = ItemStatus::Unchanged;
    first_removed.reason = None;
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
        reopened.duplicate_group("legacy", &strict.0.id).await?,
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
    // A late registry failure rolls back both the group and newly updated items.
    fixture
        .execute(
            "CREATE TABLE duplicate_link_obstruction (
            root_key TEXT NOT NULL, link_path TEXT NOT NULL,
            FOREIGN KEY (root_key, link_path) REFERENCES managed_links (root_key, link_path)
         );
         INSERT INTO duplicate_link_obstruction VALUES ('duplicate-root', 'alias.flac');",
        )
        .await?;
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
    fixture
        .execute("DROP TABLE duplicate_link_obstruction")
        .await?;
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
    assert!(store.managed_link(root, "alias.flac").await?.is_none());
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

async fn album_directory_contract(url: &str, store: &Store) -> Result<()> {
    let root = "album-root";
    let reopened = Store::connect(url).await?;
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", "release-a")
            .await?,
        None
    );
    let (first, second) = tokio::join!(
        store.album_directory(
            root,
            "Albums",
            "release-a",
            "Albums/现场's Live",
            "albums/现场's live"
        ),
        reopened.album_directory(
            root,
            "Albums",
            "release-a",
            "Albums/现场'S LIVE",
            "albums/现场's live"
        ),
    );
    let first = first?.context("one directory should be reserved")?;
    assert_eq!(second?, Some(first.clone()));
    assert!(["Albums/现场's Live", "Albums/现场'S LIVE"].contains(&first.as_str()));

    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted
            .existing_album_directory(root, "Albums", "release-a")
            .await?,
        Some(first.clone())
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-b",
                "Albums/现场'S LIVE",
                "albums/现场's live"
            )
            .await?,
        None
    );
    let suffixed = "Albums/现场's Live (release-b)";
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-b",
                suffixed,
                "albums/现场's live (release-b)"
            )
            .await?
            .as_deref(),
        Some(suffixed)
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-a",
                suffixed,
                "albums/现场's live (release-b)"
            )
            .await?,
        Some(first)
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Compilations",
                "release-a",
                "Compilations/Live",
                "compilations/live"
            )
            .await?
            .as_deref(),
        Some("Compilations/Live")
    );
    assert_eq!(
        restarted
            .album_directory(
                "another-root",
                "Albums",
                "release-c",
                "Albums/现场'S LIVE",
                "albums/现场's live"
            )
            .await?
            .as_deref(),
        Some("Albums/现场'S LIVE")
    );
    Ok(())
}

async fn album_directory_relocation_contract(store: &Store) -> Result<()> {
    let root = "relocation-root";
    let release = "release-live";
    let old = "Albums/Live";
    let target = "Archive/Artist/Live";
    let normalized = "archive/artist/live";

    // An ordinary archive neither needs nor creates a grouping reservation.
    assert!(
        store
            .can_relocate_album_directory(root, old, "Archive", release, target, normalized)
            .await?
    );
    assert!(
        store
            .relocate_album_directory(root, old, "Archive", release, target, normalized)
            .await?
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?,
        None
    );

    for (destination, key, directory, normalized_path) in [
        ("Albums", release, old, "albums/live"),
        ("Other", release, "Other/Live", "other/live"),
        ("Blocked", release, "Blocked/Elsewhere", "blocked/elsewhere"),
        ("Foreign", "foreign-release", "Foreign/Live", "foreign/live"),
    ] {
        assert_eq!(
            store
                .album_directory(root, destination, key, directory, normalized_path)
                .await?
                .as_deref(),
            Some(directory)
        );
    }
    // A reservation under either unique key blocks preflight and relocation.
    for (destination, directory, normalized_path) in [
        ("Blocked", "Blocked/Live", "blocked/live"),
        ("Foreign", "Foreign/LIVE", "foreign/live"),
    ] {
        for prior in [old, "Plain/Live"] {
            assert!(
                !store
                    .can_relocate_album_directory(
                        root,
                        prior,
                        destination,
                        release,
                        directory,
                        normalized_path
                    )
                    .await?
            );
            assert!(
                !store
                    .relocate_album_directory(
                        root,
                        prior,
                        destination,
                        release,
                        directory,
                        normalized_path
                    )
                    .await?
            );
        }
    }
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", release)
            .await?
            .as_deref(),
        Some(old)
    );
    for _ in 0..2 {
        assert!(
            store
                .can_relocate_album_directory(root, old, "Archive", release, target, normalized)
                .await?
        );
        assert!(
            store
                .relocate_album_directory(root, old, "Archive", release, target, normalized)
                .await?
        );
    }
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", release)
            .await?,
        None
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Other", release)
            .await?
            .as_deref(),
        Some("Other/Live")
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?
            .as_deref(),
        Some(target)
    );
    assert_eq!(
        store
            .album_directory(root, "Albums", "new-release", old, "albums/live")
            .await?
            .as_deref(),
        Some(old)
    );

    let moved_within_destination = "Archive/New Artist/Live";
    assert!(
        store
            .relocate_album_directory(
                root,
                target,
                "Archive",
                release,
                moved_within_destination,
                "archive/new artist/live",
            )
            .await?
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?
            .as_deref(),
        Some(moved_within_destination)
    );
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

    let mut first = item("a'一.flac");
    first.links = vec!["Compilations/old.flac".into()];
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
    moved.links = vec!["Compilations/a'一.flac".into(), "Highlights/é.flac".into()];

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
    assert_eq!(store.items(id, 0, 1, None).await?, vec![moved.clone()]);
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

async fn link_repair_contract(url: &str, store: &Store) -> Result<()> {
    let watched = source("repair-source", "repair-root", "Albums");
    let root = &watched.root_key;
    store.create_source(&watched).await?;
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
    store.set_status(&later.id, JobStatus::Failed, None).await?;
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
    refinement_contract(url, &store, &mut fixture).await?;
    archive_contract(url, &store).await?;
    group_albums_contract(url, &store).await?;
    archive_albums_contract(url, &store).await?;
    duplicate_contract(url, &store, &mut fixture).await?;
    managed_links_contract(url, &store).await?;
    album_directory_contract(url, &store).await?;
    album_directory_relocation_contract(&store).await?;
    item_contract(url, &store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    source_queue_contract(url, &store).await?;
    source_scan_contract(url, &store).await?;
    own_output_contract(url, &store).await?;
    link_repair_contract(url, &store).await?;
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
