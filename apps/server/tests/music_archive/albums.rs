use std::{fs, path::Path};

use anyhow::{Context, Result};
use musicdrawer::domain::jobs::{ItemStatus, JobStatus};
use serde_json::json;

use super::{
    album_rule, archive, library,
    media::{FIRST, SECOND, Song},
    moved, selected,
};

#[tokio::test]
async fn mixed_same_title_editions_split_without_moving_the_shared_cover() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let cover = library.root.join("Inbox/cover.jpg");
    fs::write(&cover, b"shared across editions")?;
    let mut originals = Vec::new();
    for (path, release) in [
        ("Inbox/one.wav", FIRST),
        ("Inbox/two.wav", SECOND),
        ("Inbox/three.wav", FIRST),
        ("Inbox/four.wav", SECOND),
    ] {
        let song = Song {
            release: Some(release),
            ..Song::album("Record", "Song")
        };
        originals.push((path, song.write(&library, path)?));
    }
    let job = app
        .run(archive("Inbox", json!({"albums":album_rule()})))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!((job.updated, job.failed, rows.len()), (4, 0, 4), "{rows:?}");
    let mut parents = Vec::new();
    for (path, original) in originals {
        let actual = moved(&rows, path)?;
        original.check(&library, actual)?;
        assert_eq!(Path::new(actual).file_name(), Path::new(path).file_name());
        parents.push(actual.rsplit_once('/').context("album parent")?.0);
    }
    assert_eq!(parents[0], parents[2]);
    assert_eq!(parents[1], parents[3]);
    assert_ne!(parents[0], parents[1]);
    assert!(parents.contains(&"Albums/Record"), "{parents:?}");
    assert!(parents.contains(&"Albums/Record - Band"), "{parents:?}");
    assert_eq!(fs::read(cover)?, b"shared across editions");
    let rerun = app
        .run(archive("Albums", json!({"albums":album_rule()})))
        .await?;
    assert_eq!(
        (rerun.updated, rerun.unchanged, rerun.failed),
        (0, 4, 0),
        "{rerun:?}"
    );
    Ok(())
}

#[tokio::test]
async fn default_merge_combines_same_edition_but_preserves_both_colliding_files() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let mut originals = Vec::new();
    for (path, title) in [
        ("Inbox/A/song.wav", "Intro"),
        ("Inbox/B/song.wav", "Encore"),
    ] {
        let song = Song {
            release: Some(FIRST),
            ..Song::album("Record", title)
        };
        originals.push((path, song.write(&library, path)?));
    }
    let rules = json!({"albums":album_rule()});
    let job = app.run(archive("Inbox", rules.clone())).await?;
    assert!(
        job.archive_music
            .as_ref()
            .unwrap()
            .albums
            .as_ref()
            .unwrap()
            .merge_albums
    );
    let rows = app.rows(&job).await?;
    let mut paths = [moved(&rows, originals[0].0)?, moved(&rows, originals[1].0)?];
    paths.sort();
    assert_eq!(
        paths,
        ["Albums/Record/song (2).wav", "Albums/Record/song.wav"]
    );
    let rerun = app.run(archive("Albums", rules)).await?;
    assert_eq!((rerun.updated, rerun.unchanged), (0, 2), "{rerun:?}");
    for (path, original) in originals {
        original.check(&library, moved(&rows, path)?)?;
    }
    assert_eq!(fs::read_dir(library.root.join("Albums/Record"))?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn auto_disc_uses_the_release_total_and_keeps_unknown_numbers_distinct_from_disc_one()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let cases = [
        ("Plain", None, None, "Plain/Plain.wav"),
        ("Single", Some(1), None, "Single/Single.wav"),
        ("Only", Some(1), Some(1), "Only/Only.wav"),
        ("Box", Some(1), Some(2), "Box/CD1/Box.wav"),
        ("Last", Some(2), None, "Last/CD2/Last.wav"),
    ];
    let mut originals = Vec::new();
    for (album, disc, total, target) in cases {
        let path = format!("Inbox/{album}.wav");
        let song = Song {
            disc,
            total,
            ..Song::album(album, "Intro")
        };
        originals.push((song.write(&library, &path)?, target));
    }
    let unknown = Song::album("Box", "Encore").write(&library, "Inbox/bonus.wav")?;
    let job = app
        .run(archive("Inbox", json!({"albums":album_rule()})))
        .await?;
    assert_eq!(
        (job.updated, job.failed),
        (6, 0),
        "{:?}",
        app.rows(&job).await?
    );
    for (song, target) in originals {
        song.check(&library, &format!("Albums/{target}"))?;
    }
    unknown.check(&library, "Albums/Box/Unknown Disc/bonus.wav")?;
    Ok(())
}

#[tokio::test]
async fn disc_mode_flat_and_custom_use_separate_filename_and_one_level_fallback_rules() -> Result<()>
{
    for mode in ["flat", "custom"] {
        let library = library()?;
        let app = library.start().await?;
        let known = Song {
            disc: Some(2),
            track: Some(1),
            ..Song::album("Box", "One")
        }
        .write(&library, "Inbox/a.wav")?;
        let unknown = Song {
            track: Some(2),
            ..Song::album("Box", "Two")
        }
        .write(&library, "Inbox/b.wav")?;
        let mut rule = album_rule();
        rule["disc_mode"] = json!(mode);
        rule["disc_template"] = json!("Part {disc}");
        rule["fallback_disc"] = json!("Extras");
        rule["filename_template"] = json!("{track} - {title}");
        let job = app.run(archive("Inbox", json!({"albums":rule}))).await?;
        assert_eq!((job.updated, job.failed), (2, 0), "{job:?}");
        if mode == "custom" {
            known.check(&library, "Albums/Box/Part 2/01 - One.wav")?;
            unknown.check(&library, "Albums/Box/Extras/02 - Two.wav")?;
        } else {
            known.check(&library, "Albums/Box/01 - One.wav")?;
            unknown.check(&library, "Albums/Box/02 - Two.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn custom_disc_fallback_still_missing_only_skips_the_unnumbered_member() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let known = Song {
        disc: Some(2),
        ..Song::album("Box", "One")
    }
    .write(&library, "Inbox/a.wav")?;
    let unknown = Song::album("Box", "Two").write(&library, "Inbox/b.wav")?;
    let mut rule = album_rule();
    rule["disc_mode"] = json!("custom");
    rule["disc_template"] = json!("Part {disc}");
    rule["fallback_disc"] = json!("Extra {disc}");
    let job = app.run(archive("Inbox", json!({"albums":rule}))).await?;
    let rows = app.by_reason(&job, "missing_tags").await?;
    assert_eq!(rows.len(), 1, "{job:?}");
    assert_eq!(rows[0].result.path, "Inbox/b.wav");
    assert_eq!(rows[0].result.missing, ["disc"]);
    known.check(&library, "Albums/Box/Part 2/a.wav")?;
    unknown.check(&library, "Inbox/b.wav")?;
    Ok(())
}

#[tokio::test]
async fn later_cd2_reorganizes_confirmed_cd1_only_for_a_directory_submission() -> Result<()> {
    for explicit in [true, false] {
        let library = library()?;
        let app = library.start().await?;
        let first = Song {
            disc: Some(1),
            release: Some(FIRST),
            ..Song::album("Box", "First")
        }
        .write(&library, "Inbox/one.wav")?;
        let rules = json!({"albums":album_rule()});
        let initial = app.run(archive("Inbox", rules.clone())).await?;
        assert_eq!(initial.updated, 1);
        first.check(&library, "Albums/Box/one.wav")?;
        let original_id = app.file("Albums/Box/one.wav").await?.id;
        fs::create_dir_all(library.root.join("Inbox"))?;
        let second = Song {
            disc: Some(2),
            release: Some(FIRST),
            ..Song::album("Box", "Second")
        }
        .write(&library, "Inbox/two.wav")?;
        app.scan("Inbox").await?;
        let new_id = app.file("Inbox/two.wav").await?.id;
        let request = if explicit {
            selected(std::slice::from_ref(&new_id), rules)
        } else {
            archive("Inbox", rules)
        };
        let job = app.run(request).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(moved(&rows, "Inbox/two.wav")?, "Albums/Box/CD2/two.wav");
        second.check(&library, "Albums/Box/CD2/two.wav")?;
        assert_eq!(app.file("Albums/Box/CD2/two.wav").await?.id, new_id);
        let first_path = if explicit {
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert!(!library.root.join("Albums/Box/CD1").exists());
            "Albums/Box/one.wav"
        } else {
            assert_eq!(
                moved(&rows, "Albums/Box/one.wav")?,
                "Albums/Box/CD1/one.wav"
            );
            assert!(!library.root.join("Albums/Box/one.wav").exists());
            "Albums/Box/CD1/one.wav"
        };
        first.check(&library, first_path)?;
        assert_eq!(app.file(first_path).await?.id, original_id);
    }
    Ok(())
}

#[tokio::test]
async fn merge_off_keeps_real_flac_and_mp3_sets_separate_and_rejects_only_the_ambiguous_member()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let mut originals = Vec::new();
    for extension in ["flac", "mp3"] {
        for disc in [1, 2] {
            let path = format!("Inbox/{extension}/CD{disc}/song.{extension}");
            let song = Song {
                release: Some(FIRST),
                disc: Some(disc),
                total: Some(2),
                track: Some(1),
                ..Song::album("Box", "Song")
            };
            originals.push((path.clone(), song.write(&library, &path)?, extension, disc));
        }
    }
    let loose = Song {
        release: Some(FIRST),
        disc: Some(2),
        track: Some(2),
        ..Song::album("Box", "Bonus")
    }
    .write(&library, "Inbox/Mixed/bonus.wav")?;
    let unrelated = Song::album("Unrelated", "Solo").write(&library, "Inbox/Mixed/other.wav")?;
    let mut rule = album_rule();
    rule["merge_albums"] = json!(false);
    let job = app
        .run_with_status(
            archive("Inbox", json!({"albums":rule})),
            JobStatus::PartiallyFailed,
        )
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        (job.updated, job.failed, job.skipped),
        (5, 1, 0),
        "{rows:?}"
    );
    let failed = app.by_reason(&job, "album_assignment_ambiguous").await?;
    assert_eq!(failed.len(), 1, "{rows:?}");
    assert_eq!(failed[0].result.status, ItemStatus::Failed);
    assert_eq!(failed[0].result.path, "Inbox/Mixed/bonus.wav");
    loose.check(&library, "Inbox/Mixed/bonus.wav")?;
    unrelated.check(&library, "Albums/Unrelated/other.wav")?;
    let mut folders = Vec::new();
    for (path, original, extension, disc) in &originals {
        let target = moved(&rows, path)?;
        original.check(&library, target)?;
        let parent = target
            .strip_suffix(&format!("/CD{disc}/song.{extension}"))
            .context("disc path")?;
        folders.push(parent);
    }
    assert_eq!(folders[0], folders[1]);
    assert_eq!(folders[2], folders[3]);
    assert_ne!(folders[0], folders[2]);
    assert!(folders.contains(&"Albums/Box"), "{folders:?}");
    let rerun = app.run(archive("Albums", json!({"albums":rule}))).await?;
    assert_eq!(
        (rerun.updated, rerun.unchanged, rerun.failed),
        (0, 5, 0),
        "{rerun:?}"
    );
    for (path, original, _, _) in originals {
        original.check(&library, moved(&rows, &path)?)?;
    }
    Ok(())
}
