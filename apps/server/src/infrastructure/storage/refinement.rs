use super::{Job, JobKind, Pool, Store, status_name};
use anyhow::{Result, ensure};

impl Store {
    pub async fn create_refinement(
        &self,
        job: &Job,
        root_key: &str,
        inputs: &[(String, String)],
    ) -> Result<()> {
        ensure!(job.kind == JobKind::Refine, "expected a refinement job");
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            insert_job!(&mut *tx, job, root_key);
            for (path, payload) in inputs {
                sqlx::query(
                    "INSERT INTO refinement_inputs (job_id, path, payload) VALUES ($1, $2, $3)",
                )
                .bind(&job.id)
                .bind(path)
                .bind(payload)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn refinement_input(&self, job_id: &str, path: &str) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload = sqlx::query_scalar(
                "SELECT payload FROM refinement_inputs WHERE job_id = $1 AND path = $2",
            )
            .bind(job_id)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(payload)
        })
    }
}
