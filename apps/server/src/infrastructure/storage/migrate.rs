use anyhow::{Context, Result, ensure};
use sqlx::{ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, Transaction, Type};

pub(super) async fn apply<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    migrations: &[(i64, &'static str)],
) -> Result<bool>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'r> i64: Encode<'r, DB> + Decode<'r, DB> + Type<DB>,
    for<'r> String: Encode<'r, DB> + Decode<'r, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS musicdrawer_migrations (
            version BIGINT PRIMARY KEY NOT NULL, checksum TEXT NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await?;

    let applied: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, checksum FROM musicdrawer_migrations ORDER BY version")
            .fetch_all(&mut **tx)
            .await?;
    ensure!(
        applied.len() <= migrations.len(),
        "unrecognized migration history"
    );

    for (index, &(version, script)) in migrations.iter().enumerate() {
        let checksum = blake3::hash(script.as_bytes()).to_hex().to_string();
        if let Some((applied_version, applied_checksum)) = applied.get(index) {
            ensure!(
                *applied_version == version && *applied_checksum == checksum,
                "migration history mismatch at version {version}"
            );
            continue;
        }
        sqlx::raw_sql(script)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("applying migration {version}"))?;
        sqlx::query("INSERT INTO musicdrawer_migrations (version, checksum) VALUES ($1, $2)")
            .bind(version)
            .bind(checksum)
            .execute(&mut **tx)
            .await?;
    }
    Ok(applied.len() < migrations.len())
}
