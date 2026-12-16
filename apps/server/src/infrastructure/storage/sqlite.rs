use anyhow::{Context, Result};
use sqlx::{
    ConnectOptions, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use url::Url;

const INITIAL_SCHEMA: &str = include_str!("../../../migrations/sqlite/0001_initial.sql");
const ALBUM_WORK_SCHEMA: &str = include_str!("../../../migrations/sqlite/0002_album_work.sql");
const SOURCE_CACHE_SCHEMA: &str = include_str!("../../../migrations/sqlite/0003_source_cache.sql");
const JOB_OBSERVABILITY_SCHEMA: &str =
    include_str!("../../../migrations/sqlite/0004_job_observability.sql");
const MUSIC_EVIDENCE_SCHEMA: &str =
    include_str!("../../../migrations/sqlite/0006_job_music_evidence.sql");
const SELECTION_COUNT_SCHEMA: &str =
    include_str!("../../../migrations/sqlite/0007_job_selection_count.sql");
const ARCHIVE_SCOPE_SCHEMA: &str =
    include_str!("../../../migrations/sqlite/0008_archive_scope.sql");

pub(super) const WRITE_BEGIN: &str = "BEGIN IMMEDIATE";

pub(super) async fn connect(url: &str) -> Result<SqlitePool> {
    let url = url
        .strip_prefix("sqlite://:memory:")
        .map(|tail| format!("sqlite::memory:{tail}"))
        .unwrap_or_else(|| url.to_owned());
    let mut url = Url::parse(&url)?;
    let mode = url
        .query_pairs()
        .find(|(key, _)| key == "mode")
        .map(|(_, value)| value.into_owned());
    let memory = url.path() == ":memory:" || mode.as_deref() == Some("memory");
    if !memory && mode.is_none() {
        url.query_pairs_mut().append_pair("mode", "rwc");
    }
    let options = SqliteConnectOptions::from_url(&url)?;
    let mut pool = SqlitePoolOptions::new().max_connections(8);
    if memory {
        pool = pool
            .min_connections(1)
            .max_connections(1)
            .max_lifetime(None)
            .idle_timeout(None);
    }
    let pool = pool
        .after_connect(move |conn, _| {
            Box::pin(async move {
                sqlx::raw_sql("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await?;
    let mut tx = pool.begin_with(WRITE_BEGIN).await?;
    let initialized: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = $1)",
    )
    .bind(super::schema::INITIALIZED_TABLE)
    .fetch_one(&mut *tx)
    .await?;
    super::schema::initialize(&mut tx, INITIAL_SCHEMA, initialized).await?;
    sqlx::raw_sql(ALBUM_WORK_SCHEMA)
        .execute(&mut *tx)
        .await
        .context("initializing the album work journal")?;
    let album_metadata: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('album_directories') WHERE name = 'revision')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !album_metadata {
        super::schema::add_album_directory_metadata(&mut tx).await?;
    }
    sqlx::raw_sql(SOURCE_CACHE_SCHEMA)
        .execute(&mut *tx)
        .await
        .context("initializing source cache and bindings")?;
    let job_observability: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = $1)",
    )
    .bind(super::schema::JOB_OBSERVABILITY_TABLE)
    .fetch_one(&mut *tx)
    .await?;
    if !job_observability {
        super::schema::add_job_observability(&mut tx, JOB_OBSERVABILITY_SCHEMA).await?;
    }
    sqlx::raw_sql(MUSIC_EVIDENCE_SCHEMA)
        .execute(&mut *tx)
        .await
        .context("initializing music archive evidence")?;
    let selection_count: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'selected_count')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !selection_count {
        sqlx::raw_sql(SELECTION_COUNT_SCHEMA)
            .execute(&mut *tx)
            .await
            .context("recording explicit job selection sizes")?;
    }
    sqlx::raw_sql(ARCHIVE_SCOPE_SCHEMA)
        .execute(&mut *tx)
        .await
        .context("initializing music archive scope mappings")?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/sqlite/0009_archive_selection.sql"
    ))
    .execute(&mut *tx)
    .await
    .context("initializing music archive selections")?;
    let cleanup_scan: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'cleanup_scan')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !cleanup_scan {
        sqlx::raw_sql(include_str!(
            "../../../migrations/sqlite/0010_cleanup_scan.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing cleanup scans")?;
    }
    let cleanup_operations: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'cleanup_operations')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !cleanup_operations {
        sqlx::raw_sql(include_str!(
            "../../../migrations/sqlite/0011_cleanup_operations.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing cleanup operations")?;
    }
    sqlx::raw_sql(include_str!(
        "../../../migrations/sqlite/0012_run_attempts.sql"
    ))
    .execute(&mut *tx)
    .await
    .context("initializing run attempts")?;
    let library_delete: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'library_delete_confirmations')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !library_delete {
        sqlx::raw_sql(include_str!(
            "../../../migrations/sqlite/0013_library_delete.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing library deletion jobs")?;
    }
    let task_rules: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'task_rules')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !task_rules {
        sqlx::raw_sql(include_str!(
            "../../../migrations/sqlite/0014_task_rules.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing task rules")?;
    }
    tx.commit().await?;
    if !memory {
        enable_wal(&pool).await?;
    }
    Ok(pool)
}

async fn enable_wal(pool: &SqlitePool) -> Result<()> {
    // A competing starter may still hold the schema lock when this PRAGMA runs.
    use std::time::Duration;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode = WAL")
            .fetch_one(pool)
            .await;
        match mode {
            Ok(mode) if mode == "wal" => return Ok(()),
            Err(error)
                if tokio::time::Instant::now() < deadline
                    && error.as_database_error().is_some_and(|error| {
                        error
                            .code()
                            .and_then(|code| code.parse::<u32>().ok())
                            .is_some_and(|code| matches!(code & 0xff, 5 | 6))
                    }) =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(mode) => anyhow::bail!("SQLite journal mode is {mode}, expected wal"),
            Err(error) => return Err(error.into()),
        }
    }
}
