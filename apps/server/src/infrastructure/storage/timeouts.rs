use anyhow::{Result, ensure};

use super::{Pool, Store};
use crate::domain::jobs::{ItemStatus, JobItem};

impl Store {
    pub(crate) async fn busy_started_at(&self, job: &str, path: &str) -> Result<Option<i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let since = sqlx::query_scalar(
                "SELECT s.waiting_since FROM job_file_statistics s
                 JOIN job_deferred_files d ON d.job_id = s.job_id AND d.path = s.path
                 WHERE s.job_id = $1 AND s.path = $2 AND d.reason = 'file_busy'
                    AND s.waiting_since IS NOT NULL AND s.finished_at IS NULL",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(since)
        })
    }

    pub(crate) async fn timeout_archive_group(
        &self,
        job: &str,
        album: &str,
        expected: Option<&str>,
        items: &[JobItem],
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let active = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND status = 'running' AND cancel_requested = 0",
            )
            .bind(job)
            .execute(&mut *tx)
            .await?;
            if active.rows_affected() == 0 {
                return Ok(false);
            }
            let removed = sqlx::query(
                "DELETE FROM archive_album_groups
                 WHERE job_id = $1 AND album_root = $2 AND intent IS NOT DISTINCT FROM $3
                    AND inventory_source IS NULL AND inventory_target IS NULL",
            )
            .bind(job)
            .bind(album)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
            if removed.rows_affected() != 1 {
                return Ok(false);
            }
            for item in items {
                ensure!(
                    item.status == ItemStatus::Skipped,
                    "expected skipped album member"
                );
                write_item!(&mut *tx, job, item);
            }
            delete_deferred!(&mut *tx, job, album);
            tx.commit().await?;
            Ok(true)
        })
    }
}
