use anyhow::Result;
use sqlx::Row;

use super::{Pool, Store};

pub(crate) struct CleanupFileIntent {
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) source: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) payload: String,
}

pub(crate) struct CleanupPendingWork {
    pub(crate) files: Vec<CleanupFileIntent>,
    pub(crate) copies: Vec<(String, String)>,
    pub(crate) attachments: Vec<(String, String, String)>,
    pub(crate) dispositions: Vec<String>,
    pub(crate) deletions: Vec<String>,
}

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
    pub(crate) async fn failed_album_source(
        &self,
        root: &str,
        job: &str,
        row: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let path = sqlx::query_scalar(
                "SELECT i.path FROM job_items i JOIN jobs j ON i.job_id = j.id
                 WHERE j.root_key = $1 AND j.id = $2 AND i.id = $3
                   AND j.kind = 'archive_music' AND j.selection IS NULL
                   AND j.status IN ('partially_failed', 'failed')
                   AND i.file_id IS NULL AND i.status = 'failed' AND i.reason = 'album_attachment_failed'",
            )
            .bind(root)
            .bind(job)
            .bind(row)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(path)
        })
    }

    /// Follow recorded archive moves only for a unique live physical file.
    pub(crate) async fn archived_location(
        &self,
        root: &str,
        identity: &str,
        planned: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let moves: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT f.path, i.path, i.actual_path FROM inventory_files f
                 JOIN job_items i ON i.file_id = f.id
                 JOIN jobs j ON j.id = i.job_id AND j.root_key = f.root_key
                 WHERE f.root_key = $1 AND f.identity = $2 AND f.availability = 'available'
                   AND j.kind = 'archive_music' AND i.status = 'updated' AND i.path <> i.actual_path
                   AND NOT EXISTS (SELECT 1 FROM inventory_files other
                       WHERE other.root_key = f.root_key AND other.identity = f.identity
                         AND other.availability IN ('available','unreadable') AND other.id <> f.id)
                 ORDER BY j.created_at DESC, j.id DESC",
            )
            .bind(root)
            .bind(identity)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            let Some((current, _, _)) = moves.first() else {
                return Ok(None);
            };
            let mut path = current;
            for (_, from, to) in &moves {
                if to != path {
                    return Ok(None);
                }
                if from == planned {
                    return Ok(Some(current.clone()));
                }
                path = from;
            }
            Ok(None)
        })
    }

    pub(crate) async fn cleanup_pending_work(&self, root: &str) -> Result<CleanupPendingWork> {
        let begin = match &self.pool {
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            Pool::Sqlite(_) => "BEGIN",
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            // A journal can name an alias or stage outside its input directory.
            // Filter its paths after decoding the journal for this music root.
            let files = sqlx::query(
                "SELECT j.kind, f.path, f.inventory_source AS source,
                        f.inventory_target AS target, f.payload
                 FROM file_intents f JOIN jobs j ON j.id = f.job_id WHERE j.root_key = $1",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|row| {
                Ok(CleanupFileIntent {
                    kind: row.try_get("kind")?,
                    path: row.try_get("path")?,
                    source: row.try_get("source")?,
                    target: row.try_get("target")?,
                    payload: row.try_get("payload")?,
                })
            })
            .collect::<Result<_>>()?;
            let copies = sqlx::query_as(
                "SELECT c.target, c.proof FROM album_copy_proofs c
                 JOIN jobs j ON j.id = c.job_id WHERE j.root_key = $1",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            let attachments = sqlx::query_as(
                "SELECT kind, source_path, payload FROM album_work
                 WHERE root_key = $1 AND payload <> 'null'
                 UNION ALL
                 SELECT 'job_sidecars', s.directory, s.checkpoint FROM job_sidecars s
                 JOIN jobs j ON j.id = s.job_id
                 WHERE j.root_key = $1 AND s.checkpoint IS NOT NULL AND s.checkpoint <> 'null'",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            let dispositions = sqlx::query_scalar(
                "SELECT payload FROM archive_disposition_work WHERE root_key = $1 AND recovering",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            let deletions = sqlx::query_scalar(
                "SELECT d.action FROM duplicate_groups d JOIN jobs j ON j.id = d.job_id
                 WHERE j.root_key = $1 AND d.action IS NOT NULL",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(CleanupPendingWork {
                files,
                copies,
                attachments,
                dispositions,
                deletions,
            })
        })
    }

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
