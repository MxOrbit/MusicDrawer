use anyhow::{Result, ensure};
use sqlx::{
    ConnectOptions, Connection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use url::Url;

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../../../migrations/sqlite/0001_jobs.sql")),
    (
        2,
        include_str!("../../../migrations/sqlite/0002_file_intents.sql"),
    ),
    (
        3,
        include_str!("../../../migrations/sqlite/0003_tag_jobs.sql"),
    ),
    (
        4,
        include_str!("../../../migrations/sqlite/0004_archive_tracks.sql"),
    ),
    (
        5,
        include_str!("../../../migrations/sqlite/0005_sources.sql"),
    ),
    (
        6,
        include_str!("../../../migrations/sqlite/0006_group_albums.sql"),
    ),
    (
        7,
        include_str!("../../../migrations/sqlite/0007_archive_albums.sql"),
    ),
    (
        8,
        include_str!("../../../migrations/sqlite/0008_find_duplicates.sql"),
    ),
    (
        9,
        include_str!("../../../migrations/sqlite/0009_refine.sql"),
    ),
    (
        10,
        include_str!("../../../migrations/sqlite/0010_automation.sql"),
    ),
    (
        11,
        include_str!("../../../migrations/sqlite/0011_job_statistics.sql"),
    ),
    (
        12,
        include_str!("../../../migrations/sqlite/0012_queue.sql"),
    ),
];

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
                if !memory {
                    let mode: String = sqlx::query_scalar("PRAGMA journal_mode = WAL")
                        .fetch_one(conn)
                        .await?;
                    if mode != "wal" {
                        return Err(sqlx::Error::Protocol(format!(
                            "SQLite journal mode is {mode}, expected wal"
                        )));
                    }
                }
                Ok(())
            })
        })
        .connect_with(options)
        .await?;
    // SQLite only lets us change foreign_keys outside a transaction. Pin the
    // migration to this connection and restore enforcement before sharing the pool.
    let mut conn = pool.acquire().await?;
    sqlx::raw_sql("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await?;
    let mut tx = conn.begin_with(WRITE_BEGIN).await?;
    if super::migrate::apply(&mut tx, MIGRATIONS).await? {
        let violation = sqlx::raw_sql("PRAGMA foreign_key_check")
            .fetch_optional(&mut *tx)
            .await?;
        ensure!(
            violation.is_none(),
            "SQLite migration violated foreign keys"
        );
    }
    tx.commit().await?;
    sqlx::raw_sql("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await?;
    Ok(pool)
}
