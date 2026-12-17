use anyhow::Result;

use super::{Pool, Store};
use crate::domain::jobs::StageProgress;

impl Store {
    pub(crate) async fn saved_stages(&self, id: &str) -> Result<Vec<StageProgress>> {
        let payload: Option<String> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload =
                sqlx::query_scalar("SELECT stages FROM job_stage_progress WHERE job_id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            payload
        });
        payload.map_or_else(|| Ok(Vec::new()), |json| Ok(serde_json::from_str(&json)?))
    }

    pub(crate) async fn save_stages(&self, id: &str, stages: &[StageProgress]) -> Result<()> {
        let payload = serde_json::to_string(stages)?;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO job_stage_progress (job_id, stages)
                 SELECT id, $2 FROM jobs WHERE id = $1
                 ON CONFLICT (job_id) DO UPDATE SET stages = excluded.stages",
            )
            .bind(id)
            .bind(&payload)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(())
    }
}
