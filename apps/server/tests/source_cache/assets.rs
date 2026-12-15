use std::fs;

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use musicdrawer::domain::{refinement::Catalog, stats::Provider, tagging::TagField};
use serde_json::json;

use super::fixture::{
    ALBUM, CatalogFixture, Edition, Library, RELEASE, cover, lyric, select, song, tagging, wav,
};

#[tokio::test]
async fn embedded_resources_follow_a_verified_move_and_edit_but_reject_replacement() -> Result<()> {
    let catalog = CatalogFixture::new(vec![Edition::standard(1)]).await?;
    let library = Library::new(catalog.providers(2)?).await?;
    let original = "Inbox/seed.wav";
    let target = "Saved/Fixture Album/Fixture Song 01.wav";
    let receiver = "Inbox/receiver.wav";
    let last = "Inbox/last.wav";
    fs::create_dir(library.root.join("Saved"))?;
    wav(&library.root, original, &song(1), Some(ALBUM), 1, false)?;
    let body = tagging("musicbrainz", &["lyrics", "artwork"], None, false);
    let (job, rows) = library.run(body.clone()).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let fields = &rows[0].result.updated_fields;
    assert_eq!(fields.len(), 2);
    assert!(fields.contains(&TagField::Lyrics) && fields.contains(&TagField::Artwork));
    let original_sources = library.details(&job, &rows[0]).await?.sources;
    assert_eq!(
        original_sources[0].field_providers["artwork"],
        Provider::CoverArt
    );
    assert_eq!(
        original_sources[0].field_providers["lyrics"],
        Provider::Lrclib
    );
    let id = library.id(original).await?;
    library.assets(original, 1, 1)?;
    let seed_refs = library.cache_rows("asset").await?;
    assert_eq!(
        seed_refs.len(),
        2,
        "both verified assets should be recorded: {seed_refs:?}"
    );
    assert!(
        seed_refs
            .iter()
            .all(|(_, payload, _, _)| payload.contains(&id))
    );
    let before = catalog.calls();
    let cover_path = format!("/release/{RELEASE}/front-500");
    assert_eq!(
        before.iter().filter(|call| call.path == cover_path).count(),
        1,
        "{before:?}"
    );
    assert_eq!(
        before.iter().filter(|call| call.path == "/api/get").count(),
        1,
        "{before:?}"
    );

    let (moved, rows) = library
        .run(json!({
            "kind":"archive_music","directory":"Inbox",
            "archive_music":{"mode":"full","tracks":{
                "destination":"Saved","directory_template":"{album}",
                "filename_template":"{title}","include_album_tracks":true
            }}
        }))
        .await?;
    assert_eq!((moved.updated, moved.failed), (1, 0), "{rows:?}");
    assert!(!library.root.join(original).exists());
    assert_eq!(library.id(target).await?, id);
    library
        .edit(target, &id, json!({"title":song(1).to_lowercase()}))
        .await?;
    library.assets(target, 1, 1)?;
    let (direct, rows) = library
        .run(select(
            tagging("musicbrainz", &["date"], Some(false), false),
            &[&id],
        ))
        .await?;
    assert_eq!((direct.updated, direct.failed), (1, 0), "{rows:?}");
    let calls = catalog.calls();
    let release_path = format!("/ws/2/release/{RELEASE}");
    assert_eq!(
        calls
            .iter()
            .map(|call| call.path.as_str())
            .collect::<Vec<_>>(),
        [release_path.as_str()],
        "the moved MusicBrainz input should use its saved association: {calls:?}"
    );
    let usage = library.details(&direct, &rows[0]).await?.sources[0].usage;
    assert!(
        usage.associations > 0 && usage.network_requests == 1,
        "{usage:?}"
    );

    assert_eq!(library.cache_rows("asset").await?, seed_refs);
    // Both responses would now be different if fetched. Repeat with a distinct file.
    catalog.generation(2);
    wav(&library.root, receiver, &song(1), Some(ALBUM), 1, false)?;
    library.scan().await?;
    let receiver_id = library.id(receiver).await?;
    let (job, rows) = library.run(select(body.clone(), &[&receiver_id])).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let cached = catalog.calls();
    let cached_sources = library.details(&job, &rows[0]).await?.sources;
    assert_eq!(
        cached_sources[0].field_providers,
        original_sources[0].field_providers
    );
    let usage = cached_sources[0].usage;
    let refs = library.cache_rows("asset").await?;
    assert!(
        !cached
            .iter()
            .any(|call| call.path == cover_path || call.path == "/api/get"),
        "verified moved assets should prevent asset requests: calls={cached:?} usage={usage:?} before={seed_refs:?} after={refs:?}"
    );
    assert!(usage.cache_hits >= 2, "{usage:?}");
    library.assets(receiver, 1, 1)?;
    assert_eq!(refs.len(), 2, "{refs:?}");
    for (_, payload, _, _) in &refs {
        assert!(
            payload.contains(&receiver_id),
            "latest successfully written file: {payload}"
        );
        assert!(!payload.contains(&lyric(1, 1)));
        assert!(!payload.contains(&STANDARD.encode(cover(1)?)));
    }

    // Replace the latest reference with a different physical file at the same path.
    // Keep the old inode allocated to make the identity difference deterministic.
    fs::rename(
        library.root.join(receiver),
        library.root.join("retired.bin"),
    )?;
    wav(&library.root, receiver, &song(1), Some(ALBUM), 1, false)?;
    let replacement_bytes = fs::read(library.root.join(receiver))?;
    wav(&library.root, last, &song(1), Some(ALBUM), 1, false)?;
    library.scan().await?;
    let replacement = library.id(receiver).await?;
    assert_ne!(replacement, receiver_id);
    assert!(
        library
            .links(&job, &replacement, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    let last_id = library.id(last).await?;
    let (job, rows) = library.run(select(body, &[&last_id])).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    library.assets(last, 2, 1)?;
    library.assets(target, 1, 1)?;
    assert_eq!(fs::read(library.root.join(receiver))?, replacement_bytes);
    let refreshed = catalog.calls();
    assert_eq!(
        refreshed
            .iter()
            .filter(|call| call.path == cover_path)
            .count(),
        1,
        "{refreshed:?}"
    );
    assert_eq!(
        refreshed
            .iter()
            .filter(|call| call.path == "/api/get")
            .count(),
        1,
        "{refreshed:?}"
    );
    Ok(())
}
