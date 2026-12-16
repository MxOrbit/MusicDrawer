use anyhow::{Context, Result};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use url::Url;

const INITIAL_SCHEMA: &str = include_str!("../../../migrations/postgres/0001_initial.sql");
const ALBUM_WORK_SCHEMA: &str = include_str!("../../../migrations/postgres/0002_album_work.sql");
const SOURCE_CACHE_SCHEMA: &str =
    include_str!("../../../migrations/postgres/0003_source_cache.sql");
const JOB_OBSERVABILITY_SCHEMA: &str =
    include_str!("../../../migrations/postgres/0004_job_observability.sql");
const MUSIC_EVIDENCE_SCHEMA: &str =
    include_str!("../../../migrations/postgres/0006_job_music_evidence.sql");
const SELECTION_COUNT_SCHEMA: &str =
    include_str!("../../../migrations/postgres/0007_job_selection_count.sql");
const ARCHIVE_SCOPE_SCHEMA: &str =
    include_str!("../../../migrations/postgres/0008_archive_scope.sql");

pub(super) const WRITE_BEGIN: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";
// Serialize claims and observed writes for the same music root. This lock is
// transaction-scoped so it also works through a transaction pooler.
pub(super) const LOCK_SOURCE_ROOT: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
pub(super) const LOCK_ALBUM_DIRECTORIES: &str = "SELECT pg_advisory_xact_lock(hashtextextended('MusicDrawer album directories:' || CAST($1 AS TEXT), 0))";

fn connect_options(url: &str) -> Result<PgConnectOptions> {
    let url = Url::parse(url)?;
    // SQLx 0.9.1 exposes this startup setting only on typed options.
    let mut options = PgConnectOptions::from_url(&url)?.extra_float_digits(None);
    // SQLx 0.9.1 selects the unnamed statement when the cache is disabled.
    // All parameterized operations use a transaction to pin Parse/Describe/Bind
    // to one server connection. Tracking-enabled deployments can opt into caching.
    if !url
        .query_pairs()
        .any(|(key, _)| key == "statement-cache-capacity")
    {
        options = options.statement_cache_capacity(0);
    }
    Ok(options)
}

pub(super) async fn connect(url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(connect_options(url)?)
        .await?;
    let mut tx = pool.begin_with(WRITE_BEGIN).await?;
    // Stable project lock key, the eight ASCII bytes "MusicDrw" in network order.
    sqlx::query("SELECT 1 FROM pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(*b"MusicDrw"))
        .execute(&mut *tx)
        .await?;
    let initialized: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM pg_catalog.pg_class
            WHERE relnamespace = current_schema()::regnamespace AND relname = $1
              AND relkind = 'r'
         )",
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
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute
             WHERE attrelid = 'album_directories'::regclass AND attname = 'revision'
               AND NOT attisdropped)",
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
        "SELECT EXISTS (
            SELECT 1 FROM pg_catalog.pg_class
            WHERE relnamespace = current_schema()::regnamespace AND relname = $1
              AND relkind = 'r'
         )",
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
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute
         WHERE attrelid = 'jobs'::regclass AND attname = 'selected_count' AND NOT attisdropped)",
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
        "../../../migrations/postgres/0009_archive_selection.sql"
    ))
    .execute(&mut *tx)
    .await
    .context("initializing music archive selections")?;
    let cleanup_scan: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute
         WHERE attrelid = 'jobs'::regclass AND attname = 'cleanup_scan' AND NOT attisdropped)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !cleanup_scan {
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0010_cleanup_scan.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing cleanup scans")?;
    }
    let cleanup_operations: bool =
        sqlx::query_scalar("SELECT to_regclass('cleanup_operations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !cleanup_operations {
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0011_cleanup_operations.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing cleanup operations")?;
    }
    sqlx::raw_sql(include_str!(
        "../../../migrations/postgres/0012_run_attempts.sql"
    ))
    .execute(&mut *tx)
    .await
    .context("initializing run attempts")?;
    let library_delete: bool =
        sqlx::query_scalar("SELECT to_regclass('library_delete_confirmations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !library_delete {
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0013_library_delete.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing library deletion jobs")?;
    }
    let task_rules: bool = sqlx::query_scalar("SELECT to_regclass('task_rules') IS NOT NULL")
        .fetch_one(&mut *tx)
        .await?;
    if !task_rules {
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0014_task_rules.sql"
        ))
        .execute(&mut *tx)
        .await
        .context("initializing task rules")?;
    }
    tx.commit().await?;
    Ok(pool)
}
