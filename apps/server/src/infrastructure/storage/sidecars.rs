use anyhow::{Result, ensure};

use crate::{
    domain::diagnostics::{AttachmentResult, JobFileDetails},
    infrastructure::filesystem::FileIdentity,
};

use super::{Pool, Store, write_result_details};

pub(super) fn path_key(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

macro_rules! record_job_file_move {
    ($conn:expr, $job:expr, $original:expr, $source:expr, $target:expr, $identity:expr) => {{
        let recorded = sqlx::query(
            "INSERT INTO job_file_moves (job_id, input_key, original_path, source_path, target_path, identity)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (job_id, input_key) DO UPDATE SET target_path = excluded.target_path
             WHERE job_file_moves.original_path = excluded.original_path
               AND job_file_moves.source_path = excluded.source_path
               AND job_file_moves.target_path = excluded.target_path
               AND job_file_moves.identity = excluded.identity",
        )
        .bind($job)
        .bind($crate::infrastructure::storage::sidecars::path_key($original))
        .bind($original)
        .bind($source)
        .bind($target)
        .bind(serde_json::to_string($identity)?)
        .execute($conn)
        .await?
        .rows_affected();
        anyhow::ensure!(recorded == 1, "verified job move disagrees with the existing receipt");
    }};
}
pub(super) use record_job_file_move;

impl Store {
    /// Attach diagnostics after a verified result exists, independently of its status.
    pub async fn add_job_attachments(
        &self,
        job_id: &str,
        original: &str,
        attachments: &[AttachmentResult],
        partial_album: bool,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            // Serialize with result completion and with other sidecar writers.
            sqlx::query("UPDATE jobs SET revision = revision WHERE id = $1")
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT i.id, d.details FROM job_items i
                 LEFT JOIN job_file_details d ON d.result_id = i.id
                 WHERE i.job_id = $1 AND i.path = $2 LIMIT 2",
            )
            .bind(job_id)
            .bind(original)
            .fetch_all(&mut *tx)
            .await?;
            ensure!(
                rows.len() == 1,
                "expected one result for job {job_id} input {original:?}"
            );
            let (row_id, json) = &rows[0];
            let mut details = json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            merge_attachments(&mut details, attachments, partial_album);
            if write_result_details(&mut *tx, row_id, &details).await? {
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(job_id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Return the original input, actual source and final path of each verified move.
    pub async fn job_file_moves(
        &self,
        job_id: &str,
    ) -> Result<Vec<(String, String, String, FileIdentity)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT original_path, source_path, target_path, identity FROM job_file_moves
                 WHERE job_id = $1 ORDER BY original_path",
            )
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.into_iter()
                .map(|(original, source, target, identity)| {
                    Ok((original, source, target, serde_json::from_str(&identity)?))
                })
                .collect()
        })
    }

    pub async fn has_job_sidecars(&self, job_id: &str, directory: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let exists = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM job_sidecars
                 WHERE job_id = $1 AND directory_key = $2 AND directory = $3)",
            )
            .bind(job_id)
            .bind(path_key(directory))
            .bind(directory)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(exists)
        })
    }

    /// Freeze the first observed sidecars, even when the snapshot is empty.
    pub async fn save_job_sidecars(
        &self,
        job_id: &str,
        directory: &str,
        snapshot: &str,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let saved = sqlx::query(
                "INSERT INTO job_sidecars (job_id, directory_key, directory, snapshot)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (job_id, directory_key) DO NOTHING",
            )
            .bind(job_id)
            .bind(path_key(directory))
            .bind(directory)
            .bind(snapshot)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            tx.commit().await?;
            Ok(saved)
        })
    }

    pub async fn job_sidecars(
        &self,
        job_id: &str,
        directory: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT snapshot, checkpoint FROM job_sidecars
                 WHERE job_id = $1 AND directory_key = $2 AND directory = $3",
            )
            .bind(job_id)
            .bind(path_key(directory))
            .bind(directory)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    pub async fn next_job_sidecars(
        &self,
        job_id: &str,
        after: Option<&str>,
    ) -> Result<Option<(String, String, Option<String>)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT directory, snapshot, checkpoint FROM job_sidecars
                 WHERE job_id = $1 AND (CAST($2 AS TEXT) IS NULL OR directory > $2)
                 ORDER BY directory LIMIT 1",
            )
            .bind(job_id)
            .bind(after)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    pub async fn save_job_sidecar_checkpoint(
        &self,
        job_id: &str,
        directory: &str,
        previous: Option<&str>,
        payload: &str,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let saved = sqlx::query(
                "UPDATE job_sidecars SET checkpoint = $5
                 WHERE job_id = $1 AND directory_key = $2 AND directory = $3
                   AND checkpoint IS NOT DISTINCT FROM $4",
            )
            .bind(job_id)
            .bind(path_key(directory))
            .bind(directory)
            .bind(previous)
            .bind(payload)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            tx.commit().await?;
            Ok(saved)
        })
    }
}

pub(super) fn merge_attachments(
    details: &mut JobFileDetails,
    attachments: &[AttachmentResult],
    partial_album: bool,
) {
    for attachment in attachments {
        if !details.attachments.contains(attachment) {
            details.attachments.push(attachment.clone());
        }
    }
    details.partial_album |= partial_album;
}
