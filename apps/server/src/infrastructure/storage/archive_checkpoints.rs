use std::collections::HashSet;

use anyhow::Result;
use sqlx::QueryBuilder;

use super::{Pool, Store};

// Five binds per row keeps a chunk below SQLite's 999-variable limit.
const WRITE_CHUNK_SIZE: usize = 128;

const FIRST_PAGE: &str = "SELECT checkpoint_key, version, payload FROM job_archive_checkpoints
    WHERE job_id = $1 AND stage = $2 ORDER BY checkpoint_key LIMIT $3";
const NEXT_PAGE: &str = "SELECT checkpoint_key, version, payload FROM job_archive_checkpoints
    WHERE job_id = $1 AND stage = $2 AND checkpoint_key > $3 ORDER BY checkpoint_key LIMIT $4";
const FIND_CHECKPOINT: &str = "SELECT checkpoint_key, version, payload FROM job_archive_checkpoints
    WHERE job_id = $1 AND stage = $2 AND checkpoint_key = $3";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchiveCheckpoint {
    pub key: String,
    pub version: String,
    pub payload: String,
}

impl From<(String, String, String)> for ArchiveCheckpoint {
    fn from((key, version, payload): (String, String, String)) -> Self {
        Self {
            key,
            version,
            payload,
        }
    }
}

impl Store {
    pub(crate) async fn archive_checkpoint_page(
        &self,
        job: &str,
        stage: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<ArchiveCheckpoint>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = if let Some(after) = after {
                sqlx::query_as(NEXT_PAGE)
                    .bind(job)
                    .bind(stage)
                    .bind(after)
                    .bind(limit)
                    .fetch_all(&mut *tx)
                    .await?
            } else {
                sqlx::query_as(FIRST_PAGE)
                    .bind(job)
                    .bind(stage)
                    .bind(limit)
                    .fetch_all(&mut *tx)
                    .await?
            };
            tx.commit().await?;
            Ok(rows.into_iter().map(ArchiveCheckpoint::from).collect())
        })
    }

    pub(crate) async fn archive_checkpoint(
        &self,
        job: &str,
        stage: &str,
        key: &str,
    ) -> Result<Option<ArchiveCheckpoint>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String)> = sqlx::query_as(FIND_CHECKPOINT)
                .bind(job)
                .bind(stage)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(row.map(ArchiveCheckpoint::from))
        })
    }

    /// An existing decision stays authoritative until its input version changes.
    pub(crate) async fn save_archive_checkpoint_page(
        &self,
        job: &str,
        stage: &str,
        rows: &[ArchiveCheckpoint],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        begin_write!(&self.pool, pool, tx, {
            let mut pending = rows;
            let mut keys = HashSet::with_capacity(WRITE_CHUNK_SIZE.min(rows.len()));
            while !pending.is_empty() {
                keys.clear();
                let chunk = &pending[..pending.len().min(WRITE_CHUNK_SIZE)];
                // PostgreSQL can update a conflict key only once per statement.
                // Split repeated keys into separate statements in input order.
                let len = chunk
                    .iter()
                    .position(|row| !keys.insert(row.key.as_str()))
                    .unwrap_or(chunk.len());
                let (chunk, rest) = pending.split_at(len);
                let mut query = QueryBuilder::new(
                    "INSERT INTO job_archive_checkpoints (job_id, stage, checkpoint_key, version, payload) ",
                );
                query.push_values(chunk, |mut values, row| {
                    values
                        .push_bind(job)
                        .push_bind(stage)
                        .push_bind(&row.key)
                        .push_bind(&row.version)
                        .push_bind(&row.payload);
                });
                query.push(
                    " ON CONFLICT (job_id, stage, checkpoint_key) DO UPDATE
                      SET version = excluded.version, payload = excluded.payload
                      WHERE job_archive_checkpoints.version <> excluded.version",
                );
                query.build().persistent(false).execute(&mut *tx).await?;
                pending = rest;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "archive_checkpoints/contract.rs"]
mod tests;
