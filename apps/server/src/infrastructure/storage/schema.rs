use anyhow::{Context, Result};
use sqlx::{Database, Executor, IntoArguments, Transaction};

// The initial schema creates this table atomically with the rest of the application tables.
pub(super) const INITIALIZED_TABLE: &str = "job_inventory_inputs";

pub(super) async fn initialize<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    initial_schema: &'static str,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    for script in [
        initial_schema,
        include_str!("../../../migrations/common.sql"),
    ] {
        sqlx::raw_sql(script)
            .execute(&mut **tx)
            .await
            .context("initializing the MusicDrawer database schema")?;
    }
    Ok(())
}

pub(super) async fn ensure_inventory_extensions<DB: Database>(
    tx: &mut Transaction<'_, DB>,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    // Install under the same startup lock on new and initialized databases.
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS file_tag_locks (
            file_id TEXT PRIMARY KEY REFERENCES inventory_files(id) ON DELETE CASCADE,
            fields TEXT NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initialize per-file tag locks")?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS duplicate_audio_analysis (
            file_id TEXT PRIMARY KEY REFERENCES inventory_files(id) ON DELETE CASCADE,
            identity TEXT NOT NULL,
            version TEXT NOT NULL,
            payload TEXT NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await
    .context("initialize the duplicate audio analysis cache")?;
    Ok(())
}
