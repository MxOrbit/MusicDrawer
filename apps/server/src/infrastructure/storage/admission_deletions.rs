use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use anyhow::{Context, Result};

use super::{Pool, Store};

macro_rules! finish_duplicate_work {
    ($conn:expr, $op:expr, $status:expr, $detail:expr) => {{
        let conn = $conn;
        let operation: &str = $op;
        let status: $crate::domain::jobs::JobStatus = $status;
        let detail: Option<&str> = $detail;
        let pending: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT g.job_id, g.group_id, g.action, g.group_json FROM duplicate_groups g
             JOIN duplicate_queue q ON q.job_id = g.job_id AND q.group_id = g.group_id
             WHERE q.id = $1 AND g.action IS NOT NULL AND g.completed_operation IS NULL",
        )
        .bind(operation)
        .fetch_optional(&mut *conn)
        .await?;
        let retained = if let Some((job, group, action, previous)) = pending {
            let json = $crate::infrastructure::storage::admission_deletions::review_diagnostic(
                &previous, status, detail,
            )?;
            // The publication transaction can advance the journal or commit
            // its final result after the read above. Update only that snapshot.
            sqlx::query(
                "UPDATE duplicate_groups AS g SET group_json = $5
                 WHERE g.job_id = $1 AND g.group_id = $2 AND g.action = $3 AND g.group_json = $4
                   AND g.completed_operation IS NULL AND EXISTS (
                       SELECT 1 FROM duplicate_queue q WHERE q.id = $6
                           AND q.job_id = g.job_id AND q.group_id = g.group_id
                   )",
            )
            .bind(job)
            .bind(group)
            .bind(action)
            .bind(previous)
            .bind(json)
            .bind(operation)
            .execute(&mut *conn)
            .await?
            .rows_affected()
                == 1
        } else {
            false
        };
        if !retained {
            // Keep the reservation and work row if a newer journal is pending.
            sqlx::query(
                "DELETE FROM duplicate_queue AS q WHERE q.id = $1 AND NOT EXISTS (
                    SELECT 1 FROM duplicate_groups g WHERE g.job_id = q.job_id
                        AND g.group_id = q.group_id AND g.action IS NOT NULL
                )",
            )
            .bind(operation)
            .execute(&mut *conn)
            .await?;
        }
    }};
}
pub(super) use finish_duplicate_work;

pub(super) fn review_diagnostic(
    json: &str,
    status: crate::domain::jobs::JobStatus,
    detail: Option<&str>,
) -> Result<String> {
    let mut group: serde_json::Value = serde_json::from_str(json)?;
    let reason = detail.unwrap_or(if status == crate::domain::jobs::JobStatus::Cancelled {
        "Cancellation left a pending duplicate deletion checkpoint"
    } else {
        "Duplicate deletion ended with a pending checkpoint"
    });
    let prior = group["diagnostic"]["message"].as_str();
    let diagnostic = match prior {
        Some(message) if !reason.contains(message) => {
            format!("Manual verification required: {reason}. {message}")
        }
        _ => format!("Manual verification required: {reason}"),
    };
    group["diagnostic"] = serde_json::json!({"stage": "delete", "message": diagnostic});
    Ok(serde_json::to_string(&group)?)
}

impl Store {
    /// A quick scan must wait for the receipt if a removal or replacement
    /// can have changed the visible name before committing inventory updates.
    pub(crate) async fn deletion_in_progress(&self, root: &str, path: &str) -> Result<bool> {
        let selected: Vec<String> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let cleanup_pending: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM cleanup_targets t JOIN jobs j ON j.id = t.job_id
                    WHERE j.root_key = $1 AND t.checkpoint IS NOT NULL
                      AND (t.path = $2 OR SUBSTR($2, 1, LENGTH(t.path) + 1) = t.path || '/'
                           OR EXISTS (SELECT 1 FROM managed_links l WHERE l.root_key = $1
                               AND l.target_path = t.path AND l.link_path = $2)))",
            )
            .bind(root)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            if cleanup_pending {
                tx.commit().await?;
                return Ok(true);
            }
            let paths = sqlx::query_scalar(
                "SELECT d.paths FROM duplicate_queue d JOIN jobs j ON j.id = d.job_id
                 JOIN duplicate_groups g ON g.job_id = d.job_id AND g.group_id = d.group_id
                 WHERE g.action IS NOT NULL AND j.root_key = $1",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            paths
        });
        for paths in selected {
            if serde_json::from_str::<Vec<String>>(&paths)?
                .iter()
                .any(|name| name == path)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Confirmation joins the same FIFO as jobs. Keep the scan immutable and
    /// use its original group evidence again when the deletion reaches the front.
    pub async fn enqueue_deletion(
        &self,
        id: &str,
        root: &str,
        job: &str,
        group: &str,
        paths: &[String],
        request: &str,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let position = next_queue_position!(&mut *tx);
            let inserted = sqlx::query(
                "INSERT INTO duplicate_queue (id, position, job_id, group_id, paths, request)
                 SELECT $1, $2, g.job_id, g.group_id, $5, $6 FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id
                 WHERE g.job_id = $3 AND g.group_id = $4 AND g.state = 'open' AND j.root_key = $7
                 ON CONFLICT (job_id, group_id) DO NOTHING",
            )
            .bind(id)
            .bind(position)
            .bind(job)
            .bind(group)
            .bind(serde_json::to_string(paths)?)
            .bind(request)
            .bind(root)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            crate::infrastructure::storage::dispatch::insert_operation_work!(
                &mut *tx,
                id,
                "duplicate_delete"
            );
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn deletion_paths(&self, id: &str) -> Result<Option<(Vec<String>, bool)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths: Option<(String, bool)> =
                sqlx::query_as("SELECT paths, started FROM duplicate_queue WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            paths
                .map(|(paths, started)| Ok((serde_json::from_str(&paths)?, started)))
                .transpose()
        })
    }

    pub async fn deletion_checkpoint(&self, id: &str) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let checkpoint = sqlx::query_scalar(
                "SELECT g.action FROM duplicate_groups g JOIN duplicate_queue q
                   ON q.job_id = g.job_id AND q.group_id = g.group_id
                 WHERE q.id = $1 AND g.action IS NOT NULL",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(checkpoint)
        })
    }

    /// The caller has checked the exact checkpoint against disk and found no
    /// published file. Clear it while keeping the engine's admission position.
    /// When timed out, `started` with an open group records the outcome until
    /// the engine retires the row. Otherwise cancellation can win again.
    pub(crate) async fn clear_unpublished_duplicate_action(
        &self,
        id: &str,
        expected: Option<&str>,
        timed_out: bool,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let row: Option<(String, String, String)> = sqlx::query_as(
                "SELECT g.job_id, g.group_id, g.group_json FROM duplicate_groups g
                 JOIN duplicate_queue q ON q.job_id = g.job_id AND q.group_id = g.group_id
                 WHERE q.id = $1 AND g.state IN ('open', 'deleting')
                   AND g.action IS NOT DISTINCT FROM $2",
            )
            .bind(id)
            .bind(expected)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((job, group, json)) = row else {
                tx.rollback().await?;
                return Ok(false);
            };
            let mut json: serde_json::Value = serde_json::from_str(&json)?;
            json["state"] = "open".into();
            json["deletion_timed_out"] = timed_out.into();
            json.as_object_mut()
                .context("invalid duplicate group")?
                .remove("diagnostic");
            let changed = sqlx::query(
                "UPDATE duplicate_groups SET state = 'open', action = NULL, group_json = $4
                 WHERE job_id = $1 AND group_id = $2 AND state IN ('open','deleting')
                   AND action IS NOT DISTINCT FROM $3",
            )
            .bind(&job)
            .bind(&group)
            .bind(expected)
            .bind(serde_json::to_string(&json)?)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query("UPDATE duplicate_queue SET started = $2 WHERE id = $1")
                .bind(id)
                .bind(timed_out)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn observe_duplicate_wait(
        &self,
        id: &str,
        paths: &BTreeSet<PathBuf>,
        now: i64,
    ) -> Result<Option<i64>> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let stored: Option<Option<String>> =
                sqlx::query_scalar("SELECT busy_wait FROM duplicate_queue WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(stored) = stored else {
                tx.rollback().await?;
                return Ok(None);
            };
            let mut starts: BTreeMap<PathBuf, i64> = stored
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            starts.retain(|path, _| paths.contains(path));
            for path in paths {
                starts.entry(path.clone()).or_insert(now);
            }
            let next = serde_json::to_string(&starts)?;
            if stored.as_deref() != Some(&next) {
                sqlx::query("UPDATE duplicate_queue SET busy_wait = $2 WHERE id = $1")
                    .bind(id)
                    .bind(next)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(Some(starts.into_values().min().unwrap_or(now)))
        })
    }

    pub(crate) async fn cancel_deletion(&self, id: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let cancelled = sqlx::query(
                "DELETE FROM duplicate_queue WHERE id = $1 AND NOT started AND NOT EXISTS (
                    SELECT 1 FROM duplicate_groups g WHERE g.job_id = duplicate_queue.job_id
                    AND g.group_id = duplicate_queue.group_id AND g.action IS NOT NULL
                 )",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(cancelled.rows_affected() != 0)
        })
    }
}
