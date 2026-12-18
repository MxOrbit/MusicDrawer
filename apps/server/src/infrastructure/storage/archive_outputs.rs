use anyhow::Result;

use super::{Pool, Store, album_work::work_key};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveOutputRecord {
    pub source: String,
    pub proposed: String,
    pub target: String,
    /// Verified filesystem evidence, encoded by the output adapter.
    pub proof: String,
}

impl From<(String, String, String, String)> for ArchiveOutputRecord {
    fn from((source, proposed, target, proof): (String, String, String, String)) -> Self {
        Self {
            source,
            proposed,
            target,
            proof,
        }
    }
}

impl Store {
    pub(crate) async fn cleanup_copy_receipts(
        &self,
        root: &str,
        directory: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let parent_prefix = directory
            .rsplit_once('/')
            .map_or("", |(parent, _)| &directory[..parent.len() + 1]);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT source, target, proof FROM archive_outputs
                 WHERE root_key = $1 AND proof LIKE '%\"stages\":%'
                   AND ($2 = '' OR substr(target, 1, length($2) + 1) = $2 || '/'
                        OR (substr(target, 1, length($3)) = $3
                            AND substr(target, length($3) + 1) NOT LIKE '%/%'))",
            )
            .bind(root)
            .bind(directory)
            .bind(parent_prefix)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    pub async fn archive_outputs(
        &self,
        root: &str,
        source: &str,
        proposed: &str,
    ) -> Result<Vec<ArchiveOutputRecord>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut rows: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT source, proposed, target, proof FROM archive_outputs
                 WHERE root_key = $1 AND source = $2 AND proposed = $3 AND request_key = $4",
            )
            .bind(root)
            .bind(source)
            .bind(proposed)
            .bind(work_key(source, proposed))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.sort_unstable_by(|left, right| left.2.cmp(&right.2));
            Ok(rows.into_iter().map(ArchiveOutputRecord::from).collect())
        })
    }

    pub async fn archive_output(
        &self,
        root: &str,
        target: &str,
    ) -> Result<Option<ArchiveOutputRecord>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String, String)> = sqlx::query_as(
                "SELECT source, proposed, target, proof FROM archive_outputs
                 WHERE root_key = $1 AND target = $2 AND target_key = $3",
            )
            .bind(root)
            .bind(target)
            .bind(work_key("", target))
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row.map(ArchiveOutputRecord::from))
        })
    }

    /// Insert at the target path, or update only the exact record observed there.
    /// A retry succeeds when its requested record is already present.
    pub async fn save_archive_output(
        &self,
        root: &str,
        record: &ArchiveOutputRecord,
        previous: Option<&ArchiveOutputRecord>,
    ) -> Result<bool> {
        if previous.is_some_and(|previous| previous.target != record.target) {
            return Ok(false);
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let sql = if previous.is_some() {
                "UPDATE archive_outputs SET source = $3, proposed = $4, proof = $5, request_key = $7
                 WHERE root_key = $1 AND target = $2 AND target_key = $6
                   AND ((source = $8 AND proposed = $9 AND proof = $10)
                     OR (source = $3 AND proposed = $4 AND proof = $5))"
            } else {
                "INSERT INTO archive_outputs (root_key, target, source, proposed, proof, target_key, request_key)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (root_key, target_key) DO UPDATE SET proof = excluded.proof
                 WHERE archive_outputs.target = excluded.target
                   AND archive_outputs.source = excluded.source
                   AND archive_outputs.proposed = excluded.proposed
                   AND archive_outputs.proof = excluded.proof"
            };
            let mut query = sqlx::query(sql)
                .bind(root)
                .bind(&record.target)
                .bind(&record.source)
                .bind(&record.proposed)
                .bind(&record.proof)
                .bind(work_key("", &record.target))
                .bind(work_key(&record.source, &record.proposed));
            if let Some(previous) = previous {
                query = query
                    .bind(&previous.source)
                    .bind(&previous.proposed)
                    .bind(&previous.proof);
            }
            let saved = query.execute(&mut *tx).await?.rows_affected() == 1;
            tx.commit().await?;
            Ok(saved)
        })
    }

    pub async fn forget_archive_output(
        &self,
        root: &str,
        record: &ArchiveOutputRecord,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let removed = sqlx::query(
                "DELETE FROM archive_outputs
                 WHERE root_key = $1 AND target = $2 AND source = $3 AND proposed = $4 AND proof = $5
                   AND target_key = $6",
            )
            .bind(root)
            .bind(&record.target)
            .bind(&record.source)
            .bind(&record.proposed)
            .bind(&record.proof)
            .bind(work_key("", &record.target))
            .execute(&mut *tx)
            .await?
            .rows_affected() == 1;
            tx.commit().await?;
            Ok(removed)
        })
    }

    /// Iterate by fixed-width digest so deep paths fit PostgreSQL indexes.
    /// Pass the last returned target even if its receipt was just removed.
    pub async fn archive_output_page(
        &self,
        root: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ArchiveOutputRecord>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = sqlx::QueryBuilder::new(
                "SELECT source, proposed, target, proof FROM archive_outputs WHERE root_key = ",
            );
            query.push_bind(root);
            if let Some(after) = after {
                query
                    .push(" AND target_key > ")
                    .push_bind(work_key("", after));
            }
            query
                .push(" ORDER BY target_key LIMIT ")
                .push_bind(i64::from(limit));
            let rows: Vec<(String, String, String, String)> =
                query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(ArchiveOutputRecord::from).collect())
        })
    }
}
