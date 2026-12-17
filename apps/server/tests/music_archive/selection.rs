use std::{fs, io::Cursor, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use anyhow::{Context, Result};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    picture::{Picture, PictureType},
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::domain::{
    diagnostics::JobFileDetails,
    jobs::{ItemStatus, JobStatus},
    quality::AudioQualityReason,
};
use rustix::fs::{FlockOperation, flock};
use serde_json::json;

use super::{
    Library, album_rule, archive,
    fixture::until,
    library,
    media::{FIRST, Original, SECOND, Song},
    result, selected,
};

fn rules(strategy: &str, disposition: &str) -> serde_json::Value {
    let mut rule = album_rule();
    rule["unit_selection"] = json!({
        "strategy": strategy,
        "disposition": disposition
    });
    json!({"albums": rule, "mode": "full"})
}

#[tokio::test]
async fn unavailable_winner_protects_its_copies_and_leaves_other_tracks_runnable() -> Result<()> {
    let library = library()?;
    let winner_path = "Inbox/A/Song.wav";
    let other_path = "Inbox/B/Song.wav";
    let independent_path = "Inbox/A/Second.wav";
    let track = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        ..Song::album("Record", "Song")
    };
    let winner = track.write(&library, winner_path)?;
    let other = track.write(&library, other_path)?;
    let second = Song {
        title: Some("Second"),
        track: Some(2),
        ..track
    };
    let independent = second.write(&library, independent_path)?;
    for (name, offset) in [(winner_path, 1), (other_path, 0)] {
        fs::File::open(library.root.join(name))?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset))?;
    }
    let lyric = library.root.join("Inbox/A/Song.lrc");
    let bytes = b"[00:01.00]Synthetic lyrics";
    fs::write(&lyric, bytes)?;
    let app = library.start().await?;
    app.scan("Inbox").await?;
    fs::set_permissions(&lyric, fs::Permissions::from_mode(0o000))?;
    if fs::File::open(&lyric).is_ok() {
        return Ok(()); // The test process can bypass file mode checks.
    }

    let request = rules("best", "delete");
    let first = app.submit(archive("Inbox", request.clone())).await?;
    let first = until("archive failure isolation", || async {
        let job = app.job(&first.id).await?;
        Ok(job.run_status.state.is_terminal().then_some(job))
    })
    .await?;
    let rows = app.rows(&first).await?;
    assert_eq!(
        first.run_status.result,
        Some(RunResult::PartiallyFailed),
        "{rows:?}"
    );
    assert_eq!(
        (first.updated, first.skipped, first.failed),
        (1, 1, 1),
        "{rows:?}"
    );
    let failure = result(&rows, winner_path)?;
    assert_eq!(failure.result.reason.as_deref(), Some("read_failed"));
    let blocked = result(&rows, other_path)?;
    assert_eq!(
        blocked.result.reason.as_deref(),
        Some("archive_dependency_failed")
    );
    let details: JobFileDetails = app
        .get(&format!(
            "/api/jobs/{}/items/{}/details",
            first.id, blocked.id
        ))
        .await?;
    assert_eq!(details.archive_blocked_by, [winner_path]);
    winner.check(&library, winner_path)?;
    other.check(&library, other_path)?;
    independent.check(&library, "Albums/Record/Second.wav")?;
    fs::set_permissions(&lyric, fs::Permissions::from_mode(0o600))?;
    assert_eq!(fs::read(&lyric)?, bytes);

    let ids = [failure, blocked]
        .into_iter()
        .map(|row| row.file_id.clone().context("missing bound music input"))
        .collect::<Result<Vec<_>>>()?;
    let repaired = app.run(selected(&ids, request)).await?;
    let repaired_rows = app.rows(&repaired).await?;
    assert_eq!(repaired_rows.len(), 2, "{repaired_rows:?}");
    independent.check(&library, "Albums/Record/Second.wav")?;
    Ok(())
}

#[tokio::test]
async fn best_keep_archives_verified_better_audio_when_a_lower_copys_lyric_cannot_be_read()
-> Result<()> {
    let library = library()?;
    let older = "Inbox/A/Song.wav";
    let newer = "Inbox/B/Song.wav";
    let track = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        ..Song::album("Record", "Song")
    };
    let retained = track.write(&library, older)?;
    let winner = track.write(&library, newer)?;
    for (path, offset) in [(older, 0), (newer, 1)] {
        fs::File::open(library.root.join(path))?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset))?;
    }
    let lyric = library.root.join("Inbox/A/Song.lrc");
    fs::write(&lyric, b"[00:01.00]Lyrics")?;
    fs::set_permissions(&lyric, fs::Permissions::from_mode(0o000))?;
    if fs::File::open(&lyric).is_ok() {
        return Ok(());
    }
    let app = library.start().await?;
    let job = app
        .run_with_status(
            archive("Inbox", rules("best", "keep")),
            JobStatus::PartiallyFailed,
        )
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 1),
        "{rows:?}"
    );
    assert_eq!(
        result(&rows, older)?.result.reason.as_deref(),
        Some("read_failed")
    );
    assert_eq!(result(&rows, newer)?.result.status, ItemStatus::Updated);
    winner.check(&library, "Albums/Record/Song.wav")?;
    retained.check(&library, older)?;
    fs::set_permissions(&lyric, fs::Permissions::from_mode(0o600))?;
    assert_eq!(fs::read(lyric)?, b"[00:01.00]Lyrics");
    Ok(())
}

#[tokio::test]
async fn identical_lyric_aliases_produce_one_managed_link_and_replay() -> Result<()> {
    use std::io::{ErrorKind, Write};

    let library = library()?;
    let audio = "Inbox/Song.wav";
    let song = Song::loose("Song").write(&library, audio)?;
    let words = b"[00:01.00]Lyrics";
    fs::write(library.root.join("Inbox/Song.lrc"), words)?;
    match fs::File::options()
        .write(true)
        .create_new(true)
        .open(library.root.join("Inbox/Song.LRC"))
    {
        Ok(mut alias) => alias.write_all(words)?,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let app = library.start().await?;
    let request = archive(
        "Inbox",
        json!({
            "mode": "scan",
            "tracks": { "destination": "Singles", "output": "link", "filename_template": "{title}" }
        }),
    );
    let initial = app.run(request.clone()).await?;
    assert_eq!((initial.updated, initial.failed), (1, 0));
    let target = library.root.join("Singles/Singer/Song.lrc");
    let link = fs::read_link(&target)?;
    assert_eq!(fs::read(&target)?, words);
    assert_eq!(
        fs::read_dir(target.parent().context("link parent")?)?.count(),
        2
    );
    let repeated = app.run(request).await?;
    assert_eq!((repeated.updated, repeated.failed), (0, 0));
    assert_eq!(fs::read_link(target)?, link);
    for path in ["Inbox/Song.lrc", "Inbox/Song.LRC"] {
        assert_eq!(fs::read(library.root.join(path))?, words);
    }
    song.check(&library, audio)?;
    Ok(())
}

#[tokio::test]
async fn moving_the_literal_language_owner_does_not_give_its_alias_to_the_shorter_stem()
-> Result<()> {
    use std::{
        io::{ErrorKind, Write},
        os::unix::fs::MetadataExt,
    };

    let library = library()?;
    let short = Song::loose("Song").write(&library, "Inbox/Song.flac")?;
    let literal = Song::loose("Song.en").write(&library, "Inbox/Song.en.flac")?;
    let root = &library.root;
    let bare_lyric = b"[00:00.01]Short stem lyric";
    let literal_lyric = b"[00:00.01]Literal stem lyric";
    fs::write(root.join("Inbox/Song.lrc"), bare_lyric)?;
    fs::write(root.join("Inbox/Song.en.lrc"), literal_lyric)?;
    let alias = root.join("Inbox/Song.EN.LRC");
    let mut file = match fs::File::options().write(true).create_new(true).open(alias) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    file.write_all(literal_lyric)?;
    let alias_inode = file.metadata()?.ino();
    drop(file);

    let lock = fs::File::open(root.join("Inbox/Song.flac"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let app = library.start().await?;
    let job = app
        .submit(archive(
            "Inbox",
            json!({"mode": "full", "tracks": {"destination": "Singles", "filename_template": "{title}"}}),
        ))
        .await?;
    let target = root.join("Singles/Singer");
    until(
        "literal audio and lyric move while the shorter stem is busy",
        || async {
            Ok(
                (target.join("Song.en.flac").exists() && target.join("Song.en.lrc").exists())
                    .then_some(()),
            )
        },
    )
    .await?;
    flock(lock, FlockOperation::Unlock)?;

    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(job.updated, 2);
    short.check(&library, "Singles/Singer/Song.flac")?;
    literal.check(&library, "Singles/Singer/Song.en.flac")?;
    assert_eq!(fs::read(target.join("Song.lrc"))?, bare_lyric);
    assert_eq!(fs::read(target.join("Song.en.lrc"))?, literal_lyric);
    assert!(
        fs::read_dir(&target)?
            .filter_map(|entry| entry.ok())
            .any(|entry| entry
                .metadata()
                .is_ok_and(|metadata| metadata.ino() == alias_inode)),
        "literal lyric alias was not preserved with its owner"
    );
    Ok(())
}

async fn check_best_links(
    library: &Library,
    candidates: &[&str],
    expected: &[(&str, &str)],
) -> Result<()> {
    let winner = "Inbox/newer.wav";
    for path in candidates {
        let seconds = 1_700_000_000 + u64::from(*path == winner);
        fs::File::open(library.root.join(path))?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))?;
    }
    let mut originals = Vec::new();
    for entry in fs::read_dir(library.root.join("Inbox"))? {
        let path = entry?.path();
        let name = path
            .strip_prefix(&library.root)?
            .to_str()
            .context("fixture path")?
            .to_owned();
        originals.push((name, Original::read(&path)?));
    }
    let app = library.start().await?;
    let job = app
        .run(archive(
            "Inbox",
            json!({
                "mode": "full",
                "tracks": {
                    "destination": "Singles",
                    "output": "link",
                    "filename_template": "{title}",
                    "unit_selection": {"strategy": "best"}
                }
            }),
        ))
        .await?;
    assert_eq!((job.updated, job.failed), (1, 0));
    for (name, original) in originals {
        original.check(library, &name)?;
        if let Some(suffix) = name.strip_prefix("Inbox/newer.") {
            let target = library.root.join(format!("Singles/Singer/Song.{suffix}"));
            assert_eq!(fs::read_link(target)?, Path::new("../../").join(name));
        }
    }
    let rows = app.rows(&job).await?;
    for path in candidates {
        let row = result(&rows, path)?;
        let details: JobFileDetails = app
            .get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
            .await?;
        let report = details
            .archive_selection
            .context("missing link selection")?;
        assert_eq!(report.winner, winner);
        assert_eq!(report.quality, Some(AudioQualityReason::ModifiedTime));
        assert_eq!(report.candidates.len(), candidates.len() - 1);
        let mut differences = report
            .unapplied
            .iter()
            .map(|entry| (entry.path.as_str(), entry.difference.as_str()))
            .collect::<Vec<_>>();
        differences.sort_unstable();
        assert_eq!(differences, expected, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn best_link_compares_sidecar_content_language_and_format_across_renames() -> Result<()> {
    let library = library()?;
    let candidates = [
        "Inbox/newer.wav",
        "Inbox/older.wav",
        "Inbox/renamed.wav",
        "Inbox/language.wav",
        "Inbox/format.wav",
    ];
    for path in candidates {
        Song::loose("Song").write(&library, path)?;
        let suffix = match path {
            "Inbox/language.wav" => "en.lrc",
            "Inbox/format.wav" => "srt",
            _ => "lrc",
        };
        let body = if path == "Inbox/older.wav" {
            "AAAA"
        } else {
            "BBBB"
        };
        fs::write(
            library.root.join(path).with_extension(suffix),
            format!("[00:01.00]{body}"),
        )?;
    }
    check_best_links(
        &library,
        &candidates,
        &[
            ("Inbox/format.wav", "lyrics"),
            ("Inbox/language.wav", "lyrics"),
            ("Inbox/older.wav", "lyrics"),
        ],
    )
    .await
}

#[tokio::test]
async fn best_link_distinguishes_embedded_lyrics_covers_and_actual_tags() -> Result<()> {
    let library = library()?;
    let candidates = [
        "Inbox/newer.wav",
        "Inbox/carrier.wav",
        "Inbox/cover.wav",
        "Inbox/lyrics.wav",
        "Inbox/genre.wav",
        "Inbox/custom.wav",
        "Inbox/renamed.wav",
    ];
    for path in candidates {
        let file = library.wav(path, Some("Song"))?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Song".into());
        tag.set_artist("Singer".into());
        let genre = if path == "Inbox/genre.wav" {
            "Jazz"
        } else {
            "Rock"
        };
        tag.set_genre(genre.into());
        let lyrics = if path == "Inbox/lyrics.wav" {
            "AAAA"
        } else {
            "BBBB"
        };
        if path == "Inbox/carrier.wav" {
            fs::write(file.with_extension("lrc"), lyrics)?;
        } else {
            assert!(tag.insert_text(ItemKey::UnsyncLyrics, lyrics.into()));
        }
        let red = if path == "Inbox/cover.wav" { 255 } else { 0 };
        let mut png = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(2, 2, image::Rgb([red, 64, 128]))
            .write_to(&mut png, image::ImageFormat::Png)?;
        let mut picture = Picture::from_reader(&mut png.into_inner().as_slice())?;
        picture.set_pic_type(PictureType::CoverFront);
        tag.push_picture(picture);
        let mut native = Id3v2Tag::from(tag);
        if path == "Inbox/custom.wav" {
            native.insert_user_text("custom field".into(), "Private value".into());
        }
        native.save_to_path(file, WriteOptions::default())?;
    }
    check_best_links(
        &library,
        &candidates,
        &[
            ("Inbox/carrier.wav", "lyrics"),
            ("Inbox/cover.wav", "cover"),
            ("Inbox/custom.wav", "tags"),
            ("Inbox/genre.wav", "tags"),
            ("Inbox/lyrics.wav", "lyrics"),
        ],
    )
    .await
}

#[tokio::test]
async fn scan_repeat_reuses_the_winner_copy_without_archiving_losers() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let older = "Inbox/older.wav";
    let newer = "Inbox/newer.wav";
    let song = Song::loose("Shared title");
    let older_original = song.write(&library, older)?;
    let newer_original = song.write(&library, newer)?;
    for (path, seconds) in [(older, 1_700_000_000), (newer, 1_700_001_000)] {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        fs::File::open(library.root.join(path))?
            .set_times(fs::FileTimes::new().set_modified(time))?;
    }
    let request = archive(
        "Inbox",
        json!({
            "mode": "scan",
            "tracks": {
                "destination": "Singles",
                "output": "copy",
                "conflict": "keep_both",
                "filename_template": "{title}",
                "unit_selection": {"strategy": "best"}
            }
        }),
    );
    let initial = app.run(request.clone()).await?;
    assert_eq!(initial.updated, 1);
    let first_files = fs::read_dir(library.root.join("Singles/Singer"))?
        .map(|file| file.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(first_files, ["Shared title.wav"]);

    let repeat = app.run(request).await?;
    assert_eq!(repeat.failed, 0);
    assert_eq!(repeat.updated, 0);
    let second_files = fs::read_dir(library.root.join("Singles/Singer"))?
        .map(|file| file.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(second_files, first_files);
    older_original.check(&library, older)?;
    newer_original.check(&library, newer)?;
    Ok(())
}

#[tokio::test]
async fn waiting_for_a_locked_newest_candidate_cannot_publish_or_delete_the_others() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let candidates = ["Inbox/old.wav", "Inbox/middle.wav", "Inbox/new.wav"];
    let song = Song::loose("Shared title");
    for (index, path) in candidates.iter().enumerate() {
        song.write(&library, path)?;
        let time =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + index as u64);
        fs::File::open(library.root.join(path))?
            .set_times(fs::FileTimes::new().set_modified(time))?;
    }
    let independent = "Inbox/Other/Independent.wav";
    Song::loose("Independent").write(&library, independent)?;
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(library.root.join(candidates[2]))?;
    flock(&writer, FlockOperation::NonBlockingLockExclusive)?;
    let job = app
        .submit(archive(
            "Inbox",
            json!({
                "mode": "full",
                "tracks": {
                    "destination": "Singles",
                    "filename_template": "{title}",
                    "unit_selection": {"strategy": "best", "disposition": "delete"}
                }
            }),
        ))
        .await?;
    until(
        "independent track published while a candidate is locked",
        || async {
            let job = app.job(&job.id).await?;
            Ok((job.updated == 1).then_some(()))
        },
    )
    .await?;
    for path in candidates {
        assert!(library.root.join(path).is_file(), "{path}");
    }
    assert!(
        !library
            .root
            .join("Singles/Singer/Shared title.wav")
            .exists()
    );
    assert!(
        library
            .root
            .join("Singles/Singer/Independent.wav")
            .is_file()
    );
    flock(writer, FlockOperation::Unlock)?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.updated, 4);
    assert_eq!(
        super::moved(&rows, candidates[2])?,
        "Singles/Singer/Shared title.wav"
    );
    for path in &candidates[..2] {
        assert_eq!(
            result(&rows, path)?.result.reason.as_deref(),
            Some("archive_copy_deleted")
        );
        assert!(!library.root.join(path).exists());
    }
    Ok(())
}

#[tokio::test]
async fn best_unit_preserves_other_editions_and_unselected_copies() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let preferred = "Inbox/A/winner.wav";
    let older = "Inbox/B/older.wav";
    let unselected = "Inbox/C/unselected.wav";
    let other_release = "Inbox/D/other.wav";
    let song = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        ..Song::album("Shared title", "Intro")
    };
    let keep = song.write(&library, older)?;
    let untouched = song.write(&library, unselected)?;
    let winner = song.write(&library, preferred)?;
    let second = Song {
        release: Some(SECOND),
        ..song
    };
    let different = second.write(&library, other_release)?;
    fs::write(
        library.root.join("Inbox/A/winner.lrc"),
        b"[ti:Intro]\n[00:00.00]A line",
    )?;
    let scan = app
        .submit(json!({"kind": "scan", "directory": "Inbox"}))
        .await?;
    app.finished(&scan, musicdrawer::domain::jobs::JobStatus::Completed)
        .await?;
    let ids = [
        app.file(preferred).await?.id,
        app.file(older).await?.id,
        app.file(other_release).await?.id,
    ];
    let job = app.run(selected(&ids, rules("best", "keep"))).await?;
    let rows = app.rows(&job).await?;
    let kept = result(&rows, older)?;
    assert_eq!(kept.result.status, ItemStatus::Skipped, "{rows:?}");
    assert_eq!(kept.result.reason.as_deref(), Some("archive_other_copy"));
    let details: JobFileDetails = app
        .get(&format!("/api/jobs/{}/items/{}/details", job.id, kept.id))
        .await?;
    let evidence = details
        .archive_selection
        .as_ref()
        .context("missing selection evidence")?;
    assert_eq!(evidence.winner, preferred);
    assert_eq!(evidence.candidates.len(), 1);
    assert_eq!(evidence.candidates[0].path, older);
    if evidence.fingerprint_unavailable {
        let filtered = app
            .by_reason(&job, "archive_fingerprint_unavailable")
            .await?;
        assert!(filtered.iter().any(|row| row.result.path == preferred));
        assert!(filtered.iter().any(|row| row.result.path == older));
    }
    keep.check(&library, older)?;
    untouched.check(&library, unselected)?;
    winner.check(&library, super::moved(&rows, preferred)?)?;
    different.check(&library, super::moved(&rows, other_release)?)?;
    Ok(())
}
