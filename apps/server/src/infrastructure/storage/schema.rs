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

pub(super) async fn ensure_duplicate_analysis_cache<DB: Database>(
    tx: &mut Transaction<'_, DB>,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
{
    // The cache has no required historical data. Install it under the same
    // startup lock on both new and initialized databases.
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
