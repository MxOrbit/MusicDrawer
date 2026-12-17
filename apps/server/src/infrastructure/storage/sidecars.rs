use anyhow::{Result, ensure};
use sqlx::QueryBuilder;

use crate::{
    domain::diagnostics::{AttachmentResult, JobFileDetails},
    infrastructure::filesystem::{FileIdentity, FileObservation},
};

use super::{Pool, Store, write_result_details};

pub(super) fn path_key(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

pub(crate) struct SidecarMove {
    pub(crate) original: String,
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) identity: FileIdentity,
}

impl SidecarMove {
    fn decode(
        (original, source, target, input, output): (String, String, String, String, Option<String>),
    ) -> Result<Self> {
        let identity = match output {
            Some(value) => serde_json::from_str::<FileObservation>(&value)?.identity,
            None => serde_json::from_str(&input)?,
        };
        Ok(Self {
            original,
            source,
            target,
            identity,
        })
    }
}

impl Store {
    pub(crate) async fn completed_sidecar_output_paths(
        &self,
        job: &str,
        original: &str,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT i.links, d.details FROM job_items i
                 LEFT JOIN job_file_details d ON d.result_id = i.id
                 WHERE i.job_id = $1 AND i.path = $2 AND i.status IN ('updated', 'unchanged')
                   AND NOT EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = $1 AND f.path = $2)",
            )
            .bind(job)
            .bind(original)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            let Some((links, details)) = row else {
                return Ok(Vec::new());
            };
            let mut paths = serde_json::from_str::<Vec<String>>(&links)?;
            if let Some(details) = details {
                paths.extend(serde_json::from_str::<JobFileDetails>(&details)?.copies);
            }
            paths.sort_unstable();
            paths.dedup();
            Ok(paths)
        })
    }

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
            let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
                "SELECT original_path, old_path, actual_path, identity, output_observation
                 FROM job_move_receipts WHERE job_id = $1 AND old_path <> actual_path
                 ORDER BY original_path",
            )
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.into_iter()
                .map(|row| {
                    let SidecarMove {
                        original,
                        source,
                        target,
                        identity,
                    } = SidecarMove::decode(row)?;
                    Ok((original, source, target, identity))
                })
                .collect()
        })
    }

    pub(crate) async fn completed_sidecar_moves(
        &self,
        job: &str,
        originals: &[String],
    ) -> Result<Vec<SidecarMove>> {
        with_pool!(&self.pool, pool, {
            let mut moves = Vec::new();
            for page in originals.chunks(128) {
                let mut query = QueryBuilder::new(
                    "SELECT r.original_path, r.old_path, r.actual_path, r.identity, r.output_observation
                     FROM job_move_receipts r JOIN job_items i
                        ON i.job_id = r.job_id AND i.path = r.original_path AND i.actual_path = r.actual_path
                     WHERE r.job_id = ",
                );
                query.push_bind(job).push(
                    " AND r.old_path <> r.actual_path AND i.status IN ('updated', 'unchanged')
                      AND NOT EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = r.job_id AND f.path = r.original_path)
                      AND r.input_key IN (",
                );
                for path in page {
                    // Path keys are the job's indexed stable inputs.
                    query.push_bind(path_key(path)).push(", ");
                }
                query.push("NULL)");
                let mut tx = pool.begin().await?;
                let rows = query
                    .build_query_as()
                    .persistent(false)
                    .fetch_all(&mut *tx)
                    .await?;
                tx.commit().await?;
                moves.extend(
                    rows.into_iter()
                        .map(SidecarMove::decode)
                        .collect::<Result<Vec<_>>>()?,
                );
            }
            Ok(moves)
        })
    }

    pub(crate) async fn completed_sidecar_move_from_source(
        &self,
        job: &str,
        root: &str,
        source: &str,
        identity: &FileIdentity,
    ) -> Result<Option<SidecarMove>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT r.original_path, r.old_path, r.actual_path, r.identity, r.output_observation
                 FROM job_move_receipts r JOIN job_items i
                    ON i.job_id = r.job_id AND i.path = r.original_path AND i.actual_path = r.actual_path
                 WHERE r.root_key = $1 AND r.source_key = $2 AND r.identity = $3
                   AND r.job_id = $4 AND r.old_path = $5 AND r.old_path <> r.actual_path
                   AND i.status IN ('updated', 'unchanged')
                   AND NOT EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = r.job_id AND f.path = r.original_path)",
            )
            .bind(root)
            .bind(path_key(source))
            .bind(serde_json::to_string(identity)?)
            .bind(job)
            .bind(source)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.map(SidecarMove::decode).transpose()
        })
    }

    /// Read the verified departures from this physical source subtree once no
    /// file intent can still be completing one of those moves.
    pub(crate) async fn settled_sidecar_departures(
        &self,
        job: &str,
        directory: &str,
    ) -> Result<Option<Vec<SidecarMove>>> {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM file_intents i WHERE i.job_id = $1 AND (
                        substr(i.path, 1, length($2)) = $2
                        OR substr(i.inventory_source, 1, length($2)) = $2
                    )
                )",
            )
            .bind(job)
            .bind(&prefix)
            .fetch_one(&mut *tx)
            .await?;
            if pending {
                tx.commit().await?;
                return Ok(None);
            }
            let rows = sqlx::query_as(
                "SELECT r.original_path, r.old_path, r.actual_path, r.identity,
                        r.output_observation, i.path IS NOT NULL
                 FROM job_move_receipts r LEFT JOIN file_intents i
                   ON i.job_id = r.job_id AND i.path = r.original_path
                 WHERE r.job_id = $1 AND r.old_path <> r.actual_path
                   AND substr(r.old_path, 1, length($2)) = $2 ORDER BY r.original_path",
            )
            .bind(job)
            .bind(&prefix)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            let mut moves = Vec::with_capacity(rows.len());
            for (original, source, target, identity, output, pending) in rows {
                if pending {
                    return Ok(None);
                }
                moves.push(SidecarMove::decode((
                    original, source, target, identity, output,
                ))?);
            }
            Ok(Some(moves))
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

    /// An unexecuted donor snapshot follows the selection that authorized it.
    pub(crate) async fn replace_job_sidecar_snapshot(
        &self,
        job_id: &str,
        directory: &str,
        snapshot: &str,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            sqlx::query(
                "INSERT INTO job_sidecars (job_id, directory_key, directory, snapshot)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (job_id, directory_key) DO UPDATE SET snapshot = excluded.snapshot
                 WHERE job_sidecars.directory = excluded.directory AND job_sidecars.checkpoint IS NULL
                   AND job_sidecars.snapshot <> excluded.snapshot",
            )
            .bind(job_id)
            .bind(path_key(directory))
            .bind(directory)
            .bind(snapshot)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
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
