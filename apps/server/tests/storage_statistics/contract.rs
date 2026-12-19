use super::ScopedJobFixture;
use std::time::Duration;

use anyhow::Result;
use axum::{Router, http::StatusCode};
use musicdrawer::{
    application::telemetry::{Stage, Telemetry},
    domain::{
        diagnostics::{FileError, FileErrorStage},
        jobs::{ItemStatus, JobKind, JobStatus},
        refinement::{Catalog, SearchKind},
        stats::{Provider, WorkWaitReason},
        tagging::TagField,
    },
    infrastructure::{providers::Providers, storage::Store},
};
use tokio::{net::TcpListener, time::sleep};

pub(super) async fn contract(url: &str, store: &Store) -> Result<()> {
    assert_eq!(
        store
            .extend_provider_cooldown(Provider::Migu, 2_000)
            .await?,
        2_000
    );
    let concurrent = Store::connect(url).await?;
    tokio::try_join!(
        store.extend_provider_cooldown(Provider::Migu, 5_000),
        concurrent.extend_provider_cooldown(Provider::Migu, 7_000),
        store.extend_provider_cooldown(Provider::Kuwo, 3_000),
    )?;
    assert_eq!(
        store
            .extend_provider_cooldown(Provider::Migu, 4_000)
            .await?,
        7_000
    );
    let reopened = Store::connect(url).await?;
    let active: std::collections::BTreeMap<_, _> = reopened
        .active_provider_cooldowns(2_500)
        .await?
        .into_iter()
        .collect();
    assert_eq!(
        active,
        [(Provider::Migu, 7_000), (Provider::Kuwo, 3_000)].into()
    );
    assert_eq!(
        reopened.active_provider_cooldowns(3_000).await?,
        [(Provider::Migu, 7_000)]
    );
    assert!(reopened.active_provider_cooldowns(7_000).await?.is_empty());

    let mut job = super::job("statistics-round-trip", 0);
    job.kind = JobKind::Tag;
    store.create_scoped(&job, "statistics-root").await?;
    let metrics = Telemetry::new(store.clone());

    let queued = metrics.snapshot(&job.id).await?.unwrap();
    assert!(queued.started_at.is_none());
    assert!(queued.average_file_ms.is_none());

    store.set_status(&job.id, JobStatus::Running, None).await?;
    assert!(
        metrics
            .snapshot(&job.id)
            .await?
            .unwrap()
            .started_at
            .is_some()
    );
    let track = metrics.track(&job.id, "live/现场/a.flac");
    track.start().await?;
    track
        .stage(Stage::Read, sleep(Duration::from_millis(3)))
        .await;
    track.begin_file_wait().await?;
    track.begin_file_wait().await?;

    // The same HTTP recording upsert is exercised through every database URL
    // in the storage matrix, including both statement-cache settings.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(|| async { StatusCode::BAD_GATEWAY });
        axum::serve(listener, app).await
    });
    let providers = Providers::with_endpoints(&origin, &origin, &origin)?.with_qqmusic(&origin)?;
    assert!(
        track
            .scope(providers.search_releases(Catalog::Qqmusic, SearchKind::Album, "Sample"))
            .await
            .is_err()
    );
    server.abort();
    for index in 0..22 {
        metrics
            .track(&job.id, &format!("wait/{index:02}.flac"))
            .begin_file_wait()
            .await?;
        store
            .defer_file_with_fields(
                &job.id,
                &format!("missing/{index:02}.flac"),
                "waiting_for_tags",
                2_000,
                &["album".into(), "track".into()],
            )
            .await?;
    }
    store
        .defer_file_with_fields(&job.id, "Release folder", "write_grace", 5_000, &[])
        .await?;
    store
        .defer_file_with_fields(
            &job.id,
            "overlap.flac",
            "waiting_for_tags",
            2_000,
            &["title".into()],
        )
        .await?;
    store
        .defer_file_with_fields(&job.id, "overlap.flac", "waiting_for_task", 250, &[])
        .await?;
    store.defer_busy(&job.id, "busy.flac", 1_000, None).await?;
    store
        .defer_file_with_fields(&job.id, "internal.flac", "internal_backoff", 1_000, &[])
        .await?;
    let verification = FileError {
        stage: FileErrorStage::Verify,
        message: "Could not confirm the output".into(),
    };
    assert!(
        store
            .defer_reconciliation(&job.id, "verify.flac", 1_000, &verification)
            .await?
    );
    assert!(
        !store
            .defer_reconciliation(&job.id, "verify.flac", 1_000, &verification)
            .await?
    );

    let reopened = Store::connect(url).await?;
    let recovered = Telemetry::new(reopened.clone());
    let live = recovered.snapshot(&job.id).await?.unwrap();
    assert_eq!(live.file_waiting.count, 23);
    assert_eq!(live.file_waiting.paths.len(), 20);
    assert_eq!(live.file_waiting.paths[0], "live/现场/a.flac");
    assert_eq!(live.work_waiting.len(), 3);
    let work_wait = |reason| {
        live.work_waiting
            .iter()
            .find(|wait| wait.reason == reason)
            .unwrap()
    };
    let missing = work_wait(WorkWaitReason::WaitingForTags);
    assert_eq!(missing.count, 22);
    assert_eq!(missing.paths.len(), 20);
    assert_eq!(missing.paths[0].path, "missing/00.flac");
    assert_eq!(missing.paths[0].missing_fields, ["album", "track"]);
    assert_eq!(missing.paths[19].path, "missing/19.flac");
    let grace = work_wait(WorkWaitReason::WriteGrace);
    assert_eq!(grace.count, 1);
    assert_eq!(grace.paths[0].path, "Release folder");
    assert!(grace.paths[0].missing_fields.is_empty());
    let reconcile = work_wait(WorkWaitReason::Reconciling);
    assert_eq!(reconcile.count, 1);
    assert_eq!(reconcile.paths[0].path, "verify.flac");
    assert_eq!(reconcile.paths[0].diagnostic, Some(verification));
    assert!(reopened.deferred_file(&job.id, "overlap.flac").await?);
    assert!(
        live.work_waiting
            .iter()
            .all(|wait| wait.reason != WorkWaitReason::WaitingForTask)
    );
    assert!(live.duration_ms.is_some());
    assert!(live.average_file_ms.is_none());
    let provider = &live.providers[0];
    assert_eq!(provider.provider, Provider::Qqmusic);
    assert_eq!(provider.requests, 1);
    assert_eq!(provider.failures, 1);
    assert_eq!(provider.consecutive_failures, 1);
    assert_eq!(provider.failure_paths, ["live/现场/a.flac"]);
    assert_eq!(provider.last_failure.as_ref().unwrap().reason, "http_502");

    let track = recovered.track(&job.id, "live/现场/a.flac");
    track.end_file_wait().await?;
    track.end_file_wait().await?;
    track
        .scope(track.stage(Stage::Write, sleep(Duration::from_millis(3))))
        .await;
    let mut item = super::item("live/现场/a.flac");
    item.updated_fields = vec![TagField::Title];
    item.missing = vec!["lyrics".into()];
    item.status = ItemStatus::Updated;
    item.reason = None;
    reopened.put_item(&job.id, &item).await?;
    track.finish().await?;
    track.finish().await?;

    assert!(
        metrics
            .snapshot(&job.id)
            .await?
            .unwrap()
            .finished_at
            .is_none()
    );
    store
        .set_status(&job.id, JobStatus::Completed, None)
        .await?;
    let snapshot = metrics.snapshot(&job.id).await?.unwrap();
    assert!(snapshot.finished_at.is_some());
    assert_eq!(snapshot.timed_files, 1);
    assert!(snapshot.average_file_ms.is_some_and(|value| value >= 6.0));
    assert_eq!(snapshot.totals.updated, 1);
    assert_eq!(snapshot.partial_tag_files, 1);
    assert_eq!(snapshot.updated_fields["title"], 1);
    assert_eq!(snapshot.remaining_fields["lyrics"], 1);
    assert!(snapshot.stages.read_ms >= 3);
    assert!(snapshot.stages.write_ms >= 3);
    assert_eq!(snapshot.file_waiting.count, 0);
    assert!(snapshot.file_waiting.paths.is_empty());
    assert!(snapshot.work_waiting.is_empty());
    store
        .set_status(&job.id, JobStatus::Completed, None)
        .await?;
    assert_eq!(metrics.snapshot(&job.id).await?.unwrap(), snapshot);
    assert!(metrics.snapshot("nonexistent").await?.is_none());

    let before_start = super::job("statistics-cancelled-while-queued", 0);
    store
        .create_scoped(&before_start, "statistics-root")
        .await?;
    assert!(
        store
            .cancel_confirmed(&before_start.id, &Default::default())
            .await?
            .is_some()
    );
    let cancelled = metrics.snapshot(&before_start.id).await?.unwrap();
    assert!(cancelled.started_at.is_none());
    assert!(cancelled.finished_at.is_some());
    assert!(cancelled.duration_ms.is_none());

    let mut duplicate = super::job("statistics-duplicates-finished", 0);
    duplicate.kind = JobKind::FindDuplicates;
    store.create_scoped(&duplicate, "statistics-root").await?;
    store
        .set_status(&duplicate.id, JobStatus::Running, None)
        .await?;
    store.publish_duplicate_groups(&duplicate.id, &[]).await?;
    let published = metrics.snapshot(&duplicate.id).await?.unwrap();
    assert!(published.finished_at.is_some());
    assert!(published.duration_ms.is_some());
    Ok(())
}
