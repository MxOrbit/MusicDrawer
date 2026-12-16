use std::path::Path;

use super::*;
use tokio::sync::Notify;

const READY_EDITION: &str = "10000000-0000-4000-8000-000000000003";
const READY_ARTIST: &str = "Ready Artist";
const READY_ALBUM: &str = "Ready Record";
const READY_PATHS: [&str; 2] = ["Inbox/Ready/first.wav", "Inbox/Ready/second.wav"];

fn write_ready_album(fixture: &Fixture) -> Result<()> {
    for (index, path) in READY_PATHS.into_iter().enumerate() {
        let path = fixture.root.join(path);
        track(
            &path,
            READY_ALBUM,
            Some(READY_ARTIST),
            None,
            Some(READY_EDITION),
        )?;
        let mut tags = Tag::new(TagType::Id3v2);
        tags.set_title(if index == 0 { "First" } else { "Second" }.into());
        tags.set_artist(READY_ARTIST.into());
        tags.set_album(READY_ALBUM.into());
        tags.set_track(index as u32 + 1);
        tags.insert_text(ItemKey::AlbumArtist, READY_ARTIST.into());
        let mut native = Id3v2Tag::from(tags);
        native.insert_user_text("MusicBrainz Album Id".into(), READY_EDITION.into());
        native.save_to_path(&path, WriteOptions::default())?;
    }
    Ok(())
}

#[tokio::test]
async fn closed_album_finishes_shared_attachments_while_another_lookup_waits() -> Result<()> {
    for mode in ["move", "copy", "link"] {
        let complete_lookup = Arc::new(Semaphore::new(0));
        let slow_lookup_started = Arc::new(Notify::new());
        let server = CatalogServer::bind({
            let complete_lookup = complete_lookup.clone();
            let slow_lookup_started = slow_lookup_started.clone();
            move |uri, _| {
                let complete_lookup = complete_lookup.clone();
                let slow_lookup_started = slow_lookup_started.clone();
                async move {
                    let path = request_path(&uri);
                    if path == mb_path(EDITION) {
                        slow_lookup_started.notify_one();
                        complete_lookup.acquire().await.unwrap().forget();
                        return mb_release(EDITION, "Record", ALBUM_ARTIST, Some(DATE));
                    }
                    if path == mb_path(READY_EDITION) {
                        return Json(json!({
                            "id": READY_EDITION, "title": READY_ALBUM, "date": DATE,
                            "artist-credit": [{"name": READY_ARTIST}],
                            "media": [{"position": 1, "track-count": 2, "tracks": [
                                {"position": 1, "title": "First", "recording": {"id":"20000000-0000-4000-8000-000000000001", "title":"First", "artist-credit":[{"name": READY_ARTIST}]}},
                                {"position": 2, "title": "Second", "recording": {"id":"20000000-0000-4000-8000-000000000002", "title":"Second", "artist-credit":[{"name": READY_ARTIST}]}}
                            ]}]
                        })).into_response();
                    }
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        }).await?;
        let fixture = Fixture::new(&server).await?;
        let slow = fixture.root.join("Inbox/Slow/slow.wav");
        track(&slow, "Record", Some(ALBUM_ARTIST), None, Some(EDITION))?;
        write_ready_album(&fixture)?;
        let source = fixture.root.join("Inbox/Ready/booklet.pdf");
        fs::write(&source, b"synthetic booklet")?;
        let job: Job = fixture
            .request(
                Method::POST,
                "/api/jobs",
                Some(json!({
                    "kind": "archive_music", "directory": "Inbox",
                    "archive_music": {"albums": {
                        "destination": "Library", "output": mode,
                        "directory_template": "{album_artist}/{album} ({date})",
                        "filename_template": "{title}", "disc_mode": "flat",
                        "lookup_release_date": true, "catalogs": ["musicbrainz"]
                    }}
                })),
                StatusCode::ACCEPTED,
            )
            .await?;
        let early = tokio::time::timeout(Duration::from_secs(5), async {
            slow_lookup_started.notified().await;
            eventually("independent booklet publication", || async {
                let items = fixture.items(&job.id).await?;
                let ready = READY_PATHS.iter().all(|path| {
                    items.iter().any(|row| {
                        row.result.path == *path && row.result.status == ItemStatus::Updated
                    })
                });
                if ready
                    && let Some(row) = items.iter().find(|row| row.result.path == READY_PATHS[0])
                {
                    let audio = match mode {
                        "link" => row.result.links.first(),
                        "copy" => row.result.copies.first(),
                        _ => Some(&row.result.actual_path),
                    };
                    if let Some(directory) = audio.and_then(|path| Path::new(path).parent()) {
                        anyhow::ensure!(directory.starts_with("Library"), "{mode}: {directory:?}");
                        let target = fixture.root.join(directory).join("booklet.pdf");
                        if target.is_file() {
                            let bytes = fs::read(&target)?;
                            let is_link = fs::symlink_metadata(&target)?.is_symlink();
                            return Ok(Some((target, bytes, is_link)));
                        }
                    }
                }
                Ok(None)
            })
            .await
        })
        .await;
        let slow_source_retained = slow.is_file();
        let source_retained = source.is_file();
        complete_lookup.add_permits(1);
        let (target, bytes, is_link) =
            early.with_context(|| format!("{mode} booklet waited for the unrelated lookup"))??;
        assert!(slow_source_retained, "{mode}");
        assert_eq!(source_retained, mode != "move", "{mode}");
        assert_eq!(bytes, b"synthetic booklet", "{mode}");
        assert_eq!(is_link, mode == "link", "{mode}");
        if mode == "link" {
            assert_eq!(fs::canonicalize(&target)?, fs::canonicalize(&source)?);
        }
        let final_job = fixture.finish(&job.id, JobStatus::Completed).await?;
        assert_eq!(final_job.updated, 3, "{mode}");
        assert_eq!(fs::read(&target)?, b"synthetic booklet", "{mode}");
    }
    Ok(())
}
