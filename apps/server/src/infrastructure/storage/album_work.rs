use anyhow::Result;

use super::{Pool, Store};

// Full paths can exceed PostgreSQL's B-tree entry size. The digest locates the
// row, and every exact-path read or mutation still checks both original paths.
pub(super) fn work_key(source: &str, target: &str) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(&(source.len() as u64).to_be_bytes());
    hash.update(source.as_bytes());
    hash.update(target.as_bytes());
    hash.finalize().to_hex().to_string()
}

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

    /// Hand off the original, pre-move evidence to the verified final paths.
    /// A failed insert must leave the original evidence available after pruning.
    pub async fn promote_group_inputs(
        &self,
        root: &str,
        source: &str,
        anchor: &str,
        expected: &str,
        target: &str,
        payload: &str,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            let matched = sqlx::query(
                "DELETE FROM album_work WHERE root_key = $1 AND kind = 'group_inputs'
                 AND work_key = $2 AND source_path = $3 AND target_path = $4 AND payload = $5",
            )
            .bind(root)
            .bind(work_key(source, anchor))
            .bind(source)
            .bind(anchor)
            .bind(expected)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if matched == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            let published = sqlx::query(
                "INSERT INTO album_work (root_key, kind, work_key, source_path, target_path, payload)
                 VALUES ($1, 'music_companions', $2, $3, $4, $5)
                 ON CONFLICT (root_key, kind, work_key) DO NOTHING",
            )
            .bind(root)
            .bind(work_key(source, target))
            .bind(source)
            .bind(target)
            .bind(payload)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if published == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    /// Insert if absent, or replace only the exact checkpoint observed by the caller.
    /// Callers should include an operation token in the payload if it can recur.
    pub async fn save_album_work(
        &self,
        root: &str,
        kind: &str,
        source: &str,
        target: &str,
        previous: Option<&str>,
        payload: &str,
    ) -> Result<bool> {
        let key = work_key(source, target);
        begin_write!(&self.pool, pool, tx, {
            let sql = if previous.is_some() {
                "UPDATE album_work SET payload = $6
                 WHERE root_key = $1 AND kind = $2 AND work_key = $3
                   AND source_path = $4 AND target_path = $5 AND payload = $7"
            } else {
                "INSERT INTO album_work (root_key, kind, work_key, source_path, target_path, payload)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (root_key, kind, work_key) DO NOTHING"
            };
            let mut query = sqlx::query(sql)
                .bind(root)
                .bind(kind)
                .bind(&key)
                .bind(source)
                .bind(target)
                .bind(payload);
            if let Some(previous) = previous {
                query = query.bind(previous);
            }
            let saved = query.execute(&mut *tx).await?.rows_affected() == 1;
            tx.commit().await?;
            Ok(saved)
        })
    }

    pub async fn album_work(
        &self,
        root: &str,
        kind: &str,
        source: &str,
        target: &str,
    ) -> Result<Option<String>> {
        let key = work_key(source, target);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let payload = sqlx::query_scalar(
                "SELECT payload FROM album_work
                 WHERE root_key = $1 AND kind = $2 AND work_key = $3
                   AND source_path = $4 AND target_path = $5",
            )
            .bind(root)
            .bind(kind)
            .bind(&key)
            .bind(source)
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(payload)
        })
    }

    pub(crate) async fn overlapping_album_work(
        &self,
        root: &str,
        directories: &[&str],
    ) -> Result<Vec<(String, String, String, String)>> {
        use crate::domain::admission::normalized_path;

        let scopes: Vec<_> = directories
            .iter()
            .map(|path| normalized_path(path))
            .collect();
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT kind, source_path, target_path FROM album_work
                 WHERE root_key = $1 ORDER BY kind, source_path, target_path",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            let mut work = Vec::new();
            for (kind, source, target) in rows {
                let path = normalized_path(&source);
                if !scopes
                    .iter()
                    .any(|scope| path.starts_with(scope) || scope.starts_with(&path))
                {
                    continue;
                }
                let payload = sqlx::query_scalar(
                    "SELECT payload FROM album_work WHERE root_key = $1 AND kind = $2
                     AND work_key = $3 AND source_path = $4 AND target_path = $5",
                )
                .bind(root)
                .bind(&kind)
                .bind(work_key(&source, &target))
                .bind(&source)
                .bind(&target)
                .fetch_one(&mut *tx)
                .await?;
                work.push((kind, source, target, payload));
            }
            tx.commit().await?;
            Ok(work)
        })
    }

    pub async fn next_album_work(
        &self,
        root: &str,
        kind: &str,
        after: Option<(&str, &str)>,
    ) -> Result<Option<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let sql = if after.is_some() {
                "SELECT source_path, target_path, payload FROM album_work
                 WHERE root_key = $1 AND kind = $2 AND (source_path, target_path) > ($3, $4)
                 ORDER BY source_path, target_path LIMIT 1"
            } else {
                "SELECT source_path, target_path, payload FROM album_work
                 WHERE root_key = $1 AND kind = $2 ORDER BY source_path, target_path LIMIT 1"
            };
            let mut query = sqlx::query_as(sql).bind(root).bind(kind);
            if let Some((source, target)) = after {
                query = query.bind(source).bind(target);
            }
            let entry = query.fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(entry)
        })
    }

    /// Clear a checkpoint only if it is still the one the caller reconciled.
    pub async fn finish_album_work(
        &self,
        root: &str,
        kind: &str,
        source: &str,
        target: &str,
        expected: &str,
    ) -> Result<bool> {
        let key = work_key(source, target);
        begin_write!(&self.pool, pool, tx, {
            let removed = sqlx::query(
                "DELETE FROM album_work
                 WHERE root_key = $1 AND kind = $2 AND work_key = $3
                   AND source_path = $4 AND target_path = $5 AND payload = $6",
            )
            .bind(root)
            .bind(kind)
            .bind(&key)
            .bind(source)
            .bind(target)
            .bind(expected)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            tx.commit().await?;
            Ok(removed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::jobs::{JobKind, JobStatus},
    };

    #[tokio::test]
    async fn pruning_job_history_does_not_clear_pending_album_work() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let mut job = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        job.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}"#,
        )?);
        store.create_scoped(&job, "root").await?;
        assert!(
            store
                .save_job_sidecars(&job.id, "Inbox/Album", "[]")
                .await?
        );
        assert!(
            store
                .save_album_work(
                    "root",
                    "music_companions",
                    "Inbox/Album",
                    "Library/Album",
                    None,
                    "pending"
                )
                .await?
        );
        store
            .set_status(&job.id, JobStatus::Completed, None)
            .await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert!(store.snapshot(&job.id).await?.is_none());
        assert!(store.next_job_sidecars(&job.id, None).await?.is_none());
        assert_eq!(
            store
                .album_work("root", "music_companions", "Inbox/Album", "Library/Album")
                .await?
                .as_deref(),
            Some("pending")
        );
        Ok(())
    }
}
