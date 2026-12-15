#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "music_archive/media.rs"]
mod media;
#[path = "music_archive_sidecars/outputs.rs"]
mod outputs;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{Console, Library, until};
use media::Song;
use musicdrawer::domain::{
    diagnostics::{AttachmentAction, JobFileDetails},
    jobs::{Job, JobStatus},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;

fn archive() -> Value {
    json!({
        "kind": "archive_music", "directory": "Inbox",
        "archive_music": {
            "albums": {
                "destination":"Albums", "directory_template":"{album}",
                "filename_template":"{title}", "lookup_release_date":false
            },
            "tracks": {
                "destination":"Singles", "directory_template":"",
                "filename_template":"{title}"
            }
        }
    })
}

fn library() -> Result<Library> {
    let library = Library::new()?;
    for directory in ["Inbox", "Albums", "Singles"] {
        fs::create_dir(library.root.join(directory))?;
    }
    Ok(library)
}

fn session<T>(test: impl Future<Output = Result<T>>) -> Result<T> {
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test)
}

async fn wait_for_lock(app: &Console, job: &Job) -> Result<()> {
    until("waiting for a companion", || async {
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
        Ok((stats["file_waiting"]["count"].as_i64().unwrap_or(0) > 0).then_some(()))
    })
    .await
}

async fn cancel(app: &Console, job: &Job) -> Result<()> {
    let _: Job = app
        .post(
            &format!("/api/jobs/{}/cancel", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(job, JobStatus::Cancelled).await?;
    Ok(())
}

async fn resume(app: &Console, job: &Job) -> Result<Job> {
    let resumed: Job = app
        .post(
            &format!("/api/jobs/{}/resume", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(&resumed, JobStatus::Completed).await
}

#[test]
fn legacy_archive_checks_other_journals_before_moving_and_when_resuming_attachments() -> Result<()>
{
    let library = library()?;
    let root = &library.root;
    Song::album("C", "Old").write(&library, "Inbox/B/b.wav")?;
    fs::create_dir_all(root.join("Inbox/B/Scans"))?;
    let old = root.join("Inbox/B/Scans/book.pdf");
    fs::write(&old, b"old B")?;
    let prior = fs::File::open(&old)?;
    flock(&prior, FlockOperation::NonBlockingLockExclusive)?;
    session(async {
        let app = library.start().await?;
        let job = app.submit(archive()).await?;
        wait_for_lock(&app, &job).await?;
        cancel(&app, &job).await?;
        let mut database = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(&job.id)
            .execute(&mut database)
            .await?;
        Ok(())
    })?;
    flock(&prior, FlockOperation::Unlock)?;
    let song = Song::album("Scans", "Incoming").write(&library, "Singles/A/a.wav")?;
    let book = root.join("Singles/A/book.pdf");
    fs::write(&book, b"the much larger incoming booklet")?;
    let incoming = fs::File::open(&book)?;
    let request = json!({
        "kind":"archive_albums", "directory":"Singles",
        "archive_albums":{"destination":"Inbox/B","directory_template":"{album}","lookup_release_date":false}
    });
    session(async {
        let app = library.start().await?;
        let first = app.submit(request.clone()).await?;
        let blocked = app.finished(&first, JobStatus::Completed).await?;
        assert_eq!((blocked.failed, blocked.updated), (1, 0));
        assert!(
            details(&app, &blocked)
                .await?
                .file_errors
                .iter()
                .any(|error| error.message.contains("Inbox/B/Scans"))
        );
        song.check(&library, "Singles/A/a.wav")?;
        assert_eq!(fs::metadata(&old)?.ino(), prior.metadata()?.ino());
        let mut db = SqliteConnection::connect(&library.database).await?;
        sqlx::query(
            "CREATE TABLE held_claim AS SELECT * FROM album_work WHERE kind='group_albums'",
        )
        .execute(&mut db)
        .await?;
        let removed = sqlx::query("DELETE FROM album_work WHERE kind='group_albums'")
            .execute(&mut db)
            .await?;
        assert_eq!(removed.rows_affected(), 1);
        sqlx::query(
            "CREATE TRIGGER restore_claim AFTER UPDATE OF payload ON album_work
             WHEN NEW.kind='archive_albums' AND instr(NEW.payload, '\"output\":\"Inbox/B/Scans/a.wav\"') > 0
             BEGIN
                 INSERT INTO album_work SELECT * FROM held_claim;
                 DELETE FROM held_claim;
             END",
        ).execute(&mut db).await?;
        let second = app.submit(request.clone()).await?;
        let done = app.finished(&second, JobStatus::Completed).await?;
        song.check(&library, "Inbox/B/Scans/a.wav")?;
        assert!(details(&app, &done).await?.partial_album);
        assert_eq!(fs::read(&old)?, b"old B");
        assert_eq!(fs::read(&book)?, b"the much larger incoming booklet");
        Ok(())
    })?;
    session(async {
        let app = library.start().await?;
        let retry = app.submit(request).await?;
        let done = app.finished(&retry, JobStatus::Completed).await?;
        assert_eq!((done.failed, done.updated), (1, 0));
        let report = details(&app, &done).await?;
        assert!(
            report
                .attachments
                .iter()
                .any(|result| result.action == AttachmentAction::Failed
                    && result
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("reserved by group_albums"))),
            "{report:?}"
        );
        assert_eq!(fs::read(&old)?, b"old B");
        assert_eq!(fs::metadata(&old)?.ino(), prior.metadata()?.ino());
        assert_eq!(fs::read(&book)?, b"the much larger incoming booklet");
        assert_eq!(fs::metadata(&book)?.ino(), incoming.metadata()?.ino());
        let mut db = SqliteConnection::connect(&library.database).await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM album_work WHERE kind IN ('group_albums','archive_albums')",
        )
        .fetch_one(&mut db)
        .await?;
        assert_eq!(count, 2);
        Ok(())
    })
}

#[test]
fn cross_task_reuse_respects_outgoing_inputs_even_after_history_pruning() -> Result<()> {
    for (selected, prune) in [(false, false), (true, false), (false, true)] {
        let library = library()?;
        let root = &library.root;
        let prior = Song::album("C", "B").write(&library, "Inbox/B/b.wav")?;
        Song::album("Z", "Z").write(&library, "Inbox/Z/z.wav")?;
        let book = root.join("Inbox/B/book.pdf");
        fs::write(&book, b"old B")?;
        let inode = fs::metadata(&book)?.ino();
        let lock = fs::File::open(root.join("Inbox/Z/z.wav"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let first = session(async {
            let app = library.start().await?;
            let job = app.submit(archive()).await?;
            until("B published and Z held", || async {
                let stats: Value = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
                Ok(
                    (app.job(&job.id).await?.updated == 1 && stats["file_waiting"]["count"] == 1)
                        .then_some(()),
                )
            })
            .await?;
            cancel(&app, &job).await?;
            let mut db = SqliteConnection::connect(&library.database).await?;
            if prune {
                sqlx::query("DELETE FROM jobs WHERE id = ?")
                    .bind(&job.id)
                    .execute(&mut db)
                    .await?;
            }
            let pending: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM album_work WHERE kind='group_inputs'
                 AND source_path='Inbox/B' AND target_path='Albums'",
            )
            .fetch_one(&mut db)
            .await?;
            assert_eq!(pending, 1);
            Ok(job)
        })?;
        flock(&lock, FlockOperation::Unlock)?;
        let incoming = Song::album("B", "A").write(&library, "Singles/A/a.wav")?;
        fs::write(root.join("Singles/A/book.pdf"), b"much larger incoming A")?;
        session(async {
            let app = library.start().await?;
            let mut request = archive();
            request["directory"] = json!("Singles");
            request["archive_music"]["albums"]["destination"] = json!("Inbox");
            if selected {
                app.scan("Singles").await?;
                request["selection"] =
                    json!({"mode":"files","ids":[app.file("Singles/A/a.wav").await?.id]});
            }
            let second = app.submit(request).await?;
            let done = app.finished(&second, JobStatus::Completed).await?;
            assert_eq!((done.updated, done.failed), (0, 1), "{done:?}");
            let rows = app.items(&done, &[]).await?;
            assert_eq!(
                rows[0].result.reason.as_deref(),
                Some("album_archive_conflict")
            );
            assert!(
                details(&app, &done)
                    .await?
                    .file_errors
                    .iter()
                    .any(|error| error.message.contains("Inbox/B"))
            );
            incoming.check(&library, "Singles/A/a.wav")?;
            prior.check(&library, "Albums/C/B.wav")?;
            assert_eq!(fs::metadata(&book)?.ino(), inode);
            assert_eq!(fs::read(&book)?, b"old B");
            assert_eq!(
                fs::read(root.join("Singles/A/book.pdf"))?,
                b"much larger incoming A"
            );
            if prune {
                run(&app, archive()).await?;
            } else {
                resume(&app, &first).await?;
            }
            assert_eq!(fs::metadata(root.join("Albums/C/book.pdf"))?.ino(), inode);
            assert_eq!(fs::read(root.join("Albums/C/book.pdf"))?, b"old B");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn recovered_and_new_sheets_in_one_folder_each_get_their_own_verified_moves() -> Result<()> {
    for prune in [false, true] {
        let library = library()?;
        let root = &library.root;
        Song::album("First", "one").write(&library, "Inbox/one.wav")?;
        Song::album("Second", "two").write(&library, "Inbox/two.wav")?;
        let old = root.join("Inbox/all.cue");
        fs::write(&old, b"FILE one.wav WAVE\nFILE two.wav WAVE\n")?;
        let lock = fs::File::open(&old)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        session(async {
            let app = library.start().await?;
            let first = app.submit(archive()).await?;
            wait_for_lock(&app, &first).await?;
            cancel(&app, &first).await?;
            if prune {
                let mut db = SqliteConnection::connect(&library.database).await?;
                sqlx::query("DELETE FROM jobs WHERE id = ?")
                    .bind(&first.id)
                    .execute(&mut db)
                    .await?;
            }
            Ok(())
        })?;
        flock(&lock, FlockOperation::Unlock)?;
        Song::album("Third", "three").write(&library, "Inbox/three.wav")?;
        Song::album("Fourth", "four").write(&library, "Inbox/four.wav")?;
        let new = root.join("Inbox/another.cue");
        fs::write(&new, b"FILE three.wav WAVE\nFILE four.wav WAVE\n")?;
        session(async {
            let app = library.start().await?;
            let done = run(&app, archive()).await?;
            assert_eq!(
                fs::read(&old)?,
                b"FILE ../Albums/First/one.wav WAVE\nFILE ../Albums/Second/two.wav WAVE\n"
            );
            assert_eq!(
                fs::read(&new)?,
                b"FILE ../Albums/Third/three.wav WAVE\nFILE ../Albums/Fourth/four.wav WAVE\n"
            );
            let rows = app.items(&done, &[]).await?;
            for row in rows.iter().filter(|row| row.file_id.is_some()) {
                let report: JobFileDetails = app
                    .get(&format!("/api/jobs/{}/items/{}/details", done.id, row.id))
                    .await?;
                assert_eq!(report.attachments.len(), 1, "{report:?}");
                assert_eq!(report.attachments[0].source, "Inbox/another.cue");
            }
            let before = (fs::metadata(&old)?.ino(), fs::metadata(&new)?.ino());
            assert_eq!(run(&app, archive()).await?.updated, 0);
            assert_eq!(
                (fs::metadata(&old)?.ino(), fs::metadata(&new)?.ino()),
                before
            );
            let mut db = SqliteConnection::connect(&library.database).await?;
            let pending: i64 =
                sqlx::query_scalar("SELECT count(*) FROM album_work WHERE kind='music_cue'")
                    .fetch_one(&mut db)
                    .await?;
            assert_eq!(pending, 0);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn chain_secures_outgoing_companions_before_reusing_the_intermediate_folder() -> Result<()> {
    for restart in [false, true] {
        let library = library()?;
        let root = &library.root;
        let first = Song::album("B", "A").write(&library, "Inbox/A/A.wav")?;
        let second = Song::album("C", "B").write(&library, "Inbox/B/B.wav")?;
        fs::write(root.join("Inbox/A/book.pdf"), b"larger original from A")?;
        fs::write(root.join("Inbox/B/book.pdf"), b"B")?;
        fs::write(root.join("Inbox/A/list.cue"), b"FILE A.wav WAVE\n")?;
        fs::write(root.join("Inbox/B/list.cue"), b"FILE B.wav WAVE\n")?;
        let book = fs::File::open(root.join("Inbox/B/book.pdf"))?;
        if restart {
            flock(&book, FlockOperation::NonBlockingLockExclusive)?;
        }
        let mut request = archive();
        request["archive_music"]["albums"]["destination"] = json!("Inbox");
        let mut job = session(async {
            let app = library.start().await?;
            if !restart {
                return run(&app, request).await;
            }
            let job = app.submit(request).await?;
            wait_for_lock(&app, &job).await?;
            second.check(&library, "Inbox/C/B.wav")?;
            first.check(&library, "Inbox/A/A.wav")?;
            assert_eq!(fs::read(root.join("Inbox/B/book.pdf"))?, b"B");
            cancel(&app, &job).await?;
            Ok(job)
        })?;
        if restart {
            flock(&book, FlockOperation::Unlock)?;
            job = session(async { resume(&library.start().await?, &job).await })?;
        }
        assert_eq!((job.updated, job.failed), (2, 0), "{job:?}");
        first.check(&library, "Inbox/B/A.wav")?;
        second.check(&library, "Inbox/C/B.wav")?;
        assert_eq!(
            fs::metadata(root.join("Inbox/C/book.pdf"))?.ino(),
            book.metadata()?.ino()
        );
        assert_eq!(fs::read(root.join("Inbox/C/book.pdf"))?, b"B");
        assert_eq!(
            fs::read(root.join("Inbox/B/book.pdf"))?,
            b"larger original from A"
        );
        assert_eq!(
            fs::read(root.join("Inbox/C/list.cue"))?,
            b"FILE B.wav WAVE\n"
        );
        assert_eq!(
            fs::read(root.join("Inbox/B/list.cue"))?,
            b"FILE A.wav WAVE\n"
        );
    }
    Ok(())
}

#[test]
fn target_evidence_is_checked_after_wait_and_again_on_replay() -> Result<()> {
    for (subset, restart, insert) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let library = library()?;
        let root = &library.root;
        let song = Song {
            release: Some(media::FIRST),
            ..Song::album("Record", "First")
        };
        song.write(&library, "Inbox/A/first.wav")?;
        if subset {
            song.write(&library, "Inbox/A/stationary.wav")?;
        }
        let input = root.join("Inbox/A/book.pdf");
        let output = root.join("Albums/Record/book.pdf");
        let peer = root.join("Albums/Record/peer.wav");
        let original = Song {
            release: Some(media::FIRST),
            ..Song::album("Record", "Peer")
        };
        original.write(&library, "Albums/Record/peer.wav")?;
        fs::write(&input, b"new, larger book")?;
        fs::write(&output, b"old")?;
        let before = fs::metadata(&output)?;
        let lock = fs::File::open(&input)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let change = || -> Result<()> {
            let foreign = Song {
                release: Some(media::SECOND),
                ..Song::album("Record", "Peer")
            };
            if insert {
                foreign.write(&library, "Albums/Record/foreign.wav")?;
            } else {
                let previous = fs::metadata(&peer)?;
                foreign.write(&library, "Albums/Record/peer.wav")?;
                fs::File::open(&peer)?.set_modified(previous.modified()?)?;
                assert_eq!(previous.ino(), fs::metadata(&peer)?.ino());
                assert_eq!(previous.len(), fs::metadata(&peer)?.len());
            }
            flock(&lock, FlockOperation::Unlock)?;
            Ok(())
        };
        let job = session(async {
            let app = library.start().await?;
            let mut request = archive();
            if subset {
                app.scan("").await?;
                request["selection"] =
                    json!({"mode":"files", "ids":[app.file("Inbox/A/first.wav").await?.id]});
            }
            let job = app.submit(request).await?;
            wait_for_lock(&app, &job).await?;
            if restart {
                cancel(&app, &job).await?;
            } else {
                change()?;
                let done = app.finished(&job, JobStatus::Completed).await?;
                assert!(details(&app, &done).await?.partial_album);
            }
            Ok(job)
        })?;
        if restart {
            change()?;
            session(async {
                let app = library.start().await?;
                let done = resume(&app, &job).await?;
                assert!(details(&app, &done).await?.partial_album);
                Ok(())
            })?;
        }
        assert_eq!(fs::metadata(&output)?.ino(), before.ino());
        assert_eq!(fs::read(&output)?, b"old");
        assert_eq!(fs::read(&input)?, b"new, larger book");
    }
    Ok(())
}

#[tokio::test]
async fn failed_handover_keeps_the_incoming_album_out_until_a_verified_retry() -> Result<()> {
    let library = library()?;
    let root = &library.root;
    let app = library.start().await?;
    let first = Song::album("B", "A").write(&library, "Inbox/A/A.wav")?;
    let second = Song::album("C", "B").write(&library, "Inbox/B/B.wav")?;
    for folder in ["A", "B"] {
        fs::create_dir(root.join(format!("Inbox/{folder}/Scans")))?;
        fs::write(root.join(format!("Inbox/{folder}/Scans/book.pdf")), folder)?;
    }
    fs::create_dir(root.join("Inbox/C"))?;
    fs::write(root.join("Inbox/C/Scans"), b"occupied")?;
    let mut request = archive();
    request["archive_music"]["albums"]["destination"] = json!("Inbox");
    let job = app.submit(request.clone()).await?;
    let blocked = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(blocked.failed, 1, "{blocked:?}");
    first.check(&library, "Inbox/A/A.wav")?;
    second.check(&library, "Inbox/C/B.wav")?;
    assert_eq!(fs::read(root.join("Inbox/B/Scans/book.pdf"))?, b"B");
    assert_eq!(fs::read(root.join("Inbox/A/Scans/book.pdf"))?, b"A");
    assert_eq!(fs::read(root.join("Inbox/C/Scans"))?, b"occupied");
    fs::remove_file(root.join("Inbox/C/Scans"))?;
    run(&app, request).await?;
    first.check(&library, "Inbox/B/A.wav")?;
    assert_eq!(fs::read(root.join("Inbox/C/Scans/book.pdf"))?, b"B");
    assert_eq!(fs::read(root.join("Inbox/B/Scans/book.pdf"))?, b"A");
    Ok(())
}

#[test]
fn a_different_release_on_replay_cannot_delete_the_staged_previous_booklet() -> Result<()> {
    let library = library()?;
    let root = &library.root;
    Song::album("Record", "One").write(&library, "Inbox/a.wav")?;
    Song::album("Record", "Peer").write(&library, "Albums/Record/peer.wav")?;
    let target = root.join("Albums/Record");
    fs::write(root.join("Inbox/book.pdf"), b"new larger booklet")?;
    fs::write(target.join("book.pdf"), b"old")?;
    let (first, stage) = session(async {
        let app = library.start().await?;
        let mut database = SqliteConnection::connect(&library.database).await?;
        sqlx::query(
            "CREATE TRIGGER stop_before_delete BEFORE UPDATE OF payload ON album_work
             WHEN NEW.kind = 'group_albums' AND instr(NEW.payload, '\"phase\":\"Staged\"') > 0
             BEGIN SELECT RAISE(ABORT, 'lost attachment stage acknowledgement'); END",
        )
        .execute(&mut database)
        .await?;
        let job = app.submit(archive()).await?;
        let stage = until("verified previous booklet in private stage", || async {
            Ok(fs::read_dir(&target)?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|dir| {
                    dir.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".musicdrawer-attachment-")
                })
                .map(|dir| dir.join("attachment"))
                .find(|path| path.is_file()))
        })
        .await?;
        assert_eq!(fs::read(&stage)?, b"old");
        assert_eq!(fs::read(target.join("book.pdf"))?, b"new larger booklet");
        Ok((job, stage))
    })?;
    Song::album("Other", "Foreign").write(&library, "Albums/Record/foreign.wav")?;
    session(async {
        let mut database = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DROP TRIGGER stop_before_delete")
            .execute(&mut database)
            .await?;
        let app = library.start().await?;
        let done = app.finished(&first, JobStatus::Completed).await?;
        assert!(details(&app, &done).await?.partial_album);
        assert_eq!(fs::read(&stage)?, b"old");
        assert_eq!(fs::read(target.join("book.pdf"))?, b"new larger booklet");
        Ok(())
    })?;
    Ok(())
}

#[tokio::test]
async fn a_selected_disc_never_consumes_the_booklet_shared_with_other_source_discs() -> Result<()> {
    for (template, sibling, registered, flat) in [
        (None, "CD2", false, false),
        (Some("Volume {disc}"), "Volume 2", false, false),
        (
            Some("Part {disc}/Volume {disc}"),
            "Part 2/Volume 2",
            false,
            false,
        ),
        (Some("Volume {disc}"), "Volume 2", true, false),
        (Some("Volume {disc}"), "Volume 2", true, true),
    ] {
        let library = library()?;
        let root = &library.root;
        let app = library.start().await?;
        let mut rules = archive();
        if let Some(template) = template {
            rules["archive_music"]["albums"]["disc_mode"] = json!("custom");
            rules["archive_music"]["albums"]["disc_template"] = json!(template);
        }
        let first = Song {
            disc: Some(1),
            total: Some(2),
            release: Some(media::FIRST),
            ..Song::album("Box", "One")
        };
        let path = if registered {
            first.write(&library, "Singles/Set/one.wav")?;
            let mut initial = rules.clone();
            initial["directory"] = json!("Singles");
            initial["archive_music"]["albums"]["destination"] = json!("Inbox");
            run(&app, initial).await?;
            "Inbox/Box/Volume 1/One.wav"
        } else {
            first.write(&library, "Inbox/Box/one.wav")?;
            "Inbox/Box/one.wav"
        };
        if flat {
            rules["archive_music"]["albums"]["disc_mode"] = json!("flat");
            rules["archive_music"]["albums"]["disc_template"] = Value::Null;
        }
        let peer = format!("Inbox/Box/{sibling}/two.wav");
        let untouched = Song {
            disc: Some(2),
            title: Some("Two"),
            ..first
        }
        .write(&library, &peer)?;
        let source = root.join("Inbox/Box/book.pdf");
        fs::write(&source, b"belongs to both discs")?;
        let original = fs::metadata(&source)?.ino();
        let target = root.join("Albums/Box/book.pdf");
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(&target, b"larger competing booklet".repeat(100))?;
        let prior = fs::metadata(&target)?.ino();
        app.scan("").await?;
        rules["directory"] = json!("");
        rules["selection"] = json!({"mode":"files","ids":[app.file(path).await?.id]});
        let job = run(&app, rules).await?;
        assert_eq!(job.updated, 1, "{job:?}");
        assert!(!root.join(path).exists());
        untouched.check(&library, &peer)?;
        assert_eq!(fs::read(&source)?, b"belongs to both discs");
        assert_eq!(fs::metadata(&source)?.ino(), original);
        assert_eq!(fs::read(&target)?, b"larger competing booklet".repeat(100));
        assert_eq!(fs::metadata(&target)?.ino(), prior);
        let report = details(&app, &job).await?;
        assert!(
            !report.partial_album,
            "{sibling}, registered {registered}, flat {flat}: {report:?}"
        );
        assert!(
            report
                .attachments
                .iter()
                .any(|item| item.source == "Inbox/Box/book.pdf"
                    && item.action == AttachmentAction::KeptTarget
                    && item
                        .message
                        .as_deref()
                        .is_some_and(|text| text.contains("original was retained"))),
            "{report:?}"
        );
    }
    Ok(())
}

#[test]
fn a_late_custom_source_disc_stops_destructive_publication_during_wait_and_replay() -> Result<()> {
    for restart in [false, true] {
        let library = library()?;
        let root = &library.root;
        let first = Song {
            disc: Some(1),
            total: Some(2),
            release: Some(media::FIRST),
            ..Song::album("Box", "One")
        };
        first.write(&library, "Inbox/Box/one.wav")?;
        let source = root.join("Inbox/Box/book.pdf");
        fs::write(&source, b"belongs to both discs")?;
        let lock = fs::File::open(&source)?;
        let target = root.join("Albums/Box/book.pdf");
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(&target, b"larger competing booklet".repeat(100))?;
        let prior = fs::metadata(&target)?.ino();
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let arrival = || -> Result<()> {
            Song {
                disc: Some(2),
                total: Some(2),
                release: Some(media::FIRST),
                ..Song::album("Box", "Two")
            }
            .write(&library, "Inbox/Box/Volume 2/two.wav")?;
            flock(&lock, FlockOperation::Unlock)?;
            Ok(())
        };
        let job = session(async {
            let app = library.start().await?;
            app.scan("").await?;
            let mut request = archive();
            request["archive_music"]["albums"]["disc_mode"] = json!("custom");
            request["archive_music"]["albums"]["disc_template"] = json!("Volume {disc}");
            request["directory"] = json!("");
            request["selection"] =
                json!({"mode":"files","ids":[app.file("Inbox/Box/one.wav").await?.id]});
            let job = app.submit(request).await?;
            wait_for_lock(&app, &job).await?;
            if restart {
                cancel(&app, &job).await?;
            } else {
                arrival()?;
                let done = app.finished(&job, JobStatus::Completed).await?;
                assert!(details(&app, &done).await?.partial_album);
            }
            Ok(job)
        })?;
        if restart {
            arrival()?;
            session(async {
                let app = library.start().await?;
                let done = resume(&app, &job).await?;
                assert!(details(&app, &done).await?.partial_album);
                Ok(())
            })?;
        }
        assert!(root.join("Inbox/Box/Volume 2/two.wav").exists());
        assert_eq!(fs::read(&source)?, b"belongs to both discs");
        assert_eq!(fs::metadata(&source)?.ino(), lock.metadata()?.ino());
        assert_eq!(fs::metadata(&target)?.ino(), prior);
        assert_eq!(fs::read(&target)?, b"larger competing booklet".repeat(100));
    }
    Ok(())
}

#[tokio::test]
async fn selecting_one_disc_does_not_take_the_other_discs_booklet() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    for disc in [1, 2] {
        Song {
            disc: Some(disc),
            total: Some(2),
            ..Song::album("Box", "Input")
        }
        .write(&library, &format!("Inbox/Box/CD{disc}/song.wav"))?;
    }
    fs::write(root.join("Inbox/Box/book.pdf"), b"public")?;
    fs::write(root.join("Inbox/Box/CD2/disc.pdf"), b"only two")?;
    fs::write(
        root.join("Inbox/Box/list.cue"),
        b"FILE CD1/song.wav WAVE\nFILE CD2/song.wav WAVE\n",
    )?;
    app.scan("Inbox").await?;
    let mut request = archive();
    request["selection"] =
        json!({"mode":"files","ids":[app.file("Inbox/Box/CD1/song.wav").await?.id]});
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 1);
    assert_eq!(fs::read(root.join("Albums/Box/book.pdf"))?, b"public");
    assert_eq!(fs::read(root.join("Inbox/Box/book.pdf"))?, b"public");
    assert_eq!(fs::read(root.join("Inbox/Box/CD2/disc.pdf"))?, b"only two");
    assert!(!root.join("Albums/Box/CD2").exists());
    assert_eq!(
        fs::read(root.join("Inbox/Box/list.cue"))?,
        b"FILE ../../Albums/Box/CD1/Input.wav WAVE\nFILE CD2/song.wav WAVE\n"
    );
    Ok(())
}

#[tokio::test]
async fn existing_unknown_or_sibling_disc_cannot_lose_another_editions_booklet() -> Result<()> {
    for sibling in ["Unknown Disc", "Volume 2"] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        let mut selected = Vec::new();
        let count = if sibling == "Unknown Disc" { 2 } else { 1 };
        for disc in 1..=count {
            let path = format!("Inbox/A/{disc}.wav");
            Song {
                release: Some(media::FIRST),
                disc: Some(disc),
                ..Song::album("Box", "Song")
            }
            .write(&library, &path)?;
            selected.push(path);
        }
        let foreign_path = format!("Albums/Box/{sibling}/other.wav");
        let foreign = Song {
            release: Some(media::SECOND),
            disc: (sibling == "Volume 2").then_some(2),
            ..Song::album("Box", "Foreign")
        }
        .write(&library, &foreign_path)?;
        let old = root.join("Albums/Box/book.pdf");
        fs::write(&old, b"foreign")?;
        let identity = fs::metadata(&old)?.ino();
        fs::write(
            root.join("Inbox/A/book.pdf"),
            b"larger book from a different release",
        )?;
        app.scan("").await?;
        let mut request = archive();
        let mut ids = Vec::new();
        for path in selected {
            ids.push(app.file(&path).await?.id);
        }
        request["selection"] = json!({"mode":"files","ids":ids});
        if sibling == "Volume 2" {
            request["archive_music"]["albums"]["disc_mode"] = json!("custom");
            request["archive_music"]["albums"]["disc_template"] = json!("Volume {disc}");
        }
        let job = run(&app, request).await?;
        assert_eq!(fs::read(&old)?, b"foreign");
        assert_eq!(fs::metadata(&old)?.ino(), identity);
        foreign.check(&library, &foreign_path)?;
        assert_eq!(job.updated, i64::from(count), "{job:?}");
        for item in app.items(&job, &[]).await? {
            assert!(
                !item.result.actual_path.starts_with("Albums/Box/"),
                "{item:?}"
            );
        }
        assert_eq!(
            fs::read(root.join("Albums/Box - Band/book.pdf"))?,
            b"larger book from a different release"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_out_of_edition_disc_appearing_during_the_attachment_wait_protects_both_books()
-> Result<()> {
    for sibling in ["Unknown Disc", "Volume 2", "Extras/Volume 2"] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        let incoming = Song {
            release: Some(media::FIRST),
            disc: Some(1),
            total: Some(2),
            ..Song::album("Box", "First")
        };
        incoming.write(&library, "Inbox/A/one.wav")?;
        let folder = root.join("Albums/Box");
        fs::create_dir_all(&folder)?;
        let new = root.join("Inbox/A/book.pdf");
        let old = folder.join("book.pdf");
        fs::write(&new, b"the much larger incoming book")?;
        fs::write(&old, b"foreign")?;
        let original = fs::metadata(&old)?.ino();
        let lock = fs::File::open(&new)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        app.scan("").await?;
        let mut request = archive();
        request["selection"] =
            json!({"mode":"files","ids":[app.file("Inbox/A/one.wav").await?.id]});
        if sibling != "Unknown Disc" {
            request["archive_music"]["albums"]["disc_mode"] = json!("custom");
            request["archive_music"]["albums"]["disc_template"] =
                json!(sibling.replace('2', "{disc}"));
        }
        let job = app.submit(request).await?;
        wait_for_lock(&app, &job).await?;
        Song {
            release: Some(media::SECOND),
            disc: Some(2),
            ..Song::album("Box", "Other")
        }
        .write(&library, &format!("Albums/Box/{sibling}/other.wav"))?;
        flock(&lock, FlockOperation::Unlock)?;
        let done = app.finished(&job, JobStatus::Completed).await?;
        assert!(details(&app, &done).await?.partial_album, "{sibling}");
        assert_eq!(fs::metadata(&old)?.ino(), original);
        assert_eq!(fs::read(&old)?, b"foreign");
        assert_eq!(fs::read(&new)?, b"the much larger incoming book");
    }
    Ok(())
}

#[test]
fn unified_album_rule_resumes_a_legacy_group_after_history_pruning_only_within_scope() -> Result<()>
{
    let library = library()?;
    let root = &library.root;
    Song {
        release: Some(media::FIRST),
        disc: Some(1),
        ..Song::album("Box", "One")
    }
    .write(&library, "Inbox/Set/a.wav")?;
    let book = root.join("Inbox/Set/book.pdf");
    fs::write(&book, b"bookmark")?;
    let lock = fs::File::open(&book)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    session(async {
        let app = library.start().await?;
        let job = app
            .submit(json!({
                "kind":"group_albums","directory":"Inbox",
                "group_albums":{"destination":"Albums","release_mode":"copy"}
            }))
            .await?;
        wait_for_lock(&app, &job).await?;
        cancel(&app, &job).await?;
        let mut database = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DELETE FROM jobs WHERE id = $1")
            .bind(&job.id)
            .execute(&mut database)
            .await?;
        Ok(())
    })?;
    flock(&lock, FlockOperation::Unlock)?;
    session(async {
        let app = library.start().await?;
        let mut request = archive();
        request["archive_music"] = json!({"albums":{
            "destination":"Albums","release_mode":"copy",
            "directory_template":"{album} - {album_artist}", "lookup_release_date":false
        }});
        let mut other = request.clone();
        other["archive_music"]["albums"]["destination"] = json!("Singles");
        assert_eq!(run(&app, other).await?.updated, 0);
        let mut other = request.clone();
        other["directory"] = json!("Singles");
        assert_eq!(run(&app, other).await?.updated, 0);
        assert_eq!(fs::read(&book)?, b"bookmark");
        let restored = run(&app, request.clone()).await?;
        assert_eq!(restored.updated, 1);
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", restored.id)).await?;
        assert_eq!(stats["processed_files"], 0);
        assert_eq!(stats["processed_albums"], 1);
        let output = root.join("Albums/Box - Band/book.pdf");
        assert_eq!(fs::metadata(&output)?.ino(), lock.metadata()?.ino());
        assert_eq!(fs::read(output)?, b"bookmark");
        assert!(!book.exists());
        assert_eq!(run(&app, request).await?.updated, 0);
        let mut database = SqliteConnection::connect(&library.database).await?;
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM album_work WHERE kind IN ('group_inputs','group_albums')",
        )
        .fetch_one(&mut database)
        .await?;
        assert_eq!(pending, 0);
        Ok(())
    })
}

#[test]
fn mixed_sheet_retries_without_source_audio_or_job_history() -> Result<()> {
    for cancelled in [false, true] {
        let library = library()?;
        let root = &library.root;
        Song::album("First", "One").write(&library, "Inbox/one.wav")?;
        Song::album("Second", "Two").write(&library, "Inbox/two.wav")?;
        let directory = root.join("Inbox");
        let sheet = directory.join("all.cue");
        let original = b"FILE one.wav WAVE\nFILE two.wav WAVE\n";
        fs::write(&sheet, original)?;
        let lock = fs::File::open(&sheet)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        session(async {
            let app = library.start().await?;
            let job = app.submit(archive()).await?;
            wait_for_lock(&app, &job).await?;
            if cancelled {
                cancel(&app, &job).await?;
                flock(&lock, FlockOperation::Unlock)?;
            } else {
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o555))?;
                flock(&lock, FlockOperation::Unlock)?;
                let done = app.finished(&job, JobStatus::Completed).await;
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
                let report = details(&app, &done?).await?;
                assert!(
                    report.partial_album
                        && report
                            .attachments
                            .iter()
                            .any(|item| item.action == AttachmentAction::Failed),
                    "{report:?}"
                );
            }
            assert_eq!(fs::read(&sheet)?, original);
            let mut database = SqliteConnection::connect(&library.database).await?;
            sqlx::query("DELETE FROM jobs WHERE id = $1")
                .bind(&job.id)
                .execute(&mut database)
                .await?;
            let pending: i64 =
                sqlx::query_scalar("SELECT count(*) FROM album_work WHERE kind='music_cue'")
                    .fetch_one(&mut database)
                    .await?;
            assert_eq!(pending, 1);
            Ok(())
        })?;
        session(async {
            let app = library.start().await?;
            let mut other = archive();
            other["archive_music"]["albums"]["destination"] = json!("Singles");
            let ignored = run(&app, other).await?;
            assert_eq!(ignored.updated, 0);
            assert_eq!(fs::read(&sheet)?, original);
            let done = run(&app, archive()).await?;
            assert_eq!(done.updated, 1, "{done:?}");
            assert_eq!(
                fs::read(&sheet)?,
                b"FILE ../Albums/First/One.wav WAVE\nFILE ../Albums/Second/Two.wav WAVE\n"
            );
            let again = run(&app, archive()).await?;
            assert_eq!(again.updated, 0);
            Ok(())
        })?;
    }
    Ok(())
}

async fn run(app: &Console, request: Value) -> Result<Job> {
    let job = app.submit(request).await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(job.failed, 0, "{job:?}");
    Ok(job)
}

async fn details(app: &Console, job: &Job) -> Result<JobFileDetails> {
    let rows = app.items(job, &[]).await?;
    let row = rows.first().context("missing item")?;
    app.get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
        .await
}

#[tokio::test]
async fn selected_member_copies_common_files_and_keeps_a_shared_sheet_with_the_peer() -> Result<()>
{
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = Song::album("Record", "One").write(&library, "Inbox/a.wav")?;
    let peer = Song::album("Record", "Two").write(&library, "Inbox/b.wav")?;
    fs::create_dir(root.join("Inbox/Scans"))?;
    fs::write(root.join("Inbox/cover.jpg"), b"shared cover")?;
    fs::write(root.join("Inbox/Scans/book.pdf"), b"book")?;
    fs::write(root.join("Inbox/a.zh.srt"), b"only one")?;
    fs::write(root.join("Inbox/b.en.lrc"), b"only two")?;
    fs::write(
        root.join("Inbox/list.cue"),
        b"FILE a.wav WAVE\r\nFILE b.wav WAVE\r\n",
    )?;
    app.scan("Inbox").await?;
    let mut request = archive();
    request["selection"] = json!({"mode":"files", "ids":[app.file("Inbox/a.wav").await?.id]});
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 1, "{job:?}");
    peer.check(&library, "Inbox/b.wav")?;
    selected.check(&library, "Albums/Record/One.wav")?;
    for name in ["cover.jpg", "Scans/book.pdf"] {
        let original = root.join("Inbox").join(name);
        let copy = root.join("Albums/Record").join(name);
        assert_eq!(fs::read(&original)?, fs::read(&copy)?);
        assert_ne!(fs::metadata(original)?.ino(), fs::metadata(copy)?.ino());
    }
    assert_eq!(
        fs::read(root.join("Albums/Record/One.zh.srt"))?,
        b"only one"
    );
    assert_eq!(fs::read(root.join("Inbox/b.en.lrc"))?, b"only two");
    assert_eq!(
        fs::read(root.join("Inbox/list.cue"))?,
        b"FILE ../Albums/Record/One.wav WAVE\r\nFILE b.wav WAVE\r\n"
    );
    assert!(!root.join("Albums/Record/list.cue").exists());
    let report = details(&app, &job).await?;
    assert!(!report.partial_album, "{report:?}");
    assert!(
        report
            .attachments
            .iter()
            .any(|item| item.source == "Inbox/cover.jpg"
                && item.target == "Albums/Record/cover.jpg"
                && item.action == AttachmentAction::Updated)
    );
    Ok(())
}

#[tokio::test]
async fn full_album_uses_actual_disc_directories_and_only_cleans_verified_empties() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    for (disc, title) in [(1, "First"), (2, "Last")] {
        Song {
            disc: Some(disc),
            total: Some(2),
            ..Song::album("Box", title)
        }
        .write(&library, &format!("Inbox/Set/CD{disc}/input.wav"))?;
    }
    let cover = root.join("Inbox/Set/cover.jpg");
    fs::write(&cover, b"box art")?;
    let inode = fs::metadata(&cover)?.ino();
    fs::write(root.join("Inbox/Set/CD1/disc.pdf"), b"disc booklet")?;
    fs::write(
        root.join("Inbox/Set/CD1/disc.cue"),
        b"FILE input.wav WAVE\n",
    )?;
    fs::write(
        root.join("Inbox/Set/all.cue"),
        b"FILE CD1/input.wav WAVE\nFILE CD2/input.wav WAVE\n",
    )?;
    fs::write(root.join("Inbox/Set/CD2/private.bin"), b"untouched")?;
    let mut request = archive();
    request["archive_music"]["albums"]["disc_mode"] = json!("custom");
    request["archive_music"]["albums"]["disc_template"] = json!("Part {disc}");
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 2, "{job:?}");
    let folder = root.join("Albums/Box");
    assert_eq!(fs::metadata(folder.join("cover.jpg"))?.ino(), inode);
    assert_eq!(fs::read(folder.join("Part 1/disc.pdf"))?, b"disc booklet");
    assert_eq!(
        fs::read(folder.join("Part 1/disc.cue"))?,
        b"FILE First.wav WAVE\n"
    );
    assert_eq!(
        fs::read(folder.join("all.cue"))?,
        b"FILE \"Part 1/First.wav\" WAVE\nFILE \"Part 2/Last.wav\" WAVE\n"
    );
    assert!(!root.join("Inbox/Set/CD1").exists());
    assert_eq!(
        fs::read(root.join("Inbox/Set/CD2/private.bin"))?,
        b"untouched"
    );
    assert!(!cover.exists());
    let mut flatten = archive();
    flatten["directory"] = json!("Albums");
    flatten["archive_music"]["albums"]["destination"] = json!("Singles");
    flatten["archive_music"]["albums"]["disc_mode"] = json!("flat");
    let retry = run(&app, flatten).await?;
    assert_eq!(retry.updated, 2, "{retry:?}");
    let flat = root.join("Singles/Box");
    assert_eq!(fs::metadata(flat.join("cover.jpg"))?.ino(), inode);
    assert_eq!(fs::read(flat.join("disc.pdf"))?, b"disc booklet");
    assert_eq!(fs::read(flat.join("disc.cue"))?, b"FILE First.wav WAVE\n");
    assert_eq!(
        fs::read(flat.join("all.cue"))?,
        b"FILE \"First.wav\" WAVE\nFILE \"Last.wav\" WAVE\n"
    );
    Ok(())
}

#[tokio::test]
async fn mixed_album_and_loose_tracks_rewrite_confirmed_references_but_leave_public_art()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::album("Record", "One").write(&library, "Inbox/a.wav")?;
    Song::loose("Loose").write(&library, "Inbox/b.wav")?;
    fs::write(root.join("Inbox/cover.jpg"), b"unattributed")?;
    fs::write(
        root.join("Inbox/all.cue"),
        b"FILE a.wav WAVE\nFILE b.wav WAVE\n",
    )?;
    fs::write(root.join("Inbox/solo.cue"), b"FILE b.wav WAVE\n")?;
    let job = run(&app, archive()).await?;
    assert_eq!(job.updated, 2, "{job:?}");
    assert_eq!(fs::read(root.join("Inbox/cover.jpg"))?, b"unattributed");
    assert!(!root.join("Albums/Record/cover.jpg").exists());
    assert!(!root.join("Singles/cover.jpg").exists());
    assert_eq!(
        fs::read(root.join("Inbox/all.cue"))?,
        b"FILE ../Albums/Record/One.wav WAVE\nFILE ../Singles/Loose.wav WAVE\n"
    );
    assert_eq!(
        fs::read(root.join("Singles/solo.cue"))?,
        b"FILE Loose.wav WAVE\n"
    );
    Ok(())
}

#[tokio::test]
async fn keep_directory_updates_only_authorized_paths_and_honors_disabled_cue() -> Result<()> {
    for update in [true, false] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        Song::album("Record", "One").write(&library, "a.wav")?;
        Song::loose("Two").write(&library, "b.wav")?;
        let sheet = root.join("all.cue");
        let original = b"FILE a.wav WAVE\nFILE b.wav WAVE\n";
        fs::write(&sheet, original)?;
        let unsafe_text = b"FILE a.wav WAVE\nFILE ../outside.wav WAVE\n";
        fs::write(root.join("external.cue"), unsafe_text)?;
        fs::write(root.join("cover.jpg"), b"home")?;
        let inode = fs::metadata(root.join("cover.jpg"))?.ino();
        let job = run(
            &app,
            json!({
                "kind":"archive_music", "directory":"",
                "archive_music":{"albums":{"filename_template":"{title}"},
                    "tracks":{"filename_template":"{title}"}, "update_cue":update}
            }),
        )
        .await?;
        assert_eq!(job.updated, 2, "{job:?}");
        assert!(root.join("One.wav").is_file() && root.join("Two.wav").is_file());
        if update {
            assert_eq!(fs::read(&sheet)?, b"FILE One.wav WAVE\nFILE Two.wav WAVE\n");
        } else {
            assert_eq!(fs::read(&sheet)?, original);
        }
        assert_eq!(fs::read(root.join("external.cue"))?, unsafe_text);
        assert_eq!(fs::metadata(root.join("cover.jpg"))?.ino(), inode);
    }
    Ok(())
}

#[tokio::test]
async fn loose_disabled_cue_moves_raw_without_replacing_a_collision_at_music_root() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::loose("One").write(&library, "Inbox/a.wav")?;
    let bytes = b"FILE a.wav WAVE\r\nREM \xFF\r\n";
    fs::write(root.join("Inbox/all.cue"), bytes)?;
    fs::write(root.join("all.cue"), b"already here")?;
    let job = run(&app, json!({
        "kind":"archive_music","directory":"Inbox",
        "archive_music":{"tracks":{"destination":"","directory_template":"","filename_template":"{title}"},
            "update_cue":false}
    })).await?;
    assert_eq!(job.updated, 1);
    assert!(root.join("One.wav").is_file());
    assert_eq!(fs::read(root.join("all.cue"))?, b"already here");
    assert_eq!(fs::read(root.join("all (2).cue"))?, bytes);
    assert!(!root.join("Inbox/all.cue").exists());
    Ok(())
}

#[tokio::test]
async fn full_album_retry_after_history_pruning_refuses_a_replaced_companion() -> Result<()> {
    for replace in [false, true] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        Song::album("Record", "One").write(&library, "Inbox/Set/a.wav")?;
        let book = root.join("Inbox/Set/book.pdf");
        fs::write(&book, b"original")?;
        let lock = fs::File::open(&book)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let first = app.submit(archive()).await?;
        until("attachment busy after moving the track", || async {
            let stats: Value = app.get(&format!("/api/jobs/{}/stats", first.id)).await?;
            Ok((stats["file_waiting"]["paths"] == json!(["Inbox/Set/book.pdf"])).then_some(()))
        })
        .await?;
        let _: Job = app
            .post(
                &format!("/api/jobs/{}/cancel", first.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        app.finished(&first, JobStatus::Cancelled).await?;
        flock(&lock, FlockOperation::Unlock)?;
        let mut database = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DELETE FROM jobs WHERE id = $1")
            .bind(&first.id)
            .execute(&mut database)
            .await?;
        if replace {
            fs::rename(&book, root.join("original.saved"))?;
            fs::write(&book, b"foreign")?;
        }
        let retry = app.submit(archive()).await?;
        let retry = app.finished(&retry, JobStatus::Completed).await?;
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", retry.id)).await?;
        assert_eq!(stats["processed_files"], 0, "{stats:?}");
        assert_eq!(stats["processed_albums"], 1, "{stats:?}");
        let target = root.join("Albums/Record/book.pdf");
        assert!(root.join("Albums/Record/One.wav").is_file());
        if replace {
            assert_eq!(retry.failed, 1, "{retry:?}");
            assert_eq!(fs::read(book)?, b"foreign");
            assert!(!target.exists());
        } else {
            assert_eq!(retry.updated, 1, "{retry:?}");
            assert_eq!(fs::read(target)?, b"original");
            assert!(!root.join("Inbox/Set").exists());
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_album_keeps_public_files_until_the_remaining_member_moves() -> Result<()> {
    let library = library()?;
    let root = &library.root;
    let app = library.start().await?;
    let first_song = Song {
        disc: Some(1),
        total: Some(2),
        ..Song::album("Record", "First")
    }
    .write(&library, "Inbox/a.wav")?;
    let second_song = Song {
        disc: Some(2),
        total: Some(2),
        ..Song::album("Record", "Second")
    }
    .write(&library, "Inbox/b.wav")?;
    let cover = root.join("Inbox/cover.jpg");
    let sheet = root.join("Inbox/list.cue");
    let original = b"FILE a.wav WAVE\nFILE b.wav WAVE\n";
    fs::write(&cover, b"art")?;
    fs::write(&sheet, original)?;
    fs::create_dir_all(root.join("Albums/Record/CD2"))?;
    let lock = fs::File::open(root.join("Albums/Record/CD2"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let first = app.submit(archive()).await?;
    until("first member moved while second is busy", || async {
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", first.id)).await?;
        Ok((stats["file_waiting"]["count"] == 1
            && root.join("Albums/Record/CD1/First.wav").is_file()
            && root.join("Inbox/b.wav").is_file())
        .then_some(()))
    })
    .await?;
    let _: Job = app
        .post(
            &format!("/api/jobs/{}/cancel", first.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(&first, JobStatus::Cancelled).await?;
    assert_eq!(fs::read(&cover)?, b"art");
    assert_eq!(fs::read(&sheet)?, original);
    assert!(!root.join("Albums/Record/cover.jpg").exists());
    flock(&lock, FlockOperation::Unlock)?;
    let next = run(&app, archive()).await?;
    assert_eq!(next.updated, 1, "{next:?}");
    first_song.check(&library, "Albums/Record/CD1/First.wav")?;
    second_song.check(&library, "Albums/Record/CD2/Second.wav")?;
    assert_eq!(fs::read(root.join("Albums/Record/cover.jpg"))?, b"art");
    assert_eq!(
        fs::read(root.join("Albums/Record/list.cue"))?,
        b"FILE CD1/First.wav WAVE\nFILE CD2/Second.wav WAVE\n"
    );
    assert!(!cover.exists() && !sheet.exists());
    Ok(())
}

#[tokio::test]
async fn external_sheet_replacement_during_a_companion_wait_is_preserved() -> Result<()> {
    let library = library()?;
    let root = &library.root;
    let app = library.start().await?;
    Song::album("Record", "First").write(&library, "Inbox/a.wav")?;
    let sheet = root.join("Inbox/list.cue");
    fs::write(&sheet, b"FILE a.wav WAVE\n")?;
    let book = root.join("Inbox/book.pdf");
    fs::write(&book, b"pending")?;
    let lock = fs::File::open(&book)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app.submit(archive()).await?;
    until("public attachment wait", || async {
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
        Ok((stats["file_waiting"]["paths"] == json!(["Inbox/book.pdf"])).then_some(()))
    })
    .await?;
    fs::rename(&sheet, root.join("prior.cue"))?;
    let external = b"FILE a.wav WAVE\nREM private edit\n";
    fs::write(&sheet, external)?;
    flock(&lock, FlockOperation::Unlock)?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(fs::read(&sheet)?, external);
    assert!(!root.join("Albums/Record/list.cue").exists());
    let report = details(&app, &job).await?;
    assert!(
        report
            .attachments
            .iter()
            .any(|item| item.source == "Inbox/list.cue"
                && item.action == AttachmentAction::Retained
                && item.message.is_some()),
        "{report:?}"
    );
    Ok(())
}

#[tokio::test]
async fn partial_copy_compares_only_the_independent_copy_and_the_verified_occupant() -> Result<()> {
    for policy in ["best", "keep_all"] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        Song::album("Record", "First").write(&library, "Inbox/a.wav")?;
        Song::album("Record", "Second").write(&library, "Inbox/b.wav")?;
        let source = root.join("Inbox/book.pdf");
        let target = root.join("Albums/Record");
        fs::create_dir_all(&target)?;
        fs::write(&source, b"longer shared booklet")?;
        let inode = fs::metadata(&source)?.ino();
        fs::write(target.join("book.pdf"), b"short")?;
        app.scan("Inbox").await?;
        let mut request = archive();
        request["archive_music"]["albums"]["attachment_policy"] = json!(policy);
        request["selection"] = json!({"mode":"files","ids":[app.file("Inbox/a.wav").await?.id]});
        let job = run(&app, request).await?;
        assert_eq!(job.updated, 1);
        assert_eq!(fs::metadata(&source)?.ino(), inode);
        assert_eq!(fs::read(&source)?, b"longer shared booklet");
        if policy == "best" {
            assert_eq!(fs::read(target.join("book.pdf"))?, b"longer shared booklet");
            assert_eq!(fs::read_dir(&target)?.count(), 2);
        } else {
            assert_eq!(fs::read(target.join("book.pdf"))?, b"short");
            assert_eq!(
                fs::read(target.join("book (2).pdf"))?,
                b"longer shared booklet"
            );
            assert_eq!(fs::read_dir(&target)?.count(), 3);
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_album_at_the_music_root_can_move_its_sheet_and_art_to_a_subdirectory() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::album("Record", "First").write(&library, "a.wav")?;
    fs::write(root.join("list.cue"), b"FILE a.wav WAVE\n")?;
    fs::write(root.join("cover.jpg"), b"root cover")?;
    let mut request = archive();
    request["directory"] = json!("");
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 1, "{job:?}");
    assert_eq!(
        fs::read(root.join("Albums/Record/list.cue"))?,
        b"FILE First.wav WAVE\n"
    );
    assert_eq!(
        fs::read(root.join("Albums/Record/cover.jpg"))?,
        b"root cover"
    );
    assert!(!root.join("list.cue").exists() && !root.join("cover.jpg").exists());
    Ok(())
}

#[tokio::test]
async fn in_place_rename_keeps_the_single_disc_sheet_at_its_parent() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::album("Record", "One").write(&library, "Inbox/CD1/input.wav")?;
    let sheet = root.join("Inbox/disc.cue");
    fs::write(&sheet, b"FILE CD1/input.wav WAVE\n")?;
    let job = run(
        &app,
        json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"albums":{"destination":null,"filename_template":"{title}"}}
        }),
    )
    .await?;
    assert_eq!(job.updated, 1, "{job:?}");
    assert_eq!(fs::read(sheet)?, b"FILE CD1/One.wav WAVE\n");
    assert!(!root.join("Inbox/CD1/disc.cue").exists());
    Ok(())
}

#[tokio::test]
async fn all_tracks_rule_carries_only_an_unambiguous_albums_art() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::album("Record", "One").write(&library, "Inbox/Set/a.wav")?;
    Song::album("Record", "Two").write(&library, "Inbox/Set/b.wav")?;
    Song::loose("Loose").write(&library, "Inbox/Other/c.wav")?;
    fs::write(root.join("Inbox/Set/cover.jpg"), b"album")?;
    fs::write(root.join("Inbox/Other/cover.jpg"), b"loose")?;
    let job = run(&app, json!({
        "kind":"archive_music", "directory":"Inbox",
        "archive_music":{"tracks":{"destination":"Singles","include_album_tracks":true, "directory_template":"{artist}"}}
    })).await?;
    assert_eq!(job.updated, 3, "{job:?}");
    assert_eq!(fs::read(root.join("Singles/Singer/cover.jpg"))?, b"album");
    assert!(!root.join("Inbox/Set/cover.jpg").exists());
    assert_eq!(fs::read(root.join("Inbox/Other/cover.jpg"))?, b"loose");
    Ok(())
}
