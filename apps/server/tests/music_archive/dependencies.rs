use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::{FileExt, MetadataExt},
};

use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use musicdrawer::domain::jobs::{ItemStatus, Job, JobStatus};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};

use super::{
    archive,
    fixture::{Console, Library, until},
    library,
    media::Song,
    moved,
};

fn rename() -> Value {
    archive("Inbox", json!({"tracks":{"filename_template":"{title}"}}))
}

fn organize() -> Value {
    archive(
        "Inbox",
        json!({
            "albums":{"destination":"Inbox", "directory_template":"{album}", "lookup_release_date":false}
        }),
    )
}

#[tokio::test]
async fn filename_chain_vacates_each_target_and_only_the_real_cycle_stays_put() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let mut tracks = Vec::new();
    for (source, title) in [("A", "B"), ("B", "C"), ("C", "D"), ("X", "Y"), ("Y", "X")] {
        let path = format!("Inbox/{source}.wav");
        let original = Song::loose(title).write(&library, &path)?;
        tracks.push((path, title, original));
    }
    let job = app.run(rename()).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (3, 2, 0),
        "{rows:?}"
    );
    for (source, title, original) in tracks {
        if matches!(title, "X" | "Y") {
            let row = super::result(&rows, &source)?;
            assert_eq!(row.result.status, ItemStatus::Skipped);
            assert_eq!(row.result.reason.as_deref(), Some("album_dependency_cycle"));
            assert_eq!(row.result.actual_path, source);
            original.check(&library, &source)?;
        } else {
            let target = format!("Inbox/{title}.wav");
            assert_eq!(moved(&rows, &source)?, target);
            original.check(&library, &target)?;
        }
    }
    assert!(!library.root.join("Inbox/A.wav").exists());
    assert_eq!(fs::read_dir(library.root.join("Inbox"))?.count(), 5);
    Ok(())
}

#[tokio::test]
async fn album_directory_dependencies_resolve_before_suffixes_and_isolate_a_closed_cycle()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let mut albums = Vec::new();
    for (source, album) in [("A", "B"), ("B", "C"), ("C", "D"), ("X", "Y"), ("Y", "X")] {
        let path = format!("Inbox/{source}/{source}.wav");
        let original = Song::album(album, "Intro").write(&library, &path)?;
        albums.push((path, source, album, original));
    }
    let job = app.run(organize()).await?;
    let rows = app.rows(&job).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (3, 2, 0),
        "{rows:?}"
    );
    let cycle = app.by_reason(&job, "album_dependency_cycle").await?;
    assert_eq!(cycle.len(), 2);
    for (path, source, album, original) in albums {
        if matches!(source, "X" | "Y") {
            let row = super::result(&cycle, &path)?;
            assert_eq!(row.result.status, ItemStatus::Skipped);
            assert_eq!(row.result.actual_path, path);
            original.check(&library, &path)?;
        } else {
            let target = format!("Inbox/{album}/{source}.wav");
            assert_eq!(moved(&rows, &path)?, target);
            original.check(&library, &target)?;
        }
    }
    Ok(())
}

async fn wait_for_lock(app: &Console, job: &Job) -> Result<()> {
    until("a durable external file wait", || async {
        let stats = app.stats(job).await?;
        if stats.file_waiting.count > 0 {
            return Ok(Some(()));
        }
        let current = app.job(&job.id).await?;
        ensure!(
            !current.run_status.state.is_terminal(),
            "ended before wait: {current:?}"
        );
        Ok(None)
    })
    .await
}

fn lock(library: &Library, path: &str) -> Result<File> {
    let writer = File::options()
        .read(true)
        .write(true)
        .open(library.root.join(path))?;
    flock(&writer, FlockOperation::NonBlockingLockExclusive)?;
    Ok(writer)
}

#[tokio::test]
async fn changed_title_breaks_a_blocked_cycle_and_a_late_arrival_is_outside_the_frozen_input()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let left = Song::loose("Second").write(&library, "Inbox/Origin.wav")?;
    Song::loose("Origin").write(&library, "Inbox/Second.wav")?;
    let writer = lock(&library, "Inbox/Second.wav")?;
    let inode = writer.metadata()?.ino();
    let job = app.submit(rename()).await?;
    wait_for_lock(&app, &job).await?;
    let late = Song::loose("Late").write(&library, "Inbox/new.wav")?;
    let mut edited = fs::read(library.root.join("Inbox/Second.wav"))?;
    let offset = edited
        .windows(6)
        .position(|part| part == b"Origin")
        .context("native title")?;
    let modified = writer.metadata()?.modified()?;
    writer.write_all_at(b"Finish", offset as u64)?;
    writer.set_times(FileTimes::new().set_modified(modified))?;
    edited[offset..offset + 6].copy_from_slice(b"Finish");
    flock(writer, FlockOperation::Unlock)?;
    let done = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&done).await?;
    assert_eq!((done.updated, rows.len()), (2, 2), "{rows:?}");
    assert_eq!(moved(&rows, "Inbox/Origin.wav")?, "Inbox/Second.wav");
    assert_eq!(moved(&rows, "Inbox/Second.wav")?, "Inbox/Finish.wav");
    left.check(&library, "Inbox/Second.wav")?;
    let finished = library.root.join("Inbox/Finish.wav");
    assert_eq!(finished.metadata()?.ino(), inode);
    assert!(fs::read(finished)? == edited);
    assert!(!library.root.join("Inbox/Second (2).wav").exists());
    late.check(&library, "Inbox/new.wav")?;
    assert!(!library.root.join("Inbox/Late.wav").exists());
    Ok(())
}

#[tokio::test]
async fn locked_album_is_a_live_directory_dependency_while_unrelated_music_can_move() -> Result<()>
{
    let library = library()?;
    let app = library.start().await?;
    let upstream = Song::album("B", "First").write(&library, "Inbox/A/first.wav")?;
    let downstream = Song::album("C", "Second").write(&library, "Inbox/B/second.wav")?;
    let other = Song::album("Ready", "Other").write(&library, "Inbox/Independent/free.wav")?;
    let writer = lock(&library, "Inbox/B/second.wav")?;
    let job = app.submit(organize()).await?;
    wait_for_lock(&app, &job).await?;
    until("unrelated album to finish while B is locked", || async {
        let rows = app.rows(&job).await?;
        Ok(rows
            .iter()
            .any(|row| row.result.actual_path == "Inbox/Ready/free.wav")
            .then_some(()))
    })
    .await?;
    other.check(&library, "Inbox/Ready/free.wav")?;
    downstream.check(&library, "Inbox/B/second.wav")?;
    flock(writer, FlockOperation::Unlock)?;
    let done = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&done).await?;
    assert_eq!(
        (done.updated, done.skipped, done.failed),
        (3, 0, 0),
        "{rows:?}"
    );
    assert_eq!(moved(&rows, "Inbox/A/first.wav")?, "Inbox/B/first.wav");
    assert_eq!(moved(&rows, "Inbox/B/second.wav")?, "Inbox/C/second.wav");
    upstream.check(&library, "Inbox/B/first.wav")?;
    downstream.check(&library, "Inbox/C/second.wav")?;
    Ok(())
}

#[tokio::test]
async fn cancellation_leaves_the_locked_album_untouched_and_resume_only_moves_frozen_members()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let original = Song::album("Record", "Song").write(&library, "Inbox/Raw/a.wav")?;
    let writer = lock(&library, "Inbox/Raw/a.wav")?;
    let job = app.submit(organize()).await?;
    wait_for_lock(&app, &job).await?;
    app.cancel(&job).await?;
    let cancelled = app.finished(&job, JobStatus::Cancelled).await?;
    assert!(cancelled.can_resume, "{cancelled:?}");
    assert_eq!(cancelled.updated, 0);
    original.check(&library, "Inbox/Raw/a.wav")?;
    assert!(!library.root.join("Inbox/Record/a.wav").exists());
    let late = Song::album("Record", "Extra").write(&library, "Inbox/Raw/new.wav")?;
    flock(writer, FlockOperation::Unlock)?;
    let resumed: Job = app
        .post(
            &format!("/api/jobs/{}/resume", job.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    assert_eq!(resumed.id, job.id);
    let done = app.finished(&resumed, JobStatus::Completed).await?;
    let rows = app.rows(&done).await?;
    assert_eq!((done.updated, rows.len()), (1, 1), "{rows:?}");
    assert_eq!(moved(&rows, "Inbox/Raw/a.wav")?, "Inbox/Record/a.wav");
    original.check(&library, "Inbox/Record/a.wav")?;
    late.check(&library, "Inbox/Raw/new.wav")?;
    assert!(!library.root.join("Inbox/Record/new.wav").exists());
    Ok(())
}

#[tokio::test]
async fn arriving_disc_with_translated_title_regroups_the_same_release_id() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let first = Song {
        disc: Some(1),
        release: Some(super::media::FIRST),
        ..Song::album("Original", "One")
    }
    .write(&library, "Inbox/CD1/one.wav")?;
    let request = archive("Inbox", json!({"albums": super::album_rule()}));
    app.run(request.clone()).await?;
    let second = Song {
        disc: Some(2),
        release: Some(super::media::FIRST),
        ..Song::album("Translated", "Two")
    }
    .write(&library, "Inbox/CD2/two.wav")?;
    let job = app.run(request).await?;
    let rows = app.rows(&job).await?;
    let one = moved(&rows, "Albums/Original/one.wav")?;
    let two = moved(&rows, "Inbox/CD2/two.wav")?;
    first.check(&library, one)?;
    second.check(&library, two)?;
    assert_eq!(
        one.strip_suffix("/CD1/one.wav").context("first disc")?,
        two.strip_suffix("/CD2/two.wav").context("second disc")?
    );
    Ok(())
}

#[tokio::test]
async fn resumed_first_disc_requires_the_same_edition_for_target_only_peers() -> Result<()> {
    for changed in [false, true] {
        let library = library()?;
        let app = library.start().await?;
        let path = "Albums/Record/one.wav";
        let first = Song {
            disc: Some(1),
            release: Some(super::media::FIRST),
            ..Song::album("Record", "One")
        }
        .write(&library, path)?;
        let second = Song {
            disc: Some(2),
            release: Some(super::media::FIRST),
            ..Song::album("Record", "Two")
        }
        .write(&library, "Inbox/two.wav")?;
        fs::create_dir(library.root.join("Albums/Record/CD1"))?;
        let gate = File::open(library.root.join("Albums/Record/CD1"))?;
        flock(&gate, FlockOperation::NonBlockingLockExclusive)?;
        let job = app
            .submit(archive("Inbox", json!({"albums":super::album_rule()})))
            .await?;
        wait_for_lock(&app, &job).await?;
        until("the second disc to commit", || async {
            Ok((app.job(&job.id).await?.updated == 1).then_some(()))
        })
        .await?;
        app.cancel(&job).await?;
        app.finished(&job, JobStatus::Cancelled).await?;
        flock(gate, FlockOperation::Unlock)?;
        let mut bytes = fs::read(library.root.join(path))?;
        if changed {
            let file = File::options().write(true).open(library.root.join(path))?;
            let index = bytes
                .windows(36)
                .position(|data| data == super::media::FIRST.as_bytes())
                .context("native MBID")?;
            let modified = file.metadata()?.modified()?;
            file.write_all_at(super::media::SECOND.as_bytes(), index as u64)?;
            file.set_times(FileTimes::new().set_modified(modified))?;
            bytes[index..index + 36].copy_from_slice(super::media::SECOND.as_bytes());
        }
        let _: Job = app
            .post(
                &format!("/api/jobs/{}/resume", job.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let done = app.finished(&job, JobStatus::Completed).await?;
        second.check(&library, "Albums/Record/CD2/two.wav")?;
        if changed {
            assert_eq!(app.by_reason(&done, "archive_peer_changed").await?.len(), 1);
            assert!(fs::read(library.root.join(path))? == bytes);
        } else {
            first.check(&library, "Albums/Record/CD1/one.wav")?;
            assert_eq!(done.updated, 2);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_weak_source_cannot_enroll_two_incompatible_destination_editions() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let source = Song::album("Box", "Input").write(&library, "Inbox/a.wav")?;
    let mut outputs = Vec::new();
    for (folder, id) in [
        ("Standard", super::media::FIRST),
        ("Deluxe", super::media::SECOND),
    ] {
        let path = format!("Albums/{folder}/b.wav");
        let file = Song {
            release: Some(id),
            ..Song::album("Box", folder)
        }
        .write(&library, &path)?;
        outputs.push((path, file));
    }
    let mut rule = super::album_rule();
    rule["filename_template"] = json!("{title}");
    let job = app.run(archive("Inbox", json!({"albums":rule}))).await?;
    assert_eq!(job.updated, 0);
    source.check(&library, "Inbox/a.wav")?;
    for (path, file) in outputs {
        file.check(&library, &path)?;
    }
    Ok(())
}

#[tokio::test]
async fn a_stationary_album_peer_releases_its_name_for_a_numbered_collision() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let existing = Song::album("Box", "First").write(&library, "Albums/Box/song.wav")?;
    let incoming = Song::album("Box", "Second").write(&library, "Inbox/song.wav")?;
    let job = app
        .run(archive("Inbox", json!({"albums":super::album_rule()})))
        .await?;
    assert_eq!((job.updated, job.unchanged, job.skipped), (1, 1, 0));
    existing.check(&library, "Albums/Box/song.wav")?;
    incoming.check(&library, "Albums/Box/song (2).wav")?;
    Ok(())
}

#[tokio::test]
async fn a_numbered_collision_waits_for_an_earlier_occupant_to_vacate() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let arriving = Song::loose("Song").write(&library, "Inbox/A.wav")?;
    let occupant = Song::loose("Song").write(&library, "Inbox/Song.wav")?;
    let departing = Song::loose("Elsewhere").write(&library, "Inbox/Song (2).wav")?;
    let gate = lock(&library, "Inbox/Song (2).wav")?;
    let job = app.submit(rename()).await?;
    wait_for_lock(&app, &job).await?;
    flock(gate, FlockOperation::Unlock)?;
    let done = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!((done.updated, done.unchanged), (2, 1));
    arriving.check(&library, "Inbox/Song (2).wav")?;
    occupant.check(&library, "Inbox/Song.wav")?;
    departing.check(&library, "Inbox/Elsewhere.wav")?;
    Ok(())
}

#[tokio::test]
async fn a_busy_sibling_disc_can_change_the_layout_without_blocking_other_releases() -> Result<()> {
    for disc in ["Inbox/Set2/b.wav", "Albums/Box/b.wav"] {
        let library = library()?;
        let app = library.start().await?;
        let first = Song {
            disc: Some(1),
            ..Song::album("Box", "First")
        }
        .write(&library, "Inbox/Set1/a.wav")?;
        let second = Song {
            disc: Some(2),
            ..Song::album("Box", "Second")
        }
        .write(&library, disc)?;
        let ready = Song::album("Other", "Other").write(&library, "Inbox/Unrelated/c.wav")?;
        let gate = lock(&library, disc)?;
        let job = app
            .submit(archive("Inbox", json!({"albums":super::album_rule()})))
            .await?;
        wait_for_lock(&app, &job).await?;
        until(
            "unrelated release to finish while disc 2 is locked",
            || async { Ok((app.job(&job.id).await?.updated >= 1).then_some(())) },
        )
        .await?;
        ready.check(&library, "Albums/Other/c.wav")?;
        first.check(&library, "Inbox/Set1/a.wav")?;
        flock(gate, FlockOperation::Unlock)?;
        let done = app.finished(&job, JobStatus::Completed).await?;
        assert_eq!(done.updated, 3);
        first.check(&library, "Albums/Box/CD1/a.wav")?;
        second.check(&library, "Albums/Box/CD2/b.wav")?;
    }
    Ok(())
}

#[tokio::test]
async fn a_weak_target_track_does_not_leave_its_conflicting_release() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let other = Song {
        release: Some(super::media::SECOND),
        ..Song::album("Box", "Other")
    }
    .write(&library, "Albums/Box/b.wav")?;
    let weak = Song {
        disc: Some(2),
        ..Song::album("Box", "Extra")
    }
    .write(&library, "Albums/Box/c.wav")?;
    let incoming = Song {
        disc: Some(1),
        release: Some(super::media::FIRST),
        ..Song::album("Box", "New")
    }
    .write(&library, "Inbox/a.wav")?;
    let job = app
        .run(archive("Inbox", json!({"albums": super::album_rule()})))
        .await?;
    other.check(&library, "Albums/Box/b.wav")?;
    weak.check(&library, "Albums/Box/c.wav")?;
    assert_eq!(job.updated, 1);
    let rows = app.rows(&job).await?;
    let path = moved(&rows, "Inbox/a.wav")?;
    assert!(!path.contains("/CD1/"), "Rejected peer influenced {path}");
    incoming.check(&library, path)?;
    Ok(())
}

#[tokio::test]
async fn a_busy_incoming_disc_keeps_possible_peers_but_a_loose_song_cannot_stall_the_album()
-> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let first = Song {
        disc: Some(1),
        ..Song::album("Box", "First")
    }
    .write(&library, "Albums/Box/a.wav")?;
    let second = Song {
        disc: Some(2),
        ..Song::album("Box", "Second")
    }
    .write(&library, "Inbox/Set/b.wav")?;
    let loose = Song::loose("Single").write(&library, "Inbox/Set/c.wav")?;
    let album_lock = lock(&library, "Inbox/Set/b.wav")?;
    let loose_lock = lock(&library, "Inbox/Set/c.wav")?;
    let job = app
        .submit(archive(
            "Inbox",
            json!({"albums":super::album_rule(),"tracks":{"destination":"Singles"}}),
        ))
        .await?;
    until("both busy inputs", || async {
        Ok((app.stats(&job).await?.file_waiting.count == 2).then_some(()))
    })
    .await?;
    flock(album_lock, FlockOperation::Unlock)?;
    until(
        "both discs to finish while a loose song is being written",
        || async { Ok((app.job(&job.id).await?.updated == 2).then_some(())) },
    )
    .await?;
    first.check(&library, "Albums/Box/CD1/a.wav")?;
    second.check(&library, "Albums/Box/CD2/b.wav")?;
    flock(loose_lock, FlockOperation::Unlock)?;
    assert_eq!(app.finished(&job, JobStatus::Completed).await?.updated, 3);
    loose.check(&library, "Singles/Singer/c.wav")?;
    Ok(())
}

#[tokio::test]
async fn a_late_conflicting_sibling_withdraws_the_peers_cached_disc_layout() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let first = Song {
        disc: Some(1),
        release: Some(super::media::FIRST),
        ..Song::album("Box", "New")
    }
    .write(&library, "Inbox/first.wav")?;
    let weak = Song {
        disc: Some(2),
        ..Song::album("Box", "Bonus")
    }
    .write(&library, "Albums/Deluxe/bonus.wav")?;
    let mut gates = Vec::new();
    for disc in ["CD1", "CD2"] {
        let path = library.root.join("Albums/Box").join(disc);
        fs::create_dir_all(&path)?;
        let gate = File::open(path)?;
        flock(&gate, FlockOperation::NonBlockingLockExclusive)?;
        gates.push(gate);
    }
    let job = app
        .submit(archive("Inbox", json!({"albums":super::album_rule()})))
        .await?;
    until("both proposed disc directories to be occupied", || async {
        Ok((app.stats(&job).await?.file_waiting.count == 2).then_some(()))
    })
    .await?;
    let second = Song {
        disc: Some(2),
        release: Some(super::media::SECOND),
        ..Song::album("Box", "Other")
    }
    .write(&library, "Albums/Deluxe/other.wav")?;
    for gate in gates {
        flock(gate, FlockOperation::Unlock)?;
    }
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(app.by_reason(&job, "archive_peer_changed").await?.len(), 1);
    first.check(&library, "Albums/Box/first.wav")?;
    weak.check(&library, "Albums/Deluxe/bonus.wav")?;
    second.check(&library, "Albums/Deluxe/other.wav")?;
    Ok(())
}
