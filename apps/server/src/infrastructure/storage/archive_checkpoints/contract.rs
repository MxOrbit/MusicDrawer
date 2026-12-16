use anyhow::Result;

use super::WRITE_CHUNK_SIZE;
use crate::{
    application::queued,
    domain::jobs::{JobKind, JobStatus},
    infrastructure::storage::{ArchiveCheckpoint, Pool, Store},
};

fn checkpoint(key: &str, version: &str, payload: &str) -> ArchiveCheckpoint {
    ArchiveCheckpoint {
        key: key.into(),
        version: version.into(),
        payload: payload.into(),
    }
}

const STAGE: &str = "selection";

#[tokio::test]
async fn archive_checkpoint_store_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL").unwrap_or_else(|_| {
        format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("checkpoints.db").display()
        )
    });
    let store = Store::connect(&url).await?;
    let mut completed = queued(JobKind::ArchiveMusic, "Inbox".into())?;
    let mut active = queued(JobKind::ArchiveMusic, "Other".into())?;
    for job in [&mut completed, &mut active] {
        job.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}"#,
        )?);
        store.create_scoped(job, "checkpoint-fixture").await?;
    }
    let job = &completed.id;
    let active = &active.id;
    assert!(
        store
            .archive_checkpoint_page(job, STAGE, None, 1)
            .await?
            .is_empty()
    );

    if let Pool::Sqlite(pool) = &store.pool {
        // Detect an UPDATE even when it would only assign the current values.
        sqlx::raw_sql(
            "CREATE TRIGGER reject_archive_checkpoint_rewrite
             BEFORE UPDATE ON job_archive_checkpoints WHEN NEW.version = OLD.version
             BEGIN SELECT RAISE(ABORT, 'rewrote an unchanged version'); END",
        )
        .execute(pool)
        .await?;
    }

    let first = checkpoint("Z", "v1", r#"{"pick":"first"}"#);
    let middle = checkpoint("a", "v1", r#"{"pick":"second"}"#);
    let last = checkpoint("现场", "v1", r#"{"pick":"第三"}"#);
    let stale_payload = checkpoint("Z", "v1", r#"{"pick":"late"}"#);
    store
        .save_archive_checkpoint_page(
            job,
            STAGE,
            &[last.clone(), first.clone(), stale_payload, middle.clone()],
        )
        .await?;
    store
        .save_archive_checkpoint_page(job, STAGE, std::slice::from_ref(&first))
        .await?;
    assert_eq!(
        store.archive_checkpoint(job, STAGE, "Z").await?,
        Some(first.clone())
    );

    let revised = checkpoint("Z", "v2", r#"{"pick":"revised"}"#);
    for _ in 0..2 {
        store
            .save_archive_checkpoint_page(job, STAGE, std::slice::from_ref(&revised))
            .await?;
    }
    let other = checkpoint("Z", "other", "independent");
    store
        .save_archive_checkpoint_page(job, "publication", std::slice::from_ref(&other))
        .await?;
    store
        .save_archive_checkpoint_page(active, STAGE, std::slice::from_ref(&other))
        .await?;

    drop(store);
    let store = Store::connect(&url).await?;
    assert_eq!(
        store.archive_checkpoint_page(job, STAGE, None, 2).await?,
        [revised.clone(), middle]
    );
    assert_eq!(
        store
            .archive_checkpoint_page(job, STAGE, Some("a"), 2)
            .await?,
        [last]
    );
    assert!(
        store
            .archive_checkpoint_page(job, STAGE, Some("现场"), 2)
            .await?
            .is_empty()
    );
    assert_eq!(
        store.archive_checkpoint(job, "publication", "Z").await?,
        Some(other.clone())
    );
    assert_eq!(
        store.archive_checkpoint(active, STAGE, "Z").await?,
        Some(other.clone())
    );

    // The last row violates a fixture constraint in a second SQL statement.
    // The preceding chunk includes both an update and new rows to roll back.
    let collision = "checkpoint-contract-collision";
    with_pool!(&store.pool, pool, {
        sqlx::raw_sql(
            "CREATE UNIQUE INDEX checkpoint_contract_unique_version
             ON job_archive_checkpoints (version) WHERE version = 'checkpoint-contract-collision'",
        )
        .execute(pool)
        .await?;
    });
    let mut page = vec![checkpoint("Z", collision, "recalculate")];
    page.extend((1..WRITE_CHUNK_SIZE).map(|i| checkpoint(&format!("batch/{i}"), "v1", "new")));
    page.push(checkpoint("batch/last", collision, "last"));
    let error = store
        .save_archive_checkpoint_page(job, STAGE, &page)
        .await
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::Database(error)) if error.is_unique_violation()),
        "{error:#}"
    );
    assert_eq!(
        store.archive_checkpoint(job, STAGE, "Z").await?,
        Some(revised)
    );
    assert!(
        store
            .archive_checkpoint(job, STAGE, "batch/1")
            .await?
            .is_none()
    );
    assert!(
        store
            .archive_checkpoint(job, STAGE, "batch/last")
            .await?
            .is_none()
    );

    with_pool!(&store.pool, pool, {
        sqlx::raw_sql("DROP INDEX checkpoint_contract_unique_version")
            .execute(pool)
            .await?;
    });
    store
        .save_archive_checkpoint_page(job, STAGE, &page)
        .await?;
    assert_eq!(
        store.archive_checkpoint(job, STAGE, "Z").await?.as_ref(),
        page.first()
    );
    assert_eq!(
        store
            .archive_checkpoint(job, STAGE, "batch/last")
            .await?
            .as_ref(),
        page.last()
    );
    store.set_status(job, JobStatus::Completed, None).await?;
    assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
    assert!(store.get(job).await?.is_none());
    for stage in [STAGE, "publication"] {
        assert!(
            store
                .archive_checkpoint_page(job, stage, None, 1)
                .await?
                .is_empty()
        );
    }
    assert_eq!(
        store.archive_checkpoint(active, STAGE, "Z").await?,
        Some(other)
    );
    Ok(())
}
