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
            if !album.is_empty() && !items.is_empty() {
                super::statistics::insert_processed_album!(&mut *tx, job, album);
            }
            delete_deferred!(&mut *tx, job, album);
            tx.commit().await?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn library_album_timeout_commits_outcomes_and_count_together() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        let job = "timeout";
        let album = "Current";
        let mut item = JobItem::failed("Original/track.flac".into(), "file_busy_timeout");
        item.status = ItemStatus::Skipped;
        sqlx::query(
            "INSERT INTO jobs (id, kind, directory, options, created_at, status)
             VALUES ($1, 'archive_albums', 'Inbox', '{}', 1, 'running')",
        )
        .bind(job)
        .execute(pool)
        .await?;
        store
            .add_archive_inputs(job, &[(album.into(), item.path.clone())])
            .await?;
        store.seal_archive_inputs(job).await?;
        store.save_archive_group_intent(job, album, "saved").await?;
        store.defer_file(job, album, "file_busy", 1).await?;
        sqlx::raw_sql(
            "CREATE TRIGGER block_album_count BEFORE INSERT ON job_processed_albums
             BEGIN SELECT RAISE(ABORT, 'album count blocked'); END;",
        )
        .execute(pool)
        .await?;
        let items = std::slice::from_ref(&item);
        let timeout = store
            .timeout_archive_group(job, album, Some("saved"), items)
            .await;
        assert!(format!("{:#}", timeout.unwrap_err()).contains("album count blocked"));
        let rolled_back = store.job_statistics(job, 100).await?.unwrap();
        assert_eq!(rolled_back.processed_files, 0);
        assert_eq!(rolled_back.processed_albums, Some(0));
        assert!(store.deferred_file(job, album).await?);
        assert_eq!(
            store.archive_group_intent(job, album).await?.as_deref(),
            Some("saved")
        );

        sqlx::query("DROP TRIGGER block_album_count")
            .execute(pool)
            .await?;
        assert!(
            store
                .timeout_archive_group(job, album, Some("saved"), items)
                .await?
        );
        assert!(
            !store
                .timeout_archive_group(job, album, Some("saved"), items)
                .await?
        );
        let saved = store.job_statistics(job, 100).await?.unwrap();
        assert_eq!(saved.processed_files, 1);
        assert_eq!(saved.processed_albums, Some(1));
        assert!(!store.deferred_file(job, album).await?);
        Ok(())
    }
}
