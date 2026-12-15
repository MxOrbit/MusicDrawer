use std::{collections::HashSet, fs};

use anyhow::Result;
use axum::http::StatusCode;
use musicdrawer::domain::jobs::ItemStatus;
use serde_json::{Value, json};

use super::{album_rule, archive, library, media::Song, moved, result, selected};

#[tokio::test]
async fn disabled_rules_reject_submission_and_all_four_valid_routes_use_only_their_scope()
-> Result<()> {
    for (albums, tracks, all) in [
        (false, false, false),
        (true, true, true),
        (true, false, false),
        (false, true, false),
        (false, true, true),
    ] {
        let library = library()?;
        let app = library.start().await?;
        let member = Song::album("Record", "Entry").write(&library, "Inbox/in.wav")?;
        let loose = Song::loose("Solo").write(&library, "Inbox/out.wav")?;
        let mut rules = json!({});
        if albums {
            rules["albums"] = album_rule();
        }
        if tracks {
            rules["tracks"] = json!({
                "destination":"Singles", "directory_template":"{artist}",
                "filename_template":"{title}", "include_album_tracks":all
            });
        }
        let request = archive("Inbox", rules);
        if !albums && !tracks {
            let _: Value = app
                .post("/api/jobs", request, StatusCode::BAD_REQUEST)
                .await?;
            let jobs: Vec<Value> = app.get("/api/jobs").await?;
            assert!(jobs.is_empty());
            member.check(&library, "Inbox/in.wav")?;
            loose.check(&library, "Inbox/out.wav")?;
            continue;
        }
        let job = app.run(request).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(job.failed, 0, "{rows:?}");
        if albums || all {
            let target = if albums {
                "Albums/Record/in.wav"
            } else {
                "Singles/Singer/Entry.wav"
            };
            assert_eq!(moved(&rows, "Inbox/in.wav")?, target);
            member.check(&library, target)?;
        } else {
            let excluded = app.by_reason(&job, "album_track_excluded").await?;
            assert_eq!(excluded.len(), 1);
            assert_eq!(
                result(&excluded, "Inbox/in.wav")?.result.status,
                ItemStatus::Skipped
            );
            member.check(&library, "Inbox/in.wav")?;
        }
        if tracks {
            assert_eq!(moved(&rows, "Inbox/out.wav")?, "Singles/Singer/Solo.wav");
            loose.check(&library, "Singles/Singer/Solo.wav")?;
            let saved = job.archive_music.unwrap().tracks.unwrap();
            assert_eq!(saved.include_album_tracks, !albums && all);
        } else {
            let excluded = app.by_reason(&job, "non_album_track_excluded").await?;
            assert_eq!(excluded.len(), 1);
            assert_eq!(
                result(&excluded, "Inbox/out.wav")?.result.status,
                ItemStatus::Skipped
            );
            loose.check(&library, "Inbox/out.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn omitted_or_null_destination_renames_in_place_and_missing_title_skips_only_that_track()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song::album("Record", "Intro").write(&library, "Inbox/set/a.wav")?;
    let loose = Song::loose("Single").write(&library, "Inbox/misc/b.wav")?;
    let untitled = Song {
        title: None,
        ..Song::loose("")
    }
    .write(&library, "Inbox/misc/c.wav")?;
    let job = app
        .run(archive(
            "Inbox",
            json!({
                "albums":{"filename_template":"{track} - {title}", "lookup_release_date":false},
                "tracks":{"destination":null, "filename_template":"{artist} - {title}"}
            }),
        ))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.missing_tags),
        (2, 1, 2),
        "{job:?}"
    );
    let rows = app.rows(&job).await?;
    let renamed = result(&rows, "Inbox/set/a.wav")?;
    assert_eq!(renamed.result.status, ItemStatus::Updated);
    assert_eq!(renamed.result.missing, ["track"]);
    member.check(&library, "Inbox/set/Intro.wav")?;
    loose.check(&library, "Inbox/misc/Singer - Single.wav")?;
    untitled.check(&library, "Inbox/misc/c.wav")?;
    let missing = app.by_reason(&job, "missing_tags").await?;
    assert_eq!(
        result(&missing, "Inbox/misc/c.wav")?.result.missing,
        ["title"]
    );
    Ok(())
}

#[tokio::test]
async fn explicit_rename_protects_an_unselected_occupant_even_when_its_tags_would_vacate_the_name()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song::loose("Second").write(&library, "Inbox/First.wav")?;
    let stationary = Song::loose("Third").write(&library, "Inbox/Second.wav")?;
    app.scan("Inbox").await?;
    let chosen = app.file("Inbox/First.wav").await?.id;
    let other = app.file("Inbox/Second.wav").await?.id;
    let job = app
        .run(selected(
            std::slice::from_ref(&chosen),
            json!({"tracks":{"filename_template":"{title}"}}),
        ))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].file_id.as_ref(), Some(&chosen));
    assert_eq!(moved(&rows, "Inbox/First.wav")?, "Inbox/Second (2).wav");
    member.check(&library, "Inbox/Second (2).wav")?;
    stationary.check(&library, "Inbox/Second.wav")?;
    assert_eq!(app.file("Inbox/Second.wav").await?.id, other);
    assert!(!library.root.join("Inbox/Third.wav").exists());
    Ok(())
}

#[tokio::test]
async fn root_destination_and_same_root_rerun_keep_only_the_final_paths() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song::album("Record", "Intro").write(&library, "Inbox/raw/a.wav")?;
    let loose = Song::loose("Single").write(&library, "Inbox/raw/b.wav")?;
    let request = archive(
        "",
        json!({
            "albums":{"destination":"", "directory_template":"{album}", "lookup_release_date":false},
            "tracks":{"destination":"", "directory_template":"", "filename_template":"{title}"}
        }),
    );
    let first = app.run(request.clone()).await?;
    assert_eq!((first.updated, app.rows(&first).await?.len()), (2, 2));
    let second = app.run(request).await?;
    assert_eq!(
        (second.updated, second.failed, second.unchanged),
        (0, 0, 2),
        "{second:?}"
    );
    member.check(&library, "Record/a.wav")?;
    loose.check(&library, "Single.wav")?;
    assert!(!library.root.join("Inbox/raw/a.wav").exists());
    assert!(!library.root.join("Inbox/raw/b.wav").exists());
    assert_eq!(app.files(&[]).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn custom_filename_keeps_or_skips_and_album_errors_never_fall_through_to_singles()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song::album("Record", "Intro").write(&library, "Inbox/a.wav")?;
    let loose = Song::loose("Solo").write(&library, "Inbox/b.wav")?;
    let mut rule = album_rule();
    rule["custom_filename"] = json!(true);
    rule["filename_template"] = json!("{track} - {title}");
    rule["skip_missing_filename"] = json!(true);
    let job = app
        .run(archive(
            "Inbox",
            json!({
                "albums":rule,
                "tracks":{"destination":"Singles", "directory_template":"", "custom_filename":true,
                          "filename_template":"{track} - {title}", "skip_missing_filename":false,
                          "include_album_tracks":true}
            }),
        ))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.missing_tags),
        (1, 1, 2),
        "{job:?}"
    );
    let missing = app.by_reason(&job, "missing_tags").await?;
    assert_eq!(result(&missing, "Inbox/a.wav")?.result.missing, ["track"]);
    let preserved = app.by_reason(&job, "filename_preserved").await?;
    assert_eq!(preserved.len(), 1);
    assert_eq!(moved(&preserved, "Inbox/b.wav")?, "Singles/b.wav");
    assert_eq!(preserved[0].result.missing, ["track"]);
    member.check(&library, "Inbox/a.wav")?;
    loose.check(&library, "Singles/b.wav")?;
    let rerun = app
        .run(archive(
            "Singles",
            json!({
                "tracks":{"destination":"Singles", "directory_template":"", "custom_filename":true,
                          "filename_template":"{track} - {title}", "skip_missing_filename":false}
            }),
        ))
        .await?;
    let unchanged = app.by_reason(&rerun, "filename_preserved").await?;
    assert_eq!(
        result(&unchanged, "Singles/b.wav")?.result.status,
        ItemStatus::Unchanged
    );
    assert_eq!(unchanged[0].result.missing, ["track"]);
    loose.check(&library, "Singles/b.wav")?;
    Ok(())
}

#[tokio::test]
async fn custom_album_and_track_directories_try_one_fallback_then_report_missing_fields()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song::album("Record", "Intro").write(&library, "Inbox/a.wav")?;
    let loose = Song::loose("Solo").write(&library, "Inbox/b.wav")?;
    let uncredited = Song {
        artist: None,
        ..Song::loose("Solo")
    }
    .write(&library, "Inbox/c.wav")?;
    let job = app.run(archive("Inbox", json!({
        "albums":{"destination":"Albums", "custom_directory":true, "directory_template":"{album} ({date})",
                  "fallback_directory":"Alt/{album}", "lookup_release_date":false},
        "tracks":{"destination":"Singles", "custom_directory":true, "directory_template":"{date}",
                  "fallback_directory":"{artist}"}
    }))).await?;
    assert_eq!(
        (job.updated, job.skipped, job.missing_tags),
        (2, 1, 1),
        "{job:?}"
    );
    member.check(&library, "Albums/Alt/Record/a.wav")?;
    loose.check(&library, "Singles/Singer/b.wav")?;
    uncredited.check(&library, "Inbox/c.wav")?;
    let missing = app.by_reason(&job, "missing_tags").await?;
    assert!(
        result(&missing, "Inbox/c.wav")?
            .result
            .missing
            .iter()
            .any(|key| key == "artist")
    );
    Ok(())
}

#[tokio::test]
async fn missing_custom_album_fallback_stays_in_place_even_with_a_working_track_rule() -> Result<()>
{
    let library = library()?;
    let app = library.start().await?;
    let member = Song {
        album_artist: None,
        artist: None,
        release: Some(super::media::FIRST),
        ..Song::album("Record", "Intro")
    }
    .write(&library, "Inbox/a.wav")?;
    let loose = Song::loose("Solo").write(&library, "Inbox/b.wav")?;
    let job = app.run(archive("Inbox", json!({
        "albums":{"destination":"Albums", "custom_directory":true, "directory_template":"{album} ({date})",
                  "fallback_directory":"{album_artist}/{album}", "lookup_release_date":false},
        "tracks":{"destination":"Singles", "directory_template":"", "include_album_tracks":true}
    }))).await?;
    let missing = app.by_reason(&job, "missing_tags").await?;
    assert_eq!(missing.len(), 1, "{job:?}");
    let fields = &result(&missing, "Inbox/a.wav")?.result.missing;
    assert!(fields.iter().any(|field| field == "date"), "{fields:?}");
    assert!(
        fields.iter().any(|field| field == "album_artist"),
        "{fields:?}"
    );
    member.check(&library, "Inbox/a.wav")?;
    loose.check(&library, "Singles/b.wav")?;
    assert_eq!(fs::read_dir(library.root.join("Albums"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn offline_builtin_omits_recording_year_and_empty_delimiters_without_changing_tags()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let member = Song {
        artist: None,
        album_artist: None,
        recording_date: Some("1998"),
        release: Some(super::media::FIRST),
        ..Song::album("Record", "Intro")
    }
    .write(&library, "Inbox/a.wav")?;
    let loose = Song {
        title: None,
        ..Song::loose("")
    }
    .write(&library, "Inbox/b.wav")?;
    let uncredited = Song {
        artist: None,
        ..Song::loose("Uncredited")
    }
    .write(&library, "Inbox/c.wav")?;
    let job = app.run(archive("Inbox", json!({
        "albums":{"destination":"Albums", "directory_template":"{album_artist}/{album} ({date})",
                  "filename_template":"{track} - {title}", "lookup_release_date":false},
        "tracks":{"destination":"Singles", "directory_template":"", "filename_template":"{artist} - {title}"}
    }))).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        moved(&rows, "Inbox/a.wav")?,
        "Albums/Various Artists/Record/Intro.wav"
    );
    member.check(&library, "Albums/Various Artists/Record/Intro.wav")?;
    loose.check(&library, "Singles/b.wav")?;
    uncredited.check(&library, "Singles/Uncredited.wav")?;
    assert_eq!(result(&rows, "Inbox/b.wav")?.result.missing, ["title"]);
    assert!(
        !job.archive_music
            .unwrap()
            .albums
            .unwrap()
            .lookup_release_date
    );
    Ok(())
}

#[tokio::test]
async fn cross_page_selection_freezes_only_matching_ids_and_leaves_unselected_peers_in_place()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let mut originals = Vec::new();
    for index in 0..102 {
        let path = format!("Inbox/{index:03}.wav");
        let song = Song::album("Record", "Entry").write(&library, &path)?;
        originals.push((path, song));
    }
    let peer = Song::album("Record", "Other").write(&library, "Inbox/peer.wav")?;
    let target = Song::album("Record", "Other").write(&library, "Albums/Record/existing.wav")?;
    assert_eq!(app.scan("").await?.failed, 0);
    let peer_id = app.file("Inbox/peer.wav").await?.id;
    let target_id = app.file("Albums/Record/existing.wav").await?.id;
    let ids = app
        .select(
            "/api/library/selection",
            json!({"directory":"Inbox", "title":"Entry"}),
        )
        .await?;
    assert_eq!(ids.len(), 102);
    let mut pages = HashSet::new();
    for offset in ["0", "100"] {
        let page = app
            .files(&[
                ("directory", "Inbox"),
                ("title", "Entry"),
                ("offset", offset),
                ("limit", "100"),
            ])
            .await?;
        pages.extend(page.into_iter().map(|file| file.id));
    }
    assert_eq!(pages, ids.iter().cloned().collect());
    let job = app
        .run(selected(&ids, json!({"albums":album_rule()})))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!((job.updated, rows.len()), (102, 102), "{job:?}");
    for (path, song) in originals {
        let row = result(&rows, &path)?;
        assert!(pages.remove(row.file_id.as_ref().unwrap()));
        let target = format!("Albums/Record/{}", path.strip_prefix("Inbox/").unwrap());
        assert_eq!(moved(&rows, &path)?, target);
        song.check(&library, &target)?;
    }
    assert!(pages.is_empty());
    peer.check(&library, "Inbox/peer.wav")?;
    target.check(&library, "Albums/Record/existing.wav")?;
    assert_eq!(app.file("Inbox/peer.wav").await?.id, peer_id);
    assert_eq!(app.file("Albums/Record/existing.wav").await?.id, target_id);
    assert_eq!(
        fs::read_dir(library.root.join("Albums/Record"))?.count(),
        103
    );
    Ok(())
}
