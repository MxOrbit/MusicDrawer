use anyhow::Result;
use musicdrawer::domain::{
    diagnostics::LookupOutcome::{Found, NoData, NoMatch, NotQueried},
    refinement::Catalog::{Musicbrainz, Netease, Qqmusic},
    source_cache::{
        Confidence::{Relaxed, Strict},
        SourceLink,
    },
    stats::Provider,
    tagging::TagField::{AlbumArtist, Date, RecordingId, ReleaseId},
};

#[path = "source_matching/fixture.rs"]
mod fixture;
#[path = "source_matching/revalidation.rs"]
mod revalidation;

use fixture::{
    ARCHIVE_TEMPLATE, Call, DATE, Edition, Expected, Fixture, MB_DATE, NEAR_ALBUM, PRIORITY_ARTIST,
    QQ_DATE, Workflow, check_both, found,
};

#[tokio::test]
async fn tag_stats_explain_a_partial_result_against_the_provider_requests() -> Result<()> {
    let editions = [Edition::netease(Some(PRIORITY_ARTIST))];
    let fixture = Fixture::new(&editions, Workflow::Tag).await?;
    let (job, [row]) = fixture
        .tag_one(&[Netease], &[AlbumArtist, Date], "strict")
        .await?;
    assert_eq!(row.result.updated_fields, [AlbumArtist]);
    assert_eq!(row.result.missing, [Date.as_str()]);
    let calls = fixture.take_calls();
    assert_eq!(
        calls,
        [
            Call::Search(Netease),
            Call::Detail(Netease, editions[0].id.into())
        ]
    );
    let details = fixture.details(&job, &row).await?;
    let [source] = details.sources.as_slice() else {
        anyhow::bail!("expected one source diagnostic: {details:?}");
    };
    assert_eq!(source.catalog, Netease);
    assert_eq!((source.outcome, source.confidence), (Found, Some(Strict)));
    assert_eq!(source.fields, [AlbumArtist]);
    assert_eq!(source.usage.network_requests, calls.len() as u32);
    assert!(source.errors.is_empty());

    let stats = fixture.stats(&job).await?;
    assert_eq!((stats.processed_files, stats.processed_albums), (1, None));
    assert_eq!(stats.partial_tag_files, 1);
    assert_eq!(
        stats.updated_fields,
        [(AlbumArtist.as_str().into(), 1)].into()
    );
    assert_eq!(stats.remaining_fields, [(Date.as_str().into(), 1)].into());
    assert_eq!(stats.network_requests, calls.len() as i64);
    assert_eq!(
        (stats.cache_hits, stats.shared_requests, stats.associations),
        (0, 0, 0)
    );
    let [provider] = stats.providers.as_slice() else {
        anyhow::bail!("expected one provider row: {:?}", stats.providers);
    };
    assert_eq!(provider.provider, Provider::Netease);
    assert_eq!(provider.requests, stats.network_requests);
    assert_eq!((provider.failures, provider.rate_limited), (0, 0));
    Ok(())
}

#[tokio::test]
async fn two_actual_strict_matches_fill_separate_fields_in_relaxed_mode() -> Result<()> {
    let editions = [
        Edition::netease(Some(PRIORITY_ARTIST)),
        Edition::qq(Some("priority release artist"), Some(DATE)),
        Edition::musicbrainz(Some("Unused artist"), Some(MB_DATE)),
    ];
    check_both(
        &editions,
        Some("relaxed"),
        Expected::new(Some(PRIORITY_ARTIST), Some(DATE), &[0, 1]),
        &[found(0, Strict, &[AlbumArtist]), found(1, Strict, &[Date])],
    )
    .await
}

#[tokio::test]
async fn strict_contribution_rejects_a_relaxed_date_and_continues_to_strict() -> Result<()> {
    let editions = [
        Edition::netease(Some(PRIORITY_ARTIST)),
        Edition {
            title: NEAR_ALBUM,
            ..Edition::qq(None, Some(QQ_DATE))
        },
        Edition::musicbrainz(None, Some(MB_DATE)),
    ];
    check_both(
        &editions,
        Some("relaxed"),
        Expected::new(Some(PRIORITY_ARTIST), Some(MB_DATE), &[0, 1, 2])
            .without_links(&[1])
            .noncontributor(1, NoMatch, Some("strict_match_required"), Some(Relaxed)),
        &[found(0, Strict, &[AlbumArtist]), found(2, Strict, &[Date])],
    )
    .await
}

#[tokio::test]
async fn an_exact_title_and_track_table_do_not_override_conflicting_release_artists() -> Result<()>
{
    let editions = [
        Edition::netease(Some(PRIORITY_ARTIST)),
        Edition::qq(Some("A Different Release Artist"), Some(QQ_DATE)),
        Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE)),
    ];
    check_both(
        &editions,
        Some("strict"),
        Expected::new(Some(PRIORITY_ARTIST), Some(MB_DATE), &[0, 1, 2]).without_links(&[1]),
        &[found(0, Strict, &[AlbumArtist]), found(2, Strict, &[Date])],
    )
    .await
}

#[tokio::test]
async fn a_relaxed_first_contribution_locks_the_edition() -> Result<()> {
    let editions = [
        Edition {
            title: NEAR_ALBUM,
            ..Edition::netease(Some(PRIORITY_ARTIST))
        },
        Edition::qq(None, Some(QQ_DATE)),
    ];
    check_both(
        &editions,
        Some("relaxed"),
        Expected::new(Some(PRIORITY_ARTIST), None, &[0])
            .without_links(&[1])
            .noncontributor(1, NotQueried, Some("relaxed_release_locked"), None),
        &[found(0, Relaxed, &[AlbumArtist])],
    )
    .await
}

#[tokio::test]
async fn a_relaxed_match_without_a_requested_value_does_not_lock() -> Result<()> {
    let editions = [
        Edition {
            title: NEAR_ALBUM,
            ..Edition::netease(None)
        },
        Edition::qq(Some(PRIORITY_ARTIST), Some(DATE)),
    ];
    check_both(
        &editions,
        Some("relaxed"),
        Expected::new(Some(PRIORITY_ARTIST), Some(DATE), &[0, 1]).noncontributor(
            0,
            NoData,
            None,
            Some(Relaxed),
        ),
        &[found(1, Strict, &[AlbumArtist, Date])],
    )
    .await
}

#[tokio::test]
async fn equally_plausible_editions_do_not_choose_the_first_result() -> Result<()> {
    let editions = [
        Edition {
            title: NEAR_ALBUM,
            ..Edition::qq(Some("First candidate"), Some(QQ_DATE))
        },
        Edition {
            id: "0024bjiL2aocxT",
            title: NEAR_ALBUM,
            ..Edition::qq(Some("Second candidate"), Some(MB_DATE))
        },
        Edition::netease(Some(PRIORITY_ARTIST)),
    ];
    check_both(
        &editions,
        Some("relaxed"),
        Expected::new(Some(PRIORITY_ARTIST), None, &[0, 1, 2])
            .without_links(&[0])
            .noncontributor(0, NoMatch, Some("ambiguous_match"), None),
        &[found(2, Strict, &[AlbumArtist])],
    )
    .await
}

#[tokio::test]
async fn default_strict_rejects_near_titles_in_both_workflows() -> Result<()> {
    let editions = [
        Edition {
            title: NEAR_ALBUM,
            ..Edition::netease(Some("Near edition artist"))
        },
        Edition::qq(Some(PRIORITY_ARTIST), Some(DATE)),
    ];
    check_both(
        &editions,
        None,
        Expected::new(Some(PRIORITY_ARTIST), Some(DATE), &[0, 1])
            .search_only(&[0])
            .without_links(&[0]),
        &[found(1, Strict, &[AlbumArtist, Date])],
    )
    .await
}

#[tokio::test]
async fn archive_strict_requires_every_track_at_the_expected_position() -> Result<()> {
    let editions = [
        Edition {
            tracks: fixture::SWAPPED_TRACKS,
            ..Edition::qq(Some("Wrong edition artist"), Some(QQ_DATE))
        },
        Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE)),
    ];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    fixture
        .check(
            &[Qqmusic, Musicbrainz],
            Some("strict"),
            ARCHIVE_TEMPLATE,
            Expected::new(Some(PRIORITY_ARTIST), Some(MB_DATE), &[0, 1]).without_links(&[0]),
            &[found(1, Strict, &[AlbumArtist, Date])],
        )
        .await
}

#[tokio::test]
async fn archive_artist_only_lookup_moves_without_writing_provider_tags() -> Result<()> {
    let editions = [
        Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE)),
        Edition::qq(Some("Unused artist"), Some(QQ_DATE)),
    ];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    fixture
        .check(
            &[Musicbrainz, Qqmusic],
            None,
            "{album_artist}/{album}",
            Expected::new(Some(PRIORITY_ARTIST), None, &[0]).without_links(&[1]),
            &[found(0, Strict, &[AlbumArtist])],
        )
        .await
}

#[tokio::test]
async fn archive_with_lookup_disabled_uses_the_artist_fallback_without_requesting_sources()
-> Result<()> {
    let editions = [Edition::netease(Some(PRIORITY_ARTIST))];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    fixture
        .check(
            &[Netease],
            None,
            "{album_artist}/{album}",
            Expected::new(None, None, &[]).offline().without_links(&[0]),
            &[],
        )
        .await
}

#[tokio::test]
async fn a_relaxed_musicbrainz_write_cannot_prove_itself_on_a_later_strict_job() -> Result<()> {
    let editions = [
        Edition {
            title: NEAR_ALBUM,
            ..Edition::musicbrainz(Some("Relaxed album artist"), Some(MB_DATE))
        },
        Edition::qq(Some(PRIORITY_ARTIST), Some(DATE)),
    ];
    let [mb, qq] = editions;
    let fixture = Fixture::new(&editions, Workflow::Tag).await?;
    let (job, [first]) = fixture
        .tag_one(&[Musicbrainz], &[RecordingId, ReleaseId], "relaxed")
        .await?;
    assert_eq!(first.result.updated_fields, [RecordingId, ReleaseId]);
    let initial = fixture.details(&job, &first).await?;
    assert_eq!(initial.sources[0].confidence, Some(Relaxed));
    let embedded = fixture.tags(&first.result.path)?;
    assert_eq!(embedded.release_id.as_deref(), Some(mb.id));
    assert_eq!(embedded.recording_id, Some(mb.track_id(1)));
    let [saved]: [SourceLink; 1] = fixture
        .links(&job, &first, Musicbrainz)
        .await?
        .try_into()
        .unwrap();
    assert_eq!(saved.matched.confidence, Relaxed);
    assert_eq!(
        fixture.take_calls(),
        [
            Call::Search(Musicbrainz),
            Call::BrowseMusicbrainz,
            Call::Detail(Musicbrainz, mb.id.into())
        ]
    );

    let (job, [second]) = fixture
        .tag_one(&[Musicbrainz, Qqmusic], &[AlbumArtist, Date], "strict")
        .await?;
    assert_eq!(first.file_id, second.file_id);
    assert_eq!(second.result.updated_fields, [AlbumArtist, Date]);
    assert!(second.result.missing.is_empty());
    let result = fixture.tags(&second.result.path)?;
    assert_eq!(result.date.as_deref(), Some(DATE));
    assert_eq!(result.album_artist.as_deref(), Some(PRIORITY_ARTIST));
    assert_eq!(result.release_id, embedded.release_id);
    let details = fixture.details(&job, &second).await?;
    assert_eq!(details.sources[0].catalog, Musicbrainz);
    assert_eq!(details.sources[0].outcome, NoMatch);
    assert!(details.sources[0].fields.is_empty());
    assert_eq!(details.sources[1].confidence, Some(Strict));
    let [retained]: [SourceLink; 1] = fixture
        .links(&job, &second, Musicbrainz)
        .await?
        .try_into()
        .unwrap();
    assert_eq!(retained.matched, saved.matched);
    // The fixture only accepts searches containing local title/album evidence.
    assert_eq!(
        fixture.take_calls(),
        [
            Call::Search(Musicbrainz),
            Call::Search(Qqmusic),
            Call::Detail(Qqmusic, qq.id.into())
        ]
    );
    Ok(())
}
