use anyhow::{Result, ensure};
use sqlx::QueryBuilder;

use super::{Pool, Store};
use crate::domain::duplicates::{DuplicateEvidence, DuplicateGroup, DuplicateState};

const BATCH_SIZE: usize = 128;

macro_rules! mark_deleted_items {
    ($tx:expr, $job_id:expr, $deleted:expr) => {{
        for removed in $deleted.chunks(BATCH_SIZE) {
            let mut query = QueryBuilder::new(
                "UPDATE job_items SET status = 'updated', actual_path = '', reason = 'duplicate_deleted'
                 WHERE actual_path <> '' AND job_id = ",
            );
            query.push_bind($job_id).push(" AND path IN (");
            let mut paths = query.separated(", ");
            for path in removed {
                paths.push_bind(path);
            }
            paths.push_unseparated(")");
            query.build().execute($tx).await?;
        }
    }};
}

impl Store {
    /// Clear partial per-file outcomes before rescanning an interrupted job.
    pub async fn reset_duplicate_scan(&self, job_id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE jobs SET updated = 0, unchanged = 0, skipped = 0, failed = 0,
                 missing_tags = 0, reason = NULL
                 WHERE id = $1 AND kind = 'find_duplicates' AND status = 'running'",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            ensure!(result.rows_affected() == 1, "duplicate scan is not running");
            sqlx::query("DELETE FROM job_items WHERE job_id = $1")
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    /// Publish all results and complete the scan in one transaction.
    pub async fn publish_duplicate_groups(
        &self,
        job_id: &str,
        groups: &[(DuplicateGroup, String)],
    ) -> Result<()> {
        let rows = groups
            .iter()
            .map(|(group, evidence)| {
                ensure!(
                    group.state == DuplicateState::Open,
                    "new duplicate group is not open"
                );
                let has_strict = group.pairs.iter().any(|pair| {
                    matches!(
                        pair.evidence,
                        DuplicateEvidence::IdenticalFile | DuplicateEvidence::IdenticalPcm
                    )
                });
                let has_weak = group
                    .pairs
                    .iter()
                    .any(|pair| matches!(pair.evidence, DuplicateEvidence::SimilarAudio));
                Ok((
                    &group.id,
                    i64::from(has_strict),
                    i64::from(has_weak),
                    serde_json::to_string(group)?,
                    evidence,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET status = CASE
                    WHEN status = 'cancelled' OR cancel_requested = 1 THEN 'cancelled' ELSE 'completed' END,
                    reason = NULL
                 WHERE id = $1 AND kind = 'find_duplicates' AND status IN ('running', 'cancelled')
                 RETURNING status",
            )
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
            ensure!(status.is_some(), "duplicate scan is not running");
            super::statistics::finalize_job_statistics!(
                &mut *tx,
                job_id,
                jiff::Timestamp::now().as_millisecond()
            );
            if status.as_deref() == Some("cancelled") {
                delete_job_deferrals!(&mut *tx, job_id);
                tx.commit().await?;
                return Ok(());
            }
            sqlx::query("DELETE FROM duplicate_groups WHERE job_id = $1")
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            for batch in rows.chunks(BATCH_SIZE) {
                let mut query = QueryBuilder::new(
                    "INSERT INTO duplicate_groups
                     (job_id, group_id, has_strict, has_weak, group_json, evidence, state) ",
                );
                query.push_values(batch, |mut row, (id, strict, weak, group, evidence)| {
                    row.push_bind(job_id)
                        .push_bind(id)
                        .push_bind(*strict)
                        .push_bind(*weak)
                        .push_bind(group)
                        .push_bind(evidence)
                        .push("'open'");
                });
                query.build().execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn duplicate_groups(
        &self,
        job_id: &str,
        filter: Option<bool>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<DuplicateGroup>> {
        let predicate = match filter {
            None => "",
            Some(false) => " AND has_strict = 1",
            Some(true) => " AND has_weak = 1",
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query =
                QueryBuilder::new("SELECT group_json FROM duplicate_groups WHERE job_id = ");
            query
                .push_bind(job_id)
                .push(predicate)
                .push(" ORDER BY group_id LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            let groups: Vec<String> = query.build_query_scalar().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            groups
                .iter()
                .map(|group| Ok(serde_json::from_str(group)?))
                .collect()
        })
    }

    pub async fn duplicate_group(
        &self,
        job_id: &str,
        id: &str,
    ) -> Result<Option<(DuplicateGroup, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT group_json, evidence FROM duplicate_groups WHERE job_id = $1 AND group_id = $2",
            )
            .bind(job_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.map(|(group, evidence)| Ok((serde_json::from_str(&group)?, evidence)))
                .transpose()
        })
    }

    pub async fn begin_duplicate_action(
        &self,
        job_id: &str,
        id: &str,
        group: &DuplicateGroup,
        intent: Option<&str>,
    ) -> Result<bool> {
        ensure!(group.id == id, "duplicate group id mismatch");
        let state = match (group.state, intent) {
            (DuplicateState::Kept, None) => "kept",
            (DuplicateState::Deleting, Some(_)) => "deleting",
            _ => anyhow::bail!("invalid duplicate action"),
        };
        let payload = serde_json::to_string(group)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE duplicate_groups SET state = $3, group_json = $4, action = $5
                 WHERE job_id = $1 AND group_id = $2 AND state = 'open'",
            )
            .bind(job_id)
            .bind(id)
            .bind(state)
            .bind(&payload)
            .bind(intent)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }

    pub async fn save_duplicate_action(
        &self,
        job_id: &str,
        id: &str,
        payload: &str,
        progress: Option<&DuplicateGroup>,
    ) -> Result<()> {
        let group_json = progress.map(serde_json::to_string).transpose()?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE duplicate_groups SET action = $3, group_json = COALESCE($4, group_json)
                 WHERE job_id = $1 AND group_id = $2 AND state = 'deleting'",
            )
            .bind(job_id)
            .bind(id)
            .bind(payload)
            .bind(group_json)
            .execute(&mut *tx)
            .await?;
            ensure!(
                result.rows_affected() == 1,
                "duplicate action is not pending"
            );
            if let Some(progress) = progress {
                mark_deleted_items!(&mut *tx, job_id, progress.deleted);
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn finish_duplicate_action(
        &self,
        job_id: &str,
        group: &DuplicateGroup,
    ) -> Result<()> {
        let state = match group.state {
            DuplicateState::Resolved => "resolved",
            DuplicateState::Conflict => "conflict",
            _ => anyhow::bail!("duplicate action is not final"),
        };
        let payload = serde_json::to_string(group)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE duplicate_groups SET state = $3, group_json = $4, action = NULL
                 WHERE job_id = $1 AND group_id = $2 AND state = 'deleting'",
            )
            .bind(job_id)
            .bind(&group.id)
            .bind(state)
            .bind(&payload)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                let stored: Option<String> = sqlx::query_scalar(
                    "SELECT group_json FROM duplicate_groups
                     WHERE job_id = $1 AND group_id = $2 AND state = $3",
                )
                .bind(job_id)
                .bind(&group.id)
                .bind(state)
                .fetch_optional(&mut *tx)
                .await?;
                ensure!(
                    stored.as_deref() == Some(&payload),
                    "duplicate action is not pending"
                );
            } else {
                mark_deleted_items!(&mut *tx, job_id, group.deleted);
                for removed in group.deleted.chunks(BATCH_SIZE) {
                    let mut query = QueryBuilder::new(
                        "DELETE FROM managed_links WHERE root_key = (SELECT root_key FROM jobs WHERE id = ",
                    );
                    query.push_bind(job_id).push(") AND target_path IN (");
                    let mut paths = query.separated(", ");
                    for path in removed {
                        paths.push_bind(path);
                    }
                    paths.push_unseparated(")");
                    query.build().execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Return one pending deletion on the active root in (job_id, group_id) order.
    pub async fn next_duplicate_action(
        &self,
        root: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new(
                "SELECT g.job_id, g.group_id, g.action FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id WHERE g.action IS NOT NULL AND j.root_key = ",
            );
            query.push_bind(root);
            if let Some((job_id, group_id)) = after {
                query
                    .push(" AND (g.job_id, g.group_id) > (")
                    .push_bind(job_id)
                    .push(", ")
                    .push_bind(group_id)
                    .push(")");
            }
            query.push(" ORDER BY g.job_id, g.group_id LIMIT 1");
            let row = query.build_query_as().fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(row)
        })
    }
}
