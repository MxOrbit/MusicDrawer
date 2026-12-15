use std::{fs, os::unix::fs::MetadataExt};

use anyhow::{Context, Result};
use musicdrawer::domain::jobs::JobStatus;
use serde_json::{Value, json};

use super::{
    archive, library,
    media::{FIRST, Song},
    result,
};

fn tracks(destination: &str, mode: &str, output: &str) -> Value {
    json!({
        "mode": mode,
        "tracks": {
            "destination": destination, "output": output, "conflict": "keep_both",
            "directory_template": "", "filename_template": "{title}"
        }
    })
}

fn inode(library: &super::Library, path: &str) -> Result<u64> {
    Ok(fs::metadata(library.root.join(path))?.ino())
}

#[tokio::test]
async fn strict_scan_aligns_catalogued_and_uncatalogued_copies_but_checks_companions() -> Result<()>
{
    let lib = library()?;
    let app = lib.start().await?;
    // A is published by this application. B is indexed separately. C is first
    // discovered during archive. D only matches at the audio file.
    let source_a = Song::loose("A").write(&lib, "Inbox/A.wav")?;
    app.run(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    let a = inode(&lib, "Singles/A.wav")?;
    for title in ["B", "C", "D"] {
        Song::loose(title).write(&lib, &format!("Inbox/{title}.wav"))?;
        fs::copy(
            lib.root.join(format!("Inbox/{title}.wav")),
            lib.root.join(format!("Singles/{title}.wav")),
        )?;
    }
    fs::write(lib.root.join("Inbox/D.lrc"), "[00:01.00]Source lyric\n")?;
    fs::write(
        lib.root.join("Singles/D.lrc"),
        "[00:01.00]Different lyric\n",
    )?;
    app.post::<Value>(
        "/api/library/scan-file",
        json!({"path":"Singles/B.wav"}),
        axum::http::StatusCode::OK,
    )
    .await?;
    let b = app.file("Singles/B.wav").await?.id;
    assert!(app.files(&[("q", "Singles/C.wav")]).await?.is_empty());
    let c = inode(&lib, "Singles/C.wav")?;
    let d = inode(&lib, "Singles/D.wav")?;

    let scan = app
        .run(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    let rows = app.rows(&scan).await?;
    assert_eq!(scan.failed, 0, "{rows:?}");
    assert_eq!(inode(&lib, "Singles/A.wav")?, a);
    assert_eq!(app.file("Singles/B.wav").await?.id, b);
    assert_eq!(inode(&lib, "Singles/C.wav")?, c);
    assert_eq!(inode(&lib, "Singles/D.wav")?, d);
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/D.lrc"))?,
        "[00:01.00]Different lyric\n"
    );
    assert_eq!(
        fs::read_dir(lib.root.join("Singles"))?.count(),
        7,
        "{rows:?}"
    );
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/D (2).lrc"))?,
        "[00:01.00]Source lyric\n",
    );
    source_a.check(&lib, "Inbox/A.wav")?;

    let database = app
        .run(archive("Inbox", tracks("Singles", "database", "copy")))
        .await?;
    assert_eq!(database.updated, 0, "{:?}", app.rows(&database).await?);
    assert_eq!(database.failed, 0);
    assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 7);
    assert_eq!(inode(&lib, "Singles/D.wav")?, d);
    Ok(())
}

#[tokio::test]
async fn scan_target_extras_follow_the_switch_and_full_includes_them() -> Result<()> {
    for (mode, include_extras, expected) in [
        ("scan", false, false),
        ("scan", true, true),
        ("full", false, true),
    ] {
        let lib = library()?;
        let app = lib.start().await?;
        let input = Song::loose("Input").write(&lib, "Inbox/raw.wav")?;
        let extra = Song::loose("Extra").write(&lib, "Singles/raw-extra.wav")?;
        let mut rules = tracks("Singles", mode, "move");
        rules["include_target_extras"] = json!(include_extras);
        let job = app.run(archive("Inbox", rules)).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(job.failed, 0, "{mode}/{include_extras}: {rows:?}");
        input.check(&lib, "Singles/Input.wav")?;
        if expected {
            extra.check(&lib, "Singles/Extra.wav")?;
            assert!(!lib.root.join("Singles/raw-extra.wav").exists());
        } else {
            extra.check(&lib, "Singles/raw-extra.wav")?;
            assert!(!lib.root.join("Singles/Extra.wav").exists());
        }
    }
    Ok(())
}

#[tokio::test]
async fn database_archive_reports_unknown_move_target_and_isolates_changed_rules() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let source = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    let occupied = Song::loose("Other").write(&lib, "Singles/Song.wav")?;
    app.scan("").await?;

    let conflict = app
        .run_with_status(
            archive("Inbox", tracks("Singles", "database", "move")),
            JobStatus::Failed,
        )
        .await?;
    assert_eq!(conflict.updated, 0, "{:?}", app.rows(&conflict).await?);
    let conflicts = app.by_reason(&conflict, "archive_unknown_target").await?;
    assert_eq!(conflicts.len(), 1, "{:?}", app.rows(&conflict).await?);
    assert_eq!(conflicts[0].result.path, "Inbox/raw.wav");
    source.check(&lib, "Inbox/raw.wav")?;
    occupied.check(&lib, "Singles/Song.wav")?;

    let moved = app
        .run(archive("Inbox", tracks("Albums", "database", "copy")))
        .await?;
    assert_eq!(moved.updated, 1, "{:?}", app.rows(&moved).await?);
    let first = inode(&lib, "Albums/Song.wav")?;
    let mut rule = tracks("Albums", "database", "copy");
    rule["tracks"]["filename_template"] = json!("{artist} - {title}");
    let changed = app.run(archive("Inbox", rule.clone())).await?;
    assert_eq!(changed.updated, 1, "{:?}", app.rows(&changed).await?);
    let second = inode(&lib, "Albums/Singer - Song.wav")?;
    let repeat = app.run(archive("Inbox", rule)).await?;
    assert_eq!(repeat.updated, 0, "{:?}", app.rows(&repeat).await?);
    assert_eq!(inode(&lib, "Albums/Song.wav")?, first);
    assert_eq!(inode(&lib, "Albums/Singer - Song.wav")?, second);
    assert_eq!(fs::read_dir(lib.root.join("Albums"))?.count(), 2);
    source.check(&lib, "Inbox/raw.wav")?;
    occupied.check(&lib, "Singles/Song.wav")?;
    Ok(())
}

#[tokio::test]
async fn same_root_and_nested_copy_scans_do_not_recursively_import_outputs() -> Result<()> {
    for (source, destination, base_paths) in [
        ("", "", ["raw.wav", "Song.wav"]),
        (
            "Inbox",
            "Inbox/Inside",
            ["Inbox/raw.wav", "Inbox/Inside/Song.wav"],
        ),
    ] {
        let lib = library()?;
        if !destination.is_empty() {
            fs::create_dir_all(lib.root.join(destination))?;
        }
        let input = Song::loose("Song").write(&lib, base_paths[0])?;
        let app = lib.start().await?;
        let rule = tracks(destination, "scan", "copy");
        let first = app.run(archive(source, rule.clone())).await?;
        assert_eq!(first.updated, 1, "{:?}", app.rows(&first).await?);
        let output = inode(&lib, base_paths[1])?;
        let second = app.run(archive(source, rule.clone())).await?;
        let rows = app.rows(&second).await?;
        assert_eq!(second.updated, 0, "{rows:?}");
        assert_eq!(second.failed, 0, "{rows:?}");
        let mapped = app.by_reason(&second, "archive_already_mapped").await?;
        assert_eq!(mapped.len(), 1, "{rows:?}");
        assert_eq!(mapped[0].result.path, base_paths[0]);
        assert_eq!(inode(&lib, base_paths[1])?, output);
        input.check(&lib, base_paths[0])?;
        let candidate = lib.root.join(base_paths[1]);
        assert!(!candidate.with_file_name("Song (2).wav").exists());

        let new_path = lib.root.join(source).join("new-arrival.wav");
        let relative = new_path
            .strip_prefix(&lib.root)?
            .to_str()
            .context("fixture path")?;
        Song::loose("Late").write(&lib, relative)?;
        let third = app.run(archive(source, rule)).await?;
        assert_eq!(third.updated, 1, "{:?}", app.rows(&third).await?);
        assert!(lib.root.join(destination).join("Late.wav").is_file());
        assert_eq!(inode(&lib, base_paths[1])?, output);
    }
    Ok(())
}

#[tokio::test]
async fn same_root_database_archive_settles_a_scanned_in_place_edit() -> Result<()> {
    let lib = library()?;
    let original = Song::loose("Song").write(&lib, "incoming.wav")?;
    let app = lib.start().await?;
    let initial = app.run(archive("", tracks("", "scan", "move"))).await?;
    assert_eq!(initial.updated, 1, "{:?}", app.rows(&initial).await?);
    original.check(&lib, "Song.wav")?;
    let before = app.file("Song.wav").await?;

    let path = lib.root.join("Song.wav");
    let mut bytes = fs::read(&path)?;
    let artist = bytes
        .windows(b"Singer".len())
        .position(|window| window == b"Singer")
        .context("artist tag in the WAV fixture")?;
    bytes[artist..artist + b"Artist".len()].copy_from_slice(b"Artist");
    let identity = inode(&lib, "Song.wav")?;
    fs::write(&path, &bytes)?;
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    app.scan("").await?;
    let scanned = app.file("Song.wav").await?;
    assert_eq!(scanned.id, before.id);
    assert!(scanned.revision > before.revision);
    assert_eq!(
        scanned
            .media
            .as_ref()
            .and_then(|media| media.artist.as_deref()),
        Some("Artist")
    );

    let database = archive("", tracks("", "database", "move"));
    let changed = app.run(database.clone()).await?;
    let rows = app.rows(&changed).await?;
    assert_eq!(
        (changed.updated, changed.unchanged, changed.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    let row = result(&rows, "Song.wav")?;
    assert_eq!(row.file_id.as_ref(), Some(&before.id));
    assert_eq!(row.result.actual_path, "Song.wav");
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    assert_eq!(fs::read(&path)?, bytes);

    let repeat = app.run(database).await?;
    let rows = app.rows(&repeat).await?;
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(app.file("Song.wav").await?.id, before.id);
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

#[tokio::test]
async fn strict_scan_extends_the_same_edition_from_eight_to_ten_tracks() -> Result<()> {
    let lib = library()?;
    fs::create_dir_all(lib.root.join("Albums/Record"))?;
    let mut originals = Vec::new();
    for number in 1..=10 {
        let name = format!("{number:02}.wav");
        let title = format!("Song {number}");
        let source = format!("Inbox/Record/{name}");
        let target = format!("Albums/Record/{name}");
        let song = Song {
            release: Some(FIRST),
            track: Some(number),
            ..Song::album("Record", &title)
        };
        song.write(&lib, &source)?;
        if number <= 8 {
            fs::copy(lib.root.join(&source), lib.root.join(&target))?;
            originals.push((target.clone(), inode(&lib, &target)?));
        }
    }
    let app = lib.start().await?;
    let job = app
        .run(archive(
            "Inbox",
            json!({
                "mode":"scan",
                "albums":{"destination":"Albums","directory_template":"{album}",
                           "lookup_release_date":false, "output":"copy"}
            }),
        ))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    assert_eq!(job.updated, 2, "{rows:?}");
    assert_eq!(fs::read_dir(lib.root.join("Albums/Record"))?.count(), 10);
    for (path, original) in originals {
        assert_eq!(inode(&lib, &path)?, original);
    }
    for number in 9..=10 {
        let name = format!("{number:02}.wav");
        let row = result(&rows, &format!("Inbox/Record/{name}"))?;
        assert_eq!(
            row.result.status,
            musicdrawer::domain::jobs::ItemStatus::Updated,
            "{row:?}"
        );
        assert_eq!(
            fs::read(lib.root.join(format!("Albums/Record/{name}")))?,
            fs::read(lib.root.join(format!("Inbox/Record/{name}")))?,
        );
    }
    Ok(())
}

#[tokio::test]
async fn both_destination_roots_are_routed_by_metadata_when_reorganizing_extras() -> Result<()> {
    for (mode, extras) in [("full", false), ("scan", true), ("scan", false)] {
        let lib = library()?;
        let app = lib.start().await?;
        let single = Song::loose("One").write(&lib, "Albums/loose.wav")?;
        let album = Song::album("Record", "Two").write(&lib, "Singles/album.wav")?;
        let job=app.run(archive("Inbox",json!({
            "mode":mode, "include_target_extras":extras,
            "albums":{"destination":"Albums","directory_template":"{album}","lookup_release_date":false},
            "tracks":{"destination":"Singles","directory_template":""}
        }))).await?;
        assert_eq!(job.failed, 0);
        if mode == "full" || extras {
            assert_eq!(job.updated, 2);
            single.check(&lib, "Singles/loose.wav")?;
            album.check(&lib, "Albums/Record/album.wav")?;
        } else {
            assert_eq!(job.updated, 0);
            single.check(&lib, "Albums/loose.wav")?;
            album.check(&lib, "Singles/album.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_new_template_takes_precedence_over_an_equivalent_copy() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let input = Song::loose("Tune").write(&lib, "Inbox/raw.wav")?;
    let mut rule = tracks("Singles", "scan", "copy");
    app.run(archive("Inbox", rule.clone())).await?;
    let first = inode(&lib, "Singles/Tune.wav")?;
    rule["tracks"]["filename_template"] = json!("{artist} - {title}");
    let renamed = app.run(archive("Inbox", rule.clone())).await?;
    assert_eq!(renamed.updated, 1);
    input.check(&lib, "Inbox/raw.wav")?;
    assert_eq!(inode(&lib, "Singles/Tune.wav")?, first);
    let new = inode(&lib, "Singles/Singer - Tune.wav")?;
    assert_ne!(first, new);
    rule["mode"] = json!("database");
    let repeat = app.run(archive("Inbox", rule)).await?;
    assert_eq!(repeat.updated, 0);
    assert_eq!(inode(&lib, "Singles/Singer - Tune.wav")?, new);
    Ok(())
}

#[tokio::test]
async fn scanned_move_rechecks_edited_output_without_adopting_its_replacement() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let rules = tracks("Singles", "scan", "move");
    Song::loose("Tune").write(&lib, "Inbox/raw.wav")?;
    app.run(archive("Inbox", rules.clone())).await?;
    let original = inode(&lib, "Singles/Tune.wav")?;
    let edited = Song::loose("Edit").write(&lib, "Singles/Tune.wav")?;
    assert_eq!(inode(&lib, "Singles/Tune.wav")?, original);
    let again = app.run(archive("Inbox", rules.clone())).await?;
    assert_eq!(again.updated, 1);
    edited.check(&lib, "Singles/Edit.wav")?;
    let foreign = Song::loose("Foreign").write(&lib, "outside.wav")?;
    fs::rename(
        lib.root.join("outside.wav"),
        lib.root.join("Singles/Edit.wav"),
    )?;
    let final_job = app.run(archive("Inbox", rules)).await?;
    assert_eq!(final_job.updated, 0);
    foreign.check(&lib, "Singles/Edit.wav")?;
    Ok(())
}

#[tokio::test]
async fn a_locked_second_source_prevents_claiming_the_only_available_target() -> Result<()> {
    use super::fixture::until;
    use rustix::fs::{FlockOperation, flock};
    let lib = library()?;
    let app = lib.start().await?;
    Song::loose("Song").write(&lib, "Inbox/a.wav")?;
    for path in ["Inbox/b.wav", "Singles/Song.wav"] {
        fs::copy(lib.root.join("Inbox/a.wav"), lib.root.join(path))?;
    }
    let lock = fs::File::open(lib.root.join("Inbox/b.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app
        .submit(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    until("both inputs have been considered", || async {
        let current = app.job(&job.id).await?;
        Ok((current.updated + current.unchanged > 0
            && app.stats(&job).await?.file_waiting.count > 0)
            .then_some(()))
    })
    .await?;
    assert!(
        app.by_reason(&job, "archive_already_mapped")
            .await?
            .is_empty()
    );
    flock(lock, FlockOperation::Unlock)?;
    let done = app.finished(&job, super::JobStatus::Completed).await?;
    assert_eq!(done.updated, 2);
    assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 3);
    Ok(())
}
