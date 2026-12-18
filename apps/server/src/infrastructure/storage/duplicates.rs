use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use sqlx::QueryBuilder;

use super::{Pool, Store};
use crate::{
    domain::{
        duplicates::{DuplicateEvidence, DuplicateGroup, DuplicateState},
        inventory::{InventoryInput, InventoryObservation, ObservationChange, Publish},
    },
    infrastructure::{audio::duplicates::ComparisonCache, discovery::FileObservation},
};

const BATCH_SIZE: usize = 128;
const MAX_ANALYSIS_BYTES: usize = 256 * 1024;

impl Store {
    pub(crate) async fn save_duplicate_audio_analysis(
        &self,
        root: &str,
        file_id: &str,
        observed: &FileObservation,
        analysis: &ComparisonCache,
    ) -> Result<()> {
        let payload = serde_json::to_string(analysis)?;
        if payload.len() > MAX_ANALYSIS_BYTES {
            return Ok(());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO duplicate_audio_analysis (file_id, identity, version, payload)
                 SELECT id, identity, version, $5 FROM inventory_files
                 WHERE root_key = $1 AND id = $2 AND identity = $3 AND version = $4
                   AND availability = 'available'
                 ON CONFLICT (file_id) DO UPDATE SET identity = excluded.identity,
                    version = excluded.version, payload = excluded.payload",
            )
            .bind(root)
            .bind(file_id)
            .bind(&observed.identity)
            .bind(&observed.version)
            .bind(&payload)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }
}

pub(crate) struct DuplicateRequest {
    pub(crate) root: String,
    pub(crate) job: String,
    pub(crate) group: DuplicateGroup,
    pub(crate) request: String,
    pub(crate) checkpoint: Option<String>,
    pub(crate) started: bool,
}

pub(crate) struct DuplicateReceipt {
    pub(super) root: String,
    pub(super) group: DuplicateGroup,
}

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
    // Current media is hydrated from inventory, independently of the scan evidence.
    let mut body = group.clone();
    for file in &mut body.files {
        file.media = Default::default();
    }
    Ok(serde_json::to_string(&body)?)
}

macro_rules! publish_removals {
    ($tx:expr, $root:expr, $job:expr, $paths:expr, $files:expr) => {{
        for file in $files.iter().filter(|file| $paths.contains(&file.path)) {
            let observation = InventoryObservation {
                path: file.path.clone(),
                expected: Some(file.file.clone()),
                change: ObservationChange::Missing,
            };
            if let Publish::Applied {
                file_id: Some(id), ..
            } = super::inventory::publish($tx, $root, &observation).await?
            {
                record_own_removal!(&mut **$tx, $root, &file.path, id, $job);
            }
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
                    WHEN status = 'cancelled' OR cancel_requested = 1 THEN 'cancelled'
                    WHEN failed = 0 THEN 'completed'
                    WHEN updated + unchanged > 0 THEN 'partially_failed'
                    ELSE 'failed' END,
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
            delete_job_deferrals!(&mut *tx, job_id);
            if status.as_deref() == Some("cancelled") {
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
            let mut query = QueryBuilder::new(
                "SELECT j.root_key, g.group_json FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id WHERE g.job_id = ",
            );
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
            let groups: Vec<(String, String)> = query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            groups
        });
        let Some((root, _)) = rows.first() else {
            return Ok(Vec::new());
        };
        let mut groups: Vec<DuplicateGroup> = rows
            .iter()
            .map(|(_, group)| serde_json::from_str(group))
            .collect::<std::result::Result<_, _>>()?;
        self.hydrate_duplicate_groups(root, &mut groups).await?;
        Ok(groups)
    }

    pub async fn duplicate_group(
        &self,
        job_id: &str,
        id: &str,
    ) -> Result<Option<(DuplicateGroup, String)>> {
        let row = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String)> = sqlx::query_as(
                "SELECT j.root_key, g.group_json, g.evidence FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id WHERE g.job_id = $1 AND g.group_id = $2",
            )
            .bind(job_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row
        });
        let Some((root, group, evidence)) = row else {
            return Ok(None);
        };
        let mut group = serde_json::from_str(&group)?;
        self.hydrate_duplicate_group(&root, &mut group).await?;
        Ok(Some((group, evidence)))
    }

    pub(crate) async fn hydrate_duplicate_group(
        &self,
        root: &str,
        group: &mut DuplicateGroup,
    ) -> Result<()> {
        self.hydrate_duplicate_groups(root, std::slice::from_mut(group))
            .await
    }

    pub(crate) async fn duplicate_request(
        &self,
        operation: &str,
    ) -> Result<Option<DuplicateRequest>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String, String, Option<String>, bool)> =
                sqlx::query_as(
                    "SELECT j.root_key, q.job_id, g.group_json, q.request, g.action, q.started
                 FROM duplicate_queue q
                 JOIN duplicate_groups g ON q.job_id = g.job_id AND q.group_id = g.group_id
                 JOIN jobs j ON j.id = q.job_id WHERE q.id = $1",
                )
                .bind(operation)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            row.map(|(root, job, group, request, checkpoint, started)| {
                Ok(DuplicateRequest {
                    root,
                    job,
                    group: serde_json::from_str(&group)?,
                    request,
                    checkpoint,
                    started,
                })
            })
            .transpose()
        })
    }

    /// Read the group's receipt while the operation still owns its admission
    /// row. Also exposes the journal's progress when manual review is needed.
    pub async fn duplicate_request_group(&self, operation: &str) -> Result<Option<DuplicateGroup>> {
        let Some(mut request) = self.duplicate_request(operation).await? else {
            return Ok(None);
        };
        self.hydrate_duplicate_group(&request.root, &mut request.group)
            .await?;
        Ok(Some(request.group))
    }

    pub(crate) async fn committed_duplicate_result(
        &self,
        operation: &str,
    ) -> Result<Option<DuplicateGroup>> {
        let receipt: Option<(String, String)> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT j.root_key, g.group_json FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id WHERE g.completed_operation = $1",
            )
            .bind(operation)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row
        });
        let Some((root, payload)) = receipt else {
            return Ok(None);
        };
        let mut group = serde_json::from_str(&payload)?;
        self.hydrate_duplicate_group(&root, &mut group).await?;
        Ok(Some(group))
    }

    pub(crate) async fn render_duplicate_receipt(
        &self,
        receipt: &DuplicateReceipt,
    ) -> Result<DuplicateGroup> {
        let mut group = receipt.group.clone();
        self.hydrate_duplicate_group(&receipt.root, &mut group)
            .await?;
        Ok(group)
    }

    async fn hydrate_duplicate_groups(
        &self,
        root: &str,
        groups: &mut [DuplicateGroup],
    ) -> Result<()> {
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

    pub async fn keep_duplicate_group(&self, job_id: &str, group: &DuplicateGroup) -> Result<bool> {
        ensure!(group.state == DuplicateState::Kept, "invalid keep decision");
        let payload = stored_group(group)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE duplicate_groups SET state = 'kept', group_json = $3
                 WHERE job_id = $1 AND group_id = $2 AND state = 'open'
                   AND NOT EXISTS (SELECT 1 FROM duplicate_queue
                                   WHERE job_id = $1 AND group_id = $2 AND started)",
            )
            .bind(job_id)
            .bind(&group.id)
            .bind(&payload)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }

    pub async fn begin_duplicate_deletion(
        &self,
        operation: &str,
        job_id: &str,
        group: &DuplicateGroup,
        intent: &str,
    ) -> Result<bool> {
        ensure!(
            group.state == DuplicateState::Deleting,
            "invalid deletion state"
        );
        let payload = stored_group(group)?;
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let result = sqlx::query(
                "UPDATE duplicate_groups SET state = 'deleting', group_json = $3, action = $4
                 WHERE job_id = $1 AND group_id = $2 AND state = 'open'
                   AND EXISTS (SELECT 1 FROM duplicate_queue
                               WHERE id = $5 AND job_id = $1 AND group_id = $2 AND NOT started)",
            )
            .bind(job_id)
            .bind(&group.id)
            .bind(&payload)
            .bind(intent)
            .bind(operation)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query("UPDATE duplicate_queue SET started = TRUE WHERE id = $1")
                .bind(operation)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    pub async fn save_duplicate_action(
        &self,
        operation: &str,
        job_id: &str,
        id: &str,
        payload: &str,
        progress: Option<(&DuplicateGroup, &[String])>,
        files: &[InventoryInput],
    ) -> Result<()> {
        let group_json = progress.map(|(group, _)| stored_group(group)).transpose()?;
        let root = self
            .root_key(job_id)
            .await?
            .context("missing duplicate job")?;
        with_inventory_write!(&self.pool, tx, pg, &root, {
            let result = sqlx::query(
                "UPDATE duplicate_groups SET action = $3, group_json = COALESCE($4, group_json)
                 WHERE job_id = $1 AND group_id = $2 AND state = 'deleting'
                   AND EXISTS (SELECT 1 FROM duplicate_queue
                               WHERE id = $5 AND job_id = $1 AND group_id = $2 AND started)",
            )
            .bind(job_id)
            .bind(id)
            .bind(payload)
            .bind(group_json)
            .bind(operation)
            .execute(&mut *tx)
            .await?;
            ensure!(
                result.rows_affected() == 1,
                "duplicate action is not pending"
            );
            if let Some((_, deleted)) = progress {
                publish_removals!(&mut tx, &root, job_id, deleted, files);
                mark_deleted_items!(&mut *tx, job_id, deleted);
                if !deleted.is_empty() {
                    sqlx::query("UPDATE duplicate_queue SET busy_wait = NULL WHERE id = $1")
                        .bind(operation)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn finish_duplicate_action(
        &self,
        operation: &str,
        job_id: &str,
        group: &DuplicateGroup,
        files: &[InventoryInput],
    ) -> Result<()> {
        let state = match group.state {
            DuplicateState::Resolved => "resolved",
            DuplicateState::Conflict => "conflict",
            _ => anyhow::bail!("duplicate action is not final"),
        };
        let payload = stored_group(group)?;
        let root = self
            .root_key(job_id)
            .await?
            .context("missing duplicate job")?;
        with_inventory_write!(&self.pool, tx, pg, &root, {
            let result = sqlx::query(
                "UPDATE duplicate_groups SET state = $3, group_json = $4, action = NULL,
                    completed_operation = $5
                 WHERE job_id = $1 AND group_id = $2 AND state = 'deleting'
                   AND EXISTS (SELECT 1 FROM duplicate_queue
                               WHERE id = $5 AND job_id = $1 AND group_id = $2 AND started)",
            )
            .bind(job_id)
            .bind(&group.id)
            .bind(state)
            .bind(&payload)
            .bind(operation)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                let stored: Option<String> = sqlx::query_scalar(
                    "SELECT group_json FROM duplicate_groups
                     WHERE job_id = $1 AND group_id = $2 AND state = $3 AND completed_operation = $4",
                )
                .bind(job_id)
                .bind(&group.id)
                .bind(state)
                .bind(operation)
                .fetch_optional(&mut *tx)
                .await?;
                ensure!(
                    stored.as_deref() == Some(&payload),
                    "duplicate action is not pending"
                );
            } else {
                mark_deleted_items!(&mut *tx, job_id, group.deleted);
                publish_removals!(&mut tx, &root, job_id, group.deleted, files);
            }
            tx.commit().await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::domain::media::Media;

    #[tokio::test]
    async fn an_initialized_database_adds_the_cache_and_fences_stale_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = format!("sqlite://{}", temp.path().join("library.db").display());
        let old = Store::connect(&url).await?;
        with_pool!(&old.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query("DROP TABLE duplicate_audio_analysis")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        drop(old);
        let store = Store::connect(&url).await?;
        let observe = |version: &str, expected| InventoryObservation {
            path: "song.wav".into(),
            expected,
            change: ObservationChange::Read {
                identity: "physical-file".into(),
                version: version.into(),
                media: Media::default(),
            },
        };
        let root = "cache-test";
        store.observe_file(root, &observe("old", None)).await?;
        let old = store
            .inventory_path(root, "song.wav")
            .await?
            .context("initial file")?;
        let proof = serde_json::from_value::<ComparisonCache>(serde_json::json!({
            "algorithm": 1, "extension": "wav", "bytes": "test-digest"
        }))?;
        let old_observed = FileObservation {
            identity: old.identity.clone(),
            version: old.version.clone(),
            changed: (0, 0),
            lyrics: None,
        };
        store
            .save_duplicate_audio_analysis(root, &old.id, &old_observed, &proof)
            .await?;
        assert!(
            store
                .inventory_read_for_comparison(root, "song.wav")
                .await?
                .analysis
                .is_some()
        );
        store
            .observe_file(root, &observe("new", Some(old.clone())))
            .await?;
        let current = store
            .inventory_path(root, "song.wav")
            .await?
            .context("changed file")?;
        let current_observed = FileObservation {
            version: current.version.clone(),
            ..old_observed.clone()
        };
        assert!(
            store
                .inventory_read_for_comparison(root, "song.wav")
                .await?
                .analysis
                .is_none()
        );
        store
            .save_duplicate_audio_analysis(root, &current.id, &current_observed, &proof)
            .await?;
        store
            .save_duplicate_audio_analysis(root, &old.id, &old_observed, &proof)
            .await?;
        assert!(
            store
                .inventory_read_for_comparison(root, "song.wav")
                .await?
                .analysis
                .is_some()
        );
        Ok(())
    }
}
