use anyhow::Result;

use super::{Pool, Store};
use crate::domain::admission::Scope;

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
                 WHERE d.started AND j.root_key = $1",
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
    pub(crate) async fn enqueue_deletion(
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
            close_merge_barriers!(&mut *tx, root, &Scope::deletion(paths));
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

    pub(crate) async fn deletion_checkpoint(&self, id: &str) -> Result<Option<String>> {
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

    pub(crate) async fn timeout_deletion(&self, id: &str, expected: Option<&str>) -> Result<bool> {
        self.reset_deletion(id, expected, true).await
    }

    /// The caller has checked the exact checkpoint against disk and found
    /// no staged file. Keep the FIFO position but allow cancellation again.
    pub(crate) async fn requeue_deletion(&self, id: &str, expected: Option<&str>) -> Result<bool> {
        self.reset_deletion(id, expected, false).await
    }

    async fn reset_deletion(
        &self,
        id: &str,
        expected: Option<&str>,
        timeout: bool,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let query = if timeout {
                "DELETE FROM duplicate_queue WHERE id = $1 RETURNING job_id, group_id"
            } else {
                "UPDATE duplicate_queue SET started = FALSE WHERE id = $1 AND started
                 RETURNING job_id, group_id"
            };
            let request: Option<(String, String)> = sqlx::query_as(query)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            let Some((job, group)) = request else {
                return Ok(false);
            };
            let row: Option<String> = sqlx::query_scalar(
                "SELECT group_json FROM duplicate_groups WHERE job_id = $1 AND group_id = $2
                 AND state IN ('open','deleting') AND action IS NOT DISTINCT FROM $3",
            )
            .bind(&job)
            .bind(&group)
            .bind(expected)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(row) = row else {
                return Ok(false);
            };
            let mut json: serde_json::Value = serde_json::from_str(&row)?;
            json["state"] = "open".into();
            json["deletion_timed_out"] = timeout.into();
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
                return Ok(false);
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    pub(crate) async fn claim_deletion(
        &self,
        id: &str,
    ) -> Result<Option<(String, String, String)>> {
        begin_write!(&self.pool, pool, tx, {
            let request = sqlx::query_as(
                "UPDATE duplicate_queue SET started = TRUE WHERE id = $1
                 RETURNING job_id, group_id, request",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(request)
        })
    }

    pub(crate) async fn cancel_deletion(&self, id: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let cancelled =
                sqlx::query("DELETE FROM duplicate_queue WHERE id = $1 AND NOT started")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(cancelled.rows_affected() != 0)
        })
    }

    /// A checkpoint takes precedence over an HTTP result, including an error
    /// returned while committing the last filesystem receipt.
    pub(crate) async fn release_deletion(&self, id: &str) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let released = sqlx::query(
                "DELETE FROM duplicate_queue WHERE id = $1 AND NOT EXISTS (
                    SELECT 1 FROM duplicate_groups g WHERE g.job_id = duplicate_queue.job_id
                    AND g.group_id = duplicate_queue.group_id AND g.action IS NOT NULL
                 )",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(released.rows_affected() != 0)
        })
    }
}
