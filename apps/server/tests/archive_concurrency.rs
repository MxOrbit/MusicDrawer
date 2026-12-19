use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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
async fn archive_waits_for_the_failed_endpoint_and_resumes_when_it_recovers() -> Result<()> {
    const FAILURES: usize = 3;
    const LAST: usize = FAILURES + 1;
    fn release(index: usize) -> String {
        format!("00000000-0000-4000-8000-{index:012x}")
    }

    let server = CatalogServer::bind(|uri, attempt| async move {
        let path = request_path(&uri);
        if let Some(index) = (1..=LAST).find(|&index| path == mb_path(&release(index))) {
            if index <= FAILURES && attempt == 1 {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            return mb_release(
                &release(index),
                &format!("Album {index}"),
                ALBUM_ARTIST,
                Some(DATE),
            );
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
    // Hold a fresh lookup until the earlier failures have opened the gate.
    let last_input = format!("Inbox/Album {LAST}/song.wav");
    let locked = std::fs::File::open(fixture.root.join(&last_input))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let job = fixture
        .enqueue("Inbox", "Library", DATE_TEMPLATE, &["musicbrainz"])
        .await?;
    eventually(
        "three upstream failures to reach the job statistics",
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
    flock(&locked, FlockOperation::Unlock)?;
    let resume_at = eventually(
        "the fresh archive lookup to wait on MusicBrainz",
        || async {
            let stats = fixture.stats(&job.id).await?;
            let paused = stats.provider_waiting.iter().find(|wait| {
                wait.provider == Provider::Musicbrainz && wait.paths.contains(&last_input)
            });
            Ok(paused.map(|wait| wait.resume_at))
        },
    )
    .await?;
    assert_eq!(server.requests().len(), FAILURES);
    assert!(fixture.items(&job.id).await?.is_empty());

    // The normal job completion timeout starts once probing is due.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let remaining = resume_at.saturating_sub(now).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(remaining)).await;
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
        ((LAST + FAILURES) as i64, FAILURES as i64, 0)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), LAST + FAILURES, "{requests:?}");
    let rows = fixture.items(&job.id).await?;
    for index in 1..=LAST {
        let path = format!("Inbox/Album {index}/song.wav");
        let item = row(&rows, &path)?;
        let details = fixture.details(&job.id, item).await?;
        let source = details
            .sources
            .first()
            .context("missing source diagnostic")?;
        assert_eq!(source.outcome, LookupOutcome::Found);
        assert_eq!(
            item.result.actual_path,
            format!("Library/Album {index} ({DATE})/song.wav")
        );
        let path = mb_path(&release(index));
        let actual_requests = requests
            .iter()
            .filter(|uri| request_path(uri) == path)
            .collect::<Vec<_>>();
        let expected_requests = if index == LAST { 1 } else { 2 };
        assert_eq!(actual_requests.len(), expected_requests, "{path}");
        assert!(actual_requests.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(source.usage.network_requests, expected_requests as u32);
    }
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
        .archive_music
        .as_ref()
        .and_then(|options| options.albums.as_ref())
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
                !current.run_status.state.is_terminal(),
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
