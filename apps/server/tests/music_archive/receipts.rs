use std::fs::{self, File};

use anyhow::Result;
use axum::http::StatusCode;
use musicdrawer::domain::jobs::RunState;
use musicdrawer::domain::jobs::{ItemStatus, Job, JobStatus};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{Console, Library, archive, fixture::until, library, media::Song, result};

fn request(mode: &str, output: &str) -> Value {
    archive(
        "Inbox",
        json!({"mode":mode, "tracks":{
            "destination":"Singles", "output":output, "conflict":"keep_both",
            "directory_template":"", "filename_template":"{title}"
        }}),
    )
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

async fn resume(app: &Console, job: &Job) -> Result<Job> {
    app.post(
        &format!("/api/jobs/{}/resume", job.id),
        Value::Null,
        StatusCode::ACCEPTED,
    )
    .await
}

async fn scan_file(app: &Console, path: &str) -> Result<Value> {
    app.post(
        "/api/library/scan-file",
        json!({"path":path}),
        StatusCode::OK,
    )
    .await
}

async fn receipts(library: &Library) -> Result<SqlitePool> {
    Ok(SqlitePool::connect(&library.database).await?)
}

#[tokio::test]
async fn move_merge_keeps_inventory_id_and_refreshes_managed_audio_and_lyric_receipts() -> Result<()>
{
    use std::{
        os::unix::fs::MetadataExt,
        time::{Duration, UNIX_EPOCH},
    };

    use anyhow::Context;
    use lofty::{
        TextEncoding,
        config::WriteOptions,
        id3::v2::{Frame, Id3v2Tag, UnsynchronizedTextFrame},
        prelude::{TagExt, TaggedFileExt},
    };

    const WORDS: &str = "Contributed embedded lyrics";
    const LRC: &str = "[00:01.00]Contributed timed lyrics\n";
    for in_place in [false, true] {
        let lib = library()?;
        fs::create_dir(lib.root.join("Mirrors"))?;
        let winner = if in_place {
            "Inbox/Song.wav"
        } else {
            "Inbox/raw.wav"
        };
        let target = if in_place { winner } else { "Singles/Song.wav" };
        let sidecar = |path: &str| lib.root.join(path).with_extension("en.lrc");
        let song = Song::loose("Song");
        song.write(&lib, winner)?;
        fs::write(sidecar(winner), "[ti:Song]\n[00:01.00]\n")?;
        let winner_inode = fs::metadata(lib.root.join(winner))?.ino();
        let lyric_inode = fs::metadata(sidecar(winner))?.ino();
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(lib.root.join(winner))?
            .set_times(fs::FileTimes::new().set_modified(modified))?;

        let app = lib.start().await?;
        app.scan("Inbox").await?;
        let id = app.file(winner).await?.id;
        let mut link = request("full", "link");
        link["archive_music"]["tracks"]["destination"] = json!("Mirrors");
        assert_eq!(app.run(link).await?.updated, 1);
        let alias = lib.root.join("Mirrors/Song.wav");
        let lyric_alias = sidecar("Mirrors/Song.wav");
        let alias_inode = fs::symlink_metadata(&alias)?.ino();
        let lyric_alias_inode = fs::symlink_metadata(&lyric_alias)?.ino();

        let donor = "Inbox/donor.wav";
        song.write(&lib, donor)?;
        let donor_path = lib.root.join(donor);
        let tagged = lofty::read_from_path(&donor_path)?;
        let mut tag = Id3v2Tag::from(tagged.primary_tag().context("donor tags")?.clone());
        tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            *b"eng",
            "",
            WORDS,
        )));
        tag.save_to_path(&donor_path, WriteOptions::default())?;
        File::open(&donor_path)?
            .set_times(fs::FileTimes::new().set_modified(modified - Duration::from_secs(1)))?;
        fs::write(sidecar(donor), LRC)?;

        let mut merge = request("full", "move");
        let tracks = &mut merge["archive_music"]["tracks"];
        tracks["destination"] = json!(if in_place { "Inbox" } else { "Singles" });
        tracks["unit_selection"] = json!({"strategy":"merge", "disposition":"keep"});
        let job = app.run(merge).await?;
        let items = app.rows(&job).await?;
        let winner_result = result(&items, winner)?;
        assert_eq!(
            winner_result.result.status,
            ItemStatus::Updated,
            "{items:?}"
        );
        let current = winner_result.current.as_ref().context("missing winner")?;
        assert_eq!(
            (current.id.as_str(), current.path.as_str()),
            (id.as_str(), target)
        );
        assert_eq!(
            current.media.as_ref().and_then(|media| media.lyrics_bytes),
            Some((WORDS.len() + LRC.len()) as u64)
        );
        assert_eq!(app.file(target).await?.id, id);

        let audio_target = lib.root.join(target);
        assert_ne!(fs::metadata(&audio_target)?.ino(), winner_inode);
        assert_ne!(fs::metadata(sidecar(target))?.ino(), lyric_inode);
        assert_eq!(fs::canonicalize(&alias)?, fs::canonicalize(&audio_target)?);
        assert_eq!(
            fs::canonicalize(&lyric_alias)?,
            fs::canonicalize(sidecar(target))?
        );
        assert_eq!(fs::read_to_string(&lyric_alias)?, LRC);
        if in_place {
            assert_eq!(fs::symlink_metadata(&alias)?.ino(), alias_inode);
            assert_eq!(fs::symlink_metadata(&lyric_alias)?.ino(), lyric_alias_inode);
        }

        app.scan("").await?;
        let pool = receipts(&lib).await?;
        let registered: Vec<(String, i64)> = sqlx::query_as(
            "SELECT link_path, json_extract(receipt, '$.target.identity.inode')
             FROM managed_links ORDER BY link_path",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            registered,
            [
                (
                    "Mirrors/Song.en.lrc".into(),
                    fs::metadata(&lyric_alias)?.ino() as i64
                ),
                (
                    "Mirrors/Song.wav".into(),
                    fs::metadata(&alias)?.ino() as i64
                ),
            ]
        );

        let handoff = app
            .submit(json!({
                "kind":"find_duplicates", "directory":"",
                "selection":{"mode":"files", "ids":[id]}
            }))
            .await?;
        app.finished(&handoff, JobStatus::Completed).await?;
        let items = app.rows(&handoff).await?;
        assert_eq!(result(&items, target)?.result.status, ItemStatus::Unchanged);
    }
    Ok(())
}

#[tokio::test]
async fn an_unchanged_diagnostic_cannot_enroll_a_foreign_target() -> Result<()> {
    let lib = library()?;
    Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    Song::loose("Song").write(&lib, "Singles/foreign.wav")?;
    fs::write(lib.root.join("Singles/foreign.srt"), "foreign companion")?;
    let app = lib.start().await?;
    app.scan("").await?;
    let job = app.run(request("scan", "move")).await?;
    let rows = app.rows(&job).await?;
    let diagnostic = result(&rows, "Singles/foreign.wav")?;
    assert_eq!(diagnostic.result.status, ItemStatus::Unchanged);
    assert_eq!(
        diagnostic.result.reason.as_deref(),
        Some("archive_mapping_different")
    );

    let pool = receipts(&lib).await?;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT input_path, target_path FROM archive_scope_targets")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        rows,
        [("Singles/Song.wav".into(), "Singles/Song.wav".into())]
    );
    let foreign = Song::loose("Foreign edit").write(&lib, "Singles/foreign.wav")?;
    scan_file(&app, "Singles/foreign.wav").await?;
    let job = app.run(request("database", "move")).await?;
    assert!(app.rows(&job).await?.is_empty());
    foreign.check(&lib, "Singles/foreign.wav")?;
    Ok(())
}

#[test]
fn a_published_copy_keeps_its_original_identity_across_cancel_and_resume() -> Result<()> {
    let lib = library()?;
    Song::loose("First").write(&lib, "Inbox/a.wav")?;
    Song::loose("Second").write(&lib, "Inbox/b.wav")?;
    let blocked = File::open(lib.root.join("Inbox/b.wav"))?;
    let target = "Singles/First.wav";
    let (job, original, foreign) = runtime()?.block_on(async {
        let app = lib.start().await?;
        app.scan("Inbox").await?;
        flock(&blocked, FlockOperation::NonBlockingLockExclusive)?;
        let job = app.submit(request("database", "copy")).await?;
        until("published copy and locked sibling", || async {
            let stats = app.stats(&job).await?;
            Ok((stats.totals.updated == 1 && stats.file_waiting.count == 1).then_some(()))
        })
        .await?;
        let original = app.file(target).await?.id;
        let pool = receipts(&lib).await?;
        let stored: String = sqlx::query_scalar(
            "SELECT target_id FROM archive_scope_targets WHERE input_path = 'Inbox/a.wav'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored, original);
        app.cancel(&job).await?;
        app.finished(&job, JobStatus::Cancelled).await?;
        let foreign = Song::loose("Foreign").write(&lib, "replacement.wav")?;
        fs::rename(lib.root.join("replacement.wav"), lib.root.join(target))?;
        scan_file(&app, target).await?;
        assert_ne!(app.file(target).await?.id, original);
        Ok::<_, anyhow::Error>((job, original, foreign))
    })?;
    flock(&blocked, FlockOperation::Unlock)?;
    runtime()?.block_on(async {
        let app = lib.start().await?;
        resume(&app, &job).await?;
        app.finished(&job, JobStatus::Completed).await?;
        let pool = receipts(&lib).await?;
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT target_id FROM archive_scope_targets WHERE input_path = 'Inbox/a.wav'",
        )
        .fetch_all(&pool)
        .await?;
        assert!(stored.iter().all(|id| id == &original), "{stored:?}");
        foreign.check(&lib, target)?;
        let scan = app.run(request("scan", "copy")).await?;
        let row = app.rows(&scan).await?;
        assert!(row.iter().all(|row| {
            row.result.path != "Inbox/a.wav"
                || row.result.reason.as_deref() != Some("archive_already_mapped")
        }));
        foreign.check(&lib, target)?;
        Ok(())
    })
}

#[test]
fn an_archive_mapping_insert_failure_replays_the_published_move_after_restart() -> Result<()> {
    let lib = library()?;
    let original = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    let lyric = b"[00:01.00]Synthetic lyric";
    fs::write(lib.root.join("Inbox/raw.lrc"), lyric)?;
    fs::create_dir(lib.root.join("Mirrors"))?;
    let insensitive = lib.root.join("Inbox/RAW.WAV").exists();
    let (source, target, edited) = if insensitive {
        ("Inbox/RAW.WAV", "Singles/Song.WAV", "Singles/Edited.WAV")
    } else {
        ("Inbox/raw.wav", "Singles/Song.wav", "Singles/Edited.wav")
    };
    let (job, id) = runtime()?.block_on(async {
        let app = lib.start().await?;
        let mut link = request("full", "link");
        link["archive_music"]["tracks"]["destination"] = json!("Mirrors");
        app.run(link).await?;
        if insensitive {
            for (old, new) in [("raw.wav", "RAW.WAV"), ("raw.lrc", "RAW.LRC")] {
                let inbox = lib.root.join("Inbox");
                fs::rename(inbox.join(old), inbox.join("temporary"))?;
                fs::rename(inbox.join("temporary"), inbox.join(new))?;
            }
        }
        app.scan("Inbox").await?;
        let id = app.file(source).await?.id;
        let pool = receipts(&lib).await?;
        sqlx::query(
            "CREATE TRIGGER reject_archive_mapping BEFORE INSERT ON archive_scope_targets
             BEGIN SELECT RAISE(ABORT, 'test archive mapping storage failure'); END",
        )
        .execute(&pool)
        .await?;
        let job = app.submit(request("database", "move")).await?;
        until(
            "visible SQL reconciliation after physical publication",
            || async {
                let state = app.job(&job.id).await?;
                assert!(!state.run_status.state.is_terminal(), "{state:?}");
                if state.run_status.state != RunState::Waiting {
                    return Ok(None);
                }
                let stats = app.stats(&job).await?;
                let visible = stats.work_waiting.iter().any(|wait| {
                    wait.paths.iter().any(|path| {
                        path.diagnostic.as_ref().is_some_and(|diagnostic| {
                            diagnostic
                                .message
                                .contains("test archive mapping storage failure")
                        })
                    })
                });
                Ok(visible.then_some(()))
            },
        )
        .await?;
        original.check(&lib, target)?;
        assert!(!lib.root.join("Mirrors/Song.wav").exists());
        assert!(!lib.root.join("Mirrors/Song.lrc").exists());
        assert!(app.rows(&job).await?.is_empty());
        let mappings: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM archive_scope_targets WHERE target_path = ?")
                .bind(target)
                .fetch_one(&pool)
                .await?;
        assert_eq!(mappings, 0);
        Ok::<_, anyhow::Error>((job, id))
    })?;
    runtime()?.block_on(async {
        let pool = receipts(&lib).await?;
        sqlx::query("DROP TRIGGER reject_archive_mapping")
            .execute(&pool)
            .await?;
        let app = lib.start().await?;
        let job = app.finished(&job, JobStatus::Completed).await?;
        assert_eq!(job.updated, 1);
        original.check(&lib, target)?;
        assert_eq!(fs::read(lib.root.join("Mirrors/Song.wav"))?, fs::read(lib.root.join(target))?);
        assert_eq!(fs::read(lib.root.join("Mirrors/Song.lrc"))?, lyric);
        let links: Vec<(String, String)> = sqlx::query_as(
            "SELECT link_path, target_path FROM managed_links ORDER BY link_path",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(links, [
            ("Mirrors/Song.lrc".into(), "Singles/Song.lrc".into()),
            ("Mirrors/Song.wav".into(), target.into()),
        ]);
        let record: (String, String, String) = sqlx::query_as(
            "SELECT input_id, target_id, target_path FROM archive_scope_targets WHERE target_path = ?",
        )
        .bind(target)
        .fetch_one(&pool)
        .await?;
        assert_eq!(record, (id.clone(), id.clone(), target.into()));
        // The fixture writer identifies formats by a lowercase extension.
        Song::loose("Edited").write(&lib, "Singles/Song.wav")?;
        scan_file(&app, target).await?;
        let followup = app.run(request("database", "move")).await?;
        assert_eq!(followup.updated, 1);
        assert_eq!(app.file(edited).await?.id, id);
        assert!(!lib.root.join(target).exists());
        Ok(())
    })
}

#[tokio::test]
async fn cancellation_keeps_published_and_in_place_move_mappings_for_the_next_job() -> Result<()> {
    let lib = library()?;
    Song::loose("First").write(&lib, "Inbox/a.wav")?;
    Song::loose("Second").write(&lib, "Inbox/b.wav")?;
    Song::loose("Stationary").write(&lib, "Inbox/Stationary.wav")?;
    let blocked = File::open(lib.root.join("Inbox/b.wav"))?;
    let app = lib.start().await?;
    app.scan("Inbox").await?;
    flock(&blocked, FlockOperation::NonBlockingLockExclusive)?;

    let mut rule = request("database", "move");
    rule["archive_music"]["tracks"]["destination"] = Value::Null;
    let job = app.submit(rule.clone()).await?;
    until(
        "published rename, stationary input, and locked sibling",
        || async {
            let stats = app.stats(&job).await?;
            Ok((stats.totals.updated == 1
                && stats.totals.unchanged == 1
                && stats.file_waiting.count == 1)
                .then_some(()))
        },
    )
    .await?;
    app.cancel(&job).await?;
    app.finished(&job, JobStatus::Cancelled).await?;

    let pool = receipts(&lib).await?;
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT target_path FROM archive_scope_targets ORDER BY target_path")
            .fetch_all(&pool)
            .await?;
    assert_eq!(paths, ["Inbox/First.wav", "Inbox/Stationary.wav"]);

    let original = app.file("Inbox/First.wav").await?.id;
    Song::loose("Edited").write(&lib, "Inbox/First.wav")?;
    scan_file(&app, "Inbox/First.wav").await?;
    flock(&blocked, FlockOperation::Unlock)?;

    let next = app.run(rule).await?;
    let rows = app.rows(&next).await?;
    assert_eq!((next.updated, next.unchanged), (2, 0), "{rows:?}");
    assert_eq!(app.file("Inbox/Edited.wav").await?.id, original);
    Ok(())
}

#[tokio::test]
async fn a_verified_lyric_alias_retries_its_receipt_and_invalidates_the_output_set_on_loss()
-> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let lib = library()?;
    Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    fs::write(lib.root.join("Inbox/raw.lrc"), "[00:01.00]Original")?;
    fs::write(lib.root.join("Inbox/raw.zh.lrc"), "[00:01.00]Translation")?;
    let app = lib.start().await?;
    app.scan("Inbox").await?;
    let file_id = app.file("Inbox/raw.wav").await?.id;
    let pool = receipts(&lib).await?;
    sqlx::query(
        "CREATE TRIGGER reject_lyric_mapping BEFORE INSERT ON archive_scope_targets
         WHEN NEW.slot LIKE 'lyric-%'
         BEGIN SELECT RAISE(ABORT, 'test lyric mapping storage failure'); END",
    )
    .execute(&pool)
    .await?;

    let rule = request("database", "link");
    let job = app.submit(rule.clone()).await?;
    until("visible lyric receipt reconciliation", || async {
        let stats = app.stats(&job).await?;
        let visible = stats.work_waiting.iter().any(|wait| {
            wait.paths.iter().any(|path| {
                path.diagnostic.as_ref().is_some_and(|diagnostic| {
                    diagnostic
                        .message
                        .contains("test lyric mapping storage failure")
                })
            })
        });
        Ok(visible.then_some(()))
    })
    .await?;
    let audio = lib.root.join("Singles/Song.wav");
    let inode = fs::symlink_metadata(&audio)?.ino();
    sqlx::query("DROP TRIGGER reject_lyric_mapping")
        .execute(&pool)
        .await?;
    app.finished(&job, JobStatus::Completed).await?;

    let paths = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT target_path FROM archive_scope_targets WHERE input_id = $1 ORDER BY target_path",
        )
        .bind(&file_id)
        .fetch_all(&pool)
        .await
    };
    let expected = [
        "Singles/Song.lrc",
        "Singles/Song.wav",
        "Singles/Song.zh.lrc",
    ];
    assert_eq!(paths().await?, expected);
    assert_eq!(fs::symlink_metadata(&audio)?.ino(), inode);
    let removed = lib.root.join("Singles/Song.zh.lrc");
    assert_eq!(fs::read(&removed)?, b"[00:01.00]Translation");

    fs::remove_file(&removed)?;
    app.scan("Singles").await?;
    let live_receipt: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM managed_links WHERE link_path = $1)")
            .bind("Singles/Song.zh.lrc")
            .fetch_one(&pool)
            .await?;
    assert!(!live_receipt);
    let invalidated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM archive_scope_targets WHERE input_id = $1 AND input_revision = -1",
    )
    .bind(&file_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(invalidated, 3);
    app.run(rule).await?;
    assert_eq!(paths().await?, expected);
    assert_eq!(fs::symlink_metadata(&audio)?.ino(), inode);
    assert_eq!(fs::read(removed)?, b"[00:01.00]Translation");
    Ok(())
}
