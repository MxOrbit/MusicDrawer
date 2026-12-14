use std::collections::HashMap;

use anyhow::{Result, ensure};
use sqlx::QueryBuilder;

use super::{ManagedLink, Pool, Store};
use crate::domain::{
    duplicates::{DuplicateEvidence, DuplicateGroup, DuplicateState},
    inventory::{InventoryInput, InventoryObservation, ObservationChange, Publish},
};

const BATCH_SIZE: usize = 128;

macro_rules! mark_deleted_items {
    ($tx:expr, $job_id:expr, $deleted:expr) => {{
        for removed in $deleted.chunks(BATCH_SIZE) {
            // A deletion changes the row's primary outcome, but the original
            // comparison still ran without this evidence. Use the same
            // secondary-reason index as the album results, in this transaction.
            let mut reasons = QueryBuilder::new(
                "INSERT INTO job_album_actions (result_id, reason)
                 SELECT id, reason FROM job_items
                 WHERE reason IN ('fingerprint_unavailable_for_file', 'lyrics_unverified')
                   AND job_id = ",
            );
            reasons.push_bind($job_id).push(" AND actual_path IN (");
            let mut paths = reasons.separated(", ");
            for path in removed {
                paths.push_bind(path);
            }
            paths.push_unseparated(") ON CONFLICT (result_id, reason) DO NOTHING");
            reasons.build().execute($tx).await?;
            let mut query = QueryBuilder::new(
                "UPDATE job_items SET status = 'updated', actual_path = '', reason = 'duplicate_deleted'
                 WHERE actual_path <> '' AND job_id = ",
            );
            query.push_bind($job_id).push(" AND actual_path IN (");
            let mut paths = query.separated(", ");
            for path in removed {
                paths.push_bind(path);
            }
            paths.push_unseparated(")");
            query.build().execute($tx).await?;
        }
    }};
}

fn stored_group(group: &DuplicateGroup) -> Result<String> {
    let mut body = serde_json::to_value(group)?;
    if let Some(files) = body["files"].as_array_mut() {
        for file in files {
            if let Some(file) = file.as_object_mut() {
                file.remove("media");
            }
        }
    }
    Ok(serde_json::to_string(&body)?)
}

macro_rules! publish_removals {
    ($tx:expr, $root:expr, $job:expr, $paths:expr, $files:expr, $links:expr) => {{
        for file in $files.iter().filter(|file| $paths.contains(&file.path)) {
            let observation = InventoryObservation {
                path: file.path.clone(),
                expected: Some(file.file.clone()),
                change: ObservationChange::Missing,
            };
            if let Publish::Applied { file_id: Some(id), .. } =
                super::inventory::publish($tx, $root, &observation).await?
            {
                sqlx::query(
                    "INSERT INTO own_removals (root_key, path, file_id, job_id) VALUES ($1, $2, $3, $4)
                     ON CONFLICT (root_key, path) DO UPDATE SET file_id = excluded.file_id, job_id = excluded.job_id",
                )
                .bind($root)
                .bind(&file.path)
                .bind(id)
                .bind($job)
                .execute(&mut **$tx)
                .await?;
            }
        }
        for link in $links.iter().filter(|link| $paths.contains(&link.target_path)) {
            sqlx::query(
                "DELETE FROM managed_links WHERE root_key = $1 AND link_path = $2
                 AND target_path = $3 AND receipt = $4",
            )
            .bind($root)
            .bind(&link.link_path)
            .bind(&link.target_path)
            .bind(&link.receipt)
            .execute(&mut **$tx)
            .await?;
        }
    }};
}

impl Store {
    /// Initialize the comparison pass for a running duplicate scan.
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

    /// Publish the comparison groups and complete the scan in one transaction.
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
                    stored_group(group)?,
                    evidence,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let now = jiff::Timestamp::now().as_millisecond();
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let status: Option<String> = sqlx::query_scalar(
                "UPDATE jobs SET status = CASE
                    WHEN status = 'cancelled' OR cancel_requested = 1 THEN 'cancelled' ELSE 'completed' END,
                    reason = NULL, ended_at = $2
                 WHERE id = $1 AND kind = 'find_duplicates' AND status IN ('running', 'cancelled')
                 RETURNING status",
            )
            .bind(job_id)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            ensure!(status.is_some(), "duplicate scan is not running");
            clear_job_failure!(&mut *tx, job_id);
            super::statistics::finalize_job_statistics!(&mut *tx, job_id, now);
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
        self.filtered_duplicate_groups(job_id, filter, false, offset, limit)
            .await
    }

    pub(crate) async fn filtered_duplicate_groups(
        &self,
        job_id: &str,
        filter: Option<bool>,
        timed_out: bool,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<DuplicateGroup>> {
        let predicate = match filter {
            None => "",
            Some(false) => " AND has_strict = 1",
            Some(true) => " AND has_weak = 1",
        };
        let rows = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query =
                QueryBuilder::new("SELECT group_json FROM duplicate_groups WHERE job_id = ");
            query.push_bind(job_id).push(predicate);
            if timed_out {
                query.push(match &self.pool {
                    Pool::Sqlite(_) => " AND json_extract(group_json, '$.deletion_timed_out') = 1",
                    Pool::Postgres(_) => {
                        " AND CAST(group_json AS JSONB) ->> 'deletion_timed_out' = 'true'"
                    }
                });
            }
            query
                .push(" ORDER BY group_id LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            let groups: Vec<String> = query.build_query_scalar().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            groups
        });
        let mut groups: Vec<DuplicateGroup> = rows
            .iter()
            .map(|group| serde_json::from_str(group))
            .collect::<std::result::Result<_, _>>()?;
        let root = self.root_key(job_id).await?;
        self.hydrate_duplicate_groups(root.as_deref(), &mut groups)
            .await?;
        Ok(groups)
    }

    pub async fn duplicate_group(
        &self,
        job_id: &str,
        id: &str,
    ) -> Result<Option<(DuplicateGroup, String)>> {
        let row = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT group_json, evidence FROM duplicate_groups WHERE job_id = $1 AND group_id = $2",
            )
            .bind(job_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row
        });
        let Some((group, evidence)) = row else {
            return Ok(None);
        };
        let mut group = serde_json::from_str(&group)?;
        self.hydrate_duplicate_group(self.root_key(job_id).await?.as_deref(), &mut group)
            .await?;
        Ok(Some((group, evidence)))
    }

    pub(crate) async fn hydrate_duplicate_group(
        &self,
        root: Option<&str>,
        group: &mut DuplicateGroup,
    ) -> Result<()> {
        self.hydrate_duplicate_groups(root, std::slice::from_mut(group))
            .await
    }

    async fn hydrate_duplicate_groups(
        &self,
        root: Option<&str>,
        groups: &mut [DuplicateGroup],
    ) -> Result<()> {
        let Some(root) = root else { return Ok(()) };
        let ids = groups
            .iter()
            .flat_map(|group| &group.files)
            .filter_map(|file| file.file_id.clone())
            .collect::<Vec<_>>();
        let media = self
            .inventory_records(root, &ids)
            .await?
            .into_iter()
            .filter_map(|record| record.media.map(|media| (record.id, media)))
            .collect::<HashMap<_, _>>();
        for file in groups.iter_mut().flat_map(|group| &mut group.files) {
            file.media = file
                .file_id
                .as_ref()
                .and_then(|id| media.get(id))
                .cloned()
                .unwrap_or_default();
        }
        Ok(())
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
        let payload = stored_group(group)?;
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
        self.save_duplicate_action_observed(
            job_id,
            id,
            payload,
            progress.map(|group| (group, group.deleted.as_slice())),
            (&[], &[]),
        )
        .await
    }

    pub(crate) async fn save_duplicate_action_observed(
        &self,
        job_id: &str,
        id: &str,
        payload: &str,
        progress: Option<(&DuplicateGroup, &[String])>,
        (files, links): (&[InventoryInput], &[ManagedLink]),
    ) -> Result<()> {
        let group_json = progress.map(|(group, _)| stored_group(group)).transpose()?;
        let root = self.root_key(job_id).await?.unwrap_or_default();
        with_inventory_write!(&self.pool, tx, pg, &root, {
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
            if let Some((_, deleted)) = progress {
                publish_removals!(&mut tx, &root, job_id, deleted, files, links);
                mark_deleted_items!(&mut *tx, job_id, deleted);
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
        self.finish_duplicate_action_inner(job_id, group, None)
            .await
    }

    pub(crate) async fn finish_duplicate_action_observed(
        &self,
        job_id: &str,
        group: &DuplicateGroup,
        files: &[InventoryInput],
        links: &[ManagedLink],
    ) -> Result<()> {
        self.finish_duplicate_action_inner(job_id, group, Some((files, links)))
            .await
    }

    async fn finish_duplicate_action_inner(
        &self,
        job_id: &str,
        group: &DuplicateGroup,
        observed: Option<(&[InventoryInput], &[ManagedLink])>,
    ) -> Result<()> {
        let state = match group.state {
            DuplicateState::Resolved => "resolved",
            DuplicateState::Conflict => "conflict",
            _ => anyhow::bail!("duplicate action is not final"),
        };
        let payload = stored_group(group)?;
        let root = self.root_key(job_id).await?.unwrap_or_default();
        with_inventory_write!(&self.pool, tx, pg, &root, {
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
                if let Some((files, links)) = observed {
                    publish_removals!(&mut tx, &root, job_id, group.deleted, files, links);
                } else {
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
                 JOIN jobs j ON j.id = g.job_id WHERE g.action IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM duplicate_queue q
                                    WHERE q.job_id = g.job_id AND q.group_id = g.group_id)
                   AND j.root_key = ",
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
