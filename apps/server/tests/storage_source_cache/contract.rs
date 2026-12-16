use anyhow::Result;
use musicdrawer::{
    domain::{
        inventory::{InventoryObservation, ObservationChange},
        jobs::{Job, JobKind},
        media::Media,
        refinement::Catalog,
        source_cache::{Confidence, MatchedSource, SourceLink},
    },
    infrastructure::storage::{SourceCacheKind, Store},
};
use serde_json::json;
use sqlx::Connection;

use super::{Fixture, ScopedJobFixture, item, job, published_id, read_observation};

fn key(resource: &str) -> String {
    blake3::hash(resource.as_bytes()).to_hex().to_string()
}

pub(super) async fn contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    cache_contract(url, store).await?;
    links_contract(url, store, fixture).await
}

async fn cache_contract(url: &str, store: &Store) -> Result<()> {
    use SourceCacheKind::{Asset, Metadata};
    const NOW: i64 = 2_000_000_000;
    const DAY: i64 = 86_400;
    let shared = key("stable provider resource");
    let first_payload = json!({ "album": "Record", "tracks": ["Song"] });
    let replacement = json!({ "album": "Record", "tracks": ["Song", "B-side"] });
    let reference = json!({ "file_id": "audio-id", "hash": "cover-hash" });

    assert!(
        store
            .source_cache_get(Metadata, &shared, NOW)
            .await?
            .is_none()
    );
    store
        .source_cache_put(Metadata, &shared, &first_payload, NOW, 0)
        .await?;
    assert!(
        store
            .source_cache_get(Metadata, &shared, NOW)
            .await?
            .is_none()
    );
    store
        .source_cache_put(Metadata, &shared, &first_payload, NOW, 1)
        .await?;
    store
        .source_cache_put(Asset, &shared, &reference, NOW, 2)
        .await?;
    let reopened = Store::connect(url).await?;
    let first = reopened
        .source_cache_get(Metadata, &shared, NOW + DAY - 1)
        .await?
        .unwrap();
    assert_eq!(first.payload, first_payload);
    assert_eq!(first.expires_at, NOW + DAY);
    assert!(
        reopened
            .source_cache_get(Metadata, &shared, NOW + DAY)
            .await?
            .is_none()
    );
    store
        .source_cache_put(Metadata, &shared, &replacement, NOW + 1, 0)
        .await?;
    assert_eq!(
        reopened
            .source_cache_get(Metadata, &shared, NOW + 1)
            .await?,
        Some(first.clone())
    );

    // Stale readers and expiry cleanup both leave a refresh (even an identical
    // payload) alone. The latest asset is the only retained copy of its reference.
    store
        .source_cache_put(Metadata, &shared, &first_payload, NOW + DAY, 2)
        .await?;
    let refreshed = reopened
        .source_cache_get(Metadata, &shared, NOW + DAY)
        .await?
        .unwrap();
    assert_ne!(first.revision, refreshed.revision);
    assert!(
        !reopened
            .source_cache_invalidate(Metadata, &shared, &first.revision)
            .await?
    );
    assert_eq!(store.source_cache_prune(NOW + DAY, 32).await?, 0);
    let previous_asset = store
        .source_cache_get(Asset, &shared, NOW + DAY)
        .await?
        .unwrap();
    assert_eq!(previous_asset.payload, reference);
    let new_reference = json!({ "file_id": "new-audio-id", "hash": "cover-hash" });
    store
        .source_cache_put(Asset, &shared, &new_reference, NOW + DAY, 2)
        .await?;
    assert!(
        !reopened
            .source_cache_invalidate(Asset, &shared, &previous_asset.revision)
            .await?
    );
    assert_eq!(
        store
            .source_cache_get(Asset, &shared, NOW + DAY)
            .await?
            .unwrap()
            .payload,
        new_reference
    );

    for resource in ["older detail", "oldest reference"] {
        store
            .source_cache_put(Metadata, &key(resource), &replacement, NOW, 1)
            .await?;
    }
    assert_eq!(store.source_cache_prune(NOW + DAY, 1).await?, 1);
    assert_eq!(store.source_cache_prune(NOW + DAY, 32).await?, 1);
    assert_eq!(store.source_cache_prune(NOW + DAY, 32).await?, 0);
    assert!(
        store
            .source_cache_invalidate(Metadata, &shared, &refreshed.revision)
            .await?
    );
    assert_eq!(store.source_cache_prune(NOW + DAY * 3, 32).await?, 1);
    Ok(())
}

async fn links_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    const ROOT: &str = "source-cache-links";
    const OTHER: &str = "source-cache-other-root";
    const PATH: &str = "Album/Song.flac";
    const DESTINATION: &str = "Moved/Song.flac";
    let media = Media {
        title: Some("Song".into()),
        artist: Some("Singer".into()),
        album: Some(" ＲＥＣＯＲＤ ".into()),
        album_artist: Some("Band".into()),
        track: Some(2),
        disc: Some(1),
        ..Media::default()
    };
    let seed = read_observation(PATH, None, "physical-a", "version-1", media.clone());
    let scan = Job {
        kind: JobKind::Scan,
        directory: "Album".into(),
        ..job("source-links-history", 1)
    };
    store.create_scoped(&scan, ROOT).await?;
    let id = published_id(
        store
            .record_scan_observation(ROOT, &scan.id, &seed, &item(PATH))
            .await?,
    );
    let initial = store.inventory_input(ROOT, &id).await?.unwrap();
    let other_id = published_id(store.observe_file(OTHER, &seed).await?);
    let other = store.inventory_input(OTHER, &other_id).await?.unwrap();
    let match_track = |catalog, album_id: &str, track_id: Option<&str>, confidence| {
        SourceLink::new(
            MatchedSource {
                catalog,
                album_id: album_id.into(),
                track_id: track_id.map(str::to_owned),
                confidence,
            },
            &media,
        )
    };
    let first = match_track(
        Catalog::Musicbrainz,
        "release-1",
        Some("recording"),
        Confidence::Relaxed,
    );
    let mut alternate = match_track(Catalog::Musicbrainz, "release-2", None, Confidence::Strict);
    alternate.slot = 1;
    let mut secondary_override =
        match_track(Catalog::Musicbrainz, "release-3", None, Confidence::Manual);
    secondary_override.slot = 1;
    let other_catalog = match_track(Catalog::Discogs, "release-1", None, Confidence::Manual);
    assert_eq!(first.album_key, "record");
    assert!(store.save_source_link(ROOT, &initial.file, &first).await?);
    assert!(
        store
            .save_source_link(ROOT, &initial.file, &alternate)
            .await?
    );
    assert!(
        store
            .save_source_link(ROOT, &initial.file, &other_catalog)
            .await?
    );
    assert!(store.save_source_link(OTHER, &other.file, &first).await?);
    assert!(
        !store
            .save_source_link(OTHER, &initial.file, &alternate)
            .await?
    );
    let mut wrong = initial.file.clone();
    wrong.identity = "unrelated-physical-file".into();
    assert!(
        !store
            .save_source_link(ROOT, &wrong, &secondary_override)
            .await?
    );
    wrong.identity.clone_from(&initial.file.identity);
    wrong.version = "stale-version".into();
    assert!(
        !store
            .save_source_link(ROOT, &wrong, &secondary_override)
            .await?
    );

    fixture
        .execute("DELETE FROM jobs WHERE id = 'source-links-history'")
        .await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(
        reopened
            .source_links(ROOT, &id, Catalog::Musicbrainz)
            .await?,
        [first.clone(), alternate.clone()]
    );
    assert_eq!(
        reopened.source_links(ROOT, &id, Catalog::Discogs).await?,
        std::slice::from_ref(&other_catalog)
    );
    let bulk = reopened
        .source_links_for_files(
            ROOT,
            &[
                id.clone(),
                other_id.clone(),
                id.clone(),
                "unknown-id".into(),
            ],
            Catalog::Musicbrainz,
        )
        .await?;
    assert_eq!(bulk.len(), 1);
    assert_eq!(bulk[&id], [first.clone(), alternate.clone()]);

    let candidates = reopened
        .source_album_candidates(ROOT, Catalog::Musicbrainz, &first.album_key, None, 1)
        .await?;
    let donor = &candidates[0];
    assert_eq!(donor.file_id, id);
    assert_eq!(donor.media, media);
    assert_eq!(donor.link, first);
    let after = Some((donor.file_id.as_str(), donor.link.matched.album_id.as_str()));
    let candidates = reopened
        .source_album_candidates(ROOT, Catalog::Musicbrainz, &first.album_key, after, 8)
        .await?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].link, alternate);

    // Track edits invalidate only the track stamp. Stale writes cannot replace a slot.
    let mut new_media = media.clone();
    new_media.title = Some("New title".into());
    let edit = read_observation(
        PATH,
        Some(initial.file.clone()),
        "physical-a",
        "version-2",
        new_media.clone(),
    );
    assert_eq!(published_id(store.observe_file(ROOT, &edit).await?), id);
    assert!(
        !store
            .save_source_link(ROOT, &initial.file, &other_catalog)
            .await?
    );
    assert!(
        !store
            .save_source_link(ROOT, &initial.file, &secondary_override)
            .await?
    );
    let current = store.inventory_input(ROOT, &id).await?.unwrap();
    let candidates = reopened
        .source_album_candidates(ROOT, Catalog::Musicbrainz, "record", None, 8)
        .await?;
    assert_eq!(candidates[0].media, new_media);
    assert!(candidates[0].link.album_current(&candidates[0].media));
    assert!(!candidates[0].link.track_current(&candidates[0].media));

    // A trusted move keeps both edition associations. A later album-only edit
    // shows up in the donor media so the caller can revalidate the album stamp.
    let mut final_media = media;
    final_media.date = Some("2004-03-15".into());
    let moved = InventoryObservation {
        path: DESTINATION.into(),
        expected: None,
        change: ObservationChange::Move {
            source: PATH.into(),
            prior: current.file,
            identity: "physical-a".into(),
            version: "moved".into(),
            media: final_media.clone(),
        },
    };
    assert_eq!(published_id(store.observe_file(ROOT, &moved).await?), id);
    let candidates = reopened
        .source_album_candidates(ROOT, Catalog::Musicbrainz, "record", None, 8)
        .await?;
    assert_eq!(candidates.len(), 2);
    assert!(!candidates[0].link.album_current(&final_media));
    assert!(candidates[0].link.track_current(&final_media));
    let current = store.inventory_input(ROOT, &id).await?.unwrap();
    assert_eq!(current.path, DESTINATION);
    let primary_override = SourceLink::new(
        MatchedSource {
            catalog: Catalog::Musicbrainz,
            album_id: "manual-override".into(),
            track_id: Some("manually-confirmed-recording".into()),
            confidence: Confidence::Manual,
        },
        &final_media,
    );
    assert!(
        store
            .save_source_link(ROOT, &current.file, &primary_override)
            .await?
    );
    assert_eq!(
        store.source_links(ROOT, &id, Catalog::Musicbrainz).await?,
        [primary_override.clone(), alternate.clone()]
    );
    let candidates = reopened
        .source_album_candidates(ROOT, Catalog::Musicbrainz, "record", None, 8)
        .await?;
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.link.matched.album_id.as_str())
            .collect::<Vec<_>>(),
        ["manual-override", "release-2"]
    );
    assert!(
        store
            .save_source_link(ROOT, &current.file, &secondary_override)
            .await?
    );
    assert_eq!(
        store.source_links(ROOT, &id, Catalog::Musicbrainz).await?,
        [primary_override, secondary_override]
    );
    assert_eq!(
        store.source_links(ROOT, &id, Catalog::Discogs).await?,
        [other_catalog]
    );

    // Either order of the stale writer and the replacement transaction leaves
    // the retired ID unlinked, and a replacement cannot inherit its evidence.
    let replacement = read_observation(
        DESTINATION,
        Some(current.file.clone()),
        "physical-b",
        "new",
        final_media,
    );
    let (_, receipt) = tokio::try_join!(
        store.save_source_link(ROOT, &current.file, &alternate),
        reopened.observe_file(ROOT, &replacement)
    )?;
    let new_id = published_id(receipt);
    assert_ne!(id, new_id);
    assert!(
        store
            .source_links(ROOT, &id, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    assert!(
        store
            .source_links(ROOT, &new_id, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    assert!(
        !store
            .save_source_link(ROOT, &current.file, &alternate)
            .await?
    );
    assert_eq!(
        reopened
            .source_links(OTHER, &other_id, Catalog::Musicbrainz)
            .await?,
        [first]
    );

    let removed = InventoryObservation {
        path: PATH.into(),
        expected: Some(other.file),
        change: ObservationChange::Missing,
    };
    reopened.observe_file(OTHER, &removed).await?;
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM source_links WHERE root_key IN ($1, $2)")
                .bind(ROOT)
                .bind(OTHER)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(count, 0, "retired inventory retained source link rows");
        tx.commit().await?;
    });
    Ok(())
}
