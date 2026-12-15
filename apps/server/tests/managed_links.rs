#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod fixture;

use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{Console, Library, until};
use musicdrawer::{
    domain::jobs::{Job, JobStatus},
    infrastructure::{
        filesystem::{identity, links},
        storage::Store,
    },
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;

const LYRICS: &[u8] = b"[00:01.00]Synthesized translation\n";
const SUBTITLE: &[u8] = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSynthetic subtitle\n";

fn link_request() -> Value {
    json!({
        "kind":"archive_music", "directory":"Inbox",
        "archive_music":{"tracks":{
            "destination":"Aliases","directory_template":"","output":"link"
        }}
    })
}

fn lyric_fixture(audio: &Path) -> Result<()> {
    fs::write(audio.with_extension("zh.lrc"), LYRICS)?;
    fs::write(audio.with_extension("en.vtt"), SUBTITLE)?;
    Ok(())
}

async fn assert_receipt(
    store: &Store,
    library: &Library,
    root: &str,
    alias: &str,
    target: &str,
) -> Result<()> {
    let row = store
        .managed_link(root, alias)
        .await?
        .with_context(|| format!("missing managed alias {alias}"))?;
    let receipt: links::Receipt = serde_json::from_str(&row.receipt)?;
    assert_eq!(row.target_path, target);
    assert!(links::verify(
        &library.root,
        &receipt,
        target,
        &identity(&library.root, target)?
    )?);
    Ok(())
}

async fn submit_links(app: &Console) -> Result<Job> {
    let job = app.submit(link_request()).await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(job.failed, 0, "{job:?}");
    Ok(job)
}

#[tokio::test]
async fn existing_links_follow_tag_exchange_rename_and_old_job_cleanup() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let store = Store::connect(&library.database).await?;
    let input = library.wav("Inbox/audio.wav", Some("Renamed"))?;
    lyric_fixture(&input)?;
    fs::create_dir(library.root.join("Aliases"))?;
    app.scan("Inbox").await?;
    let job = submit_links(&app).await?;
    let root = store.root_key(&job.id).await?.context("job music root")?;
    let audio = library.root.join("Aliases/audio.wav");
    let first_inode = fs::symlink_metadata(&audio)?.ino();
    for suffix in ["wav", "zh.lrc", "en.vtt"] {
        let alias = format!("Aliases/audio.{suffix}");
        let target = format!("Inbox/audio.{suffix}");
        assert_eq!(
            fs::read_link(library.root.join(&alias))?,
            Path::new(&format!("../{target}"))
        );
        assert_receipt(&store, &library, &root, &alias, &target).await?;
    }

    let mut db = SqliteConnection::connect(&library.database).await?;
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(&job.id)
        .execute(&mut db)
        .await?;
    db.close().await?;
    assert!(store.snapshot(&job.id).await?.is_none());

    let id = app.file("Inbox/audio.wav").await?.id;
    let reviewed: Value = app
        .get(&format!("/api/refinement/files?file_id={id}"))
        .await?;
    let old_audio = fs::metadata(&input)?.ino();
    let preview: Value = app
        .post(
            "/api/refinement/preview",
            json!({
                "kind":"single_file", "file_id":id, "revision":reviewed["revision"],
                "patch":{"set":{"album":"Edited"}}
            }),
            StatusCode::OK,
        )
        .await?;
    let tag: Job = app
        .post(
            "/api/refinement/jobs",
            json!({"confirmation_id":preview["confirmation_id"]}),
            StatusCode::ACCEPTED,
        )
        .await?;
    let tag = app.finished(&tag, JobStatus::Completed).await?;
    assert_eq!((tag.updated, tag.failed), (1, 0), "{tag:?}");
    assert_ne!(fs::metadata(&input)?.ino(), old_audio);
    assert_eq!(fs::symlink_metadata(&audio)?.ino(), first_inode);
    assert_receipt(
        &store,
        &library,
        &root,
        "Aliases/audio.wav",
        "Inbox/audio.wav",
    )
    .await?;

    let rename = app
        .submit(json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"tracks":{"include_album_tracks":true,"filename_template":"{title}"}}
        }))
        .await?;
    let rename = app.finished(&rename, JobStatus::Completed).await?;
    assert_eq!((rename.updated, rename.failed), (1, 0), "{rename:?}");
    assert_eq!(app.file("Inbox/Renamed.wav").await?.id, id);
    for suffix in ["wav", "zh.lrc", "en.vtt"] {
        let alias = format!("Aliases/audio.{suffix}");
        let target = format!("Inbox/Renamed.{suffix}");
        assert_eq!(
            fs::read_link(library.root.join(&alias))?,
            Path::new(&format!("../{target}"))
        );
        assert!(!library.root.join(format!("Inbox/audio.{suffix}")).exists());
        assert_receipt(&store, &library, &root, &alias, &target).await?;
    }
    assert_eq!(fs::read(library.root.join("Aliases/audio.zh.lrc"))?, LYRICS);
    assert_eq!(
        fs::read(library.root.join("Aliases/audio.en.vtt"))?,
        SUBTITLE
    );
    Ok(())
}

#[tokio::test]
async fn scan_revokes_stale_receipts_without_unlinking_or_adopting_aliases() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let store = Store::connect(&library.database).await?;
    for filename in ["missing", "new-target", "new-alias", "unchanged"] {
        library.wav(&format!("Inbox/{filename}.wav"), Some(filename))?;
    }
    fs::create_dir(library.root.join("Aliases"))?;
    app.scan("Inbox").await?;
    let job = submit_links(&app).await?;
    let root = store.root_key(&job.id).await?.context("job music root")?;
    fs::remove_file(library.root.join("Inbox/missing.wav"))?;
    let replacement = library.wav("replacement.wav", Some("Replacement"))?;
    fs::rename(replacement, library.root.join("Inbox/new-target.wav"))?;
    let changed_alias = library.root.join("Aliases/new-alias.wav");
    fs::remove_file(&changed_alias)?;
    symlink("../Inbox/unchanged.wav", &changed_alias)?;
    symlink(
        "../Inbox/unchanged.wav",
        library.root.join("Aliases/user.wav"),
    )?;
    let paths =
        ["missing", "new-target", "new-alias", "user"].map(|name| format!("Aliases/{name}.wav"));
    let entries: Vec<_> = paths
        .iter()
        .map(|path| {
            let path = library.root.join(path);
            Ok((fs::symlink_metadata(&path)?.ino(), fs::read_link(path)?))
        })
        .collect::<Result<_>>()?;

    app.scan("Inbox").await?;
    app.scan("Aliases").await?;
    for (path, (inode, target)) in paths.iter().zip(entries) {
        assert!(store.managed_link(&root, path).await?.is_none(), "{path}");
        let path = library.root.join(path);
        assert_eq!(fs::symlink_metadata(&path)?.ino(), inode);
        assert_eq!(fs::read_link(path)?, target);
    }
    assert_receipt(
        &store,
        &library,
        &root,
        "Aliases/unchanged.wav",
        "Inbox/unchanged.wav",
    )
    .await?;
    Ok(())
}

#[test]
fn terminal_repair_records_a_published_alias_without_creating_a_missing_lyric() -> Result<()> {
    let library = Library::new()?;
    let input = library.wav("Inbox/audio.wav", Some("Audio"))?;
    lyric_fixture(&input)?;
    fs::create_dir(library.root.join("Aliases"))?;
    let audio = library.root.join("Aliases/audio.wav");
    let lyric = library.root.join("Aliases/audio.zh.lrc");
    let (id, published_inode) =
        Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let app = library.start().await?;
                app.scan("Inbox").await?;
                let mut db = SqliteConnection::connect(&library.database).await?;
                sqlx::query(
                    "CREATE TRIGGER pause_alias_receipt BEFORE INSERT ON managed_links
             BEGIN SELECT RAISE(ABORT, 'fixture: delay alias receipt'); END",
                )
                .execute(&mut db)
                .await?;
                let job = app.submit(link_request()).await?;
                let inode = until(
                    "public audio symlink before its SQLite acknowledgement",
                    || async {
                        Ok(fs::symlink_metadata(&audio)
                            .ok()
                            .filter(|meta| meta.is_symlink())
                            .map(|meta| meta.ino()))
                    },
                )
                .await?;
                let _: Job = app
                    .post(
                        &format!("/api/jobs/{}/cancel", job.id),
                        Value::Null,
                        StatusCode::ACCEPTED,
                    )
                    .await?;
                app.finished(&job, JobStatus::Cancelled).await?;
                assert!(fs::symlink_metadata(&lyric).is_err());
                sqlx::query("DROP TRIGGER pause_alias_receipt")
                    .execute(&mut db)
                    .await?;
                db.close().await?;
                anyhow::Ok((job.id, inode))
            })?;

    Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let app = library.start().await?;
            let store = Store::connect(&library.database).await?;
            let root = store.root_key(&id).await?.context("cancelled job root")?;
            until("reconciled audio alias receipt", || async {
                store.managed_link(&root, "Aliases/audio.wav").await
            })
            .await?;
            let job = app.job(&id).await?;
            assert_eq!(job.status, JobStatus::Cancelled);
            assert_eq!(fs::symlink_metadata(&audio)?.ino(), published_inode);
            assert!(fs::symlink_metadata(&lyric).is_err());
            assert!(
                store
                    .managed_link(&root, "Aliases/audio.zh.lrc")
                    .await?
                    .is_none()
            );
            assert_receipt(
                &store,
                &library,
                &root,
                "Aliases/audio.wav",
                "Inbox/audio.wav",
            )
            .await?;
            let resumed: Job = app
                .post(
                    &format!("/api/jobs/{id}/resume"),
                    Value::Null,
                    StatusCode::ACCEPTED,
                )
                .await?;
            let resumed = app.finished(&resumed, JobStatus::Completed).await?;
            assert_eq!(resumed.failed, 0, "{resumed:?}");
            assert_eq!(fs::symlink_metadata(&audio)?.ino(), published_inode);
            assert_eq!(fs::read(&lyric)?, LYRICS);
            assert_receipt(
                &store,
                &library,
                &root,
                "Aliases/audio.zh.lrc",
                "Inbox/audio.zh.lrc",
            )
            .await?;
            Ok(())
        })
}

#[tokio::test]
async fn edited_source_reuses_the_numbered_link_and_new_requests_can_fill_vacant_names()
-> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let store = Store::connect(&library.database).await?;
    let audio = library.wav("Inbox/song.wav", Some("Song"))?;
    let lyrics = audio.with_extension("zh.lrc");
    fs::write(&lyrics, LYRICS)?;
    let folder = library.root.join("Aliases");
    fs::create_dir(&folder)?;
    fs::write(folder.join("song.wav"), b"unrelated")?;
    let mut rule = link_request();
    rule["archive_music"]["tracks"]["conflict"] = json!("keep_both");
    let job = app.submit(rule.clone()).await?;
    app.finished(&job, JobStatus::Completed).await?;
    let key = store.root_key(&job.id).await?.context("music root")?;
    let numbered = folder.join("song (2).wav");
    let first = fs::symlink_metadata(&numbered)?.ino();
    let mut bytes = fs::read(&audio)?;
    bytes[44] ^= 1;
    fs::write(&audio, bytes)?;
    fs::write(&lyrics, "[00:01.20]edited")?;
    fs::write(audio.with_extension("en.vtt"), SUBTITLE)?;
    let rerun = app.submit(rule.clone()).await?;
    let done = app.finished(&rerun, JobStatus::Completed).await?;
    assert_eq!(done.updated, 1);
    assert_eq!(fs::symlink_metadata(&numbered)?.ino(), first);
    assert!(!folder.join("song (3).wav").exists());
    for suffix in ["wav", "zh.lrc", "en.vtt"] {
        let alias = format!("Aliases/song (2).{suffix}");
        assert_receipt(
            &store,
            &library,
            &key,
            &alias,
            &format!("Inbox/song.{suffix}"),
        )
        .await?;
        fs::remove_file(library.root.join(alias))?;
    }
    let recreate = app.submit(rule).await?;
    let done = app.finished(&recreate, JobStatus::Completed).await?;
    assert_eq!((done.updated, done.failed), (1, 0));
    for suffix in ["wav", "zh.lrc", "en.vtt"] {
        assert_receipt(
            &store,
            &library,
            &key,
            &format!("Aliases/song (2).{suffix}"),
            &format!("Inbox/song.{suffix}"),
        )
        .await?;
    }
    assert_eq!(fs::read(folder.join("song.wav"))?, b"unrelated");
    Ok(())
}

#[tokio::test]
async fn subsequent_moves_repair_pending_aliases_after_in_place_edits() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let library = Library::new()?;
    let app = library.start().await?;
    let store = Store::connect(&library.database).await?;
    let input = library.wav("Inbox/audio.wav", Some("Song"))?;
    lyric_fixture(&input)?;
    for name in ["Aliases", "First", "Final"] {
        fs::create_dir(library.root.join(name))?;
    }
    let links = submit_links(&app).await?;
    let key = store.root_key(&links.id).await?.context("music root")?;
    let move_to = |source: &str, target: &str| {
        json!({
            "kind": "archive_music", "directory": source,
            "archive_music": {"tracks": {"directory_template":"", "destination": target}}
        })
    };
    let aliases = library.root.join("Aliases");
    let original = fs::metadata(&aliases)?.permissions();
    fs::set_permissions(&aliases, fs::Permissions::from_mode(0o555))?;
    let job = app.submit(move_to("Inbox", "First")).await?;
    let done = app.finished(&job, JobStatus::Completed).await;
    fs::set_permissions(&aliases, original)?;
    assert_eq!(done?.failed, 1);
    assert!(store.next_link_repair(&key, None).await?.is_some());
    let moved = library.root.join("First/audio.wav");
    let mut bytes = fs::read(&moved)?;
    bytes[44] ^= 1;
    fs::write(&moved, &bytes)?;
    fs::write(moved.with_extension("zh.lrc"), "[00:02.32]Updated lyric")?;
    let job = app.submit(move_to("First", "Final")).await?;
    let done = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(done.updated, 1, "{done:?}");
    assert!(store.next_link_repair(&key, None).await?.is_none());
    for suffix in ["wav", "zh.lrc", "en.vtt"] {
        assert_receipt(
            &store,
            &library,
            &key,
            &format!("Aliases/audio.{suffix}"),
            &format!("Final/audio.{suffix}"),
        )
        .await?;
    }
    assert_eq!(fs::read(aliases.join("audio.wav"))?, bytes);
    assert_eq!(
        fs::read_to_string(aliases.join("audio.zh.lrc"))?,
        "[00:02.32]Updated lyric"
    );
    Ok(())
}
