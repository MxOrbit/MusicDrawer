#[allow(dead_code)]
#[path = "archive_concurrency/fixture.rs"]
mod fixture;
#[path = "music_archive_online/retries.rs"]
mod retries;
#[path = "music_archive_online/sidecars.rs"]
mod sidecars;

use std::{
    fs,
    os::unix::fs::{FileExt, MetadataExt},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use fixture::{
    ALBUM_ARTIST, Audio, CatalogServer, DATE, Fixture, TRACK_ARTIST, eventually, mb_path,
    mb_release, request_path, track,
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::{
    diagnostics::{LookupOutcome, SourceUsage},
    jobs::{ItemStatus, Job, JobStatus},
    source_cache::Confidence,
    stats::Provider,
    tagging::TagField,
};
use serde_json::json;
use tokio::sync::Semaphore;

const EDITION: &str = "10000000-0000-4000-8000-000000000001";
const REISSUE: &str = "10000000-0000-4000-8000-000000000002";
const FIRST: &str = "Inbox/First/one.wav";
const SECOND: &str = "Inbox/Second/two.wav";
const ORIGINAL_FOLDER: &str = "Library/Album Artist/Record (2004-03-15)";

fn edition(id: &str, complete: bool) -> Response {
    let song = |number: u32, title: &str| {
        json!({
            "position": number, "title": title,
            "recording": {
                "id": format!("20000000-0000-4000-8000-{number:012}"),
                "title": title, "artist-credit": [{"name": TRACK_ARTIST}]
            }
        })
    };
    let date = if id == EDITION { DATE } else { "2012-11" };
    Json(json!({
        "id": id, "title": "Record", "date": date,
        "artist-credit": [{"name": ALBUM_ARTIST}],
        "media": [
            {"position": 1, "track-count": 2, "tracks": [song(1,"Song"), song(2,"Two")]},
            {"position": 2, "track-count": if complete { 1 } else { 2 }, "tracks": [song(1,"Bonus")]}
        ]
    }))
    .into_response()
}

fn write_group(fixture: &Fixture) -> Result<[Audio; 2]> {
    write_group_with_artists(fixture, [None, None])
}

fn write_group_with_artists(fixture: &Fixture, artists: [Option<&str>; 2]) -> Result<[Audio; 2]> {
    let first = track(
        &fixture.root.join(FIRST),
        "Record",
        artists[0],
        None,
        Some(EDITION),
    )?;
    let second = fixture.root.join(SECOND);
    track(&second, "Record", None, None, Some(EDITION))?;
    let mut tags = Tag::new(TagType::Id3v2);
    tags.set_title("Two".into());
    tags.set_album("Record".into());
    tags.set_artist(TRACK_ARTIST.into());
    tags.set_track(2);
    if let Some(artist) = artists[1] {
        tags.insert_text(ItemKey::AlbumArtist, artist.into());
    }
    let mut native = Id3v2Tag::from(tags);
    native.insert_user_text("MusicBrainz Album Id".into(), EDITION.into());
    native.save_to_path(&second, WriteOptions::default())?;
    Ok([first, Audio::read(&second)?])
}

async fn enqueue(fixture: &Fixture, directory: &str, prefer_cache: bool) -> Result<Job> {
    fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music", "directory": directory,
                "archive_music": {"albums": {
                    "destination": "Library",
                    "directory_template": "{album_artist}/{album} ({date})",
                    "lookup_release_date": true, "catalogs": ["musicbrainz"],
                    "prefer_cache": prefer_cache
                }}
            })),
            StatusCode::ACCEPTED,
        )
        .await
}

fn assert_audio(fixture: &Fixture, expected: &Audio, path: &str) -> Result<()> {
    assert_eq!(
        &Audio::read(&fixture.root.join(path)).with_context(|| path.to_owned())?,
        expected
    );
    Ok(())
}

fn write_single(fixture: &Fixture, path: &str, title: &str, artist: &str) -> Result<Audio> {
    let path = fixture.root.join(path);
    track(&path, "Record", None, None, None)?;
    let mut tags = Id3v2Tag::default();
    tags.set_title(title.into());
    tags.set_artist(artist.into());
    tags.save_to_path(&path, WriteOptions::default())?;
    Audio::read(&path)
}

#[tokio::test]
async fn one_verified_lookup_per_release_and_one_warm_hit_for_both_members() -> Result<()> {
    let server = CatalogServer::bind(|uri, _| async move {
        if request_path(&uri) == mb_path(EDITION) {
            return edition(EDITION, true);
        }
        StatusCode::NOT_FOUND.into_response()
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let [first, second] = write_group(&fixture)?;
    for (directory, expected) in [
        (
            "Inbox",
            SourceUsage {
                network_requests: 1,
                ..Default::default()
            },
        ),
        (
            "Library",
            SourceUsage {
                cache_hits: 1,
                associations: 1,
                ..Default::default()
            },
        ),
    ] {
        let job = enqueue(&fixture, directory, true).await?;
        let job = fixture.finish(&job.id, JobStatus::Completed).await?;
        let rows = fixture.items(&job.id).await?;
        let changes = if directory == "Inbox" { (2, 0) } else { (0, 2) };
        assert_eq!((job.updated, job.unchanged), changes, "{rows:?}");
        assert_eq!(rows.len(), 2);
        let stats = fixture.stats(&job.id).await?;
        assert_eq!(stats.network_requests, i64::from(expected.network_requests));
        assert_eq!(stats.cache_hits, i64::from(expected.cache_hits));
        assert_eq!(stats.associations, i64::from(expected.associations));
        assert_eq!(stats.shared_requests, 0);
        for row in &rows {
            let details = fixture.details(&job.id, row).await?;
            let [source] = details.sources.as_slice() else {
                anyhow::bail!("expected one album source: {details:?}");
            };
            assert_eq!(source.usage, expected);
            assert_eq!(source.outcome, LookupOutcome::Found);
            assert_eq!(source.confidence, Some(Confidence::Strict));
            assert_eq!(
                source.fields,
                [TagField::AlbumArtist, TagField::Date, TagField::Disc]
            );
        }
        assert_audio(&fixture, &first, &format!("{ORIGINAL_FOLDER}/CD1/one.wav"))?;
        assert_audio(
            &fixture,
            &second,
            &format!("{ORIGINAL_FOLDER}/Unknown Disc/two.wav"),
        )?;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(request_path(&requests[0]), mb_path(EDITION));
    }
    Ok(())
}

#[tokio::test]
async fn strict_online_merge_counts_the_lookup_that_supplied_its_tags() -> Result<()> {
    let server = CatalogServer::bind(|uri, _| async move {
        if request_path(&uri) == mb_path(EDITION) {
            return edition(EDITION, true);
        }
        StatusCode::NOT_FOUND.into_response()
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    write_group(&fixture)?;
    let job: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music", "directory": "Inbox",
                "archive_music": {"albums": {
                    "destination": "Library",
                    "directory_template": "{album_artist}/{album} ({date})",
                    "lookup_release_date": true, "catalogs": ["musicbrainz"],
                    "match_mode": "relaxed", "unify_album_metadata": true,
                    "album_metadata_preference": "online",
                    "unit_selection": {"strategy": "merge"}
                }}
            })),
            StatusCode::ACCEPTED,
        )
        .await?;
    let job = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(job.updated, 2);
    for row in fixture.items(&job.id).await? {
        let bytes = fs::read(fixture.root.join(row.result.actual_path))?;
        for value in [ALBUM_ARTIST, DATE] {
            assert!(
                bytes
                    .windows(value.len())
                    .any(|bytes| bytes == value.as_bytes())
            );
        }
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(request_path(&requests[0]), mb_path(EDITION));
    let stats = fixture.stats(&job.id).await?;
    assert!(stats.usage_complete);
    assert_eq!(stats.network_requests, 1, "{stats:?}");
    assert_eq!(
        stats
            .providers
            .iter()
            .find(|stats| stats.provider == Provider::Musicbrainz)
            .context("missing MusicBrainz request statistics")?
            .requests,
        1
    );
    Ok(())
}

#[tokio::test]
async fn an_independent_track_publishes_while_album_merge_checks_its_members() -> Result<()> {
    merge_waiting_for_metadata(false).await
}

#[tokio::test]
async fn an_album_with_conflicting_artists_can_still_share_a_target_with_a_track() -> Result<()> {
    merge_waiting_for_metadata(true).await
}

async fn merge_waiting_for_metadata(shared_target: bool) -> Result<()> {
    let complete_lookup = Arc::new(Semaphore::new(0));
    let server = CatalogServer::bind({
        let complete_lookup = complete_lookup.clone();
        move |uri, _| {
            let complete_lookup = complete_lookup.clone();
            async move {
                if request_path(&uri) == mb_path(EDITION) {
                    complete_lookup.acquire().await.unwrap().forget();
                    return edition(EDITION, true);
                }
                StatusCode::NOT_FOUND.into_response()
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let (artists, destination, artist, template, title) = if shared_target {
        (
            [Some("Artist One"), Some("Artist Two")],
            "Library",
            ALBUM_ARTIST,
            "{artist}/Record",
            "Song",
        )
    } else {
        (
            [None, None],
            "Singles",
            TRACK_ARTIST,
            "{artist}",
            "Independent",
        )
    };
    write_group_with_artists(&fixture, artists)?;
    fs::create_dir_all(fixture.root.join(destination))?;
    const SINGLE: &str = "Inbox/Independent.wav";
    write_single(&fixture, SINGLE, title, artist)?;
    let independent = fixture.root.join(SINGLE);
    let job: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music", "directory": "Inbox",
                "archive_music": {
                    "albums": {
                        "destination": "Library",
                        "lookup_release_date": true, "catalogs": ["musicbrainz"],
                        "filename_template": "{title}",
                        "unify_album_metadata": true, "album_metadata_preference": "online",
                        "unit_selection": {"strategy": "merge"}
                    },
                    "tracks": {
                        "destination": destination, "filename_template": "{title}",
                        "directory_template": template, "custom_directory": shared_target
                    }
                }
            })),
            StatusCode::ACCEPTED,
        )
        .await?;
    eventually("album lookup pending", || async {
        Ok((!server.requests().is_empty()).then_some(()))
    })
    .await?;
    if shared_target {
        let published = tokio::time::timeout(
            Duration::from_millis(650),
            eventually("unrelated target publication", || async {
                Ok((!independent.exists()).then_some(()))
            }),
        )
        .await;
        assert!(
            published.is_err(),
            "the album still has an unresolved target"
        );
        assert!(independent.is_file());
    } else {
        eventually("independent publication during album lookup", || async {
            let published = fixture
                .items(&job.id)
                .await?
                .iter()
                .any(|row| row.result.actual_path == "Singles/Track Artist/Independent.wav");
            Ok(published.then_some(()))
        })
        .await?;
        assert!(!independent.exists());
    }
    assert!(fixture.root.join(FIRST).is_file());
    assert!(fixture.root.join(SECOND).is_file());
    complete_lookup.add_permits(1);
    let job = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(job.updated, 3);
    Ok(())
}

#[tokio::test]
async fn only_a_track_sharing_an_album_target_waits_for_online_naming() -> Result<()> {
    const ALBUM: &str = "Inbox/01 Album/album.wav";
    const COLLISION: &str = "Inbox/02 Collision.wav";
    const INDEPENDENT: &str = "Inbox/03 Independent.wav";
    const INDEPENDENT_TARGET: &str = "Library/Track Artist/Record (2004-03-15)/Independent.wav";
    let complete_lookup = Arc::new(Semaphore::new(0));
    let server = CatalogServer::bind({
        let complete_lookup = complete_lookup.clone();
        move |uri, _| {
            let complete_lookup = complete_lookup.clone();
            async move {
                if request_path(&uri) != mb_path(EDITION) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                complete_lookup.acquire().await.unwrap().forget();
                mb_release(EDITION, "Record", ALBUM_ARTIST, Some(DATE))
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let album = track(
        &fixture.root.join(ALBUM),
        "Record",
        Some(ALBUM_ARTIST),
        None,
        Some(EDITION),
    )?;
    let collision = write_single(&fixture, COLLISION, "Song", ALBUM_ARTIST)?;
    let independent = write_single(&fixture, INDEPENDENT, "Independent", TRACK_ARTIST)?;
    let job: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music", "directory": "Inbox",
                "archive_music": {
                    "albums": {
                        "destination": "Library",
                        "directory_template": "{album_artist}/{album} ({date})",
                        "disc_mode": "flat", "lookup_release_date": true, "catalogs": ["musicbrainz"],
                        "filename_template": "{title}"
                    },
                    "tracks": {
                        "destination": "Library", "filename_template": "{title}",
                        "custom_directory": true, "conflict": "keep_both",
                        "directory_template": "{artist}/Record (2004-03-15)"
                    }
                }
            })),
            StatusCode::ACCEPTED,
        )
        .await?;
    eventually(
        "independent track published during the album lookup",
        || async {
            let items = fixture.items(&job.id).await?;
            Ok((!server.requests().is_empty()
                && items
                    .iter()
                    .any(|row| row.result.actual_path == INDEPENDENT_TARGET))
            .then_some(()))
        },
    )
    .await?;
    assert_audio(&fixture, &independent, INDEPENDENT_TARGET)?;
    let published_early = tokio::time::timeout(
        Duration::from_millis(650),
        eventually("colliding track published before naming", || async {
            Ok((!fixture.root.join(COLLISION).exists()).then_some(()))
        }),
    )
    .await;
    assert!(
        published_early.is_err(),
        "the album target is still unresolved"
    );
    assert_audio(&fixture, &collision, COLLISION)?;
    assert_audio(&fixture, &album, ALBUM)?;
    assert!(
        !fixture
            .root
            .join(format!("{ORIGINAL_FOLDER}/Song.wav"))
            .exists()
    );

    complete_lookup.add_permits(1);
    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(
        (finished.updated, finished.failed, finished.skipped),
        (3, 0, 0)
    );
    let items = fixture.items(&job.id).await?;
    let result = |source| {
        items
            .iter()
            .find(|row| row.result.path == source)
            .with_context(|| format!("missing result for {source}"))
            .map(|row| row.result.actual_path.as_str())
    };
    let album_target = result(ALBUM)?;
    let collision_target = result(COLLISION)?;
    assert_ne!(album_target, collision_target);
    assert_audio(&fixture, &album, album_target)?;
    assert_audio(&fixture, &collision, collision_target)?;
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn twelve_online_merge_groups_leave_room_for_an_independent_track() -> Result<()> {
    const HELD: usize = 12;
    const SINGLE: &str = "Inbox/zz Independent.wav";
    const TARGET: &str = "Singles/Track Artist/Independent.wav";
    let complete_lookup = Arc::new(Semaphore::new(0));
    let releases = (0..HELD)
        .map(|index| {
            (
                format!("00000000-0000-4000-8000-{index:012x}"),
                format!("Artist {index:02}"),
            )
        })
        .collect::<Vec<_>>();
    let server = CatalogServer::bind({
        let releases = releases.clone();
        let complete_lookup = complete_lookup.clone();
        move |uri, _| {
            let complete_lookup = complete_lookup.clone();
            let release = releases
                .iter()
                .find(|(id, _)| request_path(&uri) == mb_path(id))
                .cloned();
            async move {
                let Some((id, artist)) = release else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                complete_lookup.acquire().await.unwrap().forget();
                mb_release(&id, "Record", &artist, Some(DATE))
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let mut sources = Vec::new();
    for (index, (id, artist)) in releases.iter().enumerate() {
        let source = format!("Inbox/{index:02} Album/album.wav");
        track(
            &fixture.root.join(&source),
            "Record",
            Some(artist),
            None,
            Some(id),
        )?;
        sources.push(source);
    }
    fs::create_dir(fixture.root.join("Singles"))?;
    let independent = write_single(&fixture, SINGLE, "Independent", TRACK_ARTIST)?;
    let job: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "archive_music", "directory": "Inbox",
                "archive_music": {
                    "albums": {
                        "destination": "Library",
                        "directory_template": "{album_artist}/{album} ({date})",
                        "lookup_release_date": true, "catalogs": ["musicbrainz"], "unify_album_metadata": true,
                        "album_metadata_preference": "online",
                        "unit_selection": {"strategy": "merge"}
                    },
                    "tracks": {"destination": "Singles", "filename_template": "{title}"}
                }
            })),
            StatusCode::ACCEPTED,
        )
        .await?;
    let published = tokio::time::timeout(
        Duration::from_secs(4),
        eventually(
            "independent receipt with provider responses held",
            || async {
                let items = fixture.items(&job.id).await?;
                Ok((!server.requests().is_empty()
                    && items.iter().any(|row| {
                        row.result.path == SINGLE && row.result.status == ItemStatus::Updated
                    }))
                .then_some(()))
            },
        ),
    )
    .await;
    let album_sources_intact = sources
        .iter()
        .all(|source| fixture.root.join(source).is_file());
    complete_lookup.add_permits(HELD * 2);
    published.context("online preparations blocked the independent track")??;
    assert!(album_sources_intact);
    assert_audio(&fixture, &independent, TARGET)?;
    assert_eq!(
        fixture.finish(&job.id, JobStatus::Completed).await?.updated,
        HELD as i64 + 1
    );
    Ok(())
}

#[tokio::test]
async fn incomplete_disc_evidence_and_failed_refresh_preserve_verified_naming() -> Result<()> {
    let server = CatalogServer::bind(|uri, attempt| async move {
        if request_path(&uri) == mb_path(EDITION) && attempt == 1 {
            return edition(EDITION, false);
        }
        StatusCode::BAD_REQUEST.into_response()
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let [first, second] = write_group(&fixture)?;
    for directory in ["Inbox", "Library"] {
        let job = enqueue(&fixture, directory, false).await?;
        let job = fixture.finish(&job.id, JobStatus::Completed).await?;
        let rows = fixture.items(&job.id).await?;
        let changes = if directory == "Inbox" { (2, 0) } else { (0, 2) };
        assert_eq!((job.updated, job.unchanged), changes, "{rows:?}");
        assert_eq!(fixture.stats(&job.id).await?.network_requests, 1);
        for row in &rows {
            let details = fixture.details(&job.id, row).await?;
            let source = &details.sources[0];
            if directory == "Inbox" {
                assert_eq!(source.fields, [TagField::AlbumArtist, TagField::Date]);
            } else {
                assert_eq!(source.outcome, LookupOutcome::Failed);
                assert!(!source.errors.is_empty());
                assert!(source.fields.is_empty());
            }
        }
        assert_audio(&fixture, &first, &format!("{ORIGINAL_FOLDER}/one.wav"))?;
        assert_audio(&fixture, &second, &format!("{ORIGINAL_FOLDER}/two.wav"))?;
    }
    assert_eq!(server.requests().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_changed_member_cannot_follow_the_old_response_after_lookup() -> Result<()> {
    let resume = Arc::new(Semaphore::new(0));
    let server = CatalogServer::bind({
        let resume = resume.clone();
        move |uri, attempt| {
            let resume = resume.clone();
            async move {
                if request_path(&uri) == mb_path(EDITION) {
                    if attempt == 1 {
                        resume.acquire().await.unwrap().forget();
                    }
                    return edition(EDITION, true);
                }
                if request_path(&uri) == mb_path(REISSUE) {
                    return edition(REISSUE, true);
                }
                StatusCode::NOT_FOUND.into_response()
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let [first, _] = write_group(&fixture)?;
    let job = enqueue(&fixture, "Inbox", true).await?;
    eventually("first naming request", || async {
        Ok((!server.requests().is_empty()).then_some(()))
    })
    .await?;
    let path = fixture.root.join(SECOND);
    let before = fs::metadata(&path)?;
    let offset = fs::read(&path)?
        .windows(EDITION.len())
        .position(|value| value == EDITION.as_bytes())
        .context("missing native release ID")?;
    let file = fs::OpenOptions::new().write(true).open(&path)?;
    file.write_all_at(REISSUE.as_bytes(), offset as u64)?;
    file.set_modified(before.modified()?)?;
    drop(file);
    let after = fs::metadata(&path)?;
    assert_eq!(before.ino(), after.ino());
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified()?, after.modified()?);
    let second = Audio::read(&path)?;
    resume.add_permits(1);
    let job = fixture.finish(&job.id, JobStatus::Completed).await?;
    let rows = fixture.items(&job.id).await?;
    assert_eq!(job.updated, 2, "{rows:?}");
    assert_audio(&fixture, &first, &format!("{ORIGINAL_FOLDER}/CD1/one.wav"))?;
    assert_audio(
        &fixture,
        &second,
        "Library/Album Artist/Record (2012-11)/Unknown Disc/two.wav",
    )?;
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(request_path(&requests[0]), mb_path(EDITION));
    assert_eq!(request_path(&requests[1]), mb_path(REISSUE));
    Ok(())
}
