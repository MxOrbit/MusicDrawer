use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use axum::{http::StatusCode, response::IntoResponse};
use musicdrawer::domain::{
    diagnostics::{AlbumAction, AlbumCause, LookupOutcome},
    inventory::JobFile,
    jobs::{ItemStatus, JobStatus},
    refinement::Catalog,
    stats::Provider,
    tagging::{MatchMode, TagField},
};
use rustix::fs::{FlockOperation, flock};
use tokio::sync::Semaphore;

#[path = "archive_concurrency/fixture.rs"]
mod fixture;
#[path = "archive_concurrency/revalidation.rs"]
mod revalidation;
use fixture::*;

const DATE_TEMPLATE: &str = "{album} ({date})";
const RELEASE: &str = "00000000-0000-4000-8000-010000000001";
const OTHER_RELEASE: &str = "00000000-0000-4000-8000-010000000002";
const THIRD_RELEASE: &str = "00000000-0000-4000-8000-010000000003";

fn row<'a>(rows: &'a [JobFile], path: &str) -> Result<&'a JobFile> {
    rows.iter()
        .find(|row| row.result.path == path)
        .with_context(|| format!("missing result for {path}: {rows:?}"))
}

#[tokio::test]
async fn archive_still_queries_the_source_after_repeated_http_failures() -> Result<()> {
    const FAILURES: usize = 5;
    const LAST: usize = FAILURES + 1;
    fn release(index: usize) -> String {
        format!("00000000-0000-4000-8000-{index:012x}")
    }

    let server = CatalogServer::bind(|uri, _| async move {
        let path = request_path(&uri);
        if path == mb_path(&release(LAST)) {
            return mb_release(
                &release(LAST),
                &format!("Album {LAST}"),
                ALBUM_ARTIST,
                Some(DATE),
            );
        }
        if (1..=FAILURES).any(|index| path == mb_path(&release(index))) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        StatusCode::NOT_FOUND.into_response()
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    for index in 1..=LAST {
        let name = format!("Album {index}");
        track(
            &fixture.root.join(format!("Inbox/{name}/song.wav")),
            &name,
            Some(ALBUM_ARTIST),
            None,
            Some(&release(index)),
        )?;
    }
    // Queue the successful lookup only after the earlier failures have been
    // recorded, so a circuit at lookup entry would also be observable.
    let locked = std::fs::File::open(fixture.root.join(format!("Inbox/Album {LAST}/song.wav")))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let job = fixture
        .enqueue("Inbox", "Library", DATE_TEMPLATE, &["musicbrainz"])
        .await?;
    eventually(
        "all five ordinary failures to reach the job statistics",
        || async {
            let stats = fixture.stats(&job.id).await?;
            Ok(stats
                .providers
                .iter()
                .any(|entry| {
                    entry.provider == Provider::Musicbrainz && entry.failures == FAILURES as i64
                })
                .then_some(()))
        },
    )
    .await?;
    assert_eq!(server.requests().len(), FAILURES);
    flock(&locked, FlockOperation::Unlock)?;
    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(
        (finished.updated, finished.skipped, finished.failed),
        (LAST as i64, 0, 0)
    );
    let stats = fixture.stats(&job.id).await?;
    assert!(stats.provider_waiting.is_empty());
    let provider = stats
        .providers
        .iter()
        .find(|entry| entry.provider == Provider::Musicbrainz)
        .context("missing MusicBrainz statistics")?;
    assert_eq!(
        (provider.requests, provider.failures, provider.rate_limited),
        (LAST as i64, FAILURES as i64, 0)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), LAST, "{requests:?}");
    assert_eq!(
        request_path(requests.last().context("no provider requests")?),
        mb_path(&release(LAST))
    );
    let rows = fixture.items(&job.id).await?;
    for index in 1..=LAST {
        let path = format!("Inbox/Album {index}/song.wav");
        let item = row(&rows, &path)?;
        let details = fixture.details(&job.id, item).await?;
        let source = details
            .sources
            .first()
            .context("missing source diagnostic")?;
        if index == LAST {
            assert_eq!(source.outcome, LookupOutcome::Found);
            assert_eq!(
                item.result.actual_path,
                format!("Library/Album {index} ({DATE})/song.wav")
            );
        } else {
            assert_eq!(source.outcome, LookupOutcome::Failed);
            assert_eq!(
                item.result.actual_path,
                format!("Library/Album {index}/song.wav")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn archive_cooldown_yields_beyond_capture_page_and_cancels_without_fallback() -> Result<()> {
    const PARKED: usize = 257;
    const LOCAL: &str = "Inbox/zz1 Local/local.wav";
    const REMOTE: &str = "Inbox/zz2 Other Catalog/remote.wav";
    const LOCAL_TARGET: &str = "Library/Local (2004-03-15)/local.wav";
    const REMOTE_TARGET: &str = "Library/Other Catalog (2011-07-12)/remote.wav";
    let server = CatalogServer::bind(|uri, _| async move {
        let path = request_path(&uri);
        if path == mb_path(RELEASE) {
            return mb_release(RELEASE, "Other Catalog", ALBUM_ARTIST, None);
        }
        if path.starts_with("/ws/2/release/") {
            return cooldown("600");
        }
        netease(&uri, "Other Catalog")
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    // Exercise documented cache behavior through the same public release
    // detail used by the editor. This cached release has no date.
    fixture.warm_mb_release(RELEASE).await?;

    let mut originals = Vec::new();
    for index in 0..PARKED {
        let album = format!("Waiting {index:03}");
        let path = fixture.root.join(format!("Inbox/{album}/song.wav"));
        let release = format!("00000000-0000-4000-8000-{:012x}", index + 1);
        let audio = track(&path, &album, Some(ALBUM_ARTIST), None, Some(&release))?;
        originals.push((path, audio));
    }
    let local = track(
        &fixture.root.join(LOCAL),
        "Local",
        Some(ALBUM_ARTIST),
        Some(DATE),
        None,
    )?;
    let remote = track(
        &fixture.root.join(REMOTE),
        "Other Catalog",
        Some(ALBUM_ARTIST),
        None,
        Some(RELEASE),
    )?;
    // Keep the tail unavailable until all 12 slots would be occupied by
    // network waits if cooldowns did not yield.
    let local_lock = std::fs::File::open(fixture.root.join(LOCAL))?;
    let remote_lock = std::fs::File::open(fixture.root.join(REMOTE))?;
    for file in [&local_lock, &remote_lock] {
        flock(file, FlockOperation::NonBlockingLockExclusive)?;
    }

    let job = fixture
        .enqueue(
            "Inbox",
            "Library",
            DATE_TEMPLATE,
            &["musicbrainz", "netease"],
        )
        .await?;
    let waiting = eventually(
        "at least twelve distinct albums waiting for MusicBrainz",
        || async {
            let live = fixture.stats(&job.id).await?;
            Ok(live
                .provider_waiting
                .into_iter()
                .find(|wait| wait.provider == Provider::Musicbrainz && wait.count >= 12))
        },
    )
    .await?;
    assert!(waiting.paths.len() >= 12);
    assert!(
        waiting
            .paths
            .iter()
            .all(|path| path.starts_with("Inbox/Waiting "))
    );
    assert!(fixture.root.join(LOCAL).is_file());
    assert!(fixture.root.join(REMOTE).is_file());
    for file in [&local_lock, &remote_lock] {
        flock(file, FlockOperation::Unlock)?;
    }

    let live = eventually(
        "both tail albums to commit before the cooldown expires",
        || async {
            let stats = fixture.stats(&job.id).await?;
            Ok((stats.totals.updated == 2
                && stats.provider_waiting.iter().any(|wait| {
                    wait.provider == Provider::Musicbrainz && wait.count == PARKED as i64
                }))
            .then_some(stats))
        },
    )
    .await?;
    assert_eq!(live.provider_waiting.len(), 1);
    let all_waiting = &live.provider_waiting[0];
    assert_eq!(all_waiting.resume_at, waiting.resume_at);
    assert_eq!(
        all_waiting.paths,
        (0..20)
            .map(|index| format!("Inbox/Waiting {index:03}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(fixture.job(&job.id).await?.status, JobStatus::Running);
    let mb = live
        .providers
        .iter()
        .find(|row| row.provider == Provider::Musicbrainz)
        .context("missing MusicBrainz statistics")?;
    assert_eq!((mb.requests, mb.failures, mb.rate_limited), (1, 0, 1));
    assert!(waiting.resume_at - live.started_at.context("missing start timestamp")? >= 599_000);

    fixture.cancel(&job.id).await?;
    let cancelled = fixture.finish(&job.id, JobStatus::Cancelled).await?;
    assert_eq!(
        (cancelled.updated, cancelled.skipped, cancelled.failed),
        (2, 0, 0)
    );
    let terminal = fixture.stats(&job.id).await?;
    assert!(terminal.provider_waiting.is_empty());
    assert_eq!(
        (terminal.processed_files, terminal.processed_albums),
        (2, Some(2))
    );
    let rows = fixture.items(&job.id).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(row(&rows, LOCAL)?.result.actual_path, LOCAL_TARGET);
    let remote_row = row(&rows, REMOTE)?;
    assert_eq!(remote_row.result.actual_path, REMOTE_TARGET);
    let details = fixture.details(&job.id, remote_row).await?;
    assert_eq!(details.sources.len(), 2);
    assert_eq!(details.sources[0].catalog, Catalog::Musicbrainz);
    assert_eq!(details.sources[0].outcome, LookupOutcome::NoData);
    assert!(details.sources[0].errors.is_empty());
    assert_eq!(details.sources[0].usage.cache_hits, 1);
    assert_eq!(details.sources[0].usage.network_requests, 0);
    assert_eq!(details.sources[1].catalog, Catalog::Netease);
    assert_eq!(details.sources[1].fields, [TagField::Date]);
    assert_eq!(Audio::read(&fixture.root.join(LOCAL_TARGET))?, local);
    assert_eq!(Audio::read(&fixture.root.join(REMOTE_TARGET))?, remote);
    for (path, audio) in originals {
        assert_eq!(Audio::read(&path)?, audio, "changed parked input {path:?}");
    }

    let requests = server.requests();
    let paths = requests
        .iter()
        .map(|uri| request_path(uri))
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 4, "{requests:?}");
    let warm_detail = mb_path(RELEASE);
    assert_eq!(paths[0], warm_detail);
    assert!(
        paths[1..]
            .iter()
            .any(|path| path.starts_with("/ws/2/release/") && *path != warm_detail)
    );
    assert_eq!(
        paths.iter().filter(|path| **path == NETEASE_SEARCH).count(),
        1
    );
    assert_eq!(
        paths.iter().filter(|path| **path == NETEASE_DETAIL).count(),
        1
    );
    assert_eq!(
        (
            terminal.network_requests,
            terminal.cache_hits,
            terminal.shared_requests,
            terminal.associations
        ),
        ((paths.len() - 1) as i64, 1, 0, 0),
        "the editor's prewarm HTTP request happened before this job"
    );
    assert_eq!(terminal.providers.len(), 2);
    let musicbrainz = terminal
        .providers
        .iter()
        .find(|provider| provider.provider == Provider::Musicbrainz)
        .context("missing MusicBrainz statistics")?;
    assert_eq!(
        (
            musicbrainz.requests,
            musicbrainz.cache_hits,
            musicbrainz.failures,
            musicbrainz.rate_limited
        ),
        (1, 1, 0, 1)
    );
    let netease = terminal
        .providers
        .iter()
        .find(|provider| provider.provider == Provider::Netease)
        .context("missing NetEase statistics")?;
    assert_eq!(
        (
            netease.requests,
            netease.cache_hits,
            netease.failures,
            netease.rate_limited
        ),
        (2, 0, 0, 0)
    );
    Ok(())
}

#[tokio::test]
async fn archive_retries_the_same_source_in_order_and_retains_prior_album_artist() -> Result<()> {
    const INPUT: &str = "Inbox/Mix/song.wav";
    const TARGET: &str = "Library/Album Artist/Mix (2011-07-12)/song.wav";
    let server = CatalogServer::bind(|uri, attempt| async move {
        match request_path(&uri) {
            path if path == mb_path(RELEASE) => mb_release(RELEASE, "Mix", ALBUM_ARTIST, None),
            NETEASE_DETAIL if attempt == 1 => cooldown("1"),
            _ => netease(&uri, "Mix"),
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let audio = track(&fixture.root.join(INPUT), "Mix", None, None, Some(RELEASE))?;
    let job = fixture
        .enqueue(
            "Inbox",
            "Library",
            "{album_artist}/{album} ({date})",
            &["musicbrainz", "netease", "qqmusic"],
        )
        .await?;
    let options = job
        .archive_albums
        .as_ref()
        .context("missing accepted archive options")?;
    assert_eq!(options.match_mode, MatchMode::Strict);
    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(
        (finished.updated, finished.failed, finished.skipped),
        (1, 0, 0)
    );
    let rows = fixture.items(&job.id).await?;
    let result = row(&rows, INPUT)?;
    assert_eq!(result.result.actual_path, TARGET);
    assert_eq!(Audio::read(&fixture.root.join(TARGET))?, audio);
    assert!(!fixture.root.join(INPUT).exists());
    let details = fixture.details(&job.id, result).await?;
    let used = details
        .sources
        .iter()
        .filter(|source| !source.fields.is_empty())
        .map(|source| (source.catalog, source.fields.as_slice()))
        .collect::<Vec<_>>();
    assert_eq!(
        used,
        [
            (Catalog::Musicbrainz, &[TagField::AlbumArtist][..]),
            (Catalog::Netease, &[TagField::Date][..]),
        ]
    );
    let requests = server.requests();
    let paths = requests
        .iter()
        .map(|uri| request_path(uri))
        .collect::<Vec<_>>();
    let first = mb_path(RELEASE);
    assert_eq!(
        paths,
        [
            first.as_str(),
            NETEASE_SEARCH,
            NETEASE_DETAIL,
            NETEASE_DETAIL
        ]
    );
    assert_eq!(requests[2], requests[3], "retry changed its request");
    let stats = fixture.stats(&job.id).await?;
    assert_eq!(
        (stats.processed_files, stats.processed_albums),
        (1, Some(1))
    );
    assert_eq!(stats.network_requests, requests.len() as i64);
    assert_eq!(
        (stats.cache_hits, stats.shared_requests, stats.associations),
        (0, 0, 0)
    );
    assert_eq!(details.sources[0].usage.network_requests, 1);
    assert_eq!(details.sources[1].usage.network_requests, 3);
    let provider = stats
        .providers
        .iter()
        .find(|row| row.provider == Provider::Netease)
        .context("missing NetEase statistics")?;
    assert_eq!(
        (provider.requests, provider.failures, provider.rate_limited),
        (3, 0, 1)
    );
    Ok(())
}

#[tokio::test]
async fn the_ready_album_gets_the_base_while_a_path_dependency_waits() -> Result<()> {
    const SLOW: &str = "Inbox/01 Slow (2004-03-15)/slow.wav";
    const FAST: &str = "Inbox/02 Fast/fast.wav";
    const DEPENDENT: &str = "Inbox/00 Dependent/dependent.wav";
    const BASE_TARGET: &str = "Inbox/Record (2004-03-15)/fast.wav";
    const SLOW_TARGET: &str = "Inbox/Record (2004-03-15) - Slow Artist/slow.wav";
    const DEPENDENT_TARGET: &str = "Inbox/01 Slow (2004-03-15)/dependent.wav";
    let release = Arc::new(Semaphore::new(0));
    let server = CatalogServer::bind({
        let release = release.clone();
        move |uri, _| {
            let release = release.clone();
            async move {
                if request_path(&uri) != mb_path(RELEASE) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                release.acquire().await.unwrap().forget();
                mb_release(RELEASE, "Record", "Slow Artist", Some(DATE))
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let slow = track(
        &fixture.root.join(SLOW),
        "Record",
        Some("Slow Artist"),
        None,
        Some(RELEASE),
    )?;
    let fast = track(
        &fixture.root.join(FAST),
        "Record",
        Some("Fast Artist"),
        Some(DATE),
        Some(OTHER_RELEASE),
    )?;
    let dependent = track(
        &fixture.root.join(DEPENDENT),
        "01 Slow",
        Some(ALBUM_ARTIST),
        Some(DATE),
        Some(THIRD_RELEASE),
    )?;
    let job = fixture
        .enqueue("Inbox", "Inbox", DATE_TEMPLATE, &["musicbrainz"])
        .await?;
    eventually(
        "the independent album's recorded move with the first lookup still held",
        || async {
            let current = fixture.job(&job.id).await?;
            ensure!(
                !current.status.is_terminal(),
                "job ended before releasing the slow lookup: {current:?}"
            );
            let moves = fixture.items(&job.id).await?;
            Ok((server.requests().len() == 1
                && moves.iter().any(|row| {
                    row.result.path == FAST && row.result.status == ItemStatus::Updated
                }))
            .then_some(()))
        },
    )
    .await?;
    assert_eq!(Audio::read(&fixture.root.join(BASE_TARGET))?, fast);
    assert_eq!(Audio::read(&fixture.root.join(SLOW))?, slow);
    assert_eq!(Audio::read(&fixture.root.join(DEPENDENT))?, dependent);
    assert!(!fixture.root.join(DEPENDENT_TARGET).exists());
    release.add_permits(1);

    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(
        (finished.updated, finished.failed, finished.skipped),
        (3, 0, 0)
    );
    let rows = fixture.items(&job.id).await?;
    assert_eq!(row(&rows, FAST)?.result.actual_path, BASE_TARGET);
    assert_eq!(row(&rows, DEPENDENT)?.result.actual_path, DEPENDENT_TARGET);
    let slow_row = row(&rows, SLOW)?;
    assert_eq!(slow_row.result.actual_path, SLOW_TARGET);
    let plan = fixture
        .details(&job.id, slow_row)
        .await?
        .album_plan
        .context("missing collision plan")?;
    assert_eq!(
        (plan.action, plan.cause),
        (AlbumAction::Disambiguate, AlbumCause::DifferentRelease)
    );

    let rerun = fixture
        .enqueue("Inbox", "Inbox", DATE_TEMPLATE, &["musicbrainz"])
        .await?;
    let finished = fixture.finish(&rerun.id, JobStatus::Completed).await?;
    assert_eq!(
        (
            finished.unchanged,
            finished.updated,
            finished.failed,
            finished.skipped
        ),
        (3, 0, 0, 0)
    );
    let rows = fixture.items(&rerun.id).await?;
    for (path, original) in [
        (BASE_TARGET, fast),
        (SLOW_TARGET, slow),
        (DEPENDENT_TARGET, dependent),
    ] {
        assert_eq!(row(&rows, path)?.result.status, ItemStatus::Unchanged);
        assert_eq!(Audio::read(&fixture.root.join(path))?, original);
    }
    let details = fixture.details(&rerun.id, row(&rows, SLOW_TARGET)?).await?;
    let source = details
        .sources
        .first()
        .context("missing warm lookup result")?;
    assert_eq!(source.outcome, LookupOutcome::Found);
    assert_eq!(source.usage.cache_hits, 1);
    assert_eq!(source.usage.network_requests, 0);
    assert_eq!(server.requests().len(), 1);
    Ok(())
}
