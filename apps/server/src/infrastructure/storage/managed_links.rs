use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Pool, Store};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedLink {
    pub link_path: String,
    pub target_path: String,
    pub receipt: String,
}

impl From<(String, String, String)> for ManagedLink {
    fn from((link_path, target_path, receipt): (String, String, String)) -> Self {
        Self {
            link_path,
            target_path,
            receipt,
        }
    }
}

impl Store {
    /// Return one terminal link repair after the optional (job ID, path) cursor.
    pub async fn next_link_repair(
        &self,
        root_key: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Use primary-key lookups driven by remaining intents so an empty
            // intent table never requires traversing job history.
            let mut query = sqlx::QueryBuilder::new(
                "SELECT f.job_id, f.path, f.payload FROM file_intents f
                 WHERE (SELECT j.root_key FROM jobs j
                        WHERE j.id = f.job_id AND j.status IN ('completed', 'failed', 'cancelled')) = ",
            );
            query.push_bind(root_key).push(
                " AND EXISTS (SELECT 1 FROM job_items i
                             WHERE i.job_id = f.job_id AND i.path = f.path
                               AND i.reason = 'album_link_pending')",
            );
            if let Some((job_id, path)) = after {
                query
                    .push(" AND (f.job_id, f.path) > (")
                    .push_bind(job_id)
                    .push(", ")
                    .push_bind(path)
                    .push(")");
            }
            query.push(" ORDER BY f.job_id, f.path LIMIT 1");
            let row = query.build_query_as().fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    pub async fn managed_links(
        &self,
        root_key: &str,
        target_path: &str,
    ) -> Result<Vec<ManagedLink>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT link_path, target_path, receipt FROM managed_links
                 WHERE root_key = $1 AND target_path = $2 ORDER BY link_path",
            )
            .bind(root_key)
            .bind(target_path)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(ManagedLink::from).collect())
        })
    }

    pub async fn managed_link(
        &self,
        root_key: &str,
        link_path: &str,
    ) -> Result<Option<ManagedLink>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String)> = sqlx::query_as(
                "SELECT link_path, target_path, receipt FROM managed_links
                 WHERE root_key = $1 AND link_path = $2",
            )
            .bind(root_key)
            .bind(link_path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row.map(ManagedLink::from))
        })
    }

    /// Insert a new alias or replace the expected version at the same alias path.
    /// A retry succeeds if the requested value has already been saved.
    pub async fn save_managed_link(
        &self,
        root_key: &str,
        link: &ManagedLink,
        previous: Option<&ManagedLink>,
    ) -> Result<bool> {
        if previous.is_some_and(|previous| previous.link_path != link.link_path) {
            return Ok(false);
        }

        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let query = match previous {
                Some(previous) => sqlx::query(
                    "UPDATE managed_links SET target_path = $3, receipt = $4
                     WHERE root_key = $1 AND link_path = $2
                       AND ((target_path = $5 AND receipt = $6) OR
                            (target_path = $3 AND receipt = $4))",
                )
                .bind(root_key)
                .bind(&link.link_path)
                .bind(&link.target_path)
                .bind(&link.receipt)
                .bind(&previous.target_path)
                .bind(&previous.receipt),
                None => sqlx::query(
                    "INSERT INTO managed_links (root_key, link_path, target_path, receipt)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (root_key, link_path) DO UPDATE
                     SET receipt = excluded.receipt
                     WHERE managed_links.target_path = excluded.target_path
                       AND managed_links.receipt = excluded.receipt",
                )
                .bind(root_key)
                .bind(&link.link_path)
                .bind(&link.target_path)
                .bind(&link.receipt),
            };
            let result = query.execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }
}
