use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use lofty::{
    TextEncoding,
    config::{ParseOptions, WriteOptions},
    file::AudioFile,
    id3::v2::{Frame, FrameId, Id3v2Tag, TextInformationFrame},
    iff::wav::WavFile,
    prelude::TagExt,
};
use musicdrawer::domain::{
    diagnostics::{AttachmentAction, JobFileDetails},
    jobs::JobStatus,
};
use serde_json::json;
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;

use super::{
    album_rule, archive,
    fixture::until,
    library,
    media::{FIRST, Song},
    result,
};

fn raw_tags(path: &Path) -> Result<Id3v2Tag> {
    WavFile::read_from(&mut fs::File::open(path)?, ParseOptions::default())?
        .remove_id3v2()
        .context("missing ID3 fixture tags")
}

fn modified(path: &Path, offset: u64) -> Result<()> {
    Ok(fs::File::open(path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset))?)
}

#[tokio::test]
async fn merge_delete_publishes_genre_and_publisher_and_preserves_distinct_unknown_tags()
-> Result<()> {
    let library = library()?;
    let song = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        total: Some(1),
        ..Song::album("Record", "Song")
    };
    let known = "Inbox/Known/known.wav";
    let unknown = "Inbox/Unknown/unknown.wav";
    let winner = "Inbox/Winner/winner.wav";
    for (index, name) in [known, unknown, winner].into_iter().enumerate() {
        song.write(&library, name)?;
        let path = library.root.join(name);
        let mut tag = raw_tags(&path)?;
        if name == known {
            for (id, value) in [
                ("TCON", "First Genre\0Second Genre"),
                ("TPUB", "Donor Label"),
            ] {
                tag.insert(Frame::Text(TextInformationFrame::new(
                    FrameId::Valid(id.into()),
                    TextEncoding::UTF8,
                    value,
                )));
            }
        }
        if name == unknown {
            tag.insert_user_text("custom field".into(), "Unmanaged donor tag".into());
        }
        tag.save_to_path(&path, WriteOptions::default())?;
        modified(&path, index as u64)?;
    }
    let unknown_before = fs::read(library.root.join(unknown))?;
    let app = library.start().await?;
    let mut rule = album_rule();
    rule["filename_template"] = json!("{title}");
    rule["unify_album_metadata"] = json!(true);
    rule["unit_selection"] = json!({"strategy": "merge", "disposition": "delete"});
    let job = app
        .run(archive("Inbox", json!({"mode": "full", "albums": rule})))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        result(&rows, known)?.result.reason.as_deref(),
        Some("archive_copy_deleted")
    );
    assert_eq!(
        result(&rows, unknown)?.result.reason.as_deref(),
        Some("archive_other_copy")
    );
    assert!(!library.root.join(known).exists());
    assert_eq!(fs::read(library.root.join(unknown))?, unknown_before);

    let selected = result(&rows, winner)?;
    let tag = raw_tags(&library.root.join(&selected.result.actual_path))?;
    assert_eq!(
        tag.get_text(&FrameId::Valid("TCON".into())),
        Some("First Genre\0Second Genre")
    );
    assert_eq!(
        tag.get_text(&FrameId::Valid("TPUB".into())),
        Some("Donor Label")
    );
    let details: JobFileDetails = app
        .get(&format!(
            "/api/jobs/{}/items/{}/details",
            job.id, selected.id
        ))
        .await?;
    let selection = details
        .archive_selection
        .context("missing merge selection")?;
    assert_eq!(
        selection.contributions.get("genre").map(String::as_str),
        Some(known)
    );
    assert_eq!(
        selection.contributions.get("publisher").map(String::as_str),
        Some(known)
    );
    Ok(())
}

#[test]
fn merge_recovers_the_group_output_proof_before_publishing_shared_attachments() -> Result<()> {
    let library = library()?;
    let donor = "Inbox/Donor/old.wav";
    let winner = "Inbox/Winner/winner.wav";
    let song = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        total: Some(1),
        ..Song::album("Record", "Song")
    };
    song.write(&library, donor)?;
    let donor_path = library.root.join(donor);
    let mut tag = raw_tags(&donor_path)?;
    let genre = FrameId::Valid("TCON".into());
    tag.insert(Frame::Text(TextInformationFrame::new(
        genre.clone(),
        TextEncoding::UTF8,
        "Donor Genre",
    )));
    tag.save_to_path(&donor_path, WriteOptions::default())?;
    modified(&donor_path, 1)?;
    song.write(&library, winner)?;
    let winner_path = library.root.join(winner);
    modified(&winner_path, 2)?;
    let winner_inode = fs::metadata(&winner_path)?.ino();
    let original_cue = b"REM Original\r\nFILE \"winner.wav\" WAVE\r\n";
    let booklet = b"original booklet bytes";
    let source_cue = library.root.join("Inbox/Winner/list.cue");
    let source_booklet = library.root.join("Inbox/Winner/booklet.pdf");
    fs::write(&source_cue, original_cue)?;
    fs::write(&source_booklet, booklet)?;
    let album = library.root.join("Albums/Record");
    let output = album.join("Song.wav");
    let runtime = || Builder::new_current_thread().enable_all().build();

    let (job, assembled_inode) = runtime()?.block_on(async {
        let app = library.start().await?;
        let mut db = SqliteConnection::connect(&library.database).await?;
        sqlx::query(
            "CREATE TRIGGER pause_group_checkpoint BEFORE UPDATE ON album_work
             WHEN OLD.kind = 'group_inputs' AND OLD.source_path = 'Inbox/Winner'
             BEGIN SELECT RAISE(ABORT, 'test group checkpoint failure'); END",
        )
        .execute(&mut db)
        .await?;
        let mut rule = album_rule();
        rule["filename_template"] = json!("{title}");
        rule["unit_selection"] = json!({"strategy":"merge", "disposition":"keep"});
        let job = app
            .submit(archive("Inbox", json!({"mode":"full", "albums":rule})))
            .await?;
        until("assembled move awaiting its group checkpoint", || async {
            let stats = app.stats(&job).await?;
            Ok(stats
                .work_waiting
                .iter()
                .flat_map(|wait| &wait.paths)
                .any(|path| {
                    path.diagnostic.as_ref().is_some_and(|diagnostic| {
                        diagnostic.message.contains("test group checkpoint failure")
                    })
                })
                .then_some(()))
        })
        .await?;
        let assembled_inode = fs::metadata(&output)?.ino();
        assert_ne!(assembled_inode, winner_inode);
        assert_eq!(raw_tags(&output)?.get_text(&genre), Some("Donor Genre"));
        assert_eq!(fs::read(&source_cue)?, original_cue);
        assert_eq!(fs::read(&source_booklet)?, booklet);
        assert!(!album.join("list.cue").exists());
        assert!(!album.join("booklet.pdf").exists());
        Ok::<_, anyhow::Error>((job, assembled_inode))
    })?;

    runtime()?.block_on(async {
        let mut db = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DROP TRIGGER pause_group_checkpoint")
            .execute(&mut db)
            .await?;
        let app = library.start().await?;
        let job = app.finished(&job, JobStatus::Completed).await?;
        assert_eq!((job.updated, job.failed), (1, 0));
        assert_eq!(fs::metadata(&output)?.ino(), assembled_inode);
        assert_eq!(
            fs::read(album.join("list.cue"))?,
            b"REM Original\r\nFILE \"Song.wav\" WAVE\r\n"
        );
        assert_eq!(fs::read(album.join("booklet.pdf"))?, booklet);
        assert!(!source_cue.exists());
        assert!(!source_booklet.exists());
        let rows = app.rows(&job).await?;
        let selected = result(&rows, winner)?;
        let detail: JobFileDetails = app
            .get(&format!(
                "/api/jobs/{}/items/{}/details",
                job.id, selected.id
            ))
            .await?;
        assert!(!detail.partial_album, "{detail:?}");
        assert!(detail.attachments.iter().any(|entry| {
            entry.source == "Inbox/Winner/booklet.pdf" && entry.action == AttachmentAction::Moved
        }));
        Ok(())
    })
}

#[tokio::test]
async fn merge_verifies_contributors_displaced_from_the_standard_path() -> Result<()> {
    for disposition in ["standard_path", "move_to_directory"] {
        let library = library()?;
        fs::create_dir(library.root.join("Holding"))?;
        let song = Song {
            release: Some(FIRST),
            track: Some(1),
            disc: Some(1),
            ..Song::album("Record", "Song")
        };
        let donor = "Inbox/Record/Song.wav";
        let winner = "Inbox/Unsorted/new.wav";
        let original = song.write(&library, donor)?;
        song.write(&library, winner)?;
        modified(&library.root.join(donor), 1)?;
        modified(&library.root.join(winner), 2)?;
        let lyric = "[00:00.00]First line\n[00:00.01]Second line\n";
        fs::write(library.root.join("Inbox/Record/Song.en.lrc"), lyric)?;

        let app = library.start().await?;
        let mut rule = album_rule();
        rule["destination"] = json!("Inbox");
        rule["filename_template"] = json!("{title}");
        rule["unit_selection"] = json!({"strategy": "merge", "disposition": disposition});
        if disposition == "move_to_directory" {
            rule["unit_selection"]["directory"] = json!("Holding");
        }
        let job = app
            .run(archive("Inbox", json!({"mode": "full", "albums": rule})))
            .await?;
        let rows = app.rows(&job).await?;
        let output = result(&rows, winner)?;
        assert_eq!(output.result.actual_path, donor, "{rows:?}");
        assert_eq!(
            fs::read_to_string(library.root.join("Inbox/Record/Song.en.lrc"))?,
            lyric
        );
        let relocated = result(&rows, donor)?;
        assert_eq!(
            relocated.result.reason.as_deref(),
            Some("archive_copy_moved")
        );
        original.check(&library, &relocated.result.actual_path)?;
    }
    Ok(())
}
