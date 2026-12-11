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
        let mut tx = conn.begin().await?;
        initialize(&mut tx, INITIAL, true).await?;
        tx.commit().await?;
        Ok(())
    }
}
