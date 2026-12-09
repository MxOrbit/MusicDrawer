use anyhow::Result;
use sqlx::{
    AnyPool,
    any::{AnyConnectOptions, AnyPoolOptions},
};

const MIGRATIONS: &[(i64, &str)] = &[
    (
        1,
        include_str!("../../../migrations/postgres/0001_jobs.sql"),
    ),
    (
        2,
        include_str!("../../../migrations/postgres/0002_file_intents.sql"),
    ),
    (
        3,
        include_str!("../../../migrations/postgres/0003_tag_jobs.sql"),
    ),
];

pub(super) async fn connect(url: &str) -> Result<AnyPool> {
    let mut options: AnyConnectOptions = url.parse()?;
    // SQLx 0.9.1 selects the unnamed statement when the cache is disabled.
    // All parameterized operations use a transaction to pin Parse/Describe/Bind
    // to one server connection. Tracking-enabled deployments can opt into caching.
    if !options
        .database_url
        .query_pairs()
        .any(|(key, _)| key == "statement-cache-capacity")
    {
        options
            .database_url
            .query_pairs_mut()
            .append_pair("statement-cache-capacity", "0");
    }
    let pool = AnyPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    // Stable project lock key, the eight ASCII bytes "MusicDrw" in network order.
    sqlx::query("SELECT 1 FROM pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(*b"MusicDrw"))
        .execute(&mut *tx)
        .await?;
    super::migrate::apply(&mut tx, MIGRATIONS).await?;
    tx.commit().await?;
    Ok(pool)
}
