use std::fs;

use anyhow::{Context, Result};
use musicdrawer::domain::{
    diagnostics::JobFileDetails,
    jobs::{ItemStatus, JobStatus},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::json;

use super::{
    album_rule, archive, library,
    media::{FIRST, SECOND, Song},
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
    tokio::time::sleep(std::time::Duration::from_millis(650)).await;
    for path in candidates {
        assert!(library.root.join(path).is_file(), "{path}");
    }
    assert!(fs::read_dir(library.root.join("Singles"))?.next().is_none());
    flock(writer, FlockOperation::Unlock)?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.rows(&job).await?;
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
