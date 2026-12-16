use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
};

use anyhow::Result;
use axum::http::StatusCode;
use musicdrawer::domain::{
    diagnostics::{AttachmentAction, JobFileDetails},
    inventory::FileAvailability,
    jobs::{ItemStatus, Job, JobStatus},
    stats::WorkWaitReason,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{
    archive,
    fixture::{Console, Library, until},
    incremental::{assert_ignored, automated_archive},
    library,
    media::{FIRST, Song},
    moved, result, selected,
};

fn candidate<'a>(title: &'a str) -> Song<'a> {
    Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        ..Song::album("Record", title)
    }
}

fn rules(destination: Option<&str>, disposition: &str, directory: Option<&str>) -> Value {
    let mut unit_selection = json!({
        "strategy": "best",
        "disposition": disposition,
    });
    if let Some(directory) = directory {
        unit_selection["directory"] = json!(directory);
    }
    json!({
        "mode": "full",
        "albums": {
            "destination": destination,
            "output": "move",
            "conflict": "keep_both",
            "directory_template": "{album}",
            "lookup_release_date": false,
            "unit_selection": unit_selection,
        },
    })
}

fn link_rules(destination: &str) -> Value {
    json!({
        "mode": "full",
        "albums": {
            "destination": destination,
            "output": "link",
            "conflict": "skip",
            "directory_template": "{album}",
            "filename_template": "{title}",
            "lookup_release_date": false,
        },
    })
}

#[tokio::test]
async fn automated_disposition_leaves_the_loser_and_its_protected_managed_lyric() -> Result<()> {
    for (disposition, destination, loser_path) in [
        ("delete", None, "Inbox/B/Song.wav"),
        ("move_to_directory", Some("Retained"), "Inbox/B/Song.wav"),
        ("standard_path", None, "Albums/Record/Song.wav"),
    ] {
        let lib = library()?;
        fs::create_dir(lib.root.join("Protected"))?;
        fs::create_dir(lib.root.join("Retained"))?;
        let loser = candidate("Song").write(&lib, loser_path)?;
        let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
        let lyric = b"[00:01.00]Synthetic lyric";
        fs::write(lib.root.join(loser_path).with_extension("lrc"), lyric)?;
        fs::write(lib.root.join("Inbox/A/Song.lrc"), lyric)?;
        let app = lib.start().await?;
        app.scan(if disposition == "standard_path" {
            ""
        } else {
            "Inbox"
        })
        .await?;
        let loser_id = app.file(loser_path).await?.id;
        app.run(selected(
            std::slice::from_ref(&loser_id),
            link_rules("Protected"),
        ))
        .await?;
        let alias = "Protected/Record/Song.lrc";
        let before = fs::symlink_metadata(lib.root.join(alias))?.ino();
        let pool = database(&lib).await?;
        let run = automated_archive(
            &app,
            "full",
            rules(Some("Albums"), disposition, destination),
            &[alias],
        )
        .await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        let rows = app.rows(&run).await?;
        assert_ignored(&app, &run, result(&rows, loser_path)?, loser_path, alias).await?;
        let target = moved(&rows, "Inbox/A/Song.wav")?;
        winner.check(&lib, target)?;
        assert_ne!(target, loser_path);
        loser.check(&lib, loser_path)?;
        assert_eq!(fs::symlink_metadata(lib.root.join(alias))?.ino(), before);
        assert_eq!(fs::read(lib.root.join(alias))?, lyric);
        let registered: String =
            sqlx::query_scalar("SELECT target_path FROM managed_links WHERE link_path = ?")
                .bind(alias)
                .fetch_one(&pool)
                .await?;
        assert_eq!(registered, loser_path.replace(".wav", ".lrc"));
        assert_eq!(app.file(loser_path).await?.id, loser_id);
        assert_eq!(fs::read_dir(lib.root.join("Retained"))?.count(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn automated_move_retains_an_attachment_with_a_protected_managed_link() -> Result<()> {
    let lib = library()?;
    fs::create_dir(lib.root.join("Protected"))?;
    let track = "Inbox/Record/Song.wav";
    let source = "Inbox/Record/Booklet.pdf";
    let alias = "Protected/Record/Booklet.pdf";
    let original = candidate("Song").write(&lib, track)?;
    fs::write(lib.root.join(source), b"Synthetic booklet")?;
    let app = lib.start().await?;
    app.run(archive("Inbox", link_rules("Protected"))).await?;
    let pool = database(&lib).await?;
    let saved: String = sqlx::query_scalar("SELECT receipt FROM managed_links WHERE link_path = ?")
        .bind(alias)
        .fetch_one(&pool)
        .await?;
    let run =
        automated_archive(&app, "full", rules(Some("Albums"), "keep", None), &[alias]).await?;
    let run = app.finished(&run, JobStatus::Completed).await?;
    let rows = app.rows(&run).await?;
    original.check(&lib, moved(&rows, track)?)?;
    assert_eq!(fs::read(lib.root.join(alias))?, b"Synthetic booklet");
    assert_eq!(fs::read(lib.root.join(source))?, b"Synthetic booklet");
    assert!(!lib.root.join("Albums/Record/Booklet.pdf").exists());
    let details: JobFileDetails = app
        .get(&format!(
            "/api/jobs/{}/items/{}/details",
            run.id,
            result(&rows, track)?.id
        ))
        .await?;
    assert!(
        details.attachments.iter().any(|attachment| {
            attachment.source == source
                && attachment.action == AttachmentAction::Retained
                && attachment
                    .message
                    .as_ref()
                    .is_some_and(|message| message.contains(alias))
        }),
        "{details:?}"
    );
    let current: String =
        sqlx::query_scalar("SELECT receipt FROM managed_links WHERE link_path = ?")
            .bind(alias)
            .fetch_one(&pool)
            .await?;
    assert_eq!(saved, current);
    Ok(())
}

async fn wait_reconciling(app: &Console, job: &Job, needle: &str) -> Result<()> {
    until(
        &format!("deferred reconciliation containing {needle:?}"),
        || async {
            let stats = app.stats(job).await?;
            let found = stats.work_waiting.iter().any(|wait| {
                wait.reason == WorkWaitReason::Reconciling
                    && wait.paths.iter().any(|path| {
                        path.diagnostic
                            .as_ref()
                            .is_some_and(|diagnostic| diagnostic.message.contains(needle))
                    })
            });
            Ok(found.then_some(()))
        },
    )
    .await?;
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

async fn database(library: &Library) -> Result<SqlitePool> {
    Ok(SqlitePool::connect(&library.database).await?)
}

#[tokio::test]
async fn full_jobs_cover_all_four_loser_dispositions() -> Result<()> {
    let cases = [
        (
            "standard_path",
            None,
            ItemStatus::Skipped,
            "archive_other_copy",
            "Inbox/B/Song.wav",
            false,
        ),
        (
            "move_to_directory",
            Some("Retained"),
            ItemStatus::Updated,
            "archive_copy_moved",
            "Retained/Song.wav",
            false,
        ),
        (
            "keep",
            None,
            ItemStatus::Skipped,
            "archive_other_copy",
            "Inbox/B/Song.wav",
            false,
        ),
        (
            "delete",
            None,
            ItemStatus::Updated,
            "archive_copy_deleted",
            "Inbox/B/Song.wav",
            true,
        ),
    ];

    for (disposition, directory, status, reason, actual, removed) in cases {
        let lib = library()?;
        fs::create_dir_all(lib.root.join("Retained"))?;
        let loser = candidate("Song").write(&lib, "Inbox/B/Song.wav")?;
        let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
        let app = lib.start().await?;
        let job = app
            .run(archive(
                "Inbox",
                rules(Some("Albums"), disposition, directory),
            ))
            .await?;
        let rows = app.rows(&job).await?;
        assert_eq!(rows.len(), 2, "{disposition}: {rows:?}");
        assert_eq!(job.failed, 0, "{disposition}: {rows:?}");

        let winner_path = moved(&rows, "Inbox/A/Song.wav")?;
        assert_eq!(winner_path, "Albums/Record/Song.wav", "{disposition}");
        winner.check(&lib, winner_path)?;

        let row = result(&rows, "Inbox/B/Song.wav")?;
        assert_eq!(row.result.status, status, "{disposition}: {row:?}");
        assert_eq!(
            row.result.reason.as_deref(),
            Some(reason),
            "{disposition}: {row:?}"
        );
        assert_eq!(row.result.actual_path, actual, "{disposition}: {row:?}");
        if removed {
            assert!(!lib.root.join("Inbox/B/Song.wav").exists(), "{disposition}");
        } else {
            loser.check(&lib, actual)?;
            if actual != "Inbox/B/Song.wav" {
                assert!(!lib.root.join("Inbox/B/Song.wav").exists(), "{disposition}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn same_root_jobs_cover_all_four_loser_dispositions() -> Result<()> {
    let cases = [
        (
            "standard_path",
            None,
            "Record/Song.wav",
            "Record/Song (2).wav",
            ItemStatus::Updated,
            "archive_copy_moved",
            false,
        ),
        (
            "move_to_directory",
            Some("Retained"),
            "Record/Song.wav",
            "Retained/Song.wav",
            ItemStatus::Updated,
            "archive_copy_moved",
            false,
        ),
        (
            "keep",
            None,
            "Record/Song (2).wav",
            "Record/Song.wav",
            ItemStatus::Skipped,
            "archive_other_copy",
            false,
        ),
        (
            "delete",
            None,
            "Record/Song (2).wav",
            "Record/Song.wav",
            ItemStatus::Updated,
            "archive_copy_deleted",
            true,
        ),
    ];

    for (disposition, directory, winner_actual, loser_actual, status, reason, removed) in cases {
        let lib = library()?;
        fs::create_dir_all(lib.root.join("Retained"))?;
        let loser = candidate("Song").write(&lib, "Record/Song.wav")?;
        let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
        let app = lib.start().await?;
        let job = app
            .run(archive("", rules(Some(""), disposition, directory)))
            .await?;
        let rows = app.rows(&job).await?;
        assert_eq!(rows.len(), 2, "{disposition}: {rows:?}");
        assert_eq!(job.failed, 0, "{disposition}: {rows:?}");

        let winner_path = moved(&rows, "Inbox/A/Song.wav")?;
        assert_eq!(winner_path, winner_actual, "{disposition}");
        winner.check(&lib, winner_path)?;

        let row = result(&rows, "Record/Song.wav")?;
        assert_eq!(row.result.status, status, "{disposition}: {row:?}");
        assert_eq!(
            row.result.reason.as_deref(),
            Some(reason),
            "{disposition}: {row:?}"
        );
        assert_eq!(
            row.result.actual_path, loser_actual,
            "{disposition}: {row:?}"
        );
        if removed {
            assert!(!lib.root.join("Record/Song.wav").exists(), "{disposition}");
        } else {
            loser.check(&lib, loser_actual)?;
        }
        assert!(
            !lib.root.join("Record/Song (3).wav").exists(),
            "{disposition}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn delete_preserves_shared_lyrics_and_user_links_while_maintaining_managed_links()
-> Result<()> {
    let lib = library()?;
    for directory in ["Aliases", "Mirrors", "Links"] {
        fs::create_dir_all(lib.root.join(directory))?;
    }
    let _loser = candidate("Song").write(&lib, "Inbox/B/Song.wav")?;
    let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
    let app = lib.start().await?;
    app.scan("Inbox").await?;
    let loser_id = app.file("Inbox/B/Song.wav").await?.id;

    app.run(selected(
        std::slice::from_ref(&loser_id),
        link_rules("Aliases"),
    ))
    .await?;
    app.run(selected(
        std::slice::from_ref(&loser_id),
        link_rules("Mirrors"),
    ))
    .await?;

    let alias = lib.root.join("Aliases/Record/Song.wav");
    let mirror = lib.root.join("Mirrors/Record/Song.wav");
    assert!(fs::symlink_metadata(&alias)?.is_symlink());
    assert!(fs::symlink_metadata(&mirror)?.is_symlink());

    let loose = Song::loose("Other").write(&lib, "Inbox/B/SONG.mp3")?;
    let lyric = lib.root.join("Inbox/B/Song.lrc");
    fs::write(&lyric, b"[00:01.00]Shared lyric")?;
    let lyric_inode = fs::metadata(&lyric)?.ino();

    let mirror_target = PathBuf::from("../../Inbox/B/SONG.mp3");
    fs::remove_file(&mirror)?;
    symlink(&mirror_target, &mirror)?;
    let mirror_inode = fs::symlink_metadata(&mirror)?.ino();
    let user_link = lib.root.join("Links/User.wav");
    let user_target = PathBuf::from("../Inbox/B/Song.wav");
    symlink(&user_target, &user_link)?;
    let user_inode = fs::symlink_metadata(&user_link)?.ino();

    let job = app
        .run(archive("Inbox", rules(Some("Albums"), "delete", None)))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    let winner_path = moved(&rows, "Inbox/A/Song.wav")?;
    assert_eq!(winner_path, "Albums/Record/Song.wav");
    winner.check(&lib, winner_path)?;

    let deleted = result(&rows, "Inbox/B/Song.wav")?;
    assert_eq!(deleted.result.status, ItemStatus::Updated, "{deleted:?}");
    assert_eq!(
        deleted.result.reason.as_deref(),
        Some("archive_copy_deleted"),
        "{deleted:?}"
    );
    assert!(!lib.root.join("Inbox/B/Song.wav").exists());
    assert_eq!(fs::read(&lyric)?, b"[00:01.00]Shared lyric");
    assert_eq!(fs::metadata(&lyric)?.ino(), lyric_inode);
    loose.check(&lib, "Inbox/B/SONG.mp3")?;

    assert!(
        fs::symlink_metadata(&alias).is_err(),
        "the managed alias must be removed with its target"
    );
    assert_eq!(fs::read_link(&user_link)?, user_target);
    assert_eq!(fs::symlink_metadata(&user_link)?.ino(), user_inode);
    assert_eq!(fs::read_link(&mirror)?, mirror_target);
    assert_eq!(fs::symlink_metadata(&mirror)?.ino(), mirror_inode);

    let pool = database(&lib).await?;
    let aliases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_links WHERE link_path = ?")
        .bind("Aliases/Record/Song.wav")
        .fetch_one(&pool)
        .await?;
    assert_eq!(aliases, 0);
    let mirrors: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_links WHERE link_path = ?")
        .bind("Mirrors/Record/Song.wav")
        .fetch_one(&pool)
        .await?;
    assert_eq!(mirrors, 0);
    Ok(())
}

#[tokio::test]
async fn stale_publication_proof_keeps_a_replaced_loser() -> Result<()> {
    let lib = library()?;
    let _loser = candidate("Song").write(&lib, "Inbox/B/Song.wav")?;
    let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
    let app = lib.start().await?;
    let pool = database(&lib).await?;
    sqlx::query(
        r#"CREATE TRIGGER hold_publication_proof
           BEFORE UPDATE ON archive_disposition_work
           WHEN instr(OLD.payload, '"publication":null') > 0
            AND instr(NEW.payload, '"publication":null') = 0
           BEGIN SELECT RAISE(ABORT, 'fixture publication proof pending'); END"#,
    )
    .execute(&pool)
    .await?;

    let job = app
        .submit(archive("Inbox", rules(Some("Albums"), "delete", None)))
        .await?;
    wait_reconciling(&app, &job, "fixture publication proof pending").await?;
    assert!(lib.root.join("Albums/Record/Song.wav").is_file());
    assert!(lib.root.join("Inbox/B/Song.wav").is_file());

    fs::remove_file(lib.root.join("Inbox/B/Song.wav"))?;
    let replacement = Song {
        title: Some("Replacement"),
        ..candidate("Song")
    }
    .write(&lib, "Inbox/B/Song.wav")?;
    sqlx::query("DROP TRIGGER hold_publication_proof")
        .execute(&pool)
        .await?;

    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    assert_eq!(moved(&rows, "Inbox/A/Song.wav")?, "Albums/Record/Song.wav");
    let row = result(&rows, "Inbox/B/Song.wav")?;
    assert_eq!(row.result.status, ItemStatus::Skipped, "{row:?}");
    assert_eq!(
        row.result.reason.as_deref(),
        Some("archive_selection_changed"),
        "{row:?}"
    );
    winner.check(&lib, "Albums/Record/Song.wav")?;
    replacement.check(&lib, "Inbox/B/Song.wav")?;
    Ok(())
}

#[tokio::test]
async fn lost_delete_ack_replays_once_and_resubmission_keeps_the_winner() -> Result<()> {
    let lib = library()?;
    let _loser = candidate("Song").write(&lib, "Inbox/B/Song.wav")?;
    let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
    fs::write(
        lib.root.join("Inbox/B/Song.lrc"),
        b"[00:01.00]Private lyric",
    )?;
    let app = lib.start().await?;
    let pool = database(&lib).await?;
    sqlx::query(
        r#"CREATE TRIGGER hold_delete_proof
           BEFORE UPDATE ON archive_disposition_work
           WHEN instr(NEW.payload, '"deleted_audio":["Inbox/B/Song.wav"]') > 0
           BEGIN SELECT RAISE(ABORT, 'fixture delete proof pending'); END"#,
    )
    .execute(&pool)
    .await?;

    let request = archive("Inbox", rules(Some("Albums"), "delete", None));
    let job = app.submit(request.clone()).await?;
    wait_reconciling(&app, &job, "fixture delete proof pending").await?;
    assert!(lib.root.join("Albums/Record/Song.wav").is_file());
    assert!(!lib.root.join("Inbox/B/Song.wav").exists());
    assert!(lib.root.join("Inbox/B/Song.lrc").is_file());

    sqlx::query("DROP TRIGGER hold_delete_proof")
        .execute(&pool)
        .await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    assert_eq!(moved(&rows, "Inbox/A/Song.wav")?, "Albums/Record/Song.wav");
    let row = result(&rows, "Inbox/B/Song.wav")?;
    assert_eq!(row.result.status, ItemStatus::Updated, "{row:?}");
    assert_eq!(
        row.result.reason.as_deref(),
        Some("archive_copy_deleted"),
        "{row:?}"
    );
    assert!(!lib.root.join("Inbox/B/Song.wav").exists());
    assert!(!lib.root.join("Inbox/B/Song.lrc").exists());
    winner.check(&lib, "Albums/Record/Song.wav")?;

    let repeat = app.submit(request).await?;
    let repeat = app.finished(&repeat, JobStatus::Completed).await?;
    let repeat_rows = app.rows(&repeat).await?;
    assert_eq!(repeat.failed, 0, "{repeat_rows:?}");
    assert_eq!(repeat.updated, 0, "{repeat_rows:?}");
    winner.check(&lib, "Albums/Record/Song.wav")?;
    assert!(!lib.root.join("Albums/Record/Song (2).wav").exists());
    Ok(())
}

#[test]
fn lost_delete_ack_converges_after_foreign_replacements_and_restart() -> Result<()> {
    let lib = library()?;
    let old_path = "Inbox/B/Song.wav";
    let old_lyric = lib.root.join("Inbox/B/Song.lrc");
    let _loser = candidate("Song").write(&lib, old_path)?;
    let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
    const ORIGINAL_LYRIC: &[u8] = b"[00:01.00]Private lyric";
    fs::write(&old_lyric, ORIGINAL_LYRIC)?;

    let (job, loser_id) = runtime()?.block_on(async {
        let app = lib.start().await?;
        app.scan("Inbox").await?;
        let loser_id = app.file(old_path).await?.id;
        let pool = database(&lib).await?;
        sqlx::query(
            r#"CREATE TRIGGER hold_delete_proof
               BEFORE UPDATE ON archive_disposition_work
               WHEN instr(NEW.payload, '"deleted_audio":["Inbox/B/Song.wav"]') > 0
               BEGIN SELECT RAISE(ABORT, 'fixture delete proof pending'); END"#,
        )
        .execute(&pool)
        .await?;
        let job = app
            .submit(archive("Inbox", rules(Some("Albums"), "delete", None)))
            .await?;
        wait_reconciling(&app, &job, "fixture delete proof pending").await?;
        assert!(!lib.root.join(old_path).exists());
        assert_eq!(fs::read(&old_lyric)?, ORIGINAL_LYRIC);
        pool.close().await;
        anyhow::Ok((job, loser_id))
    })?;

    let replacement = Song::loose("Unrelated replacement").write(&lib, old_path)?;
    const REPLACEMENT_LYRIC: &[u8] = b"[00:07.00]Replacement lyric";
    fs::remove_file(&old_lyric)?;
    fs::write(&old_lyric, REPLACEMENT_LYRIC)?;
    let lyric_inode = fs::metadata(&old_lyric)?.ino();
    runtime()?.block_on(async {
        let pool = database(&lib).await?;
        sqlx::query("DROP TRIGGER hold_delete_proof")
            .execute(&pool)
            .await?;
        let app = lib.start().await?;
        let job = app.finished(&job, JobStatus::Completed).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(job.failed, 0, "{rows:?}");
        let deleted = result(&rows, old_path)?;
        assert_eq!(
            deleted.result.reason.as_deref(),
            Some("archive_copy_deleted")
        );
        let old_availability: String =
            sqlx::query_scalar("SELECT availability FROM inventory_files WHERE id = ?")
                .bind(&loser_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(old_availability, "removed");
        let recovering: bool =
            sqlx::query_scalar("SELECT recovering FROM archive_disposition_work WHERE job_id = ?")
                .bind(&job.id)
                .fetch_one(&pool)
                .await?;
        assert!(!recovering);

        app.scan("Inbox").await?;
        let new_file = app.file(old_path).await?;
        assert_ne!(new_file.id, loser_id);
        let updated_rows = app.rows(&job).await?;
        let deleted = result(&updated_rows, old_path)?;
        assert_ne!(deleted.file_id.as_deref(), Some(new_file.id.as_str()));
        assert!(deleted.current.as_ref().is_none_or(|old| {
            old.id == loser_id && old.availability == FileAvailability::Removed
        }));
        replacement.check(&lib, old_path)?;
        assert_eq!(fs::read(&old_lyric)?, REPLACEMENT_LYRIC);
        assert_eq!(fs::metadata(&old_lyric)?.ino(), lyric_inode);
        winner.check(&lib, "Albums/Record/Song.wav")?;
        anyhow::Ok(())
    })?;
    Ok(())
}

#[test]
fn cancellation_between_yield_and_publication_replays_once_after_restart() -> Result<()> {
    let lib = library()?;
    fs::create_dir(lib.root.join("Aliases"))?;
    let loser = candidate("Song").write(&lib, "Record/Song.wav")?;
    let winner = candidate("Song").write(&lib, "Inbox/A/Song.wav")?;
    let lyric = lib.root.join("Record/Song.lrc");
    fs::write(&lyric, b"[00:01.00]Loser lyric")?;
    let lyric_inode = fs::metadata(&lyric)?.ino();
    let lyric_bytes = fs::read(&lyric)?;

    let job = runtime()?.block_on(async {
        let app = lib.start().await?;
        app.run(archive("Record", link_rules("Aliases"))).await?;
        let pool = database(&lib).await?;
        sqlx::query(
            r#"CREATE TRIGGER hold_yield_receipt
               BEFORE UPDATE ON archive_disposition_work
               WHEN instr(NEW.payload, '"published":true') > 0
               BEGIN SELECT RAISE(ABORT, 'fixture yield receipt pending'); END"#,
        )
        .execute(&pool)
        .await?;
        let job = app
            .submit(archive("", rules(Some(""), "standard_path", None)))
            .await?;
        wait_reconciling(&app, &job, "fixture yield receipt pending").await?;
        assert!(!lib.root.join("Record/Song.wav").exists());
        loser.check(&lib, "Record/Song (2).wav")?;
        assert_eq!(fs::read(lib.root.join("Record/Song (2).lrc"))?, lyric_bytes);
        assert!(lib.root.join("Inbox/A/Song.wav").is_file());

        let recovering: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM archive_disposition_work
             WHERE job_id = ? AND recovering = 1",
        )
        .bind(&job.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(recovering, 1);

        app.cancel(&job).await?;
        let job = app.finished(&job, JobStatus::Cancelled).await?;
        sqlx::query("DROP TRIGGER hold_yield_receipt")
            .execute(&pool)
            .await?;
        pool.close().await;
        anyhow::Ok(job)
    })?;

    assert!(!lib.root.join("Record/Song.wav").exists());
    assert!(lib.root.join("Record/Song (2).wav").is_file());
    assert!(lib.root.join("Inbox/A/Song.wav").is_file());

    runtime()?.block_on(async {
        let app = lib.start().await?;
        until(
            "startup retargets the published loser's aliases",
            || async {
                let audio = fs::read_link(lib.root.join("Aliases/Record/Song.wav"))?;
                let lyric = fs::read_link(lib.root.join("Aliases/Record/Song.lrc"))?;
                Ok((audio == Path::new("../../Record/Song (2).wav")
                    && lyric == Path::new("../../Record/Song (2).lrc"))
                .then_some(()))
            },
        )
        .await?;
        let _: Job = app
            .post(
                &format!("/api/jobs/{}/resume", job.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let job = app.finished(&job, JobStatus::Completed).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(job.failed, 0, "{rows:?}");

        winner.check(&lib, "Record/Song.wav")?;
        loser.check(&lib, "Record/Song (2).wav")?;
        assert_eq!(
            fs::metadata(lib.root.join("Record/Song (2).lrc"))?.ino(),
            lyric_inode
        );
        assert_eq!(fs::read(lib.root.join("Record/Song (2).lrc"))?, lyric_bytes);
        assert!(!lib.root.join("Record/Song.lrc").exists());
        assert!(!lib.root.join("Record/Song (3).wav").exists());

        let winner_row = result(&rows, "Inbox/A/Song.wav")?;
        assert_eq!(
            winner_row.result.status,
            ItemStatus::Updated,
            "{winner_row:?}"
        );
        assert_eq!(
            winner_row.result.actual_path, "Record/Song.wav",
            "{winner_row:?}"
        );
        let loser_row = result(&rows, "Record/Song.wav")?;
        assert_eq!(
            loser_row.result.status,
            ItemStatus::Updated,
            "{loser_row:?}"
        );
        assert_eq!(
            loser_row.result.reason.as_deref(),
            Some("archive_copy_moved"),
            "{loser_row:?}"
        );
        assert_eq!(
            loser_row.result.actual_path, "Record/Song (2).wav",
            "{loser_row:?}"
        );
        anyhow::Ok(())
    })?;
    Ok(())
}
