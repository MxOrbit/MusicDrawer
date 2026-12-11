use anyhow::Result;
use sqlx::{
    ConnectOptions, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use url::Url;

const INITIAL_SCHEMA: &str = include_str!("../../../migrations/sqlite/0001_initial.sql");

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
    let (initialized, empty): (bool, bool) = sqlx::query_as(
        "SELECT
            EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'musicdrawer_migrations'),
            NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE substr(name, 1, 7) <> 'sqlite_')",
    )
    .fetch_one(&mut *tx)
    .await?;
    super::migrate::apply(&mut tx, INITIAL_SCHEMA, initialized, empty).await?;
    tx.commit().await?;
    if !memory {
        enable_wal(&pool).await?;
    }
    Ok(pool)
}

async fn enable_wal(pool: &SqlitePool) -> Result<()> {
    // Do not change a rejected database's persistent journal setting. Two
    // valid starters may reach this PRAGMA while one still holds its schema lock.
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
