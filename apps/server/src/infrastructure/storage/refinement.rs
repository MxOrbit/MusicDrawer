use super::inventory::{active_selected_inputs, same_selected_inputs};
use super::{Job, JobKind, Pool, Store};
use crate::domain::{inventory::InventoryInput, jobs::ManualJobConfig, tagging::TagField};
use anyhow::{Result, ensure};

pub struct RefinementMemory {
    pub(crate) inputs: Vec<InventoryInput>,
    pub(crate) directory: String,
    pub(crate) prefer_cache: bool,
}

impl Store {
    pub(crate) async fn locked_fields(
        &self,
        root_key: &str,
        file_id: &str,
    ) -> Result<Vec<TagField>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let fields: Option<String> = sqlx::query_scalar(
                "SELECT l.fields FROM file_tag_locks l JOIN inventory_files f ON f.id = l.file_id
                 WHERE f.root_key = $1 AND l.file_id = $2",
            )
            .bind(root_key)
            .bind(file_id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(serde_json::from_str(fields.as_deref().unwrap_or("[]"))?)
        })
    }

    pub(crate) async fn update_tag_locks(
        &self,
        root_key: &str,
        input: &InventoryInput,
        expected: &[TagField],
        fields: &[TagField],
    ) -> Result<bool> {
        with_inventory_write!(&self.pool, tx, pg, root_key, {
            // A staged write may resume after restart, outside the original queue lease.
            let current: Option<String> = sqlx::query_scalar(
                "SELECT COALESCE(l.fields, '[]') FROM inventory_files f
                 LEFT JOIN file_tag_locks l ON f.id = l.file_id
                 WHERE f.root_key = $1 AND f.id = $2 AND f.revision = $3 AND f.availability = 'available'
                   AND NOT EXISTS (
                       SELECT 1 FROM file_intents i JOIN jobs j ON i.job_id = j.id
                       WHERE j.root_key = f.root_key
                         AND (i.path = f.path OR i.inventory_source = f.path OR i.inventory_target = f.path)
                   )",
            )
            .bind(root_key)
            .bind(&input.file.id)
            .bind(input.file.revision)
            .fetch_optional(&mut *tx)
            .await?;
            if current.as_deref() != Some(serde_json::to_string(expected)?.as_str()) {
                return Ok(false);
            }
            if fields.is_empty() {
                sqlx::query("DELETE FROM file_tag_locks WHERE file_id = $1")
                    .bind(&input.file.id)
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query(
                    "INSERT INTO file_tag_locks(file_id, fields) VALUES ($1, $2)
                     ON CONFLICT(file_id) DO UPDATE SET fields = excluded.fields",
                )
                .bind(&input.file.id)
                .bind(serde_json::to_string(fields)?)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    pub async fn save_refinement_confirmation(
        &self,
        id: &str,
        root_key: &str,
        payload: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "DELETE FROM refinement_confirmations WHERE id IN (
                    SELECT id FROM refinement_confirmations
                    WHERE job_id IS NULL AND expires_at <= $1 ORDER BY expires_at LIMIT 128
                 )",
            )
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO refinement_confirmations (id, root_key, payload, expires_at)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(root_key)
            .bind(payload)
            .bind(expires_at)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn refinement_confirmation(
        &self,
        id: &str,
        root_key: &str,
        now: i64,
    ) -> Result<Option<(Option<String>, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let confirmation = sqlx::query_as(
                "SELECT job_id, CASE WHEN job_id IS NULL THEN payload ELSE '' END
                 FROM refinement_confirmations
                 WHERE id = $1 AND root_key = $2 AND (job_id IS NOT NULL OR expires_at > $3)",
            )
            .bind(id)
            .bind(root_key)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(confirmation)
        })
    }

    #[expect(clippy::too_many_arguments)]
    pub async fn accept_refinement(
        &self,
        confirmation: &str,
        root_key: &str,
        job: &Job,
        inputs: &[(InventoryInput, String)],
        common_patch: &str,
        now: i64,
        single_edit: bool,
        memory: Option<RefinementMemory>,
    ) -> Result<Option<String>> {
        ensure!(job.kind == JobKind::Refine && !inputs.is_empty());
        ensure!(!single_edit || inputs.len() == 1);
        with_inventory_write!(&self.pool, tx, pg, root_key, {
            // Serialize acceptance inside the short transaction. An UPDATE
            // obtains the row write lock in both SQLite and PostgreSQL.
            let previous: Option<(Option<String>,)> = sqlx::query_as(
                "UPDATE refinement_confirmations SET expires_at = expires_at
                 WHERE id = $1 AND root_key = $2 AND (job_id IS NOT NULL OR expires_at > $3)
                 RETURNING job_id",
            )
            .bind(confirmation)
            .bind(root_key)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            let accepted = match previous {
                None => None,
                Some((Some(id),)) => Some(id),
                Some((None,)) => {
                    let position = insert_queued_job!(&mut *tx, job, root_key);
                    if single_edit {
                        sqlx::query(
                            "UPDATE queue_entries SET single_edit = TRUE WHERE job_id = $1",
                        )
                        .bind(&job.id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    sqlx::query(
                        "UPDATE jobs SET inputs_sealed = TRUE, selected_count = $2 WHERE id = $1",
                    )
                    .bind(&job.id)
                    .bind(inputs.len() as i64)
                    .execute(&mut *tx)
                    .await?;
                    for (input, payload) in inputs {
                        let inserted = sqlx::query(
                            "INSERT INTO refinement_inputs (job_id, path, file_id, payload)
                             SELECT $1, $2, id, $4 FROM inventory_files
                             WHERE id = $3 AND root_key = $5",
                        )
                        .bind(&job.id)
                        .bind(&input.path)
                        .bind(&input.file.id)
                        .bind(payload)
                        .bind(root_key)
                        .execute(&mut *tx)
                        .await?;
                        if inserted.rows_affected() != 1 {
                            tx.rollback().await?;
                            return Ok(None);
                        }
                        insert_inventory_input!(&mut *tx, &job.id, input);
                    }
                    sqlx::query(
                        "UPDATE refinement_confirmations SET job_id = $2, payload = $3
                         WHERE id = $1",
                    )
                    .bind(confirmation)
                    .bind(&job.id)
                    .bind(common_patch)
                    .execute(&mut *tx)
                    .await?;
                    if let Some(memory) = memory {
                        let ids = inputs
                            .iter()
                            .map(|(input, _)| &input.file.id)
                            .collect::<Vec<_>>();
                        let ids = serde_json::to_string(&ids)?;
                        let current = active_selected_inputs!(&mut *tx, pg, root_key, &ids, None);
                        // A concurrent inventory change invalidates the preference scope.
                        // The accepted task still reconciles each reviewed ID when it runs.
                        if same_selected_inputs(&memory.inputs, &current) {
                            let config = ManualJobConfig::Refine {
                                prefer_cache: memory.prefer_cache,
                            };
                            super::preferences::save_configuration!(
                                &mut *tx,
                                root_key,
                                &memory.directory,
                                &config,
                                position
                            );
                        }
                    }
                    Some(job.id.clone())
                }
            };
            tx.commit().await?;
            Ok(accepted)
        })
    }

    pub(crate) async fn refinement_paths(
        &self,
        job_id: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths = sqlx::query_scalar(
                "SELECT path FROM refinement_inputs
                 WHERE job_id = $1 AND path > $2 ORDER BY path LIMIT 256",
            )
            .bind(job_id)
            .bind(after.unwrap_or(""))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn refinement_input(
        &self,
        job_id: &str,
        path: &str,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let input = sqlx::query_as(
                "SELECT r.file_id, r.payload, c.payload FROM refinement_inputs r
                 JOIN refinement_confirmations c ON c.job_id = r.job_id
                 WHERE r.job_id = $1 AND r.path = $2",
            )
            .bind(job_id)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(input)
        })
    }
}
