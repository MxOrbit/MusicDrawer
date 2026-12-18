use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Pool, Store};
use crate::domain::admission::normalized_path;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedLink {
    pub link_path: String,
    pub target_path: String,
    pub receipt: String,
}

impl From<(String, String, String)> for ManagedLink {
    fn from((link_path, target_path, receipt): (String, String, String)) -> Self {
        Self {
            link_path,
            target_path,
            receipt,
        }
    }
}

impl Store {
    /// Return one terminal link repair after the optional (job ID, path) cursor.
    pub async fn next_link_repair(
        &self,
        root_key: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // Use primary-key lookups driven by remaining intents so an empty
            // intent table never requires traversing job history.
            let mut query = sqlx::QueryBuilder::new(
                "SELECT f.job_id, f.path, f.payload FROM file_intents f
                 WHERE (SELECT j.root_key FROM jobs j
                        WHERE j.id = f.job_id AND j.status IN (
                            'completed', 'partially_completed', 'partially_failed', 'failed', 'cancelled', 'interrupted'
                        )) = ",
            );
            query.push_bind(root_key).push(
                " AND EXISTS (SELECT 1 FROM job_items i
                             WHERE i.job_id = f.job_id AND i.path = f.path
                               AND i.reason = 'album_link_pending')",
            );
            if let Some((job_id, path)) = after {
                query
                    .push(" AND (f.job_id, f.path) > (")
                    .push_bind(job_id)
                    .push(", ")
                    .push_bind(path)
                    .push(")");
            }
            query.push(" ORDER BY f.job_id, f.path LIMIT 1");
            let row = query.build_query_as().fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    pub async fn managed_links(
        &self,
        root_key: &str,
        target_path: &str,
    ) -> Result<Vec<ManagedLink>> {
        self.link_targets(
            "SELECT link_path, target_path, receipt FROM managed_links
             WHERE root_key = $1 AND target_path = $2 ORDER BY link_path",
            root_key,
            target_path,
        )
        .await
    }

    pub(crate) async fn link_repair_scope(
        &self,
        job: &str,
        path: &str,
    ) -> Result<Option<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as(
                "SELECT COALESCE(f.inventory_source, f.path),
                        COALESCE(f.inventory_target, NULLIF(i.actual_path, ''), f.path)
                 FROM file_intents f JOIN job_items i ON i.job_id = f.job_id AND i.path = f.path
                 WHERE f.job_id = $1 AND f.path = $2 AND i.reason = 'album_link_pending'",
            )
            .bind(job)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    pub(crate) async fn managed_links_at_spelling(
        &self,
        root_key: &str,
        target_path: &str,
    ) -> Result<Vec<ManagedLink>> {
        self.link_targets(
            "SELECT link_path, target_path, receipt FROM managed_links
             WHERE root_key = $1 AND normalized_target = $2 ORDER BY link_path",
            root_key,
            &normalized_path(target_path).to_string_lossy(),
        )
        .await
    }

    async fn link_targets(
        &self,
        query: &'static str,
        root_key: &str,
        target: &str,
    ) -> Result<Vec<ManagedLink>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(query)
                .bind(root_key)
                .bind(target)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(ManagedLink::from).collect())
        })
    }

    pub async fn managed_link(
        &self,
        root_key: &str,
        link_path: &str,
    ) -> Result<Option<ManagedLink>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<(String, String, String)> = sqlx::query_as(
                "SELECT link_path, target_path, receipt FROM managed_links
                 WHERE root_key = $1 AND link_path = $2",
            )
            .bind(root_key)
            .bind(link_path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row.map(ManagedLink::from))
        })
    }

    /// Delete only the exact receipt observed by the caller.
    pub async fn forget_managed_link(&self, root_key: &str, link: &ManagedLink) -> Result<bool> {
        with_inventory_write!(&self.pool, tx, is_postgres, root_key, {
            let removed = sqlx::query(
                "DELETE FROM managed_links WHERE root_key = $1 AND link_path = $2
                 AND target_path = $3 AND receipt = $4",
            )
            .bind(root_key)
            .bind(&link.link_path)
            .bind(&link.target_path)
            .bind(&link.receipt)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if removed {
                super::archive_scope::invalidate_forgotten_archive_link!(&mut *tx, root_key, link);
            }
            tx.commit().await?;
            Ok(removed)
        })
    }

    pub(crate) async fn managed_links_in_scope(
        &self,
        root_key: &str,
        scope: &str,
        after: &str,
        limit: u32,
    ) -> Result<Vec<ManagedLink>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT link_path, target_path, receipt FROM managed_links
                 WHERE root_key = $1 AND link_path > $3
                   AND ($2 = '' OR link_path = $2 OR target_path = $2 OR
                        substr(link_path, 1, length($2) + 1) = $2 || '/' OR
                        substr(target_path, 1, length($2) + 1) = $2 || '/')
                 ORDER BY link_path LIMIT $4",
            )
            .bind(root_key)
            .bind(scope)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(ManagedLink::from).collect())
        })
    }

    pub(crate) async fn has_cleanup_links_below(
        &self,
        root_key: &str,
        directories: &[&str],
    ) -> Result<bool> {
        if directories.is_empty() {
            return Ok(false);
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = sqlx::QueryBuilder::new(
                "SELECT EXISTS (SELECT 1 FROM managed_links WHERE root_key = ",
            );
            query.push_bind(root_key).push(" AND (");
            let mut ranges = query.separated(" OR ");
            for directory in directories {
                // '/' and '0' are adjacent in byte order. This excludes
                // similarly named siblings and treats '%' and '_' literally.
                let path = match &self.pool {
                    Pool::Postgres(_) => "link_path COLLATE \"C\"",
                    Pool::Sqlite(_) => "link_path COLLATE BINARY",
                };
                ranges
                    .push("(")
                    .push_unseparated(path)
                    .push_unseparated(" = ")
                    .push_bind_unseparated(*directory)
                    .push_unseparated(" OR (")
                    .push_unseparated(path)
                    .push_unseparated(" >= ")
                    .push_bind_unseparated(format!("{directory}/"))
                    .push_unseparated(" AND ")
                    .push_unseparated(path)
                    .push_unseparated(" < ")
                    .push_bind_unseparated(format!("{directory}0"))
                    .push_unseparated("))");
            }
            query.push("))");
            let found = query.build_query_scalar().fetch_one(&mut *tx).await?;
            tx.commit().await?;
            Ok(found)
        })
    }

    pub(crate) async fn has_cleanup_link_operands(
        &self,
        root_key: &str,
        paths: &[&str],
    ) -> Result<bool> {
        if paths.is_empty() {
            return Ok(false);
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = sqlx::QueryBuilder::new(
                "SELECT EXISTS (SELECT 1 FROM managed_links WHERE root_key = ",
            );
            query.push_bind(root_key).push(" AND (link_path IN (");
            let mut links = query.separated(", ");
            for &path in paths {
                links.push_bind(path);
            }
            query.push(") OR target_path IN (");
            let mut targets = query.separated(", ");
            for &path in paths {
                targets.push_bind(path);
            }
            query.push(")))");
            let found = query.build_query_scalar().fetch_one(&mut *tx).await?;
            tx.commit().await?;
            Ok(found)
        })
    }

    /// A companion can have moved before its audio or album journal commits.
    /// An observation in that interval cannot retire the old alias receipt.
    pub(crate) async fn companion_link_pending(
        &self,
        root_key: &str,
        target: &str,
    ) -> Result<bool> {
        let prefix = target
            .rsplit_once('/')
            .map_or("", |(directory, _)| &target[..directory.len() + 1]);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let pending = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM file_intents i JOIN jobs j ON j.id = i.job_id
                     WHERE j.root_key = $1
                       AND (substr(i.inventory_source, 1, length($2)) = $2
                            OR substr(i.inventory_target, 1, length($2)) = $2)
                    UNION ALL
                    SELECT 1 FROM album_work w
                     WHERE w.root_key = $1 AND w.kind <> 'group_inputs'
                       AND (w.source_path = '' OR w.target_path = ''
                            OR substr($3, 1, length(w.source_path) + 1) = w.source_path || '/'
                            OR substr($3, 1, length(w.target_path) + 1) = w.target_path || '/')
                )",
            )
            .bind(root_key)
            .bind(prefix)
            .bind(target)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(pending)
        })
    }

    /// Insert a new alias or replace the expected version at the same alias path.
    /// A retry succeeds if the requested value has already been saved.
    pub async fn save_managed_link(
        &self,
        root_key: &str,
        link: &ManagedLink,
        previous: Option<&ManagedLink>,
    ) -> Result<bool> {
        if previous.is_some_and(|previous| previous.link_path != link.link_path) {
            return Ok(false);
        }
        let normalized = normalized_path(&link.target_path)
            .to_string_lossy()
            .into_owned();

        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let query = match previous {
                Some(previous) => sqlx::query(
                    "UPDATE managed_links SET target_path = $3, receipt = $4, normalized_target = $7
                     WHERE root_key = $1 AND link_path = $2
                       AND ((target_path = $5 AND receipt = $6) OR
                            (target_path = $3 AND receipt = $4))",
                )
                .bind(root_key)
                .bind(&link.link_path)
                .bind(&link.target_path)
                .bind(&link.receipt)
                .bind(&previous.target_path)
                .bind(&previous.receipt)
                .bind(&normalized),
                None => sqlx::query(
                    "INSERT INTO managed_links (root_key, link_path, target_path, receipt, normalized_target)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (root_key, link_path) DO UPDATE
                     SET receipt = excluded.receipt
                     WHERE managed_links.target_path = excluded.target_path
                       AND managed_links.receipt = excluded.receipt",
                )
                .bind(root_key)
                .bind(&link.link_path)
                .bind(&link.target_path)
                .bind(&link.receipt)
                .bind(&normalized),
            };
            let result = query.execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(result.rows_affected() == 1)
        })
    }
}
