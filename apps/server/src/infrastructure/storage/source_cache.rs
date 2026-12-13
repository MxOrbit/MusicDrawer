use anyhow::{Context, Result};
use serde_json::Value;
use uuid::Uuid;

use super::{Pool, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceCacheKind {
    Metadata,
    Asset,
}

impl SourceCacheKind {
    fn name(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Asset => "asset",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCacheEntry {
    pub payload: Value,
    pub revision: String,
    /// Unix seconds, assigned when the entry is written.
    pub expires_at: i64,
}

impl Store {
    pub async fn source_cache_get(
        &self,
        kind: SourceCacheKind,
        key: &str,
        now: i64,
    ) -> Result<Option<SourceCacheEntry>> {
        let row: Option<(String, String, i64)> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT payload, revision, expires_at FROM source_cache
                 WHERE kind = $1 AND cache_key = $2 AND expires_at > $3",
            )
            .bind(kind.name())
            .bind(key)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row
        });
        row.map(|(payload, revision, expires_at)| {
            Ok(SourceCacheEntry {
                payload: serde_json::from_str(&payload)?,
                revision,
                expires_at,
            })
        })
        .transpose()
    }

    /// Publish a successful response. A zero TTL leaves any prior entry alone.
    pub async fn source_cache_put(
        &self,
        kind: SourceCacheKind,
        key: &str,
        payload: &Value,
        now: i64,
        ttl_days: u64,
    ) -> Result<()> {
        if ttl_days == 0 {
            return Ok(());
        }
        let expires_at = i64::try_from(ttl_days)
            .ok()
            .and_then(|days| days.checked_mul(86_400))
            .and_then(|seconds| now.checked_add(seconds))
            .context("source cache expiry exceeds the supported timestamp range")?;
        let revision = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(payload)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO source_cache (kind, cache_key, payload, revision, expires_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (kind, cache_key) DO UPDATE SET payload = excluded.payload,
                    revision = excluded.revision, expires_at = excluded.expires_at",
            )
            .bind(kind.name())
            .bind(key)
            .bind(payload)
            .bind(revision)
            .bind(expires_at)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    pub async fn source_cache_invalidate(
        &self,
        kind: SourceCacheKind,
        key: &str,
        revision: &str,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "DELETE FROM source_cache WHERE kind = $1 AND cache_key = $2 AND revision = $3",
            )
            .bind(kind.name())
            .bind(key)
            .bind(revision)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected() != 0)
        })
    }

    /// Delete one bounded page. Compare the selected revisions again when deleting:
    /// another transaction may have refreshed an entry after expiry selection.
    pub async fn source_cache_prune(&self, now: i64, limit: u32) -> Result<u64> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "WITH expired AS MATERIALIZED (
                    SELECT kind, cache_key, revision FROM source_cache WHERE expires_at <= $1
                    ORDER BY expires_at, kind, cache_key LIMIT $2
                 )
                 DELETE FROM source_cache
                 WHERE (kind, cache_key) IN (SELECT kind, cache_key FROM expired)
                   AND revision = (
                    SELECT e.revision FROM expired e
                    WHERE e.kind = source_cache.kind AND e.cache_key = source_cache.cache_key
                 )",
            )
            .bind(now)
            .bind(i64::from(limit))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected())
        })
    }
}
