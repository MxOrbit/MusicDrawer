use anyhow::{Context, Result};
use sqlx::{Database, Executor, IntoArguments, Transaction};

// The initial schema creates this table atomically with the rest of the application tables.
pub(super) const INITIALIZED_TABLE: &str = "job_inventory_inputs";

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
        "CREATE TABLE IF NOT EXISTS job_file_details (
            result_id TEXT NOT NULL PRIMARY KEY REFERENCES job_items(id) ON DELETE CASCADE,
            details TEXT NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initializing job file details")?;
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
