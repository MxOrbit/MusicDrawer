use anyhow::{Context, Result, ensure};
use sqlx::{ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, Transaction, Type};

const MISMATCH: &str =
    "MusicDrawer database schema mismatch; this release requires a new, empty database";

pub(super) async fn apply<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    initial_schema: &'static str,
    initialized: bool,
    empty: bool,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'r> i64: Encode<'r, DB> + Decode<'r, DB> + Type<DB>,
    for<'r> String: Encode<'r, DB> + Decode<'r, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    let checksum = blake3::hash(initial_schema.as_bytes()).to_hex().to_string();
    if initialized {
        let applied: Vec<(i64, String)> = sqlx::query_as(
            "SELECT version, checksum FROM musicdrawer_migrations ORDER BY version LIMIT 2",
        )
        .fetch_all(&mut **tx)
        .await
        .context(MISMATCH)?;
        ensure!(applied == [(1, checksum)], "{MISMATCH}");
        return Ok(());
    }
    ensure!(empty, "{MISMATCH}");

    sqlx::raw_sql(initial_schema)
        .execute(&mut **tx)
        .await
        .context("initializing the MusicDrawer database schema")?;
    sqlx::raw_sql(
        "CREATE TABLE musicdrawer_migrations (
            version BIGINT PRIMARY KEY NOT NULL, checksum TEXT NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO musicdrawer_migrations (version, checksum) VALUES (1, $1)")
        .bind(checksum)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, SqliteConnection};

    #[tokio::test]
    async fn failed_initialization_rolls_back_ddl_and_identity() -> Result<()> {
        const INITIAL: &str = include_str!("../../../migrations/sqlite/0001_initial.sql");
        const BROKEN: &str = concat!(
            include_str!("../../../migrations/sqlite/0001_initial.sql"),
            "\nCREATE TABLE jobs (duplicate TEXT);"
        );
        let mut conn = SqliteConnection::connect("sqlite::memory:").await?;
        let mut tx = conn.begin().await?;
        let failure = apply(&mut tx, BROKEN, false, true).await.unwrap_err();
        assert!(format!("{failure:#}").contains("initializing the MusicDrawer database schema"));
        tx.rollback().await?;
        let objects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(objects, 0);
        let mut tx = conn.begin().await?;
        apply(&mut tx, INITIAL, false, true).await?;
        tx.commit().await?;
        let mut tx = conn.begin().await?;
        apply(&mut tx, INITIAL, true, false).await?;
        tx.commit().await?;
        Ok(())
    }
}
