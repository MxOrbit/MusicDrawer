use std::{collections::BTreeSet, fs};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{jobs::ItemStatus, refinement::Catalog, source_cache::Confidence},
    infrastructure::audio::tagging::inspect_edit,
};
use serde_json::json;

use super::fixture::{
    ALBUM, CatalogFixture, Edition, Library, RELEASE, recording_id, select, song, tagging, wav,
};

#[tokio::test]
async fn same_album_reuses_track_table_without_embedded_ids() -> Result<()> {
    check_musicbrainz_peers(0).await
}

#[tokio::test]
async fn same_album_reuses_track_table_with_one_embedded_id() -> Result<()> {
    check_musicbrainz_peers(1).await
}

#[tokio::test]
async fn same_album_reuses_track_table_with_three_embedded_ids() -> Result<()> {
    check_musicbrainz_peers(3).await
}

async fn check_musicbrainz_peers(seeded: u32) -> Result<()> {
    let catalog = CatalogFixture::new(vec![Edition::standard(12)]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    for n in 1..=12 {
        let path = format!("Inbox/Album/{n:02}.wav");
        let seed = n <= seeded;
        wav(&library.root, &path, &song(n), Some(ALBUM), n, seed)?;
        let tags = inspect_edit(&library.root, &path)?.tags;
        assert_eq!(
            tags.release_id.as_deref(),
            seed.then_some(RELEASE),
            "{path}"
        );
        assert_eq!(tags.recording_id, seed.then(|| recording_id(n)), "{path}");
    }
    let (job, rows) = library
        .run(tagging(
            "musicbrainz",
            &["date", "recording_id"],
            None,
            false,
        ))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed, rows.len()),
        (12, 0, 0, 12),
        "embedded IDs={seeded}: {rows:?}"
    );
    let calls = catalog.calls();
    let detail_path = format!("/ws/2/release/{RELEASE}");
    assert_eq!(
        calls.iter().filter(|call| call.path == detail_path).count(),
        1,
        "embedded IDs={seeded}: {calls:?}"
    );
    let searches = calls
        .iter()
        .filter(|call| {
            call.path == "/ws/2/recording"
                || (call.path == "/ws/2/release" && call.query.contains_key("query"))
        })
        .count();
    assert!(searches <= 1, "embedded IDs={seeded}: {calls:?}");
    if seeded == 0 {
        assert_eq!(searches, 1, "no established evidence: {calls:?}");
    }
    let mut tracks = BTreeSet::new();
    for n in 1..=12 {
        let path = format!("Inbox/Album/{n:02}.wav");
        let id = library.id(&path).await?;
        let links = library.links(&job, &id, Catalog::Musicbrainz).await?;
        assert_eq!(links.len(), 1, "embedded IDs={seeded}: {path}");
        assert_eq!(links[0].matched.album_id, RELEASE);
        assert_eq!(links[0].matched.confidence, Confidence::Strict);
        let expected = recording_id(n);
        assert_eq!(
            links[0].matched.track_id.as_deref(),
            Some(expected.as_str()),
            "{path}"
        );
        tracks.insert(links[0].matched.track_id.clone());
        let media = inspect_edit(&library.root, &path)?.tags;
        assert_eq!(
            media.recording_id.as_deref(),
            Some(expected.as_str()),
            "{path}"
        );
        assert_eq!(media.date.as_deref(), Some("2004-01-02"), "{path}");
    }
    assert_eq!(tracks.len(), 12);
    Ok(())
}

#[tokio::test]
async fn relaxed_automatic_mbid_does_not_bless_strict_match() -> Result<()> {
    let path = "Inbox/one.wav";
    let mut edition = Edition::standard(1);
    edition.tracks[0].1 = "First-Light".into();
    let catalog = CatalogFixture::new(vec![edition]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    wav(&library.root, path, "First–Light", Some(ALBUM), 1, false)?;
    let mut relaxed = tagging("musicbrainz", &["recording_id", "release_id"], None, false);
    relaxed["tagging"]["match_mode"] = json!("relaxed");
    let (job, rows) = library.run(relaxed).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let local = inspect_edit(&library.root, path)?.tags;
    assert_eq!(local.title.as_deref(), Some("First–Light"));
    assert_eq!(
        local.recording_id.as_deref(),
        Some(recording_id(1).as_str())
    );
    assert_eq!(local.release_id.as_deref(), Some(RELEASE));
    let id = library.id(path).await?;
    let initial = library.links(&job, &id, Catalog::Musicbrainz).await?;
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].matched.confidence, Confidence::Relaxed);
    assert!(
        catalog
            .calls()
            .iter()
            .any(|call| call.path == "/ws/2/recording")
    );
    let before = fs::read(library.root.join(path))?;

    let strict = select(
        tagging("musicbrainz", &["date"], Some(false), false),
        &[&id],
    );
    let (job, rows) = library.run(strict).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    assert_eq!(rows[0].result.status, ItemStatus::Skipped);
    assert!(rows[0].result.missing.iter().any(|field| field == "date"));
    let calls = catalog.calls();
    assert!(
        calls.iter().any(|call| {
            call.path == "/ws/2/recording"
                && call
                    .query
                    .get("query")
                    .is_some_and(|q| q.contains("First–Light"))
        }),
        "failed strict revalidation must return to independent keyword evidence: {calls:?}"
    );
    assert_eq!(fs::read(library.root.join(path))?, before);
    assert_eq!(inspect_edit(&library.root, path)?.tags.date, None);
    let after = library.links(&job, &id, Catalog::Musicbrainz).await?;
    assert!(
        after
            .iter()
            .all(|link| link.matched.confidence != Confidence::Strict)
    );
    Ok(())
}

#[tokio::test]
async fn stale_netease_track_and_album_retry_previous_id_then_fall_back() -> Result<()> {
    let path = "Inbox/one.wav";
    let original = Edition::standard(1);
    let mut other = Edition::standard(3);
    other.id += 1;
    other.tracks.remove(0);
    other.date = "2005-01-02".into();
    let mut renamed_album = other.clone();
    renamed_album.id += 1;
    renamed_album.title = "Different Fixture Album".into();
    renamed_album.date = "2006-01-02".into();
    let catalog = CatalogFixture::new(vec![original.clone()]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    wav(&library.root, path, &song(1), Some(ALBUM), 1, false)?;
    let (job, _) = library
        .run(tagging("netease", &["date"], None, false))
        .await?;
    assert_eq!(job.updated, 1);
    let id = library.id(path).await?;
    let initial = library.links(&job, &id, Catalog::Netease).await?;
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].matched.album_id, original.id.to_string());
    catalog.calls();

    catalog.editions(vec![original.clone(), other.clone(), renamed_album.clone()]);
    let tag = select(tagging("netease", &["date"], Some(false), true), &[&id]);
    for (patch, previous, next) in [
        (json!({"title":song(3),"track":2}), &original, &other),
        (json!({"album":renamed_album.title}), &other, &renamed_album),
    ] {
        library.edit(path, &id, patch).await?;
        let (job, rows) = library.run(tag.clone()).await?;
        assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
        let calls = catalog.calls();
        let old = format!("/api/album/{}", previous.id);
        let new = format!("/api/album/{}", next.id);
        let checked = calls
            .iter()
            .position(|call| call.path == old)
            .with_context(|| format!("old ID never revalidated: {calls:?}"))?;
        let search = calls
            .iter()
            .position(|call| call.path == "/api/search/get")
            .with_context(|| format!("no keyword fallback: {calls:?}"))?;
        assert!(
            checked < search && calls[search + 1..].iter().any(|call| call.path == new),
            "{calls:?}"
        );
        assert_eq!(
            inspect_edit(&library.root, path)?.tags.date.as_deref(),
            Some(next.date.as_str())
        );
        let links = library.links(&job, &id, Catalog::Netease).await?;
        assert!(
            links.iter().any(|link| {
                link.matched.album_id == next.id.to_string()
                    && link.matched.track_id.is_some()
                    && link.matched.confidence == Confidence::Strict
            }),
            "{links:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn netease_album_peers_reuse_persisted_native_song_and_album_ids() -> Result<()> {
    for seeded in [1, 3] {
        let edition = Edition::standard(12);
        let catalog = CatalogFixture::new(vec![edition.clone()]).await?;
        let mut library = Library::new(catalog.providers(2)?).await?;
        let paths: Vec<_> = (1..=12)
            .map(|n| format!("Inbox/Album/{n:02}.wav"))
            .collect();
        for (path, (number, title)) in paths.iter().zip(&edition.tracks) {
            wav(&library.root, path, title, Some(ALBUM), *number, false)?;
        }
        library.scan().await?;
        let mut ids = Vec::new();
        for path in &paths {
            ids.push(library.id(path).await?);
        }
        let tag = tagging("netease", &["date"], None, false);
        let mut last_seed = None;
        for id in ids.iter().take(seeded) {
            let (job, rows) = library.run(select(tag.clone(), &[id])).await?;
            assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
            last_seed = Some(job);
        }
        let last_seed = last_seed.context("expected at least one seed association")?;
        for (index, id) in ids.iter().enumerate() {
            let links = library.links(&last_seed, id, Catalog::Netease).await?;
            assert_eq!(
                links.len(),
                usize::from(index < seeded),
                "seeded={seeded}, track={index}"
            );
        }
        assert_eq!(
            catalog
                .calls()
                .iter()
                .filter(|call| call.path == "/api/search/get")
                .count(),
            1
        );

        library.restart(catalog.providers(0)?).await?;
        let (job, rows) = library.run(tag).await?;
        assert_eq!(
            (job.updated, job.unchanged, job.failed),
            (12 - seeded as i64, seeded as i64, 0),
            "{rows:?}"
        );
        assert!(
            catalog.calls().is_empty(),
            "remaining tracks should use the established album and its cached track table"
        );
        for (id, (number, _)) in ids.iter().zip(&edition.tracks) {
            let links = library.links(&job, id, Catalog::Netease).await?;
            let [link] = links.as_slice() else {
                anyhow::bail!("expected one native association for track {number}: {links:?}");
            };
            assert_eq!(
                link.matched.track_id.as_deref(),
                Some(number.to_string().as_str())
            );
            assert_eq!(link.matched.album_id, edition.id.to_string());
        }
    }
    Ok(())
}

const WEAK_RELEASE: &str = "a0000000-0000-4000-8000-000000000001";
const EDITION_B: &str = "b0000000-0000-4000-8000-000000000002";
const WEAK_PATH: &str = "Inbox/Album/track.wav";

async fn weak_musicbrainz_match() -> Result<(CatalogFixture, Library, String)> {
    let mut edition = Edition::standard(1);
    edition.release_id = WEAK_RELEASE.into();
    edition.tracks[0].1 = "First-Light".into();
    let catalog = CatalogFixture::new(vec![edition]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    wav(
        &library.root,
        WEAK_PATH,
        "First–Light",
        Some(ALBUM),
        1,
        false,
    )?;
    let mut task = tagging(
        "musicbrainz",
        &["recording_id", "release_id", "date"],
        None,
        false,
    );
    task["tagging"]["match_mode"] = json!("relaxed");
    let (job, rows) = library.run(task).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let id = library.id(WEAK_PATH).await?;
    let read = inspect_edit(&library.root, WEAK_PATH)?.tags;
    assert_eq!(read.title.as_deref(), Some("First–Light"));
    assert_eq!(read.date.as_deref(), Some("2004-01-02"));
    assert_eq!(read.release_id.as_deref(), Some(WEAK_RELEASE));
    assert_eq!(read.recording_id, Some(recording_id(1)));
    let links = library.links(&job, &id, Catalog::Musicbrainz).await?;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].matched.confidence, Confidence::Relaxed);
    catalog.calls();
    Ok((catalog, library, id))
}

#[tokio::test]
async fn strict_archive_cache_bypass_does_not_name_album_with_a_previous_relaxed_date() -> Result<()>
{
    let (catalog, library, id) = weak_musicbrainz_match().await?;
    fs::create_dir(library.root.join("Saved"))?;
    let bytes = fs::read(library.root.join(WEAK_PATH))?;
    let (job, rows) = library
        .run(json!({
            "kind":"archive_music","directory":"Inbox",
            "archive_music":{"albums":{
                "destination":"Saved","directory_template":"{album} ({date})",
                "lookup_release_date":true,"catalogs":["musicbrainz"],"prefer_cache":false
            }}
        }))
        .await?;
    let [row] = rows.as_slice() else {
        anyhow::bail!("expected one archive row: {rows:?}");
    };
    let calls = catalog.calls();
    assert_eq!(job.failed, 0, "{row:?}, {calls:?}");
    assert!(
        matches!(
            row.result.actual_path.as_str(),
            WEAK_PATH | "Saved/Fixture Album/track.wav"
        ),
        "the weak 2004 date cannot determine the strict archive folder: {row:?}, {calls:?}"
    );
    assert!(
        !calls.is_empty(),
        "bypassing cache must verify the candidate"
    );
    let details = library.details(&job, row).await?;
    assert!(
        details.sources.iter().all(|source| {
            source.usage.cache_hits == 0
                && !source
                    .fields
                    .contains(&musicdrawer::domain::tagging::TagField::Date)
        }),
        "{details:?}"
    );
    assert!(
        library
            .links(&job, &id, Catalog::Musicbrainz)
            .await?
            .iter()
            .all(|link| link.matched.confidence == Confidence::Relaxed)
    );
    assert_eq!(fs::read(library.root.join(&row.result.actual_path))?, bytes);
    Ok(())
}

#[tokio::test]
async fn uppercasing_relaxed_musicbrainz_ids_does_not_make_them_strict_proof() -> Result<()> {
    let (catalog, library, id) = weak_musicbrainz_match().await?;
    let recording = recording_id(1).to_ascii_uppercase();
    let release = WEAK_RELEASE.to_ascii_uppercase();
    library
        .edit(
            WEAK_PATH,
            &id,
            json!({"recording_id":recording,"release_id":release}),
        )
        .await?;
    let read = inspect_edit(&library.root, WEAK_PATH)?;
    assert_eq!(read.tags.recording_id.as_deref(), Some(recording.as_str()));
    assert_eq!(read.tags.release_id.as_deref(), Some(release.as_str()));
    assert!(!read.has_cover);
    let bytes = fs::read(library.root.join(WEAK_PATH))?;

    let (job, rows) = library
        .run(select(
            tagging("musicbrainz", &["artwork"], Some(false), false),
            &[&id],
        ))
        .await?;
    let calls = catalog.calls();
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 1, 0),
        "{rows:?}, {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.path.ends_with("/front-500")),
        "{calls:?}"
    );
    assert!(!inspect_edit(&library.root, WEAK_PATH)?.has_cover);
    assert_eq!(fs::read(library.root.join(WEAK_PATH))?, bytes);
    assert!(
        library
            .links(&job, &id, Catalog::Musicbrainz)
            .await?
            .iter()
            .all(|link| link.matched.confidence != Confidence::Strict)
    );
    Ok(())
}

#[tokio::test]
async fn title_only_manual_release_choice_wins_over_embedded_musicbrainz_ids() -> Result<()> {
    use axum::http::StatusCode;

    let a = Edition::standard(1);
    let mut b = a.clone();
    b.release_id = EDITION_B.into();
    b.date = "2005-01-02".into();
    b.tracks = vec![(2, "Manually chosen title".into())];
    let (catalog, path) = (
        CatalogFixture::new(vec![a, b.clone()]).await?,
        "Inbox/song.wav",
    );
    let library = Library::new(catalog.providers(2)?).await?;
    wav(&library.root, path, &song(1), Some(ALBUM), 1, true)?;
    library.scan().await?;
    let id = library.id(path).await?;
    let revision = library
        .request(
            "GET",
            &format!("/api/refinement/releases/musicbrainz/{EDITION_B}"),
            StatusCode::OK,
            json!(null),
        )
        .await?["revision"]
        .clone();
    assert!(revision.is_string());
    let preview = library
        .request(
            "POST",
            "/api/refinement/preview",
            StatusCode::OK,
            json!({
                "kind":"release","file_ids":[id],
                "release":{"source":"musicbrainz","id":EDITION_B,"revision":revision},
                "matches":[{"file_id":id,"track_index":0}],"scope":"matched","fields":["title"]
            }),
        )
        .await?;
    assert_eq!(preview["matched_count"], 1, "{preview}");
    let accepted: musicdrawer::domain::jobs::Job = serde_json::from_value(
        library
            .request(
                "POST",
                "/api/refinement/jobs",
                StatusCode::ACCEPTED,
                json!({"confirmation_id":preview["confirmation_id"]}),
            )
            .await?,
    )?;
    let (manual, rows) = library.results(&accepted.id).await?;
    assert_eq!((manual.updated, manual.failed), (1, 0), "{rows:?}");
    let read = inspect_edit(&library.root, path)?.tags;
    assert_eq!(read.title.as_deref(), Some(b.tracks[0].1.as_str()));
    assert_eq!(read.release_id.as_deref(), Some(RELEASE));
    assert_eq!(read.recording_id, Some(recording_id(1)));
    assert!(read.date.is_none());
    let links = library.links(&manual, &id, Catalog::Musicbrainz).await?;
    assert!(
        links.iter().any(|link| {
            link.matched.album_id == EDITION_B
                && link.matched.track_id.as_deref() == Some(recording_id(2).as_str())
                && link.matched.confidence == Confidence::Manual
        }),
        "{links:?}"
    );
    catalog.calls();

    let (job, rows) = library
        .run(select(
            tagging("musicbrainz", &["date"], Some(false), false),
            &[&id],
        ))
        .await?;
    let calls = catalog.calls();
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}, {calls:?}");
    assert_eq!(
        inspect_edit(&library.root, path)?.tags.date.as_deref(),
        Some(b.date.as_str()),
        "strict Tag should use the manually selected edition: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.path == format!("/ws/2/release/{EDITION_B}")),
        "{calls:?}"
    );
    // The date just written by MusicDrawer must not downgrade the manual
    // choice. A later run should still request B's cover, even with A's tags.
    let links = library.links(&job, &id, Catalog::Musicbrainz).await?;
    assert_eq!(links[0].matched.confidence, Confidence::Manual);
    let (job, rows) = library
        .run(select(
            tagging("musicbrainz", &["artwork"], Some(false), false),
            &[&id],
        ))
        .await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let calls = catalog.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.path == format!("/release/{EDITION_B}/front-500")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|call| !call.path.contains(RELEASE)),
        "{calls:?}"
    );
    Ok(())
}

#[tokio::test]
async fn different_explicit_release_date_uses_the_unique_compatible_edition() -> Result<()> {
    check_different_release_dates(true).await
}

#[tokio::test]
async fn different_explicit_release_date_skips_when_only_the_earlier_edition_is_available()
-> Result<()> {
    check_different_release_dates(false).await
}

async fn check_different_release_dates(second_available: bool) -> Result<()> {
    use lofty::{
        TextEncoding,
        config::{ParseOptions, WriteOptions},
        id3::v2::{Frame, FrameId, TimestampFrame, UniqueFileIdentifierFrame},
        iff::wav::WavFile,
        prelude::{AudioFile, TagExt},
    };

    let a = Edition::standard(1);
    let mut b = a.clone();
    b.release_id = EDITION_B.into();
    b.date = "2005-01-02".into();
    b.tracks[0].0 = 2;
    let catalog = CatalogFixture::new(vec![a.clone()]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    let earlier = "Inbox/Album/earlier.wav";
    let later = "Inbox/Album/later.wav";
    let write_dated_track = |path: &str, release: &str, embedded: bool| -> Result<()> {
        wav(&library.root, path, &song(1), Some(ALBUM), 1, false)?;
        let disk = library.root.join(path);
        let read_native = || -> Result<_> {
            WavFile::read_from(&mut fs::File::open(&disk)?, ParseOptions::new())?
                .remove_id3v2()
                .context("fixture WAV native ID3 tag")
        };
        let mut native = read_native()?;
        for (frame, value) in [("TDRC", "2004-01-02"), ("TDRL", release)] {
            native.insert(Frame::Timestamp(TimestampFrame::new(
                FrameId::Valid(frame.into()),
                TextEncoding::UTF8,
                value.parse()?,
            )));
        }
        if embedded {
            native.insert_user_text("MusicBrainz Album Id".into(), RELEASE.into());
            native.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
                "http://musicbrainz.org",
                recording_id(1).into_bytes(),
            )));
        }
        native.save_to_path(&disk, WriteOptions::default())?;
        let reread = read_native()?;
        for (frame, expected) in [("TDRC", "2004-01-02"), ("TDRL", release)] {
            let Some(Frame::Timestamp(value)) = reread.get(&FrameId::Valid(frame.into())) else {
                anyhow::bail!("missing native {frame} timestamp in {path}");
            };
            assert_eq!(
                value.timestamp.to_string(),
                expected,
                "native {frame} in {path}"
            );
        }
        let (_, _, tags) = musicdrawer::infrastructure::audio::read_albums(&library.root, path)?;
        let releases = musicdrawer::domain::organization::release_identities(&tags);
        assert_eq!(
            releases.first().and_then(|identity| identity.date()),
            Some(release),
            "{tags:?}"
        );
        Ok(())
    };
    write_dated_track(earlier, &a.date, true)?;
    library.scan().await?;
    let earlier_id = library.id(earlier).await?;
    let (seed, _) = library
        .run(select(
            tagging("musicbrainz", &["date"], Some(false), true),
            &[&earlier_id],
        ))
        .await?;
    let links = library
        .links(&seed, &earlier_id, Catalog::Musicbrainz)
        .await?;
    assert!(
        links.iter().any(|link| {
            link.matched.album_id == RELEASE && link.matched.confidence == Confidence::Strict
        }),
        "{links:?}"
    );
    catalog.calls();

    if second_available {
        catalog.editions(vec![a, b.clone()]);
    }
    write_dated_track(later, &b.date, false)?;
    library.scan().await?;
    let later_id = library.id(later).await?;
    let original = fs::read(library.root.join(later))?;
    let (job, rows) = library
        .run(select(
            tagging(
                "musicbrainz",
                &["recording_id", "release_id"],
                Some(false),
                false,
            ),
            &[&later_id],
        ))
        .await?;
    let calls = catalog.calls();
    let links = library.links(&job, &later_id, Catalog::Musicbrainz).await?;
    let tags = inspect_edit(&library.root, later)?.tags;
    assert_ne!(
        tags.release_id.as_deref(),
        Some(RELEASE),
        "the 2004 sibling cannot supply IDs for a 2005 release: {rows:?}, {links:?}, {calls:?}"
    );
    if second_available {
        assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}, {calls:?}");
        assert_eq!(tags.release_id.as_deref(), Some(EDITION_B));
        assert_eq!(tags.recording_id, Some(recording_id(2)));
        assert!(links.iter().any(|link| link.matched.album_id == EDITION_B));
    } else {
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (0, 1, 0),
            "{rows:?}, {calls:?}"
        );
        assert!(links.is_empty());
        assert_eq!(fs::read(library.root.join(later))?, original);
    }
    Ok(())
}
