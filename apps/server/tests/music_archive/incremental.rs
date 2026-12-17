use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
};

use anyhow::{Context, Result};
use axum::{
    body::to_bytes,
    http::{Method, StatusCode},
};
use musicdrawer::{
    domain::{
        diagnostics::JobFileDetails,
        inventory::JobFile,
        jobs::{ItemStatus, Job, JobStatus},
        sources::Source,
    },
    infrastructure::{
        filesystem::{identity, links},
        storage::Store,
    },
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};

use super::{
    Console, album_rule, archive,
    fixture::until,
    library,
    media::{FIRST, Song},
    moved,
    occupants::{archive_plan, archive_step, run_archive_plan},
    result,
};

fn tracks(destination: &str, mode: &str, output: &str) -> Value {
    json!({
        "mode": mode,
        "tracks": {
            "destination": destination, "output": output, "conflict": "keep_both",
            "directory_template": "", "filename_template": "{title}"
        }
    })
}

fn inode(library: &super::Library, path: &str) -> Result<u64> {
    Ok(fs::metadata(library.root.join(path))?.ino())
}

pub(super) async fn automated_archive(
    app: &Console,
    mode: &str,
    rules: Value,
    ignore: &[&str],
) -> Result<Job> {
    let saved = save_archive_plan(app, mode, rules, ignore).await?;
    run_archive_plan(app, &saved, "library").await
}

async fn save_archive_plan(
    app: &Console,
    mode: &str,
    mut rules: Value,
    ignore: &[&str],
) -> Result<Source> {
    // Schedules specify the execution mode on the step.
    rules
        .as_object_mut()
        .context("Archive rule options")?
        .remove("mode");
    app.post(
        "/api/sources",
        json!({"directory":"Inbox", "grace_seconds":0, "ignore":ignore,
            "plans":[archive_plan("library", vec![archive_step("archive", mode, rules)])]
        }),
        StatusCode::CREATED,
    )
    .await
}

pub(super) async fn assert_ignored(
    app: &Console,
    job: &Job,
    row: &JobFile,
    retained: &str,
    excluded: &str,
) -> Result<()> {
    assert_eq!(row.result.status, ItemStatus::Skipped, "{row:?}");
    assert_eq!(
        row.result.reason.as_deref(),
        Some("automation_ignored"),
        "{row:?}"
    );
    assert_eq!(row.result.actual_path, retained);
    let details: JobFileDetails = app
        .get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
        .await?;
    assert!(
        details
            .file_errors
            .iter()
            .any(|error| error.message.contains(excluded)),
        "expected {excluded:?} in {details:?}"
    );
    Ok(())
}

#[tokio::test]
async fn automated_move_keeps_audio_and_lyrics_required_by_protected_links() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let mut originals = Vec::new();
    for (stem, title) in [("both", "Both"), ("lyric", "Only"), ("free", "Free")] {
        let source = format!("Inbox/{stem}.wav");
        let original = Song::loose(title).write(&lib, &source)?;
        fs::write(
            lib.root.join(format!("Inbox/{stem}.lrc")),
            b"[00:01]Synthetic lyric",
        )?;
        originals.push((source, original));
    }
    fs::create_dir(lib.root.join("Inbox/Protected"))?;
    let link = app
        .run(archive("Inbox", tracks("Inbox/Protected", "full", "link")))
        .await?;
    let store = Store::connect(&lib.database).await?;
    let key = store.root_key(&link.id).await?.context("archive root")?;
    let mut protected = Vec::new();
    for alias in ["Both.wav", "Both.lrc", "Only.lrc"] {
        let alias = format!("Inbox/Protected/{alias}");
        let row = store
            .managed_link(&key, &alias)
            .await?
            .context("managed dependency")?;
        let path = lib.root.join(&alias);
        protected.push((row, fs::symlink_metadata(&path)?.ino(), fs::read(&path)?));
    }
    lib.wav("outside.wav", Some("Outside"))?;
    let stale = lib.root.join("Inbox/Protected/Free.wav");
    fs::remove_file(&stale)?;
    symlink("../../outside.wav", &stale)?;

    let run = automated_archive(
        &app,
        "full",
        tracks("Singles", "full", "move"),
        &[
            "Protected/Both.*",
            "Protected/Only.lrc",
            "Protected/Free.wav",
        ],
    )
    .await?;
    let run = app.finished(&run, JobStatus::Completed).await?;
    let rows = app.rows(&run).await?;
    for (source, alias) in [
        ("Inbox/both.wav", "Inbox/Protected/Both.wav"),
        ("Inbox/lyric.wav", "Inbox/Protected/Only.lrc"),
    ] {
        assert_ignored(&app, &run, result(&rows, source)?, source, alias).await?;
    }
    originals[0].1.check(&lib, &originals[0].0)?;
    originals[1].1.check(&lib, &originals[1].0)?;
    assert_eq!(moved(&rows, "Inbox/free.wav")?, "Singles/Free.wav");
    assert_eq!(fs::read_link(stale)?.to_str(), Some("../../outside.wav"));
    for (row, inode, bytes) in &protected {
        let path = lib.root.join(&row.link_path);
        assert_eq!(fs::symlink_metadata(&path)?.ino(), *inode);
        assert_eq!(fs::read(&path)?, *bytes);
        assert_eq!(
            store.managed_link(&key, &row.link_path).await?.as_ref(),
            Some(row)
        );
    }

    let manual = app
        .run(archive("Inbox", tracks("Singles", "full", "move")))
        .await?;
    let rows = app.rows(&manual).await?;
    assert_eq!(moved(&rows, "Inbox/both.wav")?, "Singles/Both.wav");
    assert_eq!(moved(&rows, "Inbox/lyric.wav")?, "Singles/Only.wav");
    for (row, _, bytes) in protected {
        let alias = store
            .managed_link(&key, &row.link_path)
            .await?
            .context("retargeted alias")?;
        assert!(alias.target_path.starts_with("Singles/"));
        assert!(links::verify(
            &lib.root,
            &serde_json::from_str(&alias.receipt)?,
            &alias.target_path,
            &identity(&lib.root, &alias.target_path)?
        )?);
        assert_eq!(fs::read(lib.root.join(&row.link_path))?, bytes);
    }
    Ok(())
}

#[test]
fn resumed_automation_rechecks_protected_links_using_frozen_ignore_rules() -> Result<()> {
    let lib = library()?;
    let source = "Inbox/raw.wav";
    let alias = "Inbox/Protected/Song.wav";
    let lyric = "Inbox/Protected/Song.lrc";
    let original = Song::loose("Song").write(&lib, source)?;
    fs::write(lib.root.join("Inbox/raw.lrc"), b"[00:01]Synthetic lyric")?;
    fs::create_dir(lib.root.join("Inbox/Protected"))?;
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let cancelled = runtime()?.block_on(async {
        let app = lib.start().await?;
        app.run(archive("Inbox", tracks("Inbox/Protected", "full", "link")))
            .await?;
        let writer = fs::File::options()
            .read(true)
            .write(true)
            .open(lib.root.join(source))?;
        flock(&writer, FlockOperation::NonBlockingLockExclusive)?;
        let mut saved = save_archive_plan(
            &app,
            "full",
            tracks("Singles", "full", "move"),
            &["Protected/**"],
        )
        .await?;
        let run = run_archive_plan(&app, &saved, "library").await?;
        until("protected input waiting for its write lock", || async {
            Ok((app.stats(&run).await?.file_waiting.count > 0).then_some(()))
        })
        .await?;
        app.cancel(&run).await?;
        let cancelled = app.finished(&run, JobStatus::Cancelled).await?;
        assert!(cancelled.can_resume);
        assert_eq!(cancelled.updated, 0);
        saved.config.ignore.clear();
        let response = app
            .request(
                Method::PUT,
                &format!("/api/sources/{}", saved.id),
                json!({"revision":saved.revision,"config":saved.config}),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        anyhow::Ok(cancelled)
    })?;
    runtime()?.block_on(async {
        let app = lib.start().await?;
        let resumed: Job = app
            .post(
                &format!("/api/jobs/{}/resume", cancelled.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let done = app.finished(&resumed, JobStatus::Completed).await?;
        let rows = app.rows(&done).await?;
        assert_ignored(&app, &done, result(&rows, source)?, source, alias).await?;
        original.check(&lib, source)?;
        assert_eq!(
            fs::read(lib.root.join(alias))?,
            fs::read(lib.root.join(source))?
        );
        assert_eq!(fs::read(lib.root.join(lyric))?, b"[00:01]Synthetic lyric");
        assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 0);
        Ok(())
    })
}

#[tokio::test]
async fn ignored_cue_keeps_its_referenced_audio_and_allows_unrelated_moves() -> Result<()> {
    for (directory, reference) in [("Record", "raw.wav"), ("Record/CD1", "CD1/raw.wav")] {
        let lib = library()?;
        let app = lib.start().await?;
        let source = format!("Inbox/{directory}/raw.wav");
        let track = Song::album("Record", "Song").write(&lib, &source)?;
        let free = "Inbox/Other/other.wav";
        Song::album("Other", "Free").write(&lib, free)?;
        let sheet = "Inbox/Record/disc.cue";
        let contents =
            format!("FILE \"{reference}\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n");
        fs::write(lib.root.join(sheet), &contents)?;
        let rule = json!({"albums": {"destination":"Albums", "directory_template":"{album}",
            "filename_template":"{title}", "lookup_release_date":false}});
        let run = automated_archive(&app, "full", rule.clone(), &["disc.cue"]).await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        let rows = app.rows(&run).await?;
        assert_ignored(&app, &run, result(&rows, &source)?, &source, sheet).await?;
        track.check(&lib, &source)?;
        assert_eq!(fs::read_to_string(lib.root.join(sheet))?, contents);
        assert_eq!(moved(&rows, free)?, "Albums/Other/Free.wav");
        assert!(!lib.root.join("Albums/Record").exists());
        let manual = app.run(archive("Inbox", rule)).await?;
        let rows = app.rows(&manual).await?;
        let output = moved(&rows, &source)?;
        let moved_sheet = std::path::Path::new(output).with_file_name("disc.cue");
        let updated = fs::read_to_string(lib.root.join(moved_sheet))?;
        assert!(updated.contains("FILE \"Song.wav\" WAVE"), "{updated:?}");
    }
    Ok(())
}

#[tokio::test]
async fn ignored_cue_destination_keeps_the_source_track_readable() -> Result<()> {
    for (occupied, excluded) in [
        (false, "Record/disc.cue"),
        (true, "Record/disc.cue"),
        (true, "Record/disc (2).cue"),
    ] {
        let lib = library()?;
        let app = lib.start().await?;
        let source = "Inbox/Upload/raw.wav";
        let original = Song::album("Record", "Song").write(&lib, source)?;
        let sheet = "Inbox/Upload/disc.cue";
        let original_sheet = b"FILE \"raw.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        fs::write(lib.root.join(sheet), original_sheet)?;
        let occupant = lib.root.join("Albums/Record/disc.cue");
        if occupied {
            fs::create_dir_all(occupant.parent().context("CUE output parent")?)?;
            fs::write(&occupant, b"Existing CUE bytes")?;
        }

        let rule = json!({"albums":{"destination":"Albums","directory_template":"{album}",
            "filename_template":"{title}","lookup_release_date":false}});
        let run = automated_archive(&app, "full", rule.clone(), &[excluded]).await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        let rows = app.rows(&run).await?;
        assert_ignored(
            &app,
            &run,
            result(&rows, source)?,
            source,
            &format!("Albums/{excluded}"),
        )
        .await?;
        original.check(&lib, source)?;
        assert_eq!(fs::read(lib.root.join(sheet))?, original_sheet);
        assert!(!lib.root.join("Albums/Record/Song.wav").exists());
        if occupied {
            assert_eq!(fs::read(&occupant)?, b"Existing CUE bytes");
        } else {
            assert!(!occupant.exists());
        }

        let manual = app.run(archive("Inbox", rule)).await?;
        assert_eq!(
            moved(&app.rows(&manual).await?, source)?,
            "Albums/Record/Song.wav"
        );
        let output_sheet = if occupied {
            occupant.with_file_name("disc (2).cue")
        } else {
            occupant
        };
        assert!(fs::read_to_string(output_sheet)?.contains("FILE \"Song.wav\" WAVE"));
    }
    Ok(())
}

#[tokio::test]
async fn managed_links_follow_the_original_target_spelling_after_ignores_are_cleared() -> Result<()>
{
    for suffix in ["wav", "lrc"] {
        let lib = library()?;
        let app = lib.start().await?;
        let original = Song::loose("Song").write(&lib, "Inbox/Upload/raw.wav")?;
        fs::write(
            lib.root.join("Inbox/Upload/raw.lrc"),
            b"[00:01]Synthetic lyric",
        )?;
        fs::create_dir(lib.root.join("Inbox/Protected"))?;
        let linked = app
            .run(archive("Inbox", tracks("Inbox/Protected", "full", "link")))
            .await?;
        let store = Store::connect(&lib.database).await?;
        let key = store.root_key(&linked.id).await?.context("archive root")?;
        let mut aliases = Vec::new();
        for name in ["Song.wav", "Song.lrc"] {
            let path = format!("Inbox/Protected/{name}");
            let alias = lib.root.join(&path);
            let row = store
                .managed_link(&key, &path)
                .await?
                .context("registered link")?;
            aliases.push((
                row,
                fs::read_link(&alias)?,
                fs::read(&alias)?,
                fs::symlink_metadata(alias)?.ino(),
            ));
        }

        let source = "Inbox/UPLOAD/RAW.WAV";
        let insensitive = lib.root.join(source).exists();
        if insensitive {
            fs::rename(
                lib.root.join("Inbox/Upload"),
                lib.root.join("Inbox/Temporary"),
            )?;
            fs::rename(
                lib.root.join("Inbox/Temporary"),
                lib.root.join("Inbox/UPLOAD"),
            )?;
            for (lower, upper) in [("raw.wav", "RAW.WAV"), ("raw.lrc", "RAW.LRC")] {
                let dir = lib.root.join("Inbox/UPLOAD");
                fs::rename(dir.join(lower), dir.join("temp"))?;
                fs::rename(dir.join("temp"), dir.join(upper))?;
            }
        }
        let different = if insensitive {
            "Inbox/ＵＰＬＯＡＤ/RAW.WAV"
        } else {
            source
        };
        let distinct = if lib.root.join(different).exists() {
            None
        } else {
            let draft = Path::new(different).with_file_name("distinct.wav");
            let original =
                Song::loose("Distinct").write(&lib, draft.to_str().context("fixture path")?)?;
            fs::rename(lib.root.join(draft), lib.root.join(different))?;
            Some(original)
        };
        for (row, _, bytes, _) in &aliases {
            assert_eq!(fs::read(lib.root.join(&row.link_path))?, *bytes);
        }
        let mut saved = save_archive_plan(
            &app,
            "full",
            tracks("Singles", "full", "move"),
            &[&format!("Protected/Song.{suffix}")],
        )
        .await?;
        let run = run_archive_plan(&app, &saved, "library").await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        let rows = app.rows(&run).await?;
        let (source, audio_target) = if insensitive {
            (source, "Singles/Song.WAV")
        } else {
            ("Inbox/Upload/raw.wav", "Singles/Song.wav")
        };
        let alias = format!("Inbox/Protected/Song.{suffix}");
        assert_ignored(&app, &run, result(&rows, source)?, source, &alias).await?;
        original.check(&lib, source)?;
        assert!(!lib.root.join(audio_target).exists());
        if let Some(distinct) = distinct {
            assert_eq!(moved(&rows, different)?, "Singles/Distinct.WAV");
            distinct.check(&lib, "Singles/Distinct.WAV")?;
        }
        for (row, text, bytes, inode) in &aliases {
            let alias = lib.root.join(&row.link_path);
            assert_eq!(fs::read_link(&alias)?, *text);
            assert_eq!(fs::symlink_metadata(&alias)?.ino(), *inode);
            assert_eq!(fs::read(alias)?, *bytes);
            assert_eq!(
                store.managed_link(&key, &row.link_path).await?.as_ref(),
                Some(row)
            );
        }

        saved.config.ignore.clear();
        let response = app
            .request(
                Method::PUT,
                &format!("/api/sources/{}", saved.id),
                json!({"revision":saved.revision,"config":saved.config}),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let updated: Source =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
        let run = run_archive_plan(&app, &updated, "library").await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        assert_eq!(moved(&app.rows(&run).await?, source)?, audio_target);
        original.check(&lib, audio_target)?;
        assert!(!lib.root.join(source).exists());
        for ((old, _, bytes, _), target) in
            aliases.into_iter().zip([audio_target, "Singles/Song.lrc"])
        {
            let alias = lib.root.join(&old.link_path);
            assert_eq!(fs::read_link(&alias)?, Path::new("../../").join(target));
            assert_eq!(fs::read(&alias)?, bytes);
            let row = store
                .managed_link(&key, &old.link_path)
                .await?
                .context("new link receipt")?;
            assert_eq!(row.target_path, target);
            assert!(links::verify(
                &lib.root,
                &serde_json::from_str(&row.receipt)?,
                target,
                &identity(&lib.root, target)?
            )?);
        }
    }
    Ok(())
}

#[tokio::test]
async fn automation_reports_the_ignored_lyric_path_for_move_and_copy() -> Result<()> {
    for (mode, output) in [
        ("full", "move"),
        ("scan", "move"),
        ("database", "move"),
        ("full", "copy"),
    ] {
        for (pattern, excluded) in [
            ("raw.lrc", "Inbox/raw.lrc"),
            ("Song.lrc", "Singles/Song.lrc"),
        ] {
            let lib = library()?;
            let app = lib.start().await?;
            let source = "Inbox/raw.wav";
            let track = Song::loose("Song").write(&lib, source)?;
            fs::write(lib.root.join("Inbox/raw.lrc"), b"[00:01]Synthetic lyric")?;
            if mode == "database" {
                app.scan("Inbox").await?;
            }
            let run =
                automated_archive(&app, mode, tracks("Singles", mode, output), &[pattern]).await?;
            let run = app.finished(&run, JobStatus::Completed).await?;
            assert_ignored(
                &app,
                &run,
                result(&app.rows(&run).await?, source)?,
                source,
                excluded,
            )
            .await?;
            track.check(&lib, source)?;
            assert_eq!(
                fs::read(lib.root.join("Inbox/raw.lrc"))?,
                b"[00:01]Synthetic lyric"
            );
            assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn automated_archive_ignores_nested_source_target_and_attachments() -> Result<()> {
    for mode in ["full", "scan"] {
        let lib = library()?;
        let app = lib.start().await?;
        let source_track = "Inbox/Record/raw.wav";
        Song::album("Record", "Song").write(&lib, source_track)?;
        let ignored_source = "Inbox/Record/CD2/untouched.wav";
        let source = Song::album("Record", "Source guard").write(&lib, ignored_source)?;
        let ignored_target = "Albums/#recycle/untouched.wav";
        let target = Song::album("Record", "Target guard").write(&lib, ignored_target)?;
        let blocked = "Inbox/blocked.wav";
        let blocked_output = Song::album("Blocked", "Song").write(&lib, blocked)?;
        let other_source = "Inbox/OtherSource/raw.wav";
        let nested = Song::album("Nested", "Song").write(&lib, other_source)?;
        let _: Source = app
            .post(
                "/api/sources",
                json!({"directory":"Inbox/OtherSource","enabled":false}),
                StatusCode::CREATED,
            )
            .await?;
        fs::create_dir(lib.root.join("Albums/Record"))?;
        let wanted_booklet = "Inbox/Record/Booklet.pdf";
        fs::write(lib.root.join(wanted_booklet), b"booklet")?;
        let source_cover = "Inbox/Record/cover.jpg";
        let target_cover = "Albums/Record/cover.jpg";
        fs::write(lib.root.join(source_cover), b"source artwork")?;
        fs::write(lib.root.join(target_cover), b"target artwork")?;
        let ignored_empty = "Inbox/Record/Scans/600dpi";
        fs::create_dir_all(lib.root.join(ignored_empty))?;

        let mut step = archive_step("archive", mode, json!({"albums":album_rule()}));
        step["include_target_extras"] = json!(mode == "scan");
        let saved: Source = app
            .post(
                "/api/sources",
                json!({"directory":"Inbox", "grace_seconds":0,
                    "ignore":["**/#recycle/**","**/CD2/**","**/cover.jpg","600dpi","Blocked/**"],
                    "plans":[archive_plan("library", vec![step])]
                }),
                StatusCode::CREATED,
            )
            .await?;
        let run = run_archive_plan(&app, &saved, "library").await?;
        let run = app.finished(&run, JobStatus::Completed).await?;
        let rows = app.rows(&run).await?;
        assert!(moved(&rows, source_track)?.starts_with("Albums/Record/"));
        for path in [ignored_source, ignored_target, other_source] {
            assert!(rows.iter().all(|row| row.result.path != path), "{rows:?}");
        }
        source.check(&lib, ignored_source)?;
        target.check(&lib, ignored_target)?;
        nested.check(&lib, other_source)?;
        blocked_output.check(&lib, blocked)?;
        assert!(!lib.root.join("Albums/Blocked").exists());
        for (path, expected) in [
            (source_cover, &b"source artwork"[..]),
            (target_cover, &b"target artwork"[..]),
            ("Albums/Record/Booklet.pdf", &b"booklet"[..]),
            (wanted_booklet, &b"booklet"[..]),
        ] {
            let content = fs::read(lib.root.join(path))
                .with_context(|| format!("Missing {path:?} after {mode} archive with {rows:?}"))?;
            assert_eq!(content, expected, "{mode} archive changed {path:?}");
        }
        assert!(lib.root.join(ignored_empty).is_dir());
    }
    Ok(())
}

#[tokio::test]
async fn database_archive_progress_is_independent_for_matching_plans() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let path = "Inbox/raw.wav";
    Song::loose("Song").write(&lib, path)?;
    app.scan("Inbox").await?;
    let step = archive_step(
        "archive",
        "database",
        json!({"tracks":{
            "destination":"Singles","directory_template":"","filename_template":"{title}",
            "output":"copy"
        }}),
    );
    let saved: Source = app
        .post(
            "/api/sources",
            json!({"directory":"Inbox", "grace_seconds":0,"plans":[
                archive_plan("first", vec![step.clone()]), archive_plan("second", vec![step])
            ]}),
            StatusCode::CREATED,
        )
        .await?;

    let run = run_archive_plan(&app, &saved, "first").await?;
    let run = app.finished(&run, JobStatus::Completed).await?;
    assert_eq!(app.rows(&run).await?.len(), 1);
    let copied = inode(&lib, "Singles/Song.wav")?;

    let run = run_archive_plan(&app, &saved, "second").await?;
    let run = app.finished(&run, JobStatus::Completed).await?;
    result(&app.rows(&run).await?, path)?;
    assert_eq!(inode(&lib, "Singles/Song.wav")?, copied);

    let rerun = run_archive_plan(&app, &saved, "first").await?;
    let rerun = app.finished(&rerun, JobStatus::Completed).await?;
    assert!(app.rows(&rerun).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn strict_scan_aligns_catalogued_and_uncatalogued_copies_but_checks_companions() -> Result<()>
{
    let lib = library()?;
    let app = lib.start().await?;
    // A is published by this application. B is indexed separately. C is first
    // discovered during archive. D only matches at the audio file.
    let source_a = Song::loose("A").write(&lib, "Inbox/A.wav")?;
    app.run(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    let a = inode(&lib, "Singles/A.wav")?;
    for title in ["B", "C", "D"] {
        Song::loose(title).write(&lib, &format!("Inbox/{title}.wav"))?;
        fs::copy(
            lib.root.join(format!("Inbox/{title}.wav")),
            lib.root.join(format!("Singles/{title}.wav")),
        )?;
    }
    fs::write(lib.root.join("Inbox/D.lrc"), "[00:01.00]Source lyric\n")?;
    fs::write(
        lib.root.join("Singles/D.lrc"),
        "[00:01.00]Different lyric\n",
    )?;
    app.post::<Value>(
        "/api/library/scan-file",
        json!({"path":"Singles/B.wav"}),
        axum::http::StatusCode::OK,
    )
    .await?;
    let b = app.file("Singles/B.wav").await?.id;
    assert!(app.files(&[("q", "Singles/C.wav")]).await?.is_empty());
    let c = inode(&lib, "Singles/C.wav")?;
    let d = inode(&lib, "Singles/D.wav")?;

    let scan = app
        .run(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    let rows = app.rows(&scan).await?;
    assert_eq!(scan.failed, 0, "{rows:?}");
    assert_eq!(inode(&lib, "Singles/A.wav")?, a);
    assert_eq!(app.file("Singles/B.wav").await?.id, b);
    assert_eq!(inode(&lib, "Singles/C.wav")?, c);
    assert_eq!(inode(&lib, "Singles/D.wav")?, d);
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/D.lrc"))?,
        "[00:01.00]Different lyric\n"
    );
    assert_eq!(
        fs::read_dir(lib.root.join("Singles"))?.count(),
        7,
        "{rows:?}"
    );
    assert_eq!(
        fs::read_to_string(lib.root.join("Singles/D (2).lrc"))?,
        "[00:01.00]Source lyric\n",
    );
    source_a.check(&lib, "Inbox/A.wav")?;

    let database = app
        .run(archive("Inbox", tracks("Singles", "database", "copy")))
        .await?;
    assert_eq!(database.updated, 0, "{:?}", app.rows(&database).await?);
    assert_eq!(database.failed, 0);
    assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 7);
    assert_eq!(inode(&lib, "Singles/D.wav")?, d);
    Ok(())
}

#[tokio::test]
async fn failed_target_read_keeps_an_unrelated_exact_scan_mapping_available() -> Result<()> {
    for include_extras in [false, true] {
        let lib = library()?;
        let aligned = "Singles/Aligned.wav";
        let broken = "Singles/broken.wav";
        Song::loose("Aligned").write(&lib, "Inbox/aligned.wav")?;
        fs::copy(lib.root.join("Inbox/aligned.wav"), lib.root.join(aligned))?;
        let retained = Song::loose("Outside").write(&lib, broken)?;
        let lyrics = lib.root.join("Singles/broken.lrc");
        fs::write(&lyrics, b"[00:01.00]Synthetic lyrics")?;
        fs::set_permissions(&lyrics, fs::Permissions::from_mode(0o000))?;
        if fs::File::open(&lyrics).is_ok() {
            return Ok(());
        }
        let inode_before = inode(&lib, aligned)?;
        let app = lib.start().await?;
        let mut rules = tracks("Singles", "scan", "copy");
        rules["include_target_extras"] = json!(include_extras);
        let job = app.submit(archive("Inbox", rules)).await?;
        let job = until("scan with an unreadable target to finish", || async {
            let current = app.job(&job.id).await?;
            Ok(current.run_status.state.is_terminal().then_some(current))
        })
        .await?;
        let rows = app.rows(&job).await?;
        assert_eq!(
            result(&rows, "Inbox/aligned.wav")?.result.reason.as_deref(),
            Some("archive_already_mapped"),
            "{rows:?}"
        );
        assert_eq!(job.failed, i64::from(include_extras), "{rows:?}");
        if include_extras {
            let failure = result(&rows, broken)?;
            assert_eq!(failure.result.reason.as_deref(), Some("read_failed"));
            let details: JobFileDetails = app
                .get(&format!(
                    "/api/jobs/{}/items/{}/details",
                    job.id, failure.id
                ))
                .await?;
            assert!(!details.file_errors.is_empty(), "{details:?}");
        } else {
            assert!(rows.iter().all(|row| row.result.path != broken), "{rows:?}");
        }
        retained.check(&lib, broken)?;
        assert_eq!(inode(&lib, aligned)?, inode_before);
        assert!(!lib.root.join("Singles/Aligned (2).wav").exists());
    }
    Ok(())
}

#[tokio::test]
async fn an_unreadable_album_keeps_independent_scan_mappings_available() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    Song::album("Record", "Broken").write(&lib, "Inbox/Record/broken.wav")?;
    let lyrics = lib.root.join("Inbox/Record/broken.lrc");
    fs::write(&lyrics, b"[00:01.00]Synthetic lyrics")?;
    fs::set_permissions(&lyrics, fs::Permissions::from_mode(0o000))?;
    if fs::File::open(&lyrics).is_ok() {
        return Ok(());
    }
    Song::loose("Aligned").write(&lib, "Inbox/aligned.wav")?;
    fs::copy(
        lib.root.join("Inbox/aligned.wav"),
        lib.root.join("Singles/Aligned.wav"),
    )?;
    Song::album("Different Album", "Song").write(&lib, "Inbox/Other/raw.wav")?;
    fs::create_dir_all(lib.root.join("Albums/Different Album"))?;
    fs::copy(
        lib.root.join("Inbox/Other/raw.wav"),
        lib.root.join("Albums/Different Album/Song.wav"),
    )?;

    let mut rules = tracks("Singles", "scan", "copy");
    rules["albums"] = album_rule();
    rules["albums"]["output"] = json!("copy");
    rules["albums"]["filename_template"] = json!("{title}");
    let job = app.submit(archive("Inbox", rules)).await?;
    let job = app.finished(&job, JobStatus::PartiallyFailed).await?;
    let rows = app.rows(&job).await?;
    for path in ["Inbox/aligned.wav", "Inbox/Other/raw.wav"] {
        assert_eq!(
            result(&rows, path)?.result.reason.as_deref(),
            Some("archive_already_mapped"),
            "{rows:?}"
        );
    }
    assert_eq!(
        result(&rows, "Inbox/Record/broken.wav")?
            .result
            .reason
            .as_deref(),
        Some("read_failed"),
        "{rows:?}"
    );
    assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn scan_target_extras_follow_the_switch_and_full_includes_them() -> Result<()> {
    for (mode, include_extras, expected) in [
        ("scan", false, false),
        ("scan", true, true),
        ("full", false, true),
    ] {
        let lib = library()?;
        let app = lib.start().await?;
        let input = Song::loose("Input").write(&lib, "Inbox/raw.wav")?;
        let extra = Song::loose("Extra").write(&lib, "Singles/raw-extra.wav")?;
        let mut rules = tracks("Singles", mode, "move");
        rules["include_target_extras"] = json!(include_extras);
        let job = app.run(archive("Inbox", rules)).await?;
        let rows = app.rows(&job).await?;
        assert_eq!(job.failed, 0, "{mode}/{include_extras}: {rows:?}");
        input.check(&lib, "Singles/Input.wav")?;
        if expected {
            extra.check(&lib, "Singles/Extra.wav")?;
            assert!(!lib.root.join("Singles/raw-extra.wav").exists());
        } else {
            extra.check(&lib, "Singles/raw-extra.wav")?;
            assert!(!lib.root.join("Singles/Extra.wav").exists());
        }
    }
    Ok(())
}

#[tokio::test]
async fn database_archive_reports_unknown_move_target_and_isolates_changed_rules() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let source = Song::loose("Song").write(&lib, "Inbox/raw.wav")?;
    let occupied = Song::loose("Other").write(&lib, "Singles/Song.wav")?;
    app.scan("").await?;

    let conflict = app
        .run_with_status(
            archive("Inbox", tracks("Singles", "database", "move")),
            JobStatus::Failed,
        )
        .await?;
    assert_eq!(conflict.updated, 0, "{:?}", app.rows(&conflict).await?);
    let conflicts = app.by_reason(&conflict, "archive_unknown_target").await?;
    assert_eq!(conflicts.len(), 1, "{:?}", app.rows(&conflict).await?);
    assert_eq!(conflicts[0].result.path, "Inbox/raw.wav");
    source.check(&lib, "Inbox/raw.wav")?;
    occupied.check(&lib, "Singles/Song.wav")?;

    let moved = app
        .run(archive("Inbox", tracks("Albums", "database", "copy")))
        .await?;
    assert_eq!(moved.updated, 1, "{:?}", app.rows(&moved).await?);
    let first = inode(&lib, "Albums/Song.wav")?;
    let mut rule = tracks("Albums", "database", "copy");
    rule["tracks"]["filename_template"] = json!("{artist} - {title}");
    let changed = app.run(archive("Inbox", rule.clone())).await?;
    assert_eq!(changed.updated, 1, "{:?}", app.rows(&changed).await?);
    let second = inode(&lib, "Albums/Singer - Song.wav")?;
    let repeat = app.run(archive("Inbox", rule)).await?;
    assert_eq!(repeat.updated, 0, "{:?}", app.rows(&repeat).await?);
    assert_eq!(inode(&lib, "Albums/Song.wav")?, first);
    assert_eq!(inode(&lib, "Albums/Singer - Song.wav")?, second);
    assert_eq!(fs::read_dir(lib.root.join("Albums"))?.count(), 2);
    source.check(&lib, "Inbox/raw.wav")?;
    occupied.check(&lib, "Singles/Song.wav")?;
    Ok(())
}

#[tokio::test]
async fn same_root_and_nested_copy_scans_do_not_recursively_import_outputs() -> Result<()> {
    for (source, destination, base_paths) in [
        ("", "", ["raw.wav", "Song.wav"]),
        (
            "Inbox",
            "Inbox/Inside",
            ["Inbox/raw.wav", "Inbox/Inside/Song.wav"],
        ),
    ] {
        let lib = library()?;
        if !destination.is_empty() {
            fs::create_dir_all(lib.root.join(destination))?;
        }
        let input = Song::loose("Song").write(&lib, base_paths[0])?;
        let app = lib.start().await?;
        let rule = tracks(destination, "scan", "copy");
        let first = app.run(archive(source, rule.clone())).await?;
        assert_eq!(first.updated, 1, "{:?}", app.rows(&first).await?);
        let output = inode(&lib, base_paths[1])?;
        let second = app.run(archive(source, rule.clone())).await?;
        let rows = app.rows(&second).await?;
        assert_eq!(second.updated, 0, "{rows:?}");
        assert_eq!(second.failed, 0, "{rows:?}");
        let mapped = app.by_reason(&second, "archive_already_mapped").await?;
        assert_eq!(mapped.len(), 1, "{rows:?}");
        assert_eq!(mapped[0].result.path, base_paths[0]);
        assert_eq!(inode(&lib, base_paths[1])?, output);
        input.check(&lib, base_paths[0])?;
        let candidate = lib.root.join(base_paths[1]);
        assert!(!candidate.with_file_name("Song (2).wav").exists());

        let new_path = lib.root.join(source).join("new-arrival.wav");
        let relative = new_path
            .strip_prefix(&lib.root)?
            .to_str()
            .context("fixture path")?;
        Song::loose("Late").write(&lib, relative)?;
        let third = app.run(archive(source, rule)).await?;
        assert_eq!(third.updated, 1, "{:?}", app.rows(&third).await?);
        assert!(lib.root.join(destination).join("Late.wav").is_file());
        assert_eq!(inode(&lib, base_paths[1])?, output);
    }
    Ok(())
}

#[tokio::test]
async fn same_root_database_archive_settles_a_scanned_in_place_edit() -> Result<()> {
    let lib = library()?;
    let original = Song::loose("Song").write(&lib, "incoming.wav")?;
    let app = lib.start().await?;
    let initial = app.run(archive("", tracks("", "scan", "move"))).await?;
    assert_eq!(initial.updated, 1, "{:?}", app.rows(&initial).await?);
    original.check(&lib, "Song.wav")?;
    let before = app.file("Song.wav").await?;

    let path = lib.root.join("Song.wav");
    let mut bytes = fs::read(&path)?;
    let artist = bytes
        .windows(b"Singer".len())
        .position(|window| window == b"Singer")
        .context("artist tag in the WAV fixture")?;
    bytes[artist..artist + b"Artist".len()].copy_from_slice(b"Artist");
    let identity = inode(&lib, "Song.wav")?;
    fs::write(&path, &bytes)?;
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    app.scan("").await?;
    let scanned = app.file("Song.wav").await?;
    assert_eq!(scanned.id, before.id);
    assert!(scanned.revision > before.revision);
    assert_eq!(
        scanned
            .media
            .as_ref()
            .and_then(|media| media.artist.as_deref()),
        Some("Artist")
    );

    let database = archive("", tracks("", "database", "move"));
    let changed = app.run(database.clone()).await?;
    let rows = app.rows(&changed).await?;
    assert_eq!(
        (changed.updated, changed.unchanged, changed.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    let row = result(&rows, "Song.wav")?;
    assert_eq!(row.file_id.as_ref(), Some(&before.id));
    assert_eq!(row.result.actual_path, "Song.wav");
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    assert_eq!(fs::read(&path)?, bytes);

    let repeat = app.run(database).await?;
    let rows = app.rows(&repeat).await?;
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(app.file("Song.wav").await?.id, before.id);
    assert_eq!(inode(&lib, "Song.wav")?, identity);
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

#[tokio::test]
async fn strict_scan_extends_the_same_edition_from_eight_to_ten_tracks() -> Result<()> {
    let lib = library()?;
    fs::create_dir_all(lib.root.join("Albums/Record"))?;
    let mut originals = Vec::new();
    for number in 1..=10 {
        let name = format!("{number:02}.wav");
        let title = format!("Song {number}");
        let source = format!("Inbox/Record/{name}");
        let target = format!("Albums/Record/{name}");
        let song = Song {
            release: Some(FIRST),
            track: Some(number),
            ..Song::album("Record", &title)
        };
        song.write(&lib, &source)?;
        if number <= 8 {
            fs::copy(lib.root.join(&source), lib.root.join(&target))?;
            originals.push((target.clone(), inode(&lib, &target)?));
        }
    }
    let app = lib.start().await?;
    let job = app
        .run(archive(
            "Inbox",
            json!({
                "mode":"scan",
                "albums":{"destination":"Albums","directory_template":"{album}",
                           "lookup_release_date":false, "output":"copy"}
            }),
        ))
        .await?;
    let rows = app.rows(&job).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    assert_eq!(job.updated, 2, "{rows:?}");
    assert_eq!(fs::read_dir(lib.root.join("Albums/Record"))?.count(), 10);
    for (path, original) in originals {
        assert_eq!(inode(&lib, &path)?, original);
    }
    for number in 9..=10 {
        let name = format!("{number:02}.wav");
        let row = result(&rows, &format!("Inbox/Record/{name}"))?;
        assert_eq!(
            row.result.status,
            musicdrawer::domain::jobs::ItemStatus::Updated,
            "{row:?}"
        );
        assert_eq!(
            fs::read(lib.root.join(format!("Albums/Record/{name}")))?,
            fs::read(lib.root.join(format!("Inbox/Record/{name}")))?,
        );
    }
    Ok(())
}

#[tokio::test]
async fn both_destination_roots_are_routed_by_metadata_when_reorganizing_extras() -> Result<()> {
    for (mode, extras) in [("full", false), ("scan", true), ("scan", false)] {
        let lib = library()?;
        let app = lib.start().await?;
        let single = Song::loose("One").write(&lib, "Albums/loose.wav")?;
        let album = Song::album("Record", "Two").write(&lib, "Singles/album.wav")?;
        let job=app.run(archive("Inbox",json!({
            "mode":mode, "include_target_extras":extras,
            "albums":{"destination":"Albums","directory_template":"{album}","lookup_release_date":false},
            "tracks":{"destination":"Singles","directory_template":""}
        }))).await?;
        assert_eq!(job.failed, 0);
        if mode == "full" || extras {
            assert_eq!(job.updated, 2);
            single.check(&lib, "Singles/loose.wav")?;
            album.check(&lib, "Albums/Record/album.wav")?;
        } else {
            assert_eq!(job.updated, 0);
            single.check(&lib, "Albums/loose.wav")?;
            album.check(&lib, "Singles/album.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_new_template_takes_precedence_over_an_equivalent_copy() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let input = Song::loose("Tune").write(&lib, "Inbox/raw.wav")?;
    let mut rule = tracks("Singles", "scan", "copy");
    app.run(archive("Inbox", rule.clone())).await?;
    let first = inode(&lib, "Singles/Tune.wav")?;
    rule["tracks"]["filename_template"] = json!("{artist} - {title}");
    let renamed = app.run(archive("Inbox", rule.clone())).await?;
    assert_eq!(renamed.updated, 1);
    input.check(&lib, "Inbox/raw.wav")?;
    assert_eq!(inode(&lib, "Singles/Tune.wav")?, first);
    let new = inode(&lib, "Singles/Singer - Tune.wav")?;
    assert_ne!(first, new);
    rule["mode"] = json!("database");
    let repeat = app.run(archive("Inbox", rule)).await?;
    assert_eq!(repeat.updated, 0);
    assert_eq!(inode(&lib, "Singles/Singer - Tune.wav")?, new);
    Ok(())
}

#[tokio::test]
async fn scanned_move_rechecks_edited_output_without_adopting_its_replacement() -> Result<()> {
    let lib = library()?;
    let app = lib.start().await?;
    let rules = tracks("Singles", "scan", "move");
    Song::loose("Tune").write(&lib, "Inbox/raw.wav")?;
    app.run(archive("Inbox", rules.clone())).await?;
    let original = inode(&lib, "Singles/Tune.wav")?;
    let edited = Song::loose("Edit").write(&lib, "Singles/Tune.wav")?;
    assert_eq!(inode(&lib, "Singles/Tune.wav")?, original);
    let again = app.run(archive("Inbox", rules.clone())).await?;
    assert_eq!(again.updated, 1);
    edited.check(&lib, "Singles/Edit.wav")?;
    let foreign = Song::loose("Foreign").write(&lib, "outside.wav")?;
    fs::rename(
        lib.root.join("outside.wav"),
        lib.root.join("Singles/Edit.wav"),
    )?;
    let final_job = app.run(archive("Inbox", rules)).await?;
    assert_eq!(final_job.updated, 0);
    foreign.check(&lib, "Singles/Edit.wav")?;
    Ok(())
}

#[tokio::test]
async fn a_locked_second_source_prevents_claiming_the_only_available_target() -> Result<()> {
    use super::fixture::until;
    use rustix::fs::{FlockOperation, flock};
    let lib = library()?;
    let app = lib.start().await?;
    Song::loose("Song").write(&lib, "Inbox/a.wav")?;
    for path in ["Inbox/b.wav", "Singles/Song.wav"] {
        fs::copy(lib.root.join("Inbox/a.wav"), lib.root.join(path))?;
    }
    let lock = fs::File::open(lib.root.join("Inbox/b.wav"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app
        .submit(archive("Inbox", tracks("Singles", "scan", "copy")))
        .await?;
    until("both inputs have been considered", || async {
        let current = app.job(&job.id).await?;
        Ok((current.updated + current.unchanged > 0
            && app.stats(&job).await?.file_waiting.count > 0)
            .then_some(()))
    })
    .await?;
    assert!(
        app.by_reason(&job, "archive_already_mapped")
            .await?
            .is_empty()
    );
    flock(lock, FlockOperation::Unlock)?;
    let done = app.finished(&job, super::JobStatus::Completed).await?;
    assert_eq!(done.updated, 2);
    assert_eq!(fs::read_dir(lib.root.join("Singles"))?.count(), 3);
    Ok(())
}
