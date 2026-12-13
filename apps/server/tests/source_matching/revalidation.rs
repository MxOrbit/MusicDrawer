use musicdrawer::domain::diagnostics::LookupOutcome::{Failed, Found};
use serde_json::json;

use super::fixture::{ALBUM, DIRECTORY, SWAPPED_TRACKS, TITLES};
use super::*;

fn editions_with_qq_tracks(tracks: &'static [&'static str]) -> [Edition; 3] {
    [
        Edition::netease(Some(PRIORITY_ARTIST)),
        Edition {
            tracks,
            ..Edition::qq(Some(PRIORITY_ARTIST), Some(QQ_DATE))
        },
        Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE)),
    ]
}

#[tokio::test]
async fn tag_rejects_a_different_track_table_even_when_the_selected_song_matches() -> Result<()> {
    let editions = editions_with_qq_tracks(SWAPPED_TRACKS);
    let fixture = Fixture::new(&editions, Workflow::Tag).await?;
    assert_tag_skips_conflicting_edition(&fixture).await
}

#[tokio::test]
async fn missing_credit_on_another_track_cannot_hide_a_known_artist_conflict() -> Result<()> {
    let editions = editions_with_qq_tracks(TITLES);
    let qq = editions[1];
    for partial in [false, true] {
        let fixture = Fixture::new(&editions, Workflow::Tag).await?;
        let mut detail = qq.detail();
        detail["data"]["list"][1]["singer"] = json!([{"name": "Unrelated Performer"}]);
        if partial {
            detail["data"]["list"][2]["singer"] = json!([]);
        }
        fixture.set_detail(qq, Some(detail));
        assert_tag_skips_conflicting_edition(&fixture).await?;
    }
    Ok(())
}

async fn assert_tag_skips_conflicting_edition(fixture: &Fixture<'_>) -> Result<()> {
    fixture
        .check(
            &[Netease, Qqmusic, Musicbrainz],
            Some("strict"),
            ARCHIVE_TEMPLATE,
            Expected::new(Some(PRIORITY_ARTIST), Some(MB_DATE), &[0, 1, 2])
                .without_links(&[1])
                .noncontributor(1, NoMatch, Some("different_release"), None),
            &[found(0, Strict, &[AlbumArtist]), found(2, Strict, &[Date])],
        )
        .await
}

#[tokio::test]
async fn archive_checks_a_trusted_album_id_against_the_refreshed_track_table() -> Result<()> {
    assert_archive_rejects_changed_table(SWAPPED_TRACKS).await
}

#[tokio::test]
async fn archive_rejects_a_bonus_track_on_a_previously_verified_edition() -> Result<()> {
    const EXPANDED: &[&str] = &[TITLES[0], TITLES[1], TITLES[2], "Reissue Bonus"];
    assert_archive_rejects_changed_table(EXPANDED).await
}

async fn assert_archive_rejects_changed_table(tracks: &'static [&'static str]) -> Result<()> {
    let initial = [Edition::qq(None, None)];
    let fixture = Fixture::new(&initial, Workflow::Archive).await?;
    let (job, rows) = fixture.archive(DIRECTORY, &[Qqmusic], "strict").await?;
    for row in &rows {
        let links = fixture.links(&job, row, Qqmusic).await?;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].matched.album_id, initial[0].id);
        assert_eq!(links[0].matched.confidence, Strict);
    }

    fixture.publish(&editions_with_qq_tracks(tracks));
    let (job, refreshed) = fixture
        .archive("Library", &[Netease, Qqmusic, Musicbrainz], "strict")
        .await?;
    let folder = format!("Library/{PRIORITY_ARTIST}/{ALBUM} ({MB_DATE})");
    for row in &refreshed {
        assert!(rows.iter().any(|old| old.file_id == row.file_id));
        assert_eq!(row.result.actual_path.rsplit_once('/').unwrap().0, folder);
        let sources = fixture.details(&job, row).await?.sources;
        assert_eq!(sources[0].catalog, Netease);
        assert_eq!(sources[0].fields, [AlbumArtist]);
        assert_eq!(sources[1].catalog, Qqmusic);
        assert_eq!(sources[1].usage.associations, 1);
        assert_eq!(sources[1].outcome, NoMatch);
        assert!(sources[1].fields.is_empty());
        assert_eq!(sources[2].catalog, Musicbrainz);
        assert_eq!(sources[2].fields, [Date]);
        assert_eq!(sources[2].confidence, Some(Strict));
    }
    Ok(())
}

#[tokio::test]
async fn qq_detail_cooldown_outlasts_the_album_timeout_without_falling_back() -> Result<()> {
    let editions = [
        Edition::qq(Some(PRIORITY_ARTIST), Some(QQ_DATE)),
        Edition::netease(Some("Fallback Artist")),
    ];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    fixture.limit_detail_once(editions[0], "13");
    let started = std::time::Instant::now();
    let (job, rows) = fixture
        .archive(DIRECTORY, &[Qqmusic, Netease], "strict")
        .await?;
    assert!(started.elapsed() >= std::time::Duration::from_secs(13));
    let detail = Call::Detail(Qqmusic, editions[0].id.into());
    assert_eq!(
        fixture.take_calls(),
        [Call::Search(Qqmusic), detail.clone(), detail]
    );
    let folder = format!("Library/{PRIORITY_ARTIST}/{ALBUM} ({QQ_DATE})");
    for row in &rows {
        assert_eq!(row.result.actual_path.rsplit_once('/').unwrap().0, folder);
        let sources = fixture.details(&job, row).await?.sources;
        assert_eq!(sources[0].catalog, Qqmusic);
        assert_eq!(sources[0].outcome, Found);
        assert_eq!(sources[0].fields, [AlbumArtist, Date]);
        assert_eq!(sources[0].usage.network_requests, 3);
    }
    Ok(())
}

#[tokio::test]
async fn archive_rejects_an_artist_from_a_reissue_that_conflicts_with_the_saved_date() -> Result<()>
{
    let editions = [
        Edition::musicbrainz(None, Some(MB_DATE)),
        Edition {
            title: NEAR_ALBUM,
            ..Edition::qq(Some("Artist of 2008 Reissue"), Some(QQ_DATE))
        },
    ];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    let order = [Musicbrainz, Qqmusic];
    let (first, rows) = fixture.archive(DIRECTORY, &order, "relaxed").await?;
    let folder = format!("Library/Various Artists/{ALBUM} ({MB_DATE})");
    for row in &rows {
        assert_eq!(row.result.actual_path.rsplit_once('/').unwrap().0, folder);
        assert!(fixture.links(&first, row, Qqmusic).await?.is_empty());
    }

    fixture.set_detail(editions[0], None);
    let (job, refreshed) = fixture.archive("Library", &order, "relaxed").await?;
    assert_eq!(job.unchanged, rows.len() as i64);
    for row in &refreshed {
        let previous = rows.iter().find(|old| old.file_id == row.file_id).unwrap();
        assert_eq!(row.result.actual_path, previous.result.actual_path);
        let sources = fixture.details(&job, row).await?.sources;
        assert_eq!(sources[0].outcome, Failed);
        assert_eq!(sources[1].catalog, Qqmusic);
        assert_eq!(sources[1].outcome, NoMatch);
        assert!(sources[1].fields.is_empty());
        assert!(fixture.links(&job, row, Qqmusic).await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn archive_keeps_the_confirmed_date_when_refresh_fails_and_only_a_relaxed_artist_matches()
-> Result<()> {
    let editions = [
        Edition::qq(None, Some(QQ_DATE)),
        Edition {
            title: NEAR_ALBUM,
            ..Edition::netease(Some(PRIORITY_ARTIST))
        },
    ];
    let fixture = Fixture::new(&editions, Workflow::Archive).await?;
    let order = [Qqmusic, Netease];
    let (first, rows) = fixture.archive(DIRECTORY, &order, "relaxed").await?;
    let sources = fixture.details(&first, &rows[0]).await?.sources;
    let folder = format!("{ALBUM} ({QQ_DATE})");
    let initial = format!("Library/Various Artists/{folder}");
    for row in &rows {
        assert_eq!(row.result.actual_path.rsplit_once('/').unwrap().0, initial);
    }
    assert_eq!(sources[0].fields, [Date]);
    assert_eq!(sources[0].confidence, Some(Strict));
    assert_eq!(sources[1].confidence, Some(Relaxed));
    assert!(sources[1].fields.is_empty());

    fixture.set_detail(editions[0], None);
    let (next, refreshed) = fixture.archive("Library", &order, "relaxed").await?;
    for row in &refreshed {
        let previous = rows.iter().find(|old| old.file_id == row.file_id).unwrap();
        assert_eq!(row.result.path, previous.result.actual_path);
        assert_eq!(
            row.result.actual_path.rsplit('/').nth(1),
            Some(folder.as_str())
        );
        let sources = fixture.details(&next, row).await?.sources;
        assert_eq!(sources[0].catalog, Qqmusic);
        assert_eq!(sources[0].outcome, Failed);
        assert_eq!(sources[0].usage.network_requests, 1);
    }
    Ok(())
}

#[tokio::test]
async fn a_new_strict_association_outweighs_the_old_relaxed_id_left_in_the_file() -> Result<()> {
    let old = Edition {
        title: NEAR_ALBUM,
        ..Edition::musicbrainz(Some("Earlier artist"), Some(QQ_DATE))
    };
    let current = Edition {
        id: "10000000-0000-4000-8000-000000000002",
        ..Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE))
    };
    let initial = [old];
    let fixture = Fixture::new(&initial, Workflow::Tag).await?;
    for (mode, field, expected, confidence) in [
        ("relaxed", ReleaseId, old, Relaxed),
        ("strict", Date, current, Strict),
        ("strict", AlbumArtist, current, Strict),
    ] {
        let (job, [row]) = fixture
            .tag_with_cache(&[Musicbrainz], &[field], mode, Some(false))
            .await?;
        assert_eq!(row.result.updated_fields, [field]);
        let tags = fixture.tags(&row.result.path)?;
        assert_eq!(tags.release_id.as_deref(), Some(old.id));
        let links = fixture.links(&job, &row, Musicbrainz).await?;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].matched.album_id, expected.id);
        assert_eq!(links[0].matched.confidence, confidence);
        if field == ReleaseId {
            fixture.publish(&[current]);
        } else {
            assert_eq!(tags.date.as_deref(), current.date);
        }
        if field == AlbumArtist {
            assert_eq!(tags.album_artist.as_deref(), current.artist);
        }
    }
    Ok(())
}

#[tokio::test]
async fn repeated_recording_reuses_the_position_verified_by_the_first_tag_job() -> Result<()> {
    let editions = [Edition::musicbrainz(Some(PRIORITY_ARTIST), Some(MB_DATE))];
    let fixture = Fixture::new(&editions, Workflow::Tag).await?;
    let mut detail = editions[0].detail();
    let tracks = &mut detail["media"][0]["tracks"];
    tracks[2] = tracks[0].clone();
    tracks[2]["position"] = json!(3);
    fixture.set_detail(editions[0], Some(detail));

    for field in [Date, AlbumArtist] {
        let (job, [row]) = fixture.tag_one(&[Musicbrainz], &[field], "strict").await?;
        assert_eq!(row.result.updated_fields, [field]);
        let tags = fixture.tags(&row.result.path)?;
        assert_eq!(tags.track, Some(1));
        assert_eq!(tags.date.as_deref(), Some(MB_DATE));
        let sources = fixture.details(&job, &row).await?.sources;
        assert_eq!(sources[0].outcome, Found);
        assert_eq!(sources[0].confidence, Some(Strict));
        let links = fixture.links(&job, &row, Musicbrainz).await?;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].matched.track_id, Some(editions[0].track_id(1)));
        if field == AlbumArtist {
            assert_eq!(tags.album_artist.as_deref(), Some(PRIORITY_ARTIST));
            assert_eq!(sources[0].usage.associations, 1);
            assert_eq!(sources[0].usage.network_requests, 0);
        }
    }
    Ok(())
}
