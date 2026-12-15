use anyhow::Result;

use super::{Pool, Store};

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
}
