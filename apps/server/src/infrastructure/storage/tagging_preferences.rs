use anyhow::Result;

use super::{Pool, Store};
use crate::domain::refinement::Catalog;

macro_rules! update {
    ($conn:expr, $job:expr, $remember_sources:expr) => {
        if let Some(remember) = $remember_sources
            && $job.kind == $crate::domain::jobs::JobKind::Tag
        {
            let catalogs = remember
                .then(|| serde_json::to_string(&$job.tagging.catalogs))
                .transpose()?;
            // A clear writes NULL on the same key so it serializes with saves even
            // when the database has never stored a preference.
            sqlx::query(
                "INSERT INTO tagging_preferences (singleton, catalogs) VALUES (1, $1)
                 ON CONFLICT (singleton) DO UPDATE SET catalogs = excluded.catalogs",
            )
            .bind(catalogs)
            .execute($conn)
            .await?;
        }
    };
}

pub(super) use update;

impl Store {
    pub async fn remembered_tagging_catalogs(&self) -> Result<Option<Vec<Catalog>>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let catalogs: Option<Option<String>> =
                sqlx::query_scalar("SELECT catalogs FROM tagging_preferences WHERE singleton = 1")
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(catalogs
                .flatten()
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange},
            jobs::{Job, JobKind},
            media::Media,
        },
    };

    const CATALOGS: [Catalog; 3] = [Catalog::Netease, Catalog::Discogs, Catalog::Musicbrainz];

    fn tag_job() -> Result<Job> {
        let mut job = queued(JobKind::Tag, String::new())?;
        job.tagging.catalogs = CATALOGS.to_vec();
        Ok(job)
    }

    #[tokio::test]
    async fn preferences_persist_across_roots_and_reopens() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let store = Store::connect(&url).await?;
        assert_eq!(store.remembered_tagging_catalogs().await?, None);
        let saved = tag_job()?;
        store
            .create_scoped_with_tagging_preference(&saved, "first-root", Some(true))
            .await?;
        drop(store);

        let store = Store::connect(&url).await?;
        let mut other = tag_job()?;
        other.tagging.catalogs = vec![Catalog::Qqmusic];
        store.create_scoped(&other, "second-root").await?;
        let rename = queued(JobKind::Rename, String::new())?;
        store
            .create_scoped_with_tagging_preference(&rename, "second-root", Some(false))
            .await?;
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        assert!(
            store
                .create_scoped_with_tagging_preference(&saved, "first-root", Some(false))
                .await
                .is_err()
        );
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        let cleared = tag_job()?;
        store
            .create_scoped_with_tagging_preference(&cleared, "second-root", Some(false))
            .await?;
        assert_eq!(
            store.get(&cleared.id).await?.unwrap().tagging.catalogs,
            CATALOGS
        );
        drop(store);
        assert_eq!(
            Store::connect(&url)
                .await?
                .remembered_tagging_catalogs()
                .await?,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn inventory_preference_and_frozen_job_commit_together() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "root";
        let path = "track.wav";
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: path.into(),
                    expected: None,
                    change: ObservationChange::Read {
                        identity: "identity".into(),
                        version: "version".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        let file = store.inventory_path(root, path).await?.unwrap();
        let selection = [file.id];
        let job = tag_job()?;
        assert!(
            store
                .create_inventory_job_with_tagging_preference(
                    &job,
                    root,
                    &["missing-id".into()],
                    Some(true),
                )
                .await
                .is_err()
        );
        assert_eq!(store.remembered_tagging_catalogs().await?, None);

        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_preference BEFORE INSERT ON tagging_preferences
             BEGIN SELECT RAISE(ABORT, 'injected preference failure'); END;",
        )
        .execute(pool)
        .await?;
        let error = store
            .create_inventory_job_with_tagging_preference(&job, root, &selection, Some(true))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected preference failure"));
        assert!(store.get(&job.id).await?.is_none());
        assert!(
            store
                .job_inventory_inputs(&job.id, None, 10)
                .await?
                .is_empty()
        );
        assert_eq!(store.remembered_tagging_catalogs().await?, None);

        sqlx::raw_sql("DROP TRIGGER reject_preference")
            .execute(pool)
            .await?;
        store
            .create_inventory_job_with_tagging_preference(&job, root, &selection, Some(true))
            .await?;
        assert!(store.job_inputs_sealed(&job.id).await?);
        assert_eq!(
            store.job_inventory_inputs(&job.id, None, 10).await?[0]
                .file
                .id,
            selection[0]
        );
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_save_and_clear_share_one_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let writer = Store::connect(&url).await?;
        let clearer = Store::connect(&url).await?;
        let saved = tag_job()?;
        let cleared = tag_job()?;
        tokio::try_join!(
            writer.create_scoped_with_tagging_preference(&saved, "first-root", Some(true)),
            clearer.create_scoped_with_tagging_preference(&cleared, "second-root", Some(false)),
        )?;
        assert!(writer.get(&saved.id).await?.is_some());
        assert!(writer.get(&cleared.id).await?.is_some());
        if let Some(preference) = writer.remembered_tagging_catalogs().await? {
            assert_eq!(preference, CATALOGS);
        }
        let Pool::Sqlite(pool) = &writer.pool else {
            unreachable!();
        };
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tagging_preferences")
            .fetch_one(pool)
            .await?;
        assert_eq!(rows, 1);
        Ok(())
    }
}
