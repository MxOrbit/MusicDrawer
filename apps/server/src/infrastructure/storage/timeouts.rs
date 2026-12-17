use anyhow::Result;

use super::{Pool, Store};

impl Store {
    pub(crate) async fn busy_started_at(&self, job: &str, path: &str) -> Result<Option<i64>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // File statistics use the active clock, which pauses across a
            // restart. The resource deadline uses the scheduler wall clock.
            let since = sqlx::query_scalar(
                "SELECT wait_started_at FROM task_file_work
                 WHERE job_id = $1 AND path = $2 AND stage = 'execute' AND reason = 'file_busy'
                    AND wait_started_at IS NOT NULL",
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
