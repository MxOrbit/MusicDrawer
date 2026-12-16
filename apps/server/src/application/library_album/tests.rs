use anyhow::Context;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::json;
use tower::ServiceExt;

use super::*;
use crate::{
    application::album_planning::normalized,
    domain::{
        inventory::{FileFilter, InventoryObservation, ObservationChange, Publish},
        media::{Media, MediaCache},
        organization::release_identities,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};

const RELEASE: &str = "6cf2366b-d27a-4c4a-8585-fd10bf45d8ed";
const OTHER: &str = "4591c85b-be21-41e4-ab9b-9b6291cf8d5b";

async fn fixture() -> Result<(tempfile::TempDir, Application)> {
    let temp = tempfile::tempdir()?;
    let local = "http://127.0.0.1:9";
    let app = Application::start(
        temp.path().canonicalize()?,
        Store::connect("sqlite::memory:").await?,
        Providers::with_endpoints(local, local, local)?,
    );
    app.queue.wait_ready().await;
    Ok((temp, app))
}

fn tags(album: &str, release: &str, disc: Option<u32>, track: u32) -> AlbumTags {
    AlbumTags {
        albums: vec![album.into()],
        release_ids: vec![release.into()],
        album_artists: vec!["Artist".into()],
        discs: vec![disc],
        tracks: vec![Some(track)],
        ..Default::default()
    }
}

async fn index(app: &Application, path: &str, title: &str, tags: AlbumTags) -> Result<String> {
    let media = Media {
        title: Some(title.into()),
        album: tags.albums.first().cloned(),
        album_artist: tags.album_artists.first().cloned(),
        disc: tags.discs.first().copied().flatten(),
        track: tags.tracks.first().copied().flatten(),
        cache: Some(Box::new(MediaCache::new(tags, (0, 0), vec![], "wav", None))),
        ..Default::default()
    };
    let result = app
        .store
        .observe_file(
            app.inventory_root_key()?,
            &InventoryObservation {
                path: path.into(),
                expected: None,
                change: ObservationChange::Read {
                    version: "1".into(),
                    identity: path.into(),
                    media,
                },
            },
        )
        .await?;
    let Publish::Applied {
        file_id: Some(id), ..
    } = result
    else {
        anyhow::bail!("Unexpected result for {path}: {result:?}");
    };
    Ok(id)
}

fn ids(album: &LibraryAlbum) -> Vec<&str> {
    album.tracks.iter().map(|track| track.id.as_str()).collect()
}

#[tokio::test]
async fn album_get_resolves_only_the_selected_copy_and_sorts_all_discs() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let first = index(
        &app,
        "Music/Record/CD1/z.wav",
        "First",
        tags("Record", RELEASE, Some(1), 2),
    )
    .await?;
    let second = index(
        &app,
        "Music/Record/CD1/a.wav",
        "Later",
        tags("Ｒｅｃｏｒｄ", RELEASE, Some(1), 10),
    )
    .await?;
    let third = index(
        &app,
        "Music/Record/Disc 02/b.wav",
        "Finale",
        tags("Record", RELEASE, None, 1),
    )
    .await?;
    let copy = index(
        &app,
        "Music/Copy/1.wav",
        "First",
        tags("Record", RELEASE, Some(1), 1),
    )
    .await?;
    let mixed = index(
        &app,
        "Music/Record/CD1/mixed.wav",
        "Other",
        tags("Record", OTHER, Some(1), 1),
    )
    .await?;
    index(
        &app,
        "Music/Record/Bonus/unproven.wav",
        "Bonus",
        tags("Record", RELEASE, None, 1),
    )
    .await?;

    let router = router(app.clone(), app.root.join("web"));
    let response = router
        .clone()
        .oneshot(Request::get(format!("/api/library/albums/{third}")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let album: LibraryAlbum =
        serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
    assert_eq!(album.title, "Record");
    assert_eq!(album.artist.as_deref(), Some("Artist"));
    assert_eq!(album.directory, "Music/Record");
    assert_eq!(ids(&album), [&first, &second, &third]);
    assert_eq!(
        ids(&app.library_album(&copy).await?.context("copy")?),
        [&copy]
    );
    assert_eq!(
        ids(&app.library_album(&mixed).await?.context("mixed release")?),
        [&mixed]
    );

    let path = &album.tracks[2].path;
    app.store
        .observe_file(
            app.inventory_root_key()?,
            &InventoryObservation {
                path: path.clone(),
                expected: app
                    .store
                    .inventory_path(app.inventory_root_key()?, path)
                    .await?,
                change: ObservationChange::Missing,
            },
        )
        .await?;
    let response = router
        .oneshot(Request::get(format!("/api/library/albums/{third}")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn custom_discs_require_registered_paths_and_release_evidence() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let directory = "Music/Custom";
    let key = app.inventory_root_key()?;
    let release = release_identities(&tags("Custom", RELEASE, None, 1)).remove(0);
    let row = AlbumDirectory {
        destination: "Music".into(),
        release_key: release.key(),
        directory: directory.into(),
        normalized_path: normalized(directory),
        evidence: Some(
            json!({
                "release": release,
                "proposed": directory,
                "attempt": 0,
                "discs": ["Volume One", "Set 2/Part Two"]
            })
            .to_string(),
        ),
        normalized_title: Some("custom".into()),
        revision: "fixture".into(),
    };
    assert!(app.store.confirm_album_directory(key, &row, &[]).await?);

    let first = index(
        &app,
        "Music/Custom/Volume One/first.wav",
        "One",
        tags("Custom", RELEASE, Some(1), 1),
    )
    .await?;
    let mut multiple = tags("Elsewhere", OTHER, Some(1), 1);
    multiple.albums.push("Custom".into());
    multiple.release_ids.push(RELEASE.into());
    multiple.album_artists.push("Artist".into());
    multiple.discs.push(Some(2));
    multiple.tracks.push(Some(4));
    let second = index(
        &app,
        "Music/Custom/Set 2/Part Two/second.wav",
        "Two",
        multiple,
    )
    .await?;
    let unrelated = index(
        &app,
        "Music/Custom/Volume One/foreign.wav",
        "Other",
        tags("Other", OTHER, Some(1), 1),
    )
    .await?;
    let unregistered = index(
        &app,
        "Music/Custom/Set 3/Part Three/unregistered.wav",
        "Three",
        tags("Custom", RELEASE, Some(3), 1),
    )
    .await?;
    for anchor in [&first, &second] {
        let album = app
            .library_album(anchor)
            .await?
            .context("registered album")?;
        assert_eq!(album.directory, directory);
        assert_eq!(album.title, "Custom");
        assert_eq!(ids(&album), [&first, &second]);
        assert_eq!(album.tracks[1].media.as_ref().unwrap().disc, Some(1));
        assert_eq!(
            album.positions[&second],
            super::LibraryTrackPosition {
                disc: Some(2),
                track: Some(4)
            }
        );
    }
    for anchor in [&unrelated, &unregistered] {
        let album = app.library_album(anchor).await?.context("local album")?;
        assert_eq!(ids(&album), [anchor]);
    }
    Ok(())
}

#[tokio::test]
async fn root_files_and_uncontained_disc_directories_stay_local() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let loose = index(&app, "loose.wav", "Loose", tags("Record", RELEASE, None, 1)).await?;
    let disc = index(
        &app,
        "CD1/a.wav",
        "First",
        tags("Record", RELEASE, Some(1), 1),
    )
    .await?;
    let sibling = index(
        &app,
        "CD1/b.wav",
        "Second",
        tags("Record", RELEASE, Some(1), 2),
    )
    .await?;
    index(
        &app,
        "CD2/a.wav",
        "Third",
        tags("Record", RELEASE, Some(2), 1),
    )
    .await?;
    let album = app.library_album(&loose).await?.context("root album")?;
    assert_eq!(album.directory, "");
    assert_eq!(ids(&album), [&loose]);
    let album = app.library_album(&disc).await?.context("disc album")?;
    assert_eq!(album.directory, "CD1");
    assert_eq!(ids(&album), [&disc, &sibling]);
    Ok(())
}

#[tokio::test]
async fn library_pages_and_selection_share_unicode_title_and_album_search() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let root = app.inventory_root_key()?;
    let first = index(
        &app,
        "Inbox/01.wav",
        "Élan",
        tags("Été 100%_!", RELEASE, None, 1),
    )
    .await?;
    let second = index(
        &app,
        "Inbox/02.wav",
        "Finale",
        tags("Été 100%_!", RELEASE, None, 2),
    )
    .await?;
    let outside = index(
        &app,
        "Elsewhere/path-match.wav",
        "Other",
        tags("Été 100ZZ!", OTHER, None, 1),
    )
    .await?;
    let mut filter = FileFilter {
        q: Some(" ÉTÉ 100%_! ".into()),
        ..Default::default()
    };
    for (offset, expected) in [&first, &second].into_iter().enumerate() {
        let page = app
            .store
            .inventory_files(root, &filter, offset as u32, 1)
            .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(&page[0].id, expected);
    }
    assert_eq!(
        app.store.matching_file_ids(root, None, &filter).await?,
        [first.clone(), second.clone()]
    );
    let selected = [first.clone(), second, outside.clone()];
    let review = app
        .store
        .selection_review(root, None, &filter, &selected)
        .await?;
    assert_eq!(
        (
            review.matching,
            review.total,
            review.hidden,
            review.unavailable
        ),
        (2, 3, 1, 0)
    );
    assert_eq!(review.hidden_ids, std::slice::from_ref(&outside));

    filter.q = Some("ÉLAN".into());
    assert_eq!(
        app.store.matching_file_ids(root, None, &filter).await?,
        [first]
    );
    filter.q = Some("PATH-MATCH".into());
    assert_eq!(
        app.store.matching_file_ids(root, None, &filter).await?,
        [outside]
    );
    Ok(())
}
