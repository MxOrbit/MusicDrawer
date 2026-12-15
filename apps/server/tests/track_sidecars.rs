#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod fixture;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{Console, Library, until, write_wav};
use musicdrawer::domain::{
    diagnostics::{AttachmentAction, JobFileDetails},
    jobs::{Job, JobStatus},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};

fn rename() -> Value {
    json!({
        "kind": "archive_music", "directory": "Inbox",
        "archive_music": {"tracks":{"filename_template":"{title}", "include_album_tracks":true}}
    })
}

fn group() -> Value {
    json!({
        "kind": "group_albums", "directory": "Inbox",
        "group_albums": {"destination": "Albums"}
    })
}

async fn run(app: &Console, request: Value) -> Result<Job> {
    let job = app.submit(request).await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(job.failed, 0, "{job:?}");
    Ok(job)
}

async fn details(app: &Console, job: &Job) -> Result<JobFileDetails> {
    let rows = app.items(job, &[]).await?;
    let first = rows.first().context("missing moved item")?;
    app.get(&format!("/api/jobs/{}/items/{}/details", job.id, first.id))
        .await
}

#[tokio::test]
async fn selected_rename_preserves_the_verified_stationary_peer_in_a_shared_sheet() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    library.wav("Inbox/a.wav", Some("One"))?;
    let peer = library.wav("Inbox/b.wav", Some("Two"))?;
    let peer_bytes = fs::read(&peer)?;
    let sheet = library.root.join("Inbox/list.cue");
    fs::write(&sheet, b"FILE a.wav WAVE\r\nFILE b.wav WAVE\r\n")?;
    app.scan("Inbox").await?;
    let mut request = rename();
    request["selection"] = json!({"mode":"files","ids":[app.file("Inbox/a.wav").await?.id]});
    let job = run(&app, request).await?;
    assert_eq!((job.updated, job.unchanged, job.skipped), (1, 0, 0));
    assert_eq!(fs::read(peer)?, peer_bytes);
    assert_eq!(
        fs::read(sheet)?,
        b"FILE One.wav WAVE\r\nFILE b.wav WAVE\r\n"
    );
    Ok(())
}

#[tokio::test]
async fn rename_uses_all_final_names_and_preserves_unrelated_and_unsafe_sheets() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    library.wav("Inbox/a.wav", Some("A title"))?;
    library.wav("Inbox/b.wav", Some("B title"))?;
    let sheet = library.root.join("Inbox/collection.CUE");
    fs::write(
        &sheet,
        b"REM Test\r\nFILE a.wav WAVE\r\nFILE \"b.wav\" WAVE\r\n",
    )?;
    let outside = library.wav("other.wav", Some("Private"))?;
    let bytes = fs::read(&outside)?;
    let unsafe_cue = library.root.join("Inbox/unsafe.cue");
    let unsafe_text = b"FILE \"a.wav\" WAVE\nFILE \"../other.wav\" WAVE\n";
    fs::write(&unsafe_cue, unsafe_text)?;
    let job = run(&app, rename()).await?;
    assert_eq!(job.updated, 2);
    assert_eq!(
        fs::read(&sheet)?,
        b"REM Test\r\nFILE \"A title.wav\" WAVE\r\nFILE \"B title.wav\" WAVE\r\n"
    );
    assert_eq!(fs::read(unsafe_cue)?, unsafe_text);
    assert_eq!(fs::read(outside)?, bytes);
    let report = details(&app, &job).await?;
    assert!(report.attachments.iter().any(|entry| {
        entry.source == "Inbox/collection.CUE" && entry.action == AttachmentAction::Updated
    }));
    assert!(report.attachments.iter().any(|entry| {
        entry.source == "Inbox/unsafe.cue"
            && entry.action == AttachmentAction::Retained
            && entry.message.is_some()
    }));
    Ok(())
}

#[tokio::test]
async fn archive_tracks_moves_the_sheet_and_disabled_rename_keeps_exact_bytes() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    library.wav("Inbox/a.wav", Some("New Name"))?;
    fs::create_dir(library.root.join("Tracks"))?;
    let cue = library.root.join("Inbox/source.cue");
    let bytes = b"FILE \"a.wav\" WAVE\n";
    fs::write(&cue, bytes)?;
    let mut disabled = rename();
    disabled["archive_music"]["update_cue"] = json!(false);
    let renamed = run(&app, disabled).await?;
    assert_eq!(renamed.updated, 1);
    assert!(
        !renamed
            .archive_music
            .context("archive music options")?
            .update_cue
    );
    assert_eq!(fs::read(&cue)?, bytes);
    fs::write(&cue, b"FILE \"New Name.wav\" WAVE\n")?;
    fs::write(library.root.join("Inbox/notes.txt"), b"private")?;
    let archive = run(
        &app,
        json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"tracks":{"destination":"Tracks","directory_template":"{artist}"}}
        }),
    )
    .await?;
    assert_eq!(archive.updated, 1);
    assert!(
        library
            .root
            .join("Tracks/Track Artist/New Name.wav")
            .exists()
    );
    assert!(!cue.exists());
    assert_eq!(
        fs::read(library.root.join("Tracks/Track Artist/source.cue"))?,
        b"FILE \"New Name.wav\" WAVE\n"
    );
    assert_eq!(fs::read(library.root.join("Inbox/notes.txt"))?, b"private");
    Ok(())
}

#[tokio::test]
async fn disabled_archive_tracks_carries_both_raw_sheets_on_collision() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    library.wav("Inbox/input.wav", Some("New title"))?;
    fs::create_dir(root.join("Tracks"))?;
    let raw = b"FILE \"input.wav\" WAVE\r\nREM \xFF\r\n";
    fs::write(root.join("Inbox/list.cue"), raw)?;
    fs::write(root.join("Tracks/list.cue"), raw)?;
    let job = run(&app, json!({
        "kind":"archive_music", "directory":"Inbox",
        "archive_music":{
            "tracks":{"destination":"Tracks","directory_template":"","filename_template":"{title}"},
            "update_cue":false
        }
    })).await?;
    assert_eq!(job.updated, 1);
    assert!(root.join("Tracks/New title.wav").is_file());
    assert!(!root.join("Inbox/list.cue").exists());
    assert_eq!(fs::read(root.join("Tracks/list.cue"))?, raw);
    assert_eq!(fs::read(root.join("Tracks/list (2).cue"))?, raw);
    Ok(())
}

#[tokio::test]
async fn group_flattens_disc_sheets_and_removes_only_verified_empty_subfolders() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    write_wav(
        &root.join("Inbox/Nested/CD1/a.wav"),
        Some("One"),
        Some("Record"),
    )?;
    write_wav(
        &root.join("Inbox/Nested/CD2/b.wav"),
        Some("Two"),
        Some("Record"),
    )?;
    fs::write(
        root.join("Inbox/Nested/CD1/list.cue"),
        b"FILE \"a.wav\" WAVE\n",
    )?;
    fs::write(
        root.join("Inbox/Nested/all.cue"),
        b"FILE \"CD1/a.wav\" WAVE\nFILE \"CD2/b.wav\" WAVE\n",
    )?;
    fs::write(root.join("Inbox/Nested/CD2/unknown.bin"), b"unrecognized")?;
    let job = run(&app, group()).await?;
    assert_eq!(job.updated, 2);
    let album = root.join("Albums/Record - Album Artist");
    assert_eq!(
        fs::read(album.join("list.cue"))?,
        b"FILE \"One.wav\" WAVE\n"
    );
    assert_eq!(
        fs::read(album.join("all.cue"))?,
        b"FILE \"One.wav\" WAVE\nFILE \"Two.wav\" WAVE\n"
    );
    assert!(!root.join("Inbox/Nested/CD1").exists());
    assert_eq!(
        fs::read(root.join("Inbox/Nested/CD2/unknown.bin"))?,
        b"unrecognized"
    );
    Ok(())
}

#[tokio::test]
async fn group_waits_on_one_attachment_while_an_independent_folder_finishes() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    for album in ["A", "B"] {
        write_wav(
            &root.join(format!("Inbox/{album}/a.wav")),
            Some("One"),
            Some(album),
        )?;
        fs::write(root.join(format!("Inbox/{album}/notes.txt")), album)?;
    }
    let locked = fs::File::open(root.join("Inbox/A/notes.txt"))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let job = app.submit(group()).await?;
    until(
        "second folder attachment while first is waiting",
        || async {
            let stats: Value = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
            Ok((root.join("Albums/B - Album Artist/notes.txt").is_file()
                && stats["file_waiting"]["paths"] == json!(["Inbox/A/notes.txt"]))
            .then_some(()))
        },
    )
    .await?;
    assert!(root.join("Inbox/A/notes.txt").exists());
    flock(&locked, FlockOperation::Unlock)?;
    let done = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!((done.updated, done.failed), (2, 0));
    assert_eq!(
        fs::read(root.join("Albums/A - Album Artist/notes.txt"))?,
        b"A"
    );
    assert_eq!(fs::read_dir(root.join("Inbox"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn archive_tracks_keeps_a_shared_sheet_at_source_for_different_destinations() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Tracks"))?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("First"))?;
    write_wav(&root.join("Inbox/b.wav"), Some("Two"), Some("Second"))?;
    let sheet = root.join("Inbox/list.cue");
    fs::write(&sheet, b"FILE \"a.wav\" WAVE\nFILE \"b.wav\" WAVE\n")?;
    let job = run(
        &app,
        json!({
            "kind": "archive_music", "directory": "Inbox",
            "archive_music": {"tracks":{"destination":"Tracks", "directory_template":"{album}",
                "filename_template":"{title}", "include_album_tracks":true }}
        }),
    )
    .await?;
    assert_eq!(job.updated, 2);
    assert_eq!(
        fs::read(sheet)?,
        b"FILE \"../Tracks/First/One.wav\" WAVE\nFILE \"../Tracks/Second/Two.wav\" WAVE\n"
    );
    assert!(!root.join("Tracks/First/list.cue").exists());
    assert!(!root.join("Tracks/Second/list.cue").exists());
    Ok(())
}

#[tokio::test]
async fn group_recovery_refuses_a_replaced_sidecar_or_album_directory() -> Result<()> {
    for replaced_directory in [false, true] {
        let library = Library::new()?;
        let app = library.start().await?;
        let root = &library.root;
        let target = root.join("Albums/Record - Album Artist");
        let notes = root.join("Inbox/Sub/Scans/notes.txt");
        fs::create_dir_all(&target)?;
        fs::write(target.join("Scans"), b"occupied")?;
        write_wav(&root.join("Inbox/Sub/a.wav"), Some("One"), Some("Record"))?;
        fs::create_dir(root.join("Inbox/Sub/Scans"))?;
        fs::write(&notes, b"original")?;
        let job = run(&app, group()).await?;
        assert!(details(&app, &job).await?.partial_album);
        fs::remove_file(target.join("Scans"))?;
        if replaced_directory {
            let old = root.join("Old");
            fs::rename(&target, &old)?;
            fs::create_dir(&target)?;
            fs::rename(old.join("One.wav"), target.join("One.wav"))?;
        } else {
            fs::rename(&notes, root.join("retired.txt"))?;
            fs::write(&notes, b"external")?;
        }
        let retry = app.submit(group()).await?;
        let retry = app.finished(&retry, JobStatus::Completed).await?;
        assert_eq!((retry.updated, retry.failed), (0, 1));
        assert!(details(&app, &retry).await?.partial_album);
        assert_eq!(
            fs::read(&notes)?,
            if replaced_directory {
                b"original"
            } else {
                b"external"
            }
        );
        assert!(!target.join("Scans/notes.txt").exists());
    }
    Ok(())
}

#[tokio::test]
async fn group_uses_an_empty_snapshot_for_a_flat_job_directory_without_companions() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    for number in 0..24 {
        let name = format!("Track {number}");
        write_wav(
            &root.join(format!("{number}.wav")),
            Some(&name),
            Some("Record"),
        )?;
    }
    let mut request = group();
    request["directory"] = json!("");
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 24);
    let mut database = SqliteConnection::connect(&library.database).await?;
    let snapshot: String = sqlx::query_scalar(
        "SELECT snapshot FROM job_sidecars WHERE job_id = $1 AND directory = ''",
    )
    .bind(&job.id)
    .fetch_one(&mut database)
    .await?;
    let snapshot: Value = serde_json::from_str(&snapshot)?;
    assert_eq!(snapshot["audio"], json!([]));
    assert_eq!(snapshot["files"], json!([]));
    assert!(snapshot["cleanup"].is_null());
    assert_eq!(
        fs::read_dir(root.join("Albums/Record - Album Artist"))?.count(),
        24
    );
    Ok(())
}

#[tokio::test]
async fn group_does_not_merge_a_nested_attachment_back_into_its_own_source() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let album = root.join("Albums/Record - Album Artist");
    let source = album.join("Scans");
    write_wav(&source.join("a.wav"), Some("One"), Some("Record"))?;
    fs::create_dir(source.join("Scans"))?;
    fs::write(source.join("Scans/notes.txt"), b"nested")?;
    let mut request = group();
    request["directory"] = json!("");
    let job = run(&app, request.clone()).await?;
    assert_eq!(job.updated, 1);
    assert!(album.join("One.wav").is_file());
    assert_eq!(fs::read(source.join("Scans/notes.txt"))?, b"nested");
    assert!(!source.join("notes.txt").exists());
    let retry = run(&app, request).await?;
    assert_eq!((retry.updated, retry.unchanged), (0, 1));
    assert_eq!(fs::read(source.join("Scans/notes.txt"))?, b"nested");
    Ok(())
}

#[tokio::test]
async fn new_group_job_recovers_the_first_disc_after_early_cancellation() -> Result<()> {
    retry_after_early_cancel(OriginalOutput::Intact).await
}

#[tokio::test]
async fn new_group_job_refuses_to_adopt_a_replacement_after_early_cancellation() -> Result<()> {
    retry_after_early_cancel(OriginalOutput::AudioReplaced).await
}

#[tokio::test]
async fn new_group_job_refuses_a_replaced_directory_even_when_the_track_inode_matches() -> Result<()>
{
    retry_after_early_cancel(OriginalOutput::DirectoryReplaced).await
}

#[derive(Clone, Copy, PartialEq)]
enum OriginalOutput {
    Intact,
    AudioReplaced,
    DirectoryReplaced,
}

async fn retry_after_early_cancel(output: OriginalOutput) -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let album = root.join("Albums/Record - Album Artist");
    fs::create_dir(root.join("Albums"))?;
    write_wav(&root.join("Inbox/CD1/a.wav"), Some("One"), Some("Record"))?;
    write_wav(&root.join("Inbox/CD2/b.wav"), Some("Two"), Some("Record"))?;
    fs::write(
        root.join("Inbox/list.cue"),
        b"FILE CD1/a.wav WAVE\r\nFILE CD2/b.wav WAVE\r\n",
    )?;
    fs::write(root.join("Inbox/notes.txt"), b"original longer notes")?;
    let locked = fs::File::open(root.join("Inbox/CD2/b.wav"))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let first = app.submit(group()).await?;
    until("first track moved while the other is locked", || async {
        Ok((app.job(&first.id).await?.updated == 1).then_some(()))
    })
    .await?;
    let inode = fs::metadata(album.join("One.wav"))?.ino();
    let _: Job = app
        .post(
            &format!("/api/jobs/{}/cancel", first.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(&first, JobStatus::Cancelled).await?;
    let mut database = SqliteConnection::connect(&library.database).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM album_work WHERE kind='group_inputs'")
            .fetch_one(&mut database)
            .await?,
        1
    );
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(&first.id)
        .execute(&mut database)
        .await?;
    if output == OriginalOutput::DirectoryReplaced {
        let old = root.join("retired");
        fs::rename(&album, &old)?;
        fs::create_dir(&album)?;
        fs::rename(old.join("One.wav"), album.join("One.wav"))?;
    }
    let foreign = album.join("notes.txt");
    fs::write(&foreign, b"later")?;
    let foreign_inode = fs::metadata(&foreign)?.ino();
    fs::write(root.join("Inbox/new.txt"), b"later source")?;
    if output == OriginalOutput::AudioReplaced {
        fs::rename(album.join("One.wav"), root.join("retired.wav"))?;
        fs::copy(root.join("retired.wav"), album.join("One.wav"))?;
    }
    flock(&locked, FlockOperation::Unlock)?;
    let retry = run(&app, group()).await?;
    assert_eq!((retry.updated, retry.failed), (1, 0));
    assert_eq!(fs::metadata(&foreign)?.ino(), foreign_inode);
    assert_eq!(fs::read(foreign)?, b"later");
    if output != OriginalOutput::Intact {
        assert!(details(&app, &retry).await?.partial_album);
        assert_eq!(
            fs::metadata(album.join("One.wav"))?.ino() == inode,
            output == OriginalOutput::DirectoryReplaced
        );
        assert_eq!(
            fs::read(root.join("Inbox/notes.txt"))?,
            b"original longer notes"
        );
        assert!(!album.join("list.cue").exists());
        assert_eq!(
            fs::read(root.join("Inbox/list.cue"))?,
            b"FILE CD1/a.wav WAVE\r\nFILE CD2/b.wav WAVE\r\n"
        );
        let again = app.submit(group()).await?;
        let again = app.finished(&again, JobStatus::Completed).await?;
        assert_eq!((again.updated, again.failed), (0, 1));
        let report = details(&app, &again).await?;
        assert!(report.attachments.iter().any(|entry| {
            entry
                .message
                .as_deref()
                .is_some_and(|message| message.contains("Record - Album Artist"))
        }));
        assert_eq!(fs::metadata(album.join("notes.txt"))?.ino(), foreign_inode);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM album_work WHERE kind='group_inputs'"
            )
            .fetch_one(&mut database)
            .await?,
            1
        );
        return Ok(());
    }
    assert_eq!(fs::metadata(album.join("One.wav"))?.ino(), inode);
    assert_eq!(
        fs::read(album.join("notes (2).txt"))?,
        b"original longer notes"
    );
    assert_eq!(fs::read(root.join("Inbox/new.txt"))?, b"later source");
    assert_eq!(
        fs::read(album.join("list.cue"))?,
        b"FILE One.wav WAVE\r\nFILE Two.wav WAVE\r\n"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM album_work")
            .fetch_one(&mut database)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn group_cannot_discard_a_late_occupant_after_cancellation() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    let source = root.join("Inbox/notes.txt");
    let incoming = b"original note with a larger amount of contents";
    fs::write(&source, incoming)?;
    let blocker = root.join("Inbox/00-blocked.txt");
    fs::write(&blocker, b"locked")?;
    let locked = fs::File::open(&blocker)?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let first = app.submit(group()).await?;
    until("group attachment is waiting", || async {
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", first.id)).await?;
        Ok((stats["file_waiting"]["paths"] == json!(["Inbox/00-blocked.txt"])).then_some(()))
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
    flock(&locked, FlockOperation::Unlock)?;
    let album = root.join("Albums/Record - Album Artist");
    let foreign = album.join("notes.txt");
    fs::write(&foreign, b"late")?;
    let inode = fs::metadata(&foreign)?.ino();
    let retry = run(&app, group()).await?;
    assert_eq!(retry.updated, 1);
    assert_eq!(fs::metadata(&foreign)?.ino(), inode);
    assert_eq!(fs::read(&foreign)?, b"late");
    assert_eq!(fs::read(album.join("notes (2).txt"))?, incoming);
    Ok(())
}

#[tokio::test]
async fn group_never_adopts_an_unverified_attachment_occupant_after_the_parent_is_repaired()
-> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let album = root.join("Albums/Record - Album Artist");
    fs::create_dir_all(&album)?;
    fs::write(album.join("Scans"), b"blocking the target directory")?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    fs::create_dir(root.join("Inbox/Scans"))?;
    fs::write(root.join("Inbox/Scans/notes.txt"), b"original and larger")?;
    let first = run(&app, group()).await?;
    assert!(details(&app, &first).await?.partial_album);
    fs::remove_file(album.join("Scans"))?;
    fs::create_dir(album.join("Scans"))?;
    let foreign = album.join("Scans/notes.txt");
    fs::write(&foreign, b"late")?;
    let inode = fs::metadata(&foreign)?.ino();
    let retry = run(&app, group()).await?;
    assert_eq!(retry.updated, 1);
    assert_eq!(fs::metadata(&foreign)?.ino(), inode);
    assert_eq!(fs::read(foreign)?, b"late");
    assert_eq!(
        fs::read(album.join("Scans/notes (2).txt"))?,
        b"original and larger"
    );
    Ok(())
}

#[tokio::test]
async fn group_resumes_both_discs_before_publishing_the_original_shared_sheet() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let album = root.join("Albums/Record - Album Artist");
    fs::create_dir(root.join("Albums"))?;
    write_wav(&root.join("Inbox/CD1/a.wav"), Some("One"), Some("Record"))?;
    write_wav(&root.join("Inbox/CD2/b.wav"), Some("Two"), Some("Record"))?;
    let sheet = root.join("Inbox/list.cue");
    let original = b"FILE CD1/a.wav WAVE\nFILE CD2/b.wav WAVE\n";
    fs::write(&sheet, original)?;
    fs::write(root.join("Inbox/booklet.pdf"), b"booklet")?;
    let blocked = root.join("Inbox/CD2");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o555))?;
    let first = app.submit(group()).await?;
    let result = app.finished(&first, JobStatus::Completed).await;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))?;
    let first = result?;
    assert_eq!((first.updated, first.failed), (1, 1));
    let rows = app.items(&first, &[]).await?;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        let detail: JobFileDetails = app
            .get(&format!("/api/jobs/{}/items/{}/details", first.id, row.id))
            .await?;
        assert!(detail.partial_album, "{detail:?}");
        assert!(
            detail
                .attachments
                .iter()
                .all(|entry| entry.action == AttachmentAction::Retained)
        );
    }
    assert_eq!(fs::read(&sheet)?, original);
    assert_eq!(fs::read(root.join("Inbox/booklet.pdf"))?, b"booklet");
    assert!(!album.join("list.cue").exists());
    let inode = fs::metadata(album.join("One.wav"))?.ino();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o555))?;
    let repeated = app.submit(group()).await?;
    let result = app.finished(&repeated, JobStatus::Completed).await;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))?;
    let repeated = result?;
    assert_eq!((repeated.updated, repeated.failed), (0, 1));
    assert!(details(&app, &repeated).await?.partial_album);
    assert_eq!(fs::read(&sheet)?, original);
    fs::write(root.join("Inbox/late.txt"), b"late source")?;
    fs::write(album.join("booklet.pdf"), b"new")?;
    let retry = run(&app, group()).await?;
    assert_eq!(retry.updated, 1);
    assert_eq!(fs::metadata(album.join("One.wav"))?.ino(), inode);
    assert!(album.join("Two.wav").is_file());
    assert_eq!(
        fs::read(album.join("list.cue"))?,
        b"FILE One.wav WAVE\nFILE Two.wav WAVE\n"
    );
    assert_eq!(fs::read(album.join("booklet.pdf"))?, b"new");
    assert_eq!(fs::read(album.join("booklet (2).pdf"))?, b"booklet");
    assert_eq!(fs::read(root.join("Inbox/late.txt"))?, b"late source");
    assert!(!sheet.exists());
    assert!(!details(&app, &retry).await?.partial_album);
    Ok(())
}

#[tokio::test]
async fn group_leaves_unknown_subtrees_and_links_while_moving_recognized_attachments() -> Result<()>
{
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    fs::create_dir(root.join("Inbox/Unknown"))?;
    fs::write(root.join("Inbox/Unknown/private.bin"), b"untouched")?;
    symlink("Unknown", root.join("Inbox/Link"))?;
    fs::write(root.join("Inbox/booklet.pdf"), b"booklet")?;
    let result = run(&app, group()).await?;
    assert_eq!(result.updated, 1);
    assert_eq!(
        fs::read(root.join("Albums/Record - Album Artist/booklet.pdf"))?,
        b"booklet"
    );
    assert!(!root.join("Inbox/booklet.pdf").exists());
    assert_eq!(
        fs::read(root.join("Inbox/Unknown/private.bin"))?,
        b"untouched"
    );
    assert!(root.join("Inbox/Link").is_symlink());
    Ok(())
}

#[tokio::test]
async fn group_retry_uses_the_new_keep_all_policy_and_cue_setting() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let album = root.join("Albums/Record - Album Artist");
    fs::create_dir_all(&album)?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    let original = album.join("notes.txt");
    fs::write(&original, b"target")?;
    fs::write(root.join("Inbox/notes.txt"), b"longer incoming text")?;
    let sheet = b"FILE \"a.wav\" WAVE\r\n";
    fs::write(root.join("Inbox/tracks.cue"), sheet)?;
    let locked = fs::File::open(&original)?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let first = app.submit(group()).await?;
    until("ordinary attachment intent under best policy", || async {
        let stats: Value = app.get(&format!("/api/jobs/{}/stats", first.id)).await?;
        Ok((stats["file_waiting"]["paths"] == json!(["Inbox/notes.txt"])).then_some(()))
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
    assert_eq!(fs::read(root.join("Inbox/tracks.cue"))?, sheet);
    flock(&locked, FlockOperation::Unlock)?;
    let mut retry = group();
    retry["group_albums"]["attachment_policy"] = json!("keep_all");
    retry["group_albums"]["update_cue"] = json!(false);
    let recovered = run(&app, retry).await?;
    assert_eq!(recovered.updated, 1);
    assert_eq!(fs::read(original)?, b"target");
    assert_eq!(
        fs::read(album.join("notes (2).txt"))?,
        b"longer incoming text"
    );
    assert_eq!(fs::read(album.join("tracks.cue"))?, sheet);
    assert_eq!(fs::read_dir(root.join("Inbox"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn group_recovers_only_the_authorized_remainder_after_history_removal() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let target = root.join("Albums/Record - Album Artist");
    fs::create_dir_all(&target)?;
    fs::write(target.join("Scans"), b"occupied")?;
    write_wav(&root.join("Inbox/Sub/a.wav"), Some("One"), Some("Record"))?;
    fs::create_dir(root.join("Inbox/Sub/Scans"))?;
    fs::write(root.join("Inbox/Sub/Scans/notes.txt"), b"original")?;
    let job = run(&app, group()).await?;
    assert_eq!(job.updated, 1);
    let report = details(&app, &job).await?;
    assert!(report.partial_album, "{report:?}");
    assert!(
        report
            .attachments
            .iter()
            .any(|entry| entry.action == AttachmentAction::Failed)
    );
    let mut database = SqliteConnection::connect(&library.database).await?;
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(&job.id)
        .execute(&mut database)
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM album_work WHERE kind='group_albums'")
            .fetch_one(&mut database)
            .await?,
        1
    );
    fs::remove_file(target.join("Scans"))?;
    fs::create_dir(root.join("Elsewhere"))?;
    let mut unrelated = group();
    unrelated["directory"] = json!("Elsewhere");
    run(&app, unrelated).await?;
    assert!(!target.join("Scans/notes.txt").exists());
    let moved = run(&app, group()).await?;
    assert_eq!(moved.updated, 1);
    assert_eq!(fs::read(target.join("Scans/notes.txt"))?, b"original");
    assert!(!root.join("Inbox/Sub").exists());
    assert!(root.join("Inbox").exists());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM album_work WHERE kind='group_albums'")
            .fetch_one(&mut database)
            .await?,
        0
    );
    assert_eq!(fs::read_dir(target)?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn group_moves_shared_files_only_after_every_member_reaches_the_same_album() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let folder = root.join("Albums/Record - Album Artist");
    fs::create_dir_all(&folder)?;
    write_wav(&folder.join("One.wav"), Some("One"), Some("Record"))?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    write_wav(&root.join("Inbox/b.wav"), Some("Two"), Some("Record"))?;
    fs::write(
        root.join("Inbox/list.cue"),
        b"FILE a.wav WAVE\nFILE b.wav WAVE\n",
    )?;
    fs::write(root.join("Inbox/readme.txt"), b"new")?;
    fs::create_dir(root.join("Inbox/Scans"))?;
    fs::write(root.join("Inbox/Scans/insert.pdf"), b"scanned")?;
    fs::write(folder.join("readme.txt"), b"old")?;
    fs::write(folder.join("list.cue"), b"existing sheet")?;
    let mut request = group();
    request["group_albums"]["attachment_policy"] = json!("keep_all");
    let job = run(&app, request).await?;
    assert_eq!(job.updated, 2);
    assert_eq!(fs::read(folder.join("readme.txt"))?, b"old");
    assert_eq!(fs::read(folder.join("readme (2).txt"))?, b"new");
    assert_eq!(fs::read(folder.join("Scans/insert.pdf"))?, b"scanned");
    assert_eq!(fs::read(folder.join("list.cue"))?, b"existing sheet");
    assert_eq!(
        fs::read(folder.join("list (2).cue"))?,
        b"FILE \"One (2).wav\" WAVE\nFILE Two.wav WAVE\n"
    );
    assert!(!root.join("Inbox/list.cue").exists());
    Ok(())
}

#[tokio::test]
async fn mixed_or_unselected_music_keeps_ordinary_attachments_at_source() -> Result<()> {
    for partial in [true, false] {
        let library = Library::new()?;
        let app = library.start().await?;
        let root = &library.root;
        fs::create_dir(root.join("Albums"))?;
        write_wav(&root.join("Inbox/first.wav"), Some("One"), Some("Record"))?;
        let second_album = if partial { "Record" } else { "Other" };
        write_wav(
            &root.join("Inbox/second.wav"),
            Some("Two"),
            Some(second_album),
        )?;
        fs::write(root.join("Inbox/notes.txt"), b"shared")?;
        let mut request = group();
        if partial {
            app.scan("Inbox").await?;
            let id = app.file("Inbox/first.wav").await?.id;
            request["selection"] = json!({"mode":"files","ids":[id]});
        }
        let job = run(&app, request).await?;
        assert_eq!(job.updated, if partial { 1 } else { 2 });
        assert_eq!(fs::read(root.join("Inbox/notes.txt"))?, b"shared");
        assert!(!root.join("Albums/Record - Album Artist/notes.txt").exists());
        assert!(!root.join("Albums/Other - Album Artist/notes.txt").exists());
        assert_eq!(root.join("Inbox/second.wav").exists(), partial);
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_group_resumes_the_sheet_only_after_the_locked_track_moves() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    fs::create_dir(root.join("Albums"))?;
    write_wav(&root.join("Inbox/a.wav"), Some("One"), Some("Record"))?;
    write_wav(&root.join("Inbox/b.wav"), Some("Two"), Some("Record"))?;
    let lock = fs::File::open(root.join("Inbox/b.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let bytes = b"FILE a.wav WAVE\nFILE b.wav WAVE\n";
    fs::write(root.join("Inbox/list.cue"), bytes)?;
    fs::write(root.join("Inbox/info.txt"), b"notes")?;
    let job = app.submit(group()).await?;
    until("first file reported", || async {
        Ok((app.job(&job.id).await?.updated == 1).then_some(()))
    })
    .await?;
    let _: Job = app
        .post(
            &format!("/api/jobs/{}/cancel", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(&job, JobStatus::Cancelled).await?;
    assert_eq!(fs::read(root.join("Inbox/list.cue"))?, bytes);
    assert_eq!(fs::read(root.join("Inbox/info.txt"))?, b"notes");
    flock(&lock, FlockOperation::Unlock)?;
    let resumed: Job = app
        .post(
            &format!("/api/jobs/{}/resume", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let done = app.finished(&resumed, JobStatus::Completed).await?;
    assert_eq!((done.updated, done.failed), (2, 0));
    let folder = root.join("Albums/Record - Album Artist");
    assert_eq!(
        fs::read(folder.join("list.cue"))?,
        b"FILE One.wav WAVE\nFILE Two.wav WAVE\n"
    );
    assert_eq!(fs::read(folder.join("info.txt"))?, b"notes");
    assert_eq!(fs::read_dir(folder)?.count(), 4);
    Ok(())
}
