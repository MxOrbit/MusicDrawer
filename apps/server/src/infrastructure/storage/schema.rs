use anyhow::{Context, Result};
use sqlx::{Database, Executor, IntoArguments, Transaction};

// The initial schema creates this table atomically with the rest of the application tables.
pub(super) const INITIALIZED_TABLE: &str = "job_inventory_inputs";

// Created with the usage columns and legacy job markers in one transaction.
pub(super) const JOB_OBSERVABILITY_TABLE: &str = "job_processed_albums";

pub(super) async fn add_job_observability<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    migration: &'static str,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    sqlx::raw_sql(migration)
        .execute(&mut **tx)
        .await
        .context("adding job observability statistics")?;
    Ok(())
}

// Both backends call this under their existing schema initialization lock.
pub(super) async fn add_album_directory_metadata<DB: Database>(
    tx: &mut Transaction<'_, DB>,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    sqlx::raw_sql(
        "ALTER TABLE album_directories ADD COLUMN evidence TEXT;
         ALTER TABLE album_directories ADD COLUMN normalized_title TEXT;
         ALTER TABLE album_directories ADD COLUMN revision TEXT NOT NULL DEFAULT '';
         CREATE INDEX album_directories_by_title
             ON album_directories (root_key, destination, normalized_title, release_key)
             WHERE normalized_title IS NOT NULL",
    )
    .execute(&mut **tx)
    .await
    .context("adding album directory metadata")?;
    Ok(())
}

pub(super) async fn initialize<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    initial_schema: &'static str,
    initialized: bool,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    if !initialized {
        sqlx::raw_sql(initial_schema)
            .execute(&mut **tx)
            .await
            .context("initializing the MusicDrawer database schema")?;
    }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS queue_clock (
            singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
            last_position BIGINT NOT NULL CHECK (last_position >= 0)
        );
        CREATE TABLE IF NOT EXISTS queue_entries (
            job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
            position BIGINT NOT NULL UNIQUE CHECK (position > 0),
            trigger_count BIGINT NOT NULL DEFAULT 1 CHECK (trigger_count > 0),
            single_edit BOOLEAN NOT NULL DEFAULT FALSE,
            merge_closed BOOLEAN NOT NULL DEFAULT FALSE
        );
        CREATE TABLE IF NOT EXISTS duplicate_queue (
            id TEXT PRIMARY KEY NOT NULL,
            position BIGINT NOT NULL UNIQUE,
            job_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            paths TEXT NOT NULL,
            request TEXT NOT NULL,
            started BOOLEAN NOT NULL DEFAULT FALSE,
            UNIQUE (job_id, group_id),
            FOREIGN KEY (job_id, group_id) REFERENCES duplicate_groups(job_id, group_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS jobs_admission ON jobs (root_key, id)
            WHERE status IN ('waiting_for_writes', 'queued', 'running');
        INSERT INTO queue_clock (singleton, last_position) VALUES (1, 0)
            ON CONFLICT (singleton) DO NOTHING;
        INSERT INTO queue_entries (job_id, position)
            SELECT j.id, c.last_position + ROW_NUMBER() OVER (ORDER BY j.created_at, j.id)
            FROM jobs j CROSS JOIN queue_clock c
            WHERE NOT EXISTS (SELECT 1 FROM queue_entries q WHERE q.job_id = j.id);
        UPDATE queue_clock SET last_position = (SELECT MAX(position) FROM queue_entries)
            WHERE last_position < (SELECT MAX(position) FROM queue_entries)",
    )
    .execute(&mut **tx)
    .await
    .context("initializing the durable job queue")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS job_frozen_files (
            job_id TEXT NOT NULL,
            path TEXT NOT NULL,
            physical_id TEXT NOT NULL,
            version TEXT,
            PRIMARY KEY (job_id, path),
            FOREIGN KEY (job_id, path) REFERENCES job_path_identities(job_id, path) ON DELETE CASCADE
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing frozen job input identities")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS job_file_details (
            result_id TEXT NOT NULL PRIMARY KEY REFERENCES job_items(id) ON DELETE CASCADE,
            details TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS job_album_actions (
            result_id TEXT NOT NULL REFERENCES job_items(id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            PRIMARY KEY (result_id, reason)
        );
        CREATE TABLE IF NOT EXISTS album_copy_proofs (
            job_id TEXT NOT NULL,
            path TEXT NOT NULL,
            target TEXT NOT NULL,
            proof TEXT NOT NULL,
            PRIMARY KEY (job_id, path, target),
            FOREIGN KEY (job_id, path) REFERENCES file_intents(job_id, path) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS album_copy_targets ON album_copy_proofs (target, job_id, path)",
    )
    .execute(&mut **tx)
    .await
    .context("initializing job file details")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS archive_outputs (
            root_key TEXT NOT NULL,
            target_key TEXT NOT NULL,
            request_key TEXT NOT NULL,
            source TEXT NOT NULL,
            proposed TEXT NOT NULL,
            target TEXT NOT NULL,
            proof TEXT NOT NULL,
            PRIMARY KEY (root_key, target_key)
        );
        CREATE INDEX IF NOT EXISTS archive_outputs_by_source
            ON archive_outputs (root_key, request_key);
        CREATE TABLE IF NOT EXISTS archive_disposition_work (
            job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
            root_key TEXT NOT NULL,
            winner_key TEXT NOT NULL,
            winner TEXT NOT NULL,
            payload TEXT NOT NULL,
            recovering BOOLEAN NOT NULL,
            PRIMARY KEY (job_id, winner_key)
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing the archive output registry")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS job_failures (
            job_id TEXT NOT NULL PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
            failure TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS job_reconciliation_details (
            job_id TEXT NOT NULL,
            path TEXT NOT NULL,
            diagnostic TEXT NOT NULL,
            PRIMARY KEY (job_id, path),
            FOREIGN KEY (job_id, path) REFERENCES job_deferred_files(job_id, path) ON DELETE CASCADE
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing job failure details")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS tagging_preferences (
            singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
            catalogs TEXT
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing tagging preferences")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS archive_preferences (
            template_key TEXT NOT NULL PRIMARY KEY,
            template TEXT
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing archive preferences")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, SqliteConnection};

    #[tokio::test]
    async fn legacy_queue_uses_previous_order_once_and_keeps_clock_after_cleanup() -> Result<()> {
        const INITIAL: &str = include_str!("../../../migrations/sqlite/0001_initial.sql");
        let mut conn = SqliteConnection::connect("sqlite::memory:").await?;
        sqlx::raw_sql(INITIAL).execute(&mut conn).await?;
        sqlx::raw_sql(
            "INSERT INTO jobs (id, kind, directory, created_at, status) VALUES
                ('z', 'tag', '', 5, 'queued'),
                ('b', 'scan', '', 3, 'running'),
                ('a', 'scan', '', 5, 'waiting_for_writes')",
        )
        .execute(&mut conn)
        .await?;
        for _ in 0..2 {
            let mut tx = conn.begin().await?;
            initialize(&mut tx, INITIAL, true).await?;
            tx.commit().await?;
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT job_id FROM queue_entries WHERE trigger_count = 1 AND NOT single_edit
                 ORDER BY position",
            )
            .fetch_all(&mut conn)
            .await?;
            assert_eq!(ids, ["b", "a", "z"]);
            sqlx::query("UPDATE jobs SET created_at = 1 WHERE id = 'z'")
                .execute(&mut conn)
                .await?;
        }
        sqlx::query("DELETE FROM jobs").execute(&mut conn).await?;
        let mut tx = conn.begin().await?;
        initialize(&mut tx, INITIAL, true).await?;
        tx.commit().await?;
        let state: (i64, i64) = sqlx::query_as(
            "SELECT last_position, (SELECT COUNT(*) FROM queue_entries) FROM queue_clock",
        )
        .fetch_one(&mut conn)
        .await?;
        assert_eq!(state, (3, 0));
        Ok(())
    }

    #[tokio::test]
    async fn failed_initialization_rolls_back_ddl_and_can_retry() -> Result<()> {
        const INITIAL: &str = include_str!("../../../migrations/sqlite/0001_initial.sql");
        const BROKEN: &str = concat!(
            include_str!("../../../migrations/sqlite/0001_initial.sql"),
            "\nCREATE TABLE jobs (duplicate TEXT);"
        );
        let mut conn = SqliteConnection::connect("sqlite::memory:").await?;
        let mut tx = conn.begin().await?;
        let failure = initialize(&mut tx, BROKEN, false).await.unwrap_err();
        assert!(format!("{failure:#}").contains("initializing the MusicDrawer database schema"));
        tx.rollback().await?;
        let objects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(objects, 0);
        let mut tx = conn.begin().await?;
        initialize(&mut tx, INITIAL, false).await?;
        tx.commit().await?;
        // Simulate a database initialized before these optional tables were introduced.
        sqlx::raw_sql("DROP TABLE job_file_details; DROP TABLE tagging_preferences; DROP TABLE archive_preferences")
            .execute(&mut conn)
            .await?;
        let mut tx = conn.begin().await?;
        initialize(&mut tx, INITIAL, true).await?;
        tx.commit().await?;
        let details: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_file_details")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(details, 0);
        let preferences: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tagging_preferences")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(preferences, 0);
        let templates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM archive_preferences")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(templates, 0);
        Ok(())
    }
}
