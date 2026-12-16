use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use serde::Deserialize;

use super::{Pool, Store, inventory::publish, sidecars::path_key};
use crate::domain::{
    diagnostics::ArchiveDeletionPreview,
    inventory::{InventoryObservation, Publish},
};

#[derive(Deserialize)]
struct DeletionPreviews {
    #[serde(default)]
    deletion_previews: BTreeMap<String, ArchiveDeletionPreview>,
}

impl Store {
    pub(crate) async fn archive_selection_anchors(&self, job: &str) -> Result<BTreeSet<String>> {
        with_pool!(&self.pool, pool, {
            let paths: Vec<String> = sqlx::query_scalar(
                "SELECT path FROM file_intents WHERE job_id = $1
                 UNION SELECT original_path FROM job_move_receipts WHERE job_id = $1
                 UNION SELECT winner FROM archive_disposition_work WHERE job_id = $1
                 UNION SELECT path FROM job_items
                     WHERE job_id = $1 AND status IN ('updated', 'unchanged')",
            )
            .bind(job)
            .fetch_all(pool)
            .await?;
            Ok(paths.into_iter().collect())
        })
    }

    pub(crate) async fn archive_disposition_repairs(
        &self,
        root: &str,
        cancelled: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        with_pool!(&self.pool, pool, {
            Ok(sqlx::query_as(
                "SELECT d.job_id, d.winner FROM archive_disposition_work d
                 JOIN jobs j ON j.id = d.job_id AND j.root_key = d.root_key
                 WHERE d.root_key = $1 AND d.recovering
                   AND (d.job_id = $2 OR (CAST($2 AS TEXT) IS NULL AND
                        j.status IN ('cancelled', 'failed', 'interrupted', 'completed', 'partially_failed')))
                 ORDER BY d.job_id, d.winner",
            )
            .bind(root)
            .bind(cancelled)
            .fetch_all(pool)
            .await?)
        })
    }

    pub(crate) async fn archive_disposition(
        &self,
        job: &str,
        root: &str,
        winner: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            Ok(sqlx::query_scalar(
                "SELECT payload FROM archive_disposition_work
                 WHERE job_id = $1 AND root_key = $2 AND winner_key = $3 AND winner = $4",
            )
            .bind(job)
            .bind(root)
            .bind(path_key(winner))
            .bind(winner)
            .fetch_optional(pool)
            .await?)
        })
    }

    pub(super) async fn archive_deletion_previews(
        &self,
        root: &str,
        job: &str,
        winner: &str,
        loser: Option<&str>,
    ) -> Result<Vec<ArchiveDeletionPreview>> {
        let Some(payload) = self.archive_disposition(job, root, winner).await? else {
            return Ok(Vec::new());
        };
        let mut saved: DeletionPreviews = serde_json::from_str(&payload)?;
        Ok(if let Some(loser) = loser {
            saved.deletion_previews.remove(loser).into_iter().collect()
        } else {
            saved.deletion_previews.into_values().collect()
        })
    }

    pub(crate) async fn archive_disposition_winner(
        &self,
        job: &str,
        winner: &str,
    ) -> Result<Option<(String, String, bool)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query_as(
                "SELECT actual_path, status,
                        EXISTS (SELECT 1 FROM file_intents WHERE job_id = $1 AND path = $2)
                 FROM job_items WHERE job_id = $1 AND path = $2",
            )
            .bind(job)
            .bind(winner)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result)
        })
    }

    /// The checkpoint and its verified inventory observation commit together.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn save_archive_disposition(
        &self,
        job: &str,
        root: &str,
        winner: &str,
        previous: Option<&str>,
        payload: &str,
        recovering: bool,
        observation: Option<&InventoryObservation>,
        preview_changed: bool,
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            let sql = if previous.is_some() {
                "UPDATE archive_disposition_work SET payload = $5, recovering = $6
                 WHERE job_id = $1 AND root_key = $2 AND winner_key = $3
                   AND winner = $4 AND payload = $7"
            } else {
                "INSERT INTO archive_disposition_work (job_id, root_key, winner_key, winner, payload, recovering)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (job_id, winner_key) DO NOTHING"
            };
            let query = sqlx::query(sql)
                .bind(job)
                .bind(root)
                .bind(path_key(winner))
                .bind(winner)
                .bind(payload)
                .bind(recovering);
            let result = match previous {
                Some(previous) => query.bind(previous).execute(&mut *tx).await?,
                None => query.execute(&mut *tx).await?,
            };
            ensure!(
                result.rows_affected() == 1,
                "archive disposition checkpoint changed"
            );
            if let Some(observation) = observation {
                ensure!(
                    matches!(
                        publish(&mut tx, root, observation).await?,
                        Publish::Applied { .. }
                    ),
                    "archive disposition inventory observation changed"
                );
            }
            if preview_changed {
                sqlx::query(
                    "UPDATE jobs SET revision = revision + 1 WHERE id = $1 AND root_key = $2",
                )
                .bind(job)
                .bind(root)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
