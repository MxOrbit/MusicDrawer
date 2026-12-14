use std::collections::BTreeMap;

use anyhow::{Result, ensure};

use super::{Pool, Store, postgres, sqlite};

const ADD_GROUPS_SQLITE: &str = "
    INSERT INTO archive_album_groups (job_id, album_root)
    SELECT $1, value ->> 0 FROM json_each($2) WHERE TRUE
    ON CONFLICT DO NOTHING";
const ADD_PATHS_SQLITE: &str = "
    INSERT INTO archive_album_inputs (job_id, album_root, path)
    SELECT $1, value ->> 0, value ->> 1 FROM json_each($2) WHERE TRUE
    ON CONFLICT DO NOTHING";
const ADD_GROUPS_POSTGRES: &str = "
    INSERT INTO archive_album_groups (job_id, album_root)
    SELECT CAST($1 AS TEXT), pair ->> 0
    FROM jsonb_array_elements(CAST(CAST($2 AS TEXT) AS JSONB)) AS batch(pair)
    ON CONFLICT DO NOTHING";
const ADD_PATHS_POSTGRES: &str = "
    INSERT INTO archive_album_inputs (job_id, album_root, path)
    SELECT CAST($1 AS TEXT), pair ->> 0, pair ->> 1
    FROM jsonb_array_elements(CAST(CAST($2 AS TEXT) AS JSONB)) AS batch(pair)
    ON CONFLICT DO NOTHING";

impl Store {
    /// A later job can finish an album's attachments after all audio was
    /// moved. Its one history row describes the source folder.
    pub(crate) async fn put_album_recovery(
        &self,
        id: &str,
        item: &crate::domain::jobs::JobItem,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            write_item!(&mut *tx, id, item);
            if !item.path.is_empty() {
                super::statistics::insert_processed_album!(&mut *tx, id, &item.path);
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// The scheduler needs only the folder names. Read each group's audio and
    /// potentially large recovery payload when it is actually ready to run.
    pub(crate) async fn archive_schedule(&self, job_id: &str) -> Result<Vec<(String, bool)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let groups = sqlx::query_as(
                "SELECT g.album_root, EXISTS (
                    SELECT 1 FROM job_deferred_files d
                    WHERE d.job_id = g.job_id AND d.path = g.album_root
                 )
                 FROM archive_album_groups g JOIN jobs j ON j.id = g.job_id
                 WHERE g.job_id = $1 AND j.archive_inputs_sealed = 1
                 ORDER BY (g.intent IS NULL), g.album_root",
            )
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(groups)
        })
    }

    pub(crate) async fn selected_archive_paths(
        &self,
        job_id: &str,
        root_key: &str,
    ) -> Result<BTreeMap<String, String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths: Vec<(String, String)> = sqlx::query_as(
                "SELECT i.path, f.path FROM job_inventory_inputs i
                 JOIN inventory_files f ON f.id = i.file_id
                 WHERE i.job_id = $1 AND f.root_key = $2
                   AND f.availability IN ('available', 'unreadable')",
            )
            .bind(job_id)
            .bind(root_key)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths.into_iter().collect())
        })
    }

    /// Return one retained intent on a terminal job, scoped to the active music root.
    pub async fn next_archive_repair(
        &self,
        root_key: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = sqlx::QueryBuilder::new(
                "SELECT g.job_id, g.album_root, g.intent FROM archive_album_groups g
                 WHERE g.intent IS NOT NULL AND g.inventory_source IS NOT NULL
                   AND (SELECT j.root_key FROM jobs j WHERE j.id = g.job_id
                        AND j.status IN ('completed', 'failed', 'cancelled', 'interrupted')) = ",
            );
            query.push_bind(root_key);
            if let Some((job_id, album_root)) = after {
                query
                    .push(" AND (g.job_id, g.album_root) > (")
                    .push_bind(job_id)
                    .push(", ")
                    .push_bind(album_root)
                    .push(")");
            }
            query.push(" ORDER BY g.job_id, g.album_root LIMIT 1");
            let row = query.build_query_as().fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    /// Match the original input path. An unresolved whole-album outcome can be replaced.
    pub async fn has_final_archive_item(&self, job_id: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let found = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM job_items WHERE job_id = $1 AND path = $2
                 AND (reason IS NULL OR reason <> 'album_archive_pending'))",
            )
            .bind(job_id)
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(found)
        })
    }

    /// Append a discovery page. Duplicate pairs are safe to replay before sealing.
    pub async fn add_archive_inputs(
        &self,
        job_id: &str,
        inputs: &[(String, String)],
    ) -> Result<()> {
        self.write_archive_inputs(job_id, inputs, false).await
    }

    /// Freeze the selected IDs' album roots together, replacing any partial
    /// capture from before the job was ready to plan.
    pub(crate) async fn seal_selected_archive_inputs(
        &self,
        job_id: &str,
        inputs: &[(String, String)],
    ) -> Result<()> {
        self.write_archive_inputs(job_id, inputs, true).await
    }

    async fn write_archive_inputs(
        &self,
        job_id: &str,
        inputs: &[(String, String)],
        seal_selection: bool,
    ) -> Result<()> {
        let payload = serde_json::to_string(inputs)?;
        let (begin, add_groups, add_paths) = match &self.pool {
            Pool::Sqlite(_) => (sqlite::WRITE_BEGIN, ADD_GROUPS_SQLITE, ADD_PATHS_SQLITE),
            Pool::Postgres(_) => (
                postgres::WRITE_BEGIN,
                ADD_GROUPS_POSTGRES,
                ADD_PATHS_POSTGRES,
            ),
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            // The row update locks the job against sealing or another page write.
            let result = sqlx::query(
                "UPDATE jobs SET archive_inputs_sealed = 0
                 WHERE id = $1 AND kind = 'archive_albums' AND archive_inputs_sealed = 0",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            ensure!(
                result.rows_affected() == 1,
                "album archive {job_id} is missing or has sealed inputs"
            );
            if seal_selection {
                sqlx::query("DELETE FROM archive_album_groups WHERE job_id = $1")
                    .bind(job_id)
                    .execute(&mut *tx)
                    .await?;
            }
            for statement in [add_groups, add_paths] {
                sqlx::query(statement)
                    .bind(job_id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            if seal_selection {
                sqlx::query(
                    "UPDATE jobs SET inputs_sealed = TRUE, archive_inputs_sealed = 1 WHERE id = $1",
                )
                .bind(job_id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn seal_archive_inputs(&self, job_id: &str) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE jobs SET archive_inputs_sealed = 1 WHERE id = $1 AND kind = 'archive_albums'",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            ensure!(
                result.rows_affected() == 1,
                "album archive {job_id} is missing"
            );
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn archive_inputs_sealed(&self, job_id: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let sealed = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND archive_inputs_sealed = 1)",
            )
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(sealed)
        })
    }

    /// Read one remaining group from the sealed snapshot in path order.
    pub async fn next_archive_group(
        &self,
        job_id: &str,
        after: Option<&str>,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let query = if let Some(after) = after {
                sqlx::query_scalar(
                    "SELECT album_root FROM archive_album_groups
                     WHERE job_id = $1 AND album_root > $2 AND EXISTS (
                         SELECT 1 FROM jobs WHERE id = $1 AND archive_inputs_sealed = 1
                     ) ORDER BY album_root LIMIT 1",
                )
                .bind(job_id)
                .bind(after)
            } else {
                sqlx::query_scalar(
                    "SELECT album_root FROM archive_album_groups
                     WHERE job_id = $1 AND EXISTS (
                         SELECT 1 FROM jobs WHERE id = $1 AND archive_inputs_sealed = 1
                     ) ORDER BY album_root LIMIT 1",
                )
                .bind(job_id)
            };
            let group = query.fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(group)
        })
    }

    pub async fn archive_group_paths(&self, job_id: &str, album_root: &str) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths = sqlx::query_scalar(
                "SELECT path FROM archive_album_inputs WHERE job_id = $1 AND album_root = $2
                 ORDER BY path",
            )
            .bind(job_id)
            .bind(album_root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths)
        })
    }

    pub async fn archive_group_intent(
        &self,
        job_id: &str,
        album_root: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let intent: Option<Option<String>> = sqlx::query_scalar(
                "SELECT intent FROM archive_album_groups WHERE job_id = $1 AND album_root = $2",
            )
            .bind(job_id)
            .bind(album_root)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(intent.flatten())
        })
    }

    pub async fn save_archive_group_intent(
        &self,
        job_id: &str,
        album_root: &str,
        payload: &str,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "UPDATE archive_album_groups SET intent = $3
                 WHERE job_id = $1 AND album_root = $2 AND EXISTS (
                     SELECT 1 FROM jobs WHERE id = $1 AND archive_inputs_sealed = 1
                 )",
            )
            .bind(job_id)
            .bind(album_root)
            .bind(payload)
            .execute(&mut *tx)
            .await?;
            ensure!(
                result.rows_affected() == 1,
                "album archive group is missing or unsealed"
            );
            tx.commit().await?;
            Ok(())
        })
    }

    /// Drop a confirmed unpublished plan so the same group inputs can be replanned.
    pub(crate) async fn clear_unpublished_album_intent(
        &self,
        job_id: &str,
        album_root: &str,
        payload: &str,
    ) -> Result<()> {
        with_pool!(&self.pool, pool, {
            sqlx::query(
                "UPDATE archive_album_groups SET intent = NULL, inventory_source = NULL, inventory_target = NULL
                 WHERE job_id = $1 AND album_root = $2 AND intent = $3",
            )
            .bind(job_id)
            .bind(album_root)
            .bind(payload)
            .execute(pool)
            .await?;
            Ok(())
        })
    }

    /// Retire a group after its outcomes are durable. Its inputs cascade with the intent.
    pub async fn finish_archive_group(&self, job_id: &str, album_root: &str) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            // Use the same job-first lock order as timeout and history pruning.
            let job = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND kind = 'archive_albums' AND archive_inputs_sealed = 1",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            if job.rows_affected() == 0 {
                return Ok(());
            }
            // Inputs preserve the original result path even when a selected
            // stable ID resolved to this album from another directory.
            if !album_root.is_empty() {
                sqlx::query(
                    "INSERT INTO job_processed_albums (job_id, directory)
                     SELECT g.job_id, g.album_root FROM archive_album_groups g
                     WHERE g.job_id = $1 AND g.album_root = $2 AND EXISTS (
                         SELECT 1 FROM archive_album_inputs a
                         WHERE a.job_id = g.job_id AND a.album_root = g.album_root
                           AND EXISTS (
                             SELECT 1 FROM job_items i
                             WHERE i.job_id = a.job_id AND i.path = a.path
                               AND (i.status <> 'failed' OR i.reason IS DISTINCT FROM 'album_archive_pending')
                           )
                     )
                     ON CONFLICT (job_id, directory) DO NOTHING",
                )
                .bind(job_id)
                .bind(album_root)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query("DELETE FROM archive_album_groups WHERE job_id = $1 AND album_root = $2")
                .bind(job_id)
                .bind(album_root)
                .execute(&mut *tx)
                .await?;
            delete_deferred!(&mut *tx, job_id, album_root);
            tx.commit().await?;
            Ok(())
        })
    }
}
