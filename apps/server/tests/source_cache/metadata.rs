use std::{fs, time::Duration};

use anyhow::Result;
use axum::http::StatusCode;
use musicdrawer::{
    domain::{jobs::ItemStatus, refinement::Catalog},
    infrastructure::audio::tagging::inspect_edit,
};

use super::fixture::{
    ALBUM, CatalogFixture, Edition, Library, NETEASE_ALBUM, select, song, tagging, wav,
};

#[tokio::test]
async fn netease_association_and_metadata_survive_restart_and_obey_all_four_cache_policies()
-> Result<()> {
    let mut edition = Edition::standard(1);
    let catalog = CatalogFixture::new(vec![edition.clone()]).await?;
    let mut library = Library::new(catalog.providers(2)?).await?;
    let path = "Inbox/one.wav";
    wav(&library.root, path, &song(1), Some(ALBUM), 1, false)?;
    let tag = |prefer| tagging("netease", &["date"], prefer, true);

    let start = jiff::Timestamp::now().as_second();
    let (seed, rows) = library.run(tag(None)).await?;
    assert_eq!((seed.updated, seed.failed), (1, 0), "{rows:?}");
    assert!(seed.tagging.prefer_cache);
    let calls = catalog.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path == "/api/search/get")
            .count(),
        1,
        "{calls:?}"
    );
    let detail_path = format!("/api/album/{NETEASE_ALBUM}");
    assert_eq!(
        calls.iter().filter(|call| call.path == detail_path).count(),
        1,
        "{calls:?}"
    );
    let id = library.id(path).await?;
    let links = library.links(&seed, &id, Catalog::Netease).await?;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].matched.album_id, NETEASE_ALBUM.to_string());
    assert!(links[0].matched.track_id.is_some());
    let old = library.cache_rows("metadata").await?;
    assert_eq!(old.len(), 1, "only stable album detail is durable");
    assert!((start + 172_800..=jiff::Timestamp::now().as_second() + 172_800).contains(&old[0].3));

    edition.date = "2005-01-02".into();
    catalog.editions(vec![edition.clone()]);
    let (job, rows) = library.run(tag(Some(true))).await?;
    assert_eq!((job.unchanged, job.failed), (1, 0), "{rows:?}");
    let usage = library.details(&job, &rows[0]).await?.sources[0].usage;
    assert!(usage.associations > 0 && usage.cache_hits > 0, "{usage:?}");
    assert_eq!(usage.network_requests, 0);
    assert!(catalog.calls().is_empty());
    assert_eq!(library.cache_rows("metadata").await?, old);

    let (job, rows) = library.run(tag(Some(false))).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    assert!(!job.tagging.prefer_cache);
    assert_eq!(
        inspect_edit(&library.root, path)?.tags.date.as_deref(),
        Some("2005-01-02")
    );
    let usage = library.details(&job, &rows[0]).await?.sources[0].usage;
    assert!(usage.associations > 0, "{usage:?}");
    assert_eq!((usage.network_requests, usage.cache_hits), (1, 0));
    let calls = catalog.calls();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.path.as_str())
            .collect::<Vec<_>>(),
        [&detail_path]
    );
    let refreshed = library.cache_rows("metadata").await?;
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].0, old[0].0);
    assert_ne!(refreshed[0].2, old[0].2);
    assert_ne!(refreshed[0].1, old[0].1);

    catalog.detail_error(Some(StatusCode::BAD_GATEWAY));
    let saved = fs::read(library.root.join(path))?;
    let (job, rows) = library
        .run_with_status(
            tag(Some(false)),
            musicdrawer::domain::jobs::JobStatus::Failed,
        )
        .await?;
    assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
    let calls = catalog.calls();
    assert!(
        calls.iter().any(|call| call.path == detail_path),
        "{calls:?}"
    );
    assert_eq!(library.cache_rows("metadata").await?, refreshed);
    assert_eq!(fs::read(library.root.join(path))?, saved);

    // Stop the actual application runtime and reopen the same SQLite on TTL zero.
    catalog.detail_error(None);
    edition.date = "2006-01-02".into();
    catalog.editions(vec![edition]);
    library.restart(catalog.providers(0)?).await?;
    let (job, rows) = library.run(tag(None)).await?;
    assert_eq!((job.unchanged, job.failed), (1, 0), "{rows:?}");
    let usage = library.details(&job, &rows[0]).await?.sources[0].usage;
    assert!(usage.cache_hits > 0 && usage.associations > 0, "{usage:?}");
    assert!(catalog.calls().is_empty());
    assert_eq!(library.cache_rows("metadata").await?, refreshed);
    assert_eq!(library.id(path).await?, id);

    let (job, rows) = library.run(tag(Some(false))).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let calls = catalog.calls();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.path.as_str())
            .collect::<Vec<_>>(),
        [&detail_path]
    );
    assert_eq!(
        inspect_edit(&library.root, path)?.tags.date.as_deref(),
        Some("2006-01-02")
    );
    assert_eq!(
        library.cache_rows("metadata").await?,
        refreshed,
        "TTL zero must preserve the prior payload, expiry and revision"
    );

    let (job, rows) = library.run(tag(Some(true))).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let calls = catalog.calls();
    let date = inspect_edit(&library.root, path)?.tags.date;
    let usage = library.details(&job, &rows[0]).await?.sources[0].usage;
    assert!(
        calls.is_empty(),
        "restored cache reads: date={date:?}, usage={usage:?}, calls={calls:?}"
    );
    assert_eq!(date.as_deref(), Some("2005-01-02"));
    assert_eq!(library.cache_rows("metadata").await?, refreshed);
    library.expire_metadata().await?;
    let (job, rows) = library.run(tag(None)).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let calls = catalog.calls();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.path.as_str())
            .collect::<Vec<_>>(),
        [&detail_path]
    );
    assert_eq!(
        inspect_edit(&library.root, path)?.tags.date.as_deref(),
        Some("2006-01-02")
    );
    assert!(
        library
            .cache_rows("metadata")
            .await?
            .iter()
            .all(|row| row.3 == 0)
    );
    Ok(())
}

#[tokio::test]
async fn twelve_identical_musicbrainz_searches_share_only_while_in_flight() -> Result<()> {
    let catalog = CatalogFixture::new(vec![]).await?;
    catalog.slow_search(Duration::from_millis(1500));
    let mut library = Library::new(catalog.providers(0)?).await?;
    let names: Vec<_> = (1..=12)
        .map(|n| format!("Inbox/dir-{n:02}/track.wav"))
        .collect();
    for path in &names {
        wav(&library.root, path, &song(1), None, 1, false)?;
    }
    library.scan().await?;
    let mut ids = Vec::new();
    for path in &names {
        ids.push(library.id(path).await?);
    }
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    for (index, (ttl, prefer)) in [(0, false), (0, false), (2, true), (2, true)]
        .into_iter()
        .enumerate()
    {
        if index == 2 {
            library.restart(catalog.providers(ttl)?).await?;
        }
        let tag = select(tagging("musicbrainz", &["date"], Some(prefer), false), &ids);
        let (job, rows) = library.run(tag).await?;
        assert_eq!(
            (job.skipped, job.failed, rows.len()),
            (12, 0, 12),
            "{rows:?}"
        );
        let mut usage = (0, 0, 0);
        for row in &rows {
            assert_eq!(row.result.status, ItemStatus::Skipped);
            let tally = library.details(&job, row).await?.sources[0].usage;
            usage.0 += tally.network_requests;
            usage.1 += tally.shared_requests;
            usage.2 += tally.cache_hits;
        }
        let calls = catalog.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].path, "/ws/2/recording");
        assert_eq!(usage, (1, 11, 0));
        assert!(library.cache_rows("metadata").await?.is_empty());
    }
    Ok(())
}
