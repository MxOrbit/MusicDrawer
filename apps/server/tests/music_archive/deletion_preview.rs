use std::{fs, os::unix::fs::symlink};

use anyhow::Result;
use musicdrawer::domain::jobs::RunState;
use musicdrawer::domain::{
    diagnostics::{ArchiveDeletionCounts, ArchiveDeletionPreview, JobFileDetails},
    jobs::{Job, JobStatus},
};
use serde_json::json;
use sqlx::SqlitePool;

use super::{
    archive,
    fixture::{Console, until},
    library,
    media::{FIRST, Song},
    result, selected,
};

const WINNER: &str = "Inbox/A/Song.wav";
const LOSER: &str = "Inbox/B/Song.wav";
const LYRIC: &str = "Inbox/B/Song.en.lrc";
const AUDIO_LINK: &str = "Aliases/Record/Song.wav";
const LYRIC_LINK: &str = "Aliases/Record/Song.en.lrc";

async fn preview(app: &Console, job: &Job, path: &str) -> Result<Option<ArchiveDeletionPreview>> {
    let rows = app.rows(job).await?;
    let Ok(row) = result(&rows, path) else {
        return Ok(None);
    };
    let details: JobFileDetails = app
        .get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
        .await?;
    Ok(details.archive_deletion_previews.into_iter().next())
}

#[tokio::test]
async fn archive_deletion_preview_precedes_unlink_and_replays_confirmed_counts() -> Result<()> {
    let lib = library()?;
    let root = &lib.root;
    fs::create_dir_all(root.join("Aliases"))?;
    fs::create_dir_all(root.join("Mirrors"))?;
    let song = Song {
        release: Some(FIRST),
        track: Some(1),
        disc: Some(1),
        ..Song::album("Record", "Song")
    };
    song.write(&lib, LOSER)?;
    song.write(&lib, WINNER)?;
    fs::write(root.join(LYRIC), b"[00:01.00]Lyric files\n")?;
    let app = lib.start().await?;
    app.scan("Inbox").await?;
    let loser = app.file(LOSER).await?;
    for destination in ["Aliases", "Mirrors"] {
        app.run(selected(
            std::slice::from_ref(&loser.id),
            json!({
                "albums": {
                    "destination": destination,
                    "directory_template": "{album}",
                    "output": "link",
                    "lookup_release_date": false,
                },
            }),
        ))
        .await?;
    }
    for path in [AUDIO_LINK, LYRIC_LINK] {
        assert!(fs::symlink_metadata(root.join(path))?.is_symlink());
    }
    let hand_changed = root.join("Mirrors/Record/Song.wav");
    fs::remove_file(&hand_changed)?;
    symlink("../../Inbox/A/Song.wav", &hand_changed)?;
    fs::remove_file(root.join("Mirrors/Record/Song.en.lrc"))?;
    let user_link = root.join("User.wav");
    symlink(LOSER, &user_link)?;

    let db = SqlitePool::connect(&lib.database).await?;
    sqlx::query(
        r#"CREATE TRIGGER hold_prepared_delete BEFORE UPDATE ON archive_disposition_work
           WHEN instr(NEW.payload, '"phase":"reserved"') > 0
           BEGIN SELECT RAISE(ABORT, 'fixture held before archive unlink'); END"#,
    )
    .execute(&db)
    .await?;
    let job = app
        .submit(archive(
            "Inbox",
            json!({
                "albums": {
                    "destination": "Albums",
                    "directory_template": "{album}",
                    "lookup_release_date": false,
                    "unit_selection": { "strategy": "best", "disposition": "delete" },
                },
            }),
        ))
        .await?;
    let planned = until("prepared archive deletion counts", || async {
        preview(&app, &job, WINNER).await
    })
    .await?;
    let live = until("the prepared archive waits for the locked file", || async {
        let live: Job = app.get(&format!("/api/jobs/{}", job.id)).await?;
        Ok((live.run_status.state == RunState::Waiting).then_some(live))
    })
    .await?;
    assert!(live.revision > job.revision);
    assert_eq!(planned.path, LOSER);
    assert_eq!(
        planned.prepared,
        ArchiveDeletionCounts {
            exclusive_lyrics: 1,
            managed_links: 2
        }
    );
    assert_eq!(
        planned.removed,
        ArchiveDeletionCounts {
            exclusive_lyrics: 0,
            managed_links: 0
        }
    );
    assert!(root.join(LOSER).is_file());
    assert!(root.join(LYRIC).is_file());

    // Make one verified link ineligible after preparation and lose the receipt
    // for the other one after the filesystem confirms its removal.
    fs::remove_file(root.join(LYRIC_LINK))?;
    let replacement_target = "../../Inbox/A/Song.wav";
    symlink(replacement_target, root.join(LYRIC_LINK))?;
    sqlx::query(
        r#"CREATE TRIGGER hold_alias_receipt BEFORE UPDATE ON archive_disposition_work
           WHEN instr(NEW.payload, '"checkpoint":"ConfirmedRemoved"') > 0
           BEGIN SELECT RAISE(ABORT, 'fixture lost alias receipt'); END"#,
    )
    .execute(&db)
    .await?;
    sqlx::query("DROP TRIGGER hold_prepared_delete")
        .execute(&db)
        .await?;
    until("alias unlink without its SQL receipt", || async {
        Ok((!root.join(LYRIC).exists() && !root.join(AUDIO_LINK).is_symlink()).then_some(()))
    })
    .await?;
    let interim = preview(&app, &job, WINNER).await?.unwrap();
    assert_eq!(interim.prepared, planned.prepared);
    assert_eq!(
        interim.removed,
        ArchiveDeletionCounts {
            exclusive_lyrics: 1,
            managed_links: 0
        }
    );

    sqlx::query("DROP TRIGGER hold_alias_receipt")
        .execute(&db)
        .await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    let winner = preview(&app, &job, WINNER).await?.unwrap();
    let loser = preview(&app, &job, LOSER).await?.unwrap();
    assert_eq!(winner, loser);
    assert_eq!(loser.prepared, planned.prepared);
    assert_eq!(
        loser.removed,
        ArchiveDeletionCounts {
            exclusive_lyrics: 1,
            managed_links: 1
        }
    );
    assert!(!root.join(LOSER).exists());
    assert_eq!(
        fs::read_link(root.join(LYRIC_LINK))?.to_str(),
        Some(replacement_target)
    );
    assert_eq!(
        fs::read_link(&hand_changed)?.to_str(),
        Some(replacement_target)
    );
    assert_eq!(fs::read_link(&user_link)?.to_str(), Some(LOSER));
    Ok(())
}
