use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::fs::{FlockOperation, flock};
use tempfile::{TempDir, tempdir};

use super::*;
use crate::infrastructure::filesystem::{activity::MoveBusy, identity};

thread_local! {
    static BEFORE_REMOVAL: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static BEFORE_RETIREMENT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static AFTER_RETIREMENT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

pub(super) fn before_loser_removal() {
    if let Some(inject) = BEFORE_REMOVAL.take() {
        inject();
    }
}

pub(super) fn before_backup_removal() {
    if let Some(inject) = BEFORE_RETIREMENT.take() {
        inject();
    }
}

pub(super) fn after_backup_removal() {
    if let Some(inject) = AFTER_RETIREMENT.take() {
        inject();
    }
}

fn fixture() -> Result<(TempDir, PathBuf)> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    fs::create_dir(root.join("in"))?;
    fs::create_dir(root.join("out"))?;
    Ok((temporary, root))
}

fn plan(root: &Path, path: &str, policy: AttachmentPolicy) -> Result<Intent> {
    prepare(root, "in", "out", path, &identity(root, path)?, policy)
}

fn collision(
    root: &Path,
    source: &[u8],
    target: &[u8],
    policy: AttachmentPolicy,
) -> Result<Intent> {
    fs::write(root.join("in/Info.txt"), source)?;
    fs::write(root.join("out/INFO.txt"), target)?;
    plan(root, "in/Info.txt", policy)
}

fn recovered(intent: &Intent) -> Result<Intent> {
    Ok(serde_json::from_slice(&serde_json::to_vec(intent)?)?)
}

fn next(root: &Path, intent: &Intent) -> Result<Intent> {
    match advance(root, &recovered(intent)?, &mut |_, _, _| {})? {
        Step::Checkpoint(next) => recovered(&next),
        Step::Done(result) => anyhow::bail!("Unexpected terminal result: {result:?}"),
    }
}

fn with_backup(root: &Path, intent: &Intent) -> Result<Intent> {
    let ready = next(root, intent)?;
    let allocated = next(root, &ready)?;
    next(root, &allocated)
}

fn finish(root: &Path, mut intent: Intent) -> Result<AttachmentResult> {
    for _ in 0..16 {
        match advance(root, &recovered(&intent)?, &mut |_, _, _| {})? {
            Step::Checkpoint(next) => intent = *next,
            Step::Done(result) => return Ok(result),
        }
    }
    anyhow::bail!("Attachment never finished")
}

fn stage_path(root: &Path) -> Result<PathBuf> {
    for entry in fs::read_dir(root.join("out"))? {
        let file = entry?;
        if file
            .file_name()
            .to_string_lossy()
            .starts_with(".musicdrawer-attachment-")
        {
            return Ok(file.path());
        }
    }
    anyhow::bail!("Missing stage")
}

#[test]
fn protected_publication_replays_only_the_saved_attachment_after_lost_ack() -> Result<()> {
    for (name, rewritten) in [
        ("book.pdf", None),
        ("disc.cue", Some(&b"FILE new.wav WAVE\n"[..])),
    ] {
        let (_temporary, root) = fixture()?;
        let source = format!("in/{name}");
        let target = format!("out/{name}");
        fs::write(root.join(&source), b"original")?;
        let guard = TargetGuard::capture_links(&root, "out".into(), vec![], vec![])?;
        let expected = identity(&root, &source)?;
        let stage = output::stage(
            &root,
            &source,
            &expected,
            &target,
            rewritten,
            &mut |_, _, _| {},
        )?;
        let durable: output::Staged = serde_json::from_slice(&serde_json::to_vec(&stage)?)?;
        let staged = fs::metadata(stage_path(&root)?)?.ino();
        assert!(!root.join(&target).exists());
        let receipt = stage.publish(&root, &source, &guard, &mut |_, _, _| {})?;
        assert!(receipt.verify(&root, &source, &target)?);
        assert!(receipt.matches(rewritten));
        let replay = durable.publish(&root, &source, &guard, &mut |_, _, _| {});
        if replay.is_err()
            && crate::infrastructure::filesystem::observe_identity(&root, &target)?
                .birth
                .is_none()
        {
            assert_eq!(fs::metadata(root.join(&target))?.ino(), staged);
            continue;
        }
        assert!(replay?.verify(&root, &source, &target)?);
        assert_eq!(fs::metadata(root.join(&target))?.ino(), staged);
        fs::rename(root.join(&target), root.join("prior"))?;
        fs::copy(root.join("prior"), root.join(&target))?;
        assert!(!receipt.verify(&root, &source, &target)?);
        assert!(
            durable
                .publish(&root, &source, &guard, &mut |_, _, _| {})
                .is_err()
        );
        assert_eq!(identity(&root, &source)?, expected);
        assert_eq!(fs::read(root.join(&source))?, b"original");
    }
    Ok(())
}

#[test]
fn protected_copy_refuses_an_arriving_symlink_or_an_exchanged_private_stage() -> Result<()> {
    for replace_stage in [true, false] {
        let (_temporary, root) = fixture()?;
        fs::write(root.join("in/book.pdf"), b"source")?;
        fs::write(root.join("foreign"), b"foreign")?;
        let guard = TargetGuard::capture_links(&root, "out".into(), vec![], vec![])?;
        let source = "in/book.pdf";
        let target = "out/book.pdf";
        let stage = output::stage(
            &root,
            source,
            &identity(&root, source)?,
            target,
            None,
            &mut |_, _, _| {},
        )?;
        let protected = if replace_stage {
            let path = stage_path(&root)?;
            fs::rename(&path, root.join("prior"))?;
            path
        } else {
            root.join(target)
        };
        symlink("../foreign", &protected)?;
        assert!(
            stage
                .publish(&root, source, &guard, &mut |_, _, _| {})
                .is_err()
        );
        assert_eq!(fs::read_link(&protected)?, Path::new("../foreign"));
        assert_eq!(fs::read(root.join("foreign"))?, b"foreign");
        assert_eq!(fs::read(root.join(source))?, b"source");
    }
    Ok(())
}

#[test]
fn changing_to_keep_all_reconsiders_an_unstarted_best_decision() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let plan = collision(&root, b"more complete", b"prior", AttachmentPolicy::Best)?;
    let mut decided = next(&root, &plan)?;
    assert!(decided.respect_policy(AttachmentPolicy::KeepAll)?);
    let result = finish(&root, decided)?;
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert_eq!(fs::read(root.join(result.target))?, b"more complete");
    assert_eq!(fs::read(root.join("out/INFO.txt"))?, b"prior");
    Ok(())
}

#[test]
fn ordinary_excludes_music_lyrics_cue_unknown_and_unrecognized_directories() -> Result<()> {
    let (_temporary, root) = fixture()?;
    for extension in [
        "WaV",
        "mp3",
        "FLAC",
        "m4a",
        "aac",
        "Opus",
        "LRC",
        "zh-Hant.sRt",
        "en.ASS",
        "ja.vtt",
        "CuE",
        "bin",
    ] {
        let path = format!("in/track.{extension}");
        assert!(!ordinary(&path));
        fs::write(root.join(&path), "original")?;
        assert!(plan(&root, &path, AttachmentPolicy::Best).is_err());
        assert_eq!(fs::read(root.join(path))?, b"original");
    }
    fs::create_dir(root.join("in/unrecognized"))?;
    fs::write(root.join("in/unrecognized/text.txt"), "keep")?;
    assert!(plan(&root, "in/unrecognized/text.txt", AttachmentPolicy::Best).is_err());
    assert!(fs::read_dir(root.join("out"))?.next().is_none());
    Ok(())
}

#[test]
fn full_digest_deduplicates_under_both_policies_and_equal_size_is_not_identity() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let large = vec![42; 256 * 1024];
    for policy in [AttachmentPolicy::KeepAll, AttachmentPolicy::Best] {
        let intent = collision(&root, &large, &large, policy)?;
        let inode = fs::metadata(root.join("out/INFO.txt"))?.ino();
        let result = finish(&root, intent)?;
        assert_eq!(result.action, AttachmentAction::Deduplicated);
        assert_eq!(result.target, "out/INFO.txt");
        assert_eq!(fs::metadata(root.join(&result.target))?.ino(), inode);
        assert!(!root.join("in/Info.txt").exists());
    }
    let mut different = large.clone();
    *different.last_mut().unwrap() = 99;
    let intent = collision(&root, &different, &large, AttachmentPolicy::KeepAll)?;
    fs::write(root.join("out/INFO (2).TXT"), "foreign")?;
    let result = finish(&root, intent)?;
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert_eq!(result.target, "out/Info (3).txt");
    assert_eq!(fs::read(root.join(result.target))?, different);
    assert_eq!(fs::read(root.join("out/INFO.txt"))?, large);
    assert_eq!(fs::read(root.join("out/INFO (2).TXT"))?, b"foreign");
    Ok(())
}

#[test]
fn best_prefers_nonempty_larger_then_existing_and_survives_lost_checkpoints() -> Result<()> {
    for (source, target, winner, action, reason) in [
        (
            "new",
            "",
            "new",
            AttachmentAction::ReplacedTarget,
            "non-empty file",
        ),
        (
            "",
            "old",
            "old",
            AttachmentAction::KeptTarget,
            "non-empty file",
        ),
        (
            "new",
            "old",
            "old",
            AttachmentAction::KeptTarget,
            "equal quality",
        ),
        (
            "larger",
            "old",
            "larger",
            AttachmentAction::ReplacedTarget,
            "larger file",
        ),
        (
            "new",
            "larger",
            "larger",
            AttachmentAction::KeptTarget,
            "larger file",
        ),
    ] {
        let (_temporary, root) = fixture()?;
        let intent = collision(
            &root,
            source.as_bytes(),
            target.as_bytes(),
            AttachmentPolicy::Best,
        )?;
        let ready = next(&root, &intent)?;
        next(&root, &ready)?;
        let allocated = next(&root, &ready)?;
        let backup = stage_path(&root)?.join("winner");
        assert_eq!(fs::metadata(&backup)?.len(), 0);
        let reserved = next(&root, &allocated)?;
        assert_eq!(fs::read_to_string(&backup)?, winner);
        assert_ne!(
            fs::metadata(&backup)?.ino(),
            fs::metadata(root.join("in/Info.txt"))?.ino()
        );
        assert_ne!(
            fs::metadata(&backup)?.ino(),
            fs::metadata(root.join("out/INFO.txt"))?.ino()
        );
        next(&root, &reserved)?;
        let staged = next(&root, &reserved)?;
        assert_eq!(fs::read_to_string(root.join("out/INFO.txt"))?, winner);
        assert!(!root.join("in/Info.txt").exists());
        next(&root, &staged)?;
        fs::write(root.join("in/Info.txt"), "new import")?;
        let removed = next(&root, &staged)?;
        assert_eq!(fs::read_to_string(&backup)?, winner);
        next(&root, &removed)?;
        let retired = next(&root, &removed)?;
        let outcome = finish(&root, retired.clone())?;
        assert_eq!(outcome, finish(&root, retired)?);
        assert_eq!(outcome.action, action);
        assert!(outcome.message.as_deref().unwrap().ends_with(reason));
        assert_eq!(fs::read_to_string(root.join(&outcome.target))?, winner);
        assert_eq!(fs::read(root.join("in/Info.txt"))?, b"new import");
        assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
    }
    Ok(())
}

#[test]
fn public_winner_swap_during_removal_preserves_independent_backup_on_replay() -> Result<()> {
    for (source, target) in [
        ("larger winner", "loser"),
        ("loser", "larger winner"),
        ("larger winner", "larger winner"),
    ] {
        for race in ["replace", "delete", "truncate"] {
            let (_temporary, root) = fixture()?;
            let intent = collision(
                &root,
                source.as_bytes(),
                target.as_bytes(),
                AttachmentPolicy::Best,
            )?;
            let reserved = with_backup(&root, &intent)?;
            let staged = next(&root, &reserved)?;
            let stage = stage_path(&root)?;
            let backup = stage.join("winner");
            let public = root.join("out/INFO.txt");
            let path = public.clone();
            let foreign = root.join("foreign");
            fs::write(&foreign, "foreign")?;
            BEFORE_REMOVAL.set(Some(Box::new(move || match race {
                "replace" => fs::rename(foreign, path).unwrap(),
                "delete" => fs::remove_file(path).unwrap(),
                _ => fs::write(path, "foreign").unwrap(),
            })));
            for _ in 0..2 {
                let error = next(&root, &staged).unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains(backup.strip_prefix(&root)?.to_str().unwrap()),
                    "{message}"
                );
                assert!(!stage.join("attachment").exists());
                assert_eq!(fs::read(&backup)?, b"larger winner");
                if race == "delete" {
                    assert!(!public.exists());
                } else {
                    assert_eq!(fs::read(&public)?, b"foreign");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn committed_cleanup_recovers_from_the_unlinked_descriptor_without_overwrite() -> Result<()> {
    for race in ["replace", "delete", "truncate", "occupied"] {
        let (_temporary, root) = fixture()?;
        let bytes = vec![0x5a; 256 * 1024 + 7];
        let intent = collision(&root, &bytes, b"loser", AttachmentPolicy::Best)?;
        let staged = next(&root, &with_backup(&root, &intent)?)?;
        let removed = next(&root, &staged)?;
        let retired = next(&root, &removed)?;
        let stage = stage_path(&root)?;
        let backup = stage.join("recovery");
        let prior = fs::metadata(&backup)?.ino();
        let public = root.join("out/INFO.txt");
        let target = public.clone();
        let foreign = root.join("foreign");
        fs::write(&foreign, "foreign")?;
        let private = backup.clone();
        let inject = Box::new(move || match race {
            "replace" => fs::rename(foreign, target).unwrap(),
            "delete" => fs::remove_file(target).unwrap(),
            "truncate" => fs::write(target, "foreign").unwrap(),
            _ => {
                assert!(!private.exists());
                fs::write(private, "unexpected").unwrap();
                fs::rename(foreign, target).unwrap();
            }
        });
        if race == "replace" {
            BEFORE_RETIREMENT.set(Some(inject));
        } else {
            AFTER_RETIREMENT.set(Some(inject));
        }
        let failure = next(&root, &retired).unwrap_err();
        let diagnostic = format!("{failure:#}");
        let rescue = if race == "occupied" {
            assert_eq!(fs::read(&backup)?, b"unexpected");
            fs::read_dir(&stage)?
                .filter_map(Result::ok)
                .find(|entry| entry.file_name() != "recovery")
                .context("Missing alternate recovery file")?
                .path()
        } else {
            backup
        };
        assert!(
            diagnostic.contains(rescue.strip_prefix(&root)?.to_str().unwrap()),
            "{diagnostic}"
        );
        assert_ne!(fs::metadata(&rescue)?.ino(), prior);
        assert_eq!(fs::read(&rescue)?, bytes);
        assert!(finish(&root, retired).is_err());
        assert_eq!(fs::read(&rescue)?, bytes);
        if race == "delete" {
            assert!(!public.exists());
        } else {
            assert_eq!(fs::read(&public)?, b"foreign");
        }
    }
    Ok(())
}

#[test]
fn cleanup_losing_the_stage_recovers_outside_its_replacement() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let intent = collision(&root, b"tiny", b"retained bytes", AttachmentPolicy::Best)?;
    let staged = next(&root, &with_backup(&root, &intent)?)?;
    let removed = next(&root, &staged)?;
    let retired = next(&root, &removed)?;
    let stage = stage_path(&root)?;
    let foreign = stage.clone();
    let public = root.join("out/INFO.txt");
    AFTER_RETIREMENT.set(Some(Box::new(move || {
        fs::remove_file(public).unwrap();
        fs::remove_dir(&foreign).unwrap();
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("recovery"), "unexpected").unwrap();
    })));
    let diagnostic = format!("{:#}", next(&root, &retired).unwrap_err());
    let recovery = fs::read_dir(root.join("out"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| entry.path() != stage)
        .context("Missing rescue workspace")?;
    let rescue = recovery.path().join("recovery");
    assert!(
        diagnostic.contains(rescue.strip_prefix(&root)?.to_str().unwrap()),
        "{diagnostic}"
    );
    assert_eq!(fs::read(stage.join("recovery"))?, b"unexpected");
    assert_eq!(fs::read(rescue)?, b"retained bytes");
    Ok(())
}

#[test]
fn allocated_inode_resumes_only_an_exact_prefix_and_reuses_the_completed_backup() -> Result<()> {
    for initial in ["", "partial", "partial and complete", "corrupt"] {
        let (_temporary, root) = fixture()?;
        let bytes = b"partial and complete";
        let intent = collision(&root, b"old", bytes, AttachmentPolicy::Best)?;
        let allocated = next(&root, &next(&root, &intent)?)?;
        let backup = stage_path(&root)?.join("winner");
        let inode = fs::metadata(&backup)?.ino();
        assert_eq!(fs::metadata(&backup)?.len(), 0);
        if !initial.is_empty() {
            fs::write(&backup, initial)?;
        }
        if initial == "corrupt" {
            assert!(next(&root, &allocated).is_err());
            assert_eq!(fs::read(&backup)?, b"corrupt");
            assert_eq!(fs::read(root.join("in/Info.txt"))?, b"old");
            continue;
        }
        next(&root, &allocated)?;
        let written = fs::metadata(&backup)?;
        let reserved = next(&root, &allocated)?;
        assert_eq!(fs::metadata(&backup)?.ino(), inode);
        assert_eq!(fs::metadata(&backup)?.modified()?, written.modified()?);
        assert_eq!(fs::read(&backup)?, bytes);
        assert_eq!(
            finish(&root, reserved)?.action,
            AttachmentAction::KeptTarget
        );
        assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
    }
    Ok(())
}

#[test]
fn retirement_never_overwrites_or_adopts_a_foreign_recovery_file() -> Result<()> {
    for boundary in ["before rename", "lost acknowledgement", "after commit"] {
        let (_temporary, root) = fixture()?;
        let intent = collision(&root, b"old", b"larger winner", AttachmentPolicy::Best)?;
        let staged = next(&root, &with_backup(&root, &intent)?)?;
        let removed = next(&root, &staged)?;
        let stage = stage_path(&root)?;
        let backup = stage.join("winner");
        let recovery = stage.join("recovery");
        let prior = fs::metadata(&backup)?.ino();
        let checkpoint = if boundary == "before rename" {
            removed
        } else {
            let retired = next(&root, &removed)?;
            assert_eq!(fs::metadata(&recovery)?.ino(), prior);
            fs::rename(&recovery, root.join("saved"))?;
            if boundary == "after commit" {
                retired
            } else {
                removed
            }
        };
        fs::write(&recovery, "larger winner")?;
        let foreign = fs::metadata(&recovery)?.ino();
        assert!(finish(&root, checkpoint).is_err(), "{boundary}");
        assert_eq!(fs::metadata(&recovery)?.ino(), foreign);
        assert_eq!(fs::read(&recovery)?, b"larger winner");
        if boundary == "before rename" {
            assert_eq!(fs::metadata(&backup)?.ino(), prior);
        }
    }
    Ok(())
}

#[test]
fn same_bytes_foreign_backup_is_never_adopted_or_retired() -> Result<()> {
    for advances in 1..=5 {
        let (_temporary, root) = fixture()?;
        let mut checkpoint = collision(&root, b"new", b"better", AttachmentPolicy::Best)?;
        for _ in 0..advances {
            checkpoint = next(&root, &checkpoint)?;
        }
        if advances == 1 {
            next(&root, &checkpoint)?;
        }
        let stage = stage_path(&root)?;
        let backup = stage.join("winner");
        fs::rename(&backup, root.join("prior"))?;
        fs::write(&backup, "better")?;
        let foreign = fs::metadata(&backup)?.ino();
        assert!(finish(&root, checkpoint).is_err(), "{advances}");
        assert_eq!(fs::metadata(&backup)?.ino(), foreign);
        assert_eq!(fs::read(&backup)?, b"better");
        if advances < 4 {
            assert_eq!(fs::read(root.join("in/Info.txt"))?, b"new");
        } else if advances == 4 {
            assert_eq!(fs::read(stage.join("attachment"))?, b"new");
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_sql_after_each_filesystem_step_replays_the_exact_workspace() -> Result<()> {
    replay_failed_acknowledgements(false).await
}

#[tokio::test]
async fn lost_retirement_ack_and_replaced_public_winner_preserve_recovery_bytes() -> Result<()> {
    replay_failed_acknowledgements(true).await
}

async fn replay_failed_acknowledgements(replace_before_commit: bool) -> Result<()> {
    use crate::infrastructure::storage::Store;
    use sqlx::{Connection, SqliteConnection};

    let (_temporary, root) = fixture()?;
    let url = format!("sqlite://{}", root.join("journal.db").display());
    let mut store = Store::connect(&url).await?;
    let mut db = SqliteConnection::connect(&url).await?;
    let intent = collision(&root, b"larger winner", b"old", AttachmentPolicy::Best)?;
    let winner = root.join("in/Info.txt");
    fs::set_permissions(&winner, Permissions::from_mode(0o640))?;
    let original = fs::metadata(&winner)?.ino();
    let intent = plan(&root, intent.source_path(), AttachmentPolicy::Best)?;
    let mut payload = serde_json::to_string(&intent)?;
    assert!(
        store
            .save_album_work("root", "merge", "in", "out", None, &payload)
            .await?
    );
    for step in 1..=7 {
        let current = serde_json::from_str(&payload)?;
        let prior = if step == 6 {
            Some(fs::metadata(stage_path(&root)?.join("winner"))?.ino())
        } else {
            None
        };
        let lost = advance(&root, &current, &mut |_, _, _| {})?;
        if let Some(inode) = prior {
            let stage = stage_path(&root)?;
            assert!(!stage.join("winner").exists());
            assert_eq!(fs::metadata(stage.join("recovery"))?.ino(), inode);
            if replace_before_commit {
                fs::write(root.join("foreign"), "external")?;
                fs::rename(root.join("foreign"), root.join("out/INFO.txt"))?;
            }
        }
        let trigger = if step == 7 {
            "CREATE TRIGGER fail_ack AFTER DELETE ON album_work BEGIN SELECT RAISE(ABORT, 'lost ack'); END"
        } else {
            "CREATE TRIGGER fail_ack AFTER UPDATE ON album_work BEGIN SELECT RAISE(ABORT, 'lost ack'); END"
        };
        sqlx::raw_sql(trigger).execute(&mut db).await?;
        let failure = match lost {
            Step::Checkpoint(next) => {
                let pending = serde_json::to_string(&next)?;
                store
                    .save_album_work("root", "merge", "in", "out", Some(&payload), &pending)
                    .await
            }
            Step::Done(_) => {
                store
                    .finish_album_work("root", "merge", "in", "out", &payload)
                    .await
            }
        };
        assert!(format!("{:#}", failure.unwrap_err()).contains("lost ack"));
        sqlx::raw_sql("DROP TRIGGER fail_ack")
            .execute(&mut db)
            .await?;
        store = Store::connect(&url).await?;
        let saved = store
            .album_work("root", "merge", "in", "out")
            .await?
            .unwrap();
        assert_eq!(saved, payload);
        if step == 6 && replace_before_commit {
            let recovery = stage_path(&root)?.join("recovery");
            for _ in 0..2 {
                let error = next(&root, &serde_json::from_str(&saved)?).unwrap_err();
                let diagnostic = format!("{error:#}");
                assert!(
                    diagnostic.contains(recovery.strip_prefix(&root)?.to_str().unwrap()),
                    "{diagnostic}"
                );
                assert_eq!(fs::read(root.join("out/INFO.txt"))?, b"external");
                assert_eq!(fs::read(&recovery)?, b"larger winner");
                assert_eq!(Some(fs::metadata(&recovery)?.ino()), prior);
            }
            return Ok(());
        }
        let name = if step == 6 { "recovery" } else { "winner" };
        let backup = if (2..=6).contains(&step) {
            let file = stage_path(&root)?.join(name);
            let expected: &[u8] = if step == 2 { b"" } else { b"larger winner" };
            assert_eq!(fs::read(&file)?, expected);
            Some(fs::metadata(file)?.ino())
        } else {
            None
        };
        match advance(&root, &serde_json::from_str(&saved)?, &mut |_, _, _| {})? {
            Step::Checkpoint(next) => {
                payload = serde_json::to_string(&next)?;
                assert!(
                    store
                        .save_album_work("root", "merge", "in", "out", Some(&saved), &payload)
                        .await?
                );
                if let Some(inode) = backup {
                    assert_eq!(fs::metadata(stage_path(&root)?.join(name))?.ino(), inode);
                }
            }
            Step::Done(result) => {
                assert_eq!(step, 7);
                assert_eq!(result.action, AttachmentAction::ReplacedTarget);
                assert!(
                    store
                        .finish_album_work("root", "merge", "in", "out", &saved)
                        .await?
                );
            }
        }
    }
    let output = root.join("out/INFO.txt");
    assert_eq!(fs::metadata(&output)?.ino(), original);
    assert_eq!(fs::metadata(&output)?.mode() & 0o777, 0o640);
    assert_eq!(fs::read(&output)?, b"larger winner");
    assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
    assert!(
        store
            .album_work("root", "merge", "in", "out")
            .await?
            .is_none()
    );
    Ok(())
}

#[test]
fn nested_artwork_creation_tracks_exact_changes_and_never_follows_links() -> Result<()> {
    let (_temporary, root) = fixture()?;
    fs::create_dir_all(root.join("in/Scans/600dpi/Booklet"))?;
    fs::create_dir_all(root.join("out/scans/600DPI"))?;
    let path = "in/Scans/600dpi/Booklet/cover.jpg";
    fs::write(root.join(path), "first")?;
    let mut intent = plan(&root, path, AttachmentPolicy::Best)?;
    let mut changes = Vec::new();
    let outcome = loop {
        let mut capture = |path: &str, before: Option<EntryStamp>, after: Option<EntryStamp>| {
            changes.push((path.to_owned(), before.is_some(), after.is_some()));
        };
        match advance(&root, &intent, &mut capture)? {
            Step::Checkpoint(next) => intent = recovered(&next)?,
            Step::Done(result) => break result,
        }
    };
    assert_eq!(outcome.action, AttachmentAction::Moved);
    assert_eq!(outcome.target, "out/scans/600DPI/Booklet/cover.jpg");
    assert!(changes.contains(&(path.into(), true, false)));
    assert!(changes.contains(&(outcome.target.clone(), false, true)));
    assert!(changes.contains(&("out/scans/600DPI/Booklet".into(), false, true)));
    fs::write(root.join(path), "later import")?;
    assert_eq!(finish(&root, intent)?, outcome);
    assert_eq!(fs::read(root.join(path))?, b"later import");
    fs::rename(root.join("out/scans"), root.join("other"))?;
    symlink("../other", root.join("out/scans"))?;
    assert!(plan(&root, path, AttachmentPolicy::Best).is_err());
    assert_eq!(
        fs::read(root.join("other/600DPI/Booklet/cover.jpg"))?,
        b"first"
    );
    Ok(())
}

#[test]
fn replacement_or_extra_link_cannot_authorize_staged_removal() -> Result<()> {
    for replace in ["winner", "stage", "workspace", "ancestry", "extra_link"] {
        let (_temporary, root) = fixture()?;
        let intent = collision(&root, b"new", b"better", AttachmentPolicy::Best)?;
        let reserved = with_backup(&root, &intent)?;
        let staged = next(&root, &reserved)?;
        let stage = stage_path(&root)?;
        let slot = stage.join("attachment");
        let target = root.join("out/INFO.txt");
        match replace {
            "winner" => {
                fs::rename(&target, root.join("prior"))?;
                fs::write(&target, "better")?;
            }
            "stage" => {
                fs::rename(&slot, root.join("prior"))?;
                fs::write(&slot, "new")?;
            }
            "workspace" => {
                fs::rename(&stage, root.join("prior"))?;
                fs::create_dir(&stage)?;
                fs::set_permissions(&stage, Permissions::from_mode(0o700))?;
                fs::rename(root.join("prior/attachment"), &slot)?;
            }
            "ancestry" => {
                fs::rename(root.join("out"), root.join("prior"))?;
                fs::create_dir(root.join("out"))?;
                fs::rename(root.join("prior/INFO.txt"), &target)?;
                fs::rename(root.join("prior").join(stage.file_name().unwrap()), &stage)?;
            }
            _ => fs::hard_link(&slot, root.join("extra"))?,
        }
        assert!(finish(&root, staged).is_err(), "{replace}");
        assert_eq!(fs::read(&slot)?, b"new");
        assert_eq!(fs::read(&target)?, b"better");
    }
    Ok(())
}

#[test]
fn lost_exchange_receipt_continues_without_swapping_the_original_back() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let intent = collision(&root, b"winning file", b"old", AttachmentPolicy::Best)?;
    let original = fs::metadata(root.join("in/Info.txt"))?.ino();
    let reserved = with_backup(&root, &intent)?;
    let music = MusicRoot::open(&root)?;
    rustix::fs::renameat_with(
        music.directory("in")?,
        "Info.txt",
        music.directory("out")?,
        "INFO.txt",
        RenameFlags::EXCHANGE,
    )?;
    let outcome = finish(&root, reserved)?;
    assert_eq!(outcome.action, AttachmentAction::ReplacedTarget);
    assert_eq!(fs::metadata(root.join(outcome.target))?.ino(), original);
    assert!(!root.join("in/Info.txt").exists());
    assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
    Ok(())
}

#[test]
fn read_denied_is_a_filesystem_error_and_cannot_trigger_a_size_decision() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let (_temporary, root) = fixture()?;
    let target = root.join("out/cover.png");
    fs::write(&target, "protected")?;
    fs::write(root.join("in/cover.png"), "much larger source")?;
    fs::set_permissions(&target, Permissions::from_mode(0o000))?;
    let intent = plan(&root, "in/cover.png", AttachmentPolicy::Best)?;
    let error = finish(&root, intent).unwrap_err();
    assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::ACCESS));
    fs::set_permissions(&target, Permissions::from_mode(0o600))?;
    assert_eq!(fs::read(&target)?, b"protected");
    assert_eq!(fs::read(root.join("in/cover.png"))?, b"much larger source");
    Ok(())
}

#[test]
fn safe_numbering_trims_only_whole_characters_and_skips_symlinks() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let long = format!("{}.txt", "音".repeat(83));
    let input = format!("in/{long}");
    fs::write(root.join(&input), "original")?;
    symlink("../foreign", root.join("out").join(&long))?;
    let result = finish(&root, plan(&root, &input, AttachmentPolicy::Best)?)?;
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert_eq!(result.target, format!("out/{} (2).txt", "音".repeat(82)));
    assert_eq!(fs::read(root.join(result.target))?, b"original");
    assert!(root.join("out").join(long).is_symlink());
    assert!(!root.join("foreign").exists());
    Ok(())
}

#[test]
fn occupied_after_capture_is_preserved_and_renamed_target_is_never_replaced() -> Result<()> {
    let (_temporary, root) = fixture()?;
    fs::write(root.join("in/note.txt"), "important source")?;
    let intent = plan(&root, "in/note.txt", AttachmentPolicy::Best)?;
    fs::write(root.join("out/note.txt"), "new arrival")?;
    let planned = next(&root, &intent)?;
    assert_eq!(planned.target_path(), "out/note (2).txt");
    fs::write(root.join(planned.target_path()), "another arrival")?;
    assert!(finish(&root, planned).is_err());
    assert_eq!(fs::read(root.join("out/note.txt"))?, b"new arrival");
    assert_eq!(fs::read(root.join("out/note (2).txt"))?, b"another arrival");
    assert_eq!(fs::read(root.join("in/note.txt"))?, b"important source");
    Ok(())
}

#[test]
fn lock_contention_never_downgrades_to_corrupt_or_empty() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let intent = collision(&root, b"large new content", b"old", AttachmentPolicy::Best)?;
    let file = File::open(root.join("out/INFO.txt"))?;
    flock(&file, FlockOperation::LockExclusive)?;
    assert!(finish(&root, intent.clone()).unwrap_err().is::<MoveBusy>());
    assert_eq!(fs::read(root.join("in/Info.txt"))?, b"large new content");
    assert_eq!(fs::read(root.join("out/INFO.txt"))?, b"old");
    flock(&file, FlockOperation::Unlock)?;
    let reserved = with_backup(&root, &intent)?;
    let staged = next(&root, &reserved)?;
    let file = File::open(stage_path(&root)?.join("attachment"))?;
    flock(&file, FlockOperation::LockExclusive)?;
    assert!(finish(&root, staged.clone()).unwrap_err().is::<MoveBusy>());
    flock(&file, FlockOperation::Unlock)?;
    assert_eq!(
        finish(&root, staged)?.action,
        AttachmentAction::ReplacedTarget
    );
    Ok(())
}

#[test]
fn mount_root_and_empty_cleanup_recheck_every_ancestor_and_preserve_unknowns() -> Result<()> {
    let (_temporary, root) = fixture()?;
    fs::create_dir_all(root.join("in/Scans/600dpi"))?;
    fs::create_dir(root.join("in/Covers"))?;
    fs::write(root.join("in/track.wav"), "audio")?;
    let inventory = inventory(&root, "in")?;
    let plan = cleanup_plan(&root, &inventory)?;
    fs::rename(root.join("in/track.wav"), root.join("out/track.wav"))?;
    fs::write(root.join("in/unknown.bin"), "keep")?;
    symlink("../out/track.wav", root.join("in/alias.wav"))?;
    let mut protected = plan.clone();
    protected.protect(&["in/Scans/600dpi".into()]);
    cleanup(&root, &protected, &mut |_, _, _| {})?;
    assert!(root.join("in/Scans/600dpi").exists());
    assert!(!root.join("in/Covers").exists());
    fs::rename(root.join("in/Scans"), root.join("elsewhere"))?;
    fs::create_dir_all(root.join("in/Scans/600dpi"))?;
    assert!(cleanup(&root, &plan, &mut |_, _, _| {}).is_err());
    assert!(root.join("in/Scans/600dpi").exists());
    assert!(root.join("in/alias.wav").is_symlink());
    assert_eq!(fs::read(root.join("in/unknown.bin"))?, b"keep");
    Ok(())
}

#[test]
fn restored_checkpoint_keeps_the_mount_and_every_album_ancestor_pinned() -> Result<()> {
    let (_temporary, root) = fixture()?;
    fs::create_dir(root.join("in/disc"))?;
    let mut saved = Directory::capture_at(&root, "in/disc")?;
    let mount = saved.ancestors.len() - 3;
    saved.ancestors[0].inode ^= 1;
    saved.verify(&root)?;
    for index in mount..saved.ancestors.len() {
        let mut changed = saved.clone();
        changed.ancestors[index].inode ^= 1;
        assert!(changed.verify(&root).is_err());
    }
    cleanup(&root, &Cleanup(vec![saved]), &mut |_, _, _| {})?;
    assert!(!root.join("in/disc").exists());
    Ok(())
}

#[test]
fn empty_album_cleanup_is_bottom_up_and_idempotent() -> Result<()> {
    let (_temporary, root) = fixture()?;
    fs::create_dir_all(root.join("in/Scans/600dpi/Booklets"))?;
    fs::write(root.join("in/track.wav"), "audio")?;
    let inventory = inventory(&root, "in")?;
    let plan = cleanup_plan(&root, &inventory)?;
    let saved: Cleanup = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
    fs::rename(root.join("in/track.wav"), root.join("out/track.wav"))?;
    cleanup(&root, &saved, &mut |_, _, _| {})?;
    cleanup(&root, &saved, &mut |_, _, _| {})?;
    assert!(!root.join("in").exists());
    Ok(())
}

#[test]
fn input_proof_accepts_permission_changes_but_refuses_restored_mtime_edit() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let path = "in/input.txt";
    let file = root.join(path);
    fs::write(&file, "first")?;
    let original = fs::metadata(&file)?.modified()?;
    let input = Input::capture(&root, path, &identity(&root, path)?)?;
    fs::set_permissions(&file, Permissions::from_mode(0o600))?;
    input.verify(&root, path)?;
    fs::write(&file, "other")?;
    File::open(&file)?.set_modified(original)?;
    assert!(input.verify(&root, path).is_err());
    Ok(())
}

#[test]
fn unsupported_image_decodes_preserve_both_even_for_best() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let unsupported = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic";
    fs::write(root.join("in/cover.heic"), unsupported)?;
    fs::write(root.join("out/cover.heic"), "original")?;
    let result = finish(&root, plan(&root, "in/cover.heic", AttachmentPolicy::Best)?)?;
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert!(result.message.unwrap().contains("quality"));
    assert_eq!(fs::read(root.join(result.target))?, unsupported);
    assert_eq!(fs::read(root.join("out/cover.heic"))?, b"original");
    Ok(())
}

#[test]
fn best_requires_a_decodable_winner_unless_image_digests_match() -> Result<()> {
    for other in ["bad", "damaged", "much larger", "invalid"] {
        let (_temporary, root) = fixture()?;
        fs::write(root.join("in/cover.png"), "invalid")?;
        fs::write(root.join("out/cover.png"), other)?;
        let result = finish(&root, plan(&root, "in/cover.png", AttachmentPolicy::Best)?)?;
        if other == "invalid" {
            assert_eq!(result.action, AttachmentAction::Deduplicated);
            assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
        } else {
            assert_eq!(result.action, AttachmentAction::Renamed);
            assert_eq!(result.target, "out/cover (2).png");
            assert!(result.message.unwrap().contains("image"));
            assert_eq!(fs::read(root.join(result.target))?, b"invalid");
        }
        assert_eq!(fs::read_to_string(root.join("out/cover.png"))?, other);
    }
    Ok(())
}

#[test]
fn valid_image_beats_larger_damaged_image() -> Result<()> {
    let (_temporary, root) = fixture()?;
    let image = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAABIAAAAaCAIAAAA1/5ttAAAACXBIWXMAAAABAAAAAQBPJcTW",
        "AAAAHElEQVR4nGP8w0AOYCFL16i2UW2j2ka1jWojAAChfgFiXdbFvAAAAABJRU5ErkJggg=="
    ))?;
    let mut broken = image.clone();
    let image_data = broken
        .windows(4)
        .position(|chunk| chunk == b"IDAT")
        .context("PNG image data")?
        + 4;
    broken[image_data] ^= 0xff;
    broken.extend_from_slice(b"larger");
    fs::write(root.join("in/cover.png"), &image)?;
    fs::write(root.join("out/cover.png"), &broken)?;
    let result = finish(&root, plan(&root, "in/cover.png", AttachmentPolicy::Best)?)?;
    assert_eq!(result.action, AttachmentAction::ReplacedTarget);
    assert!(
        result
            .message
            .as_deref()
            .unwrap()
            .ends_with("decodable image")
    );
    assert_eq!(result.target, "out/cover.png");
    assert_eq!(fs::read(root.join(result.target))?, image);
    assert!(!root.join("in/cover.png").exists());
    assert_eq!(fs::read_dir(root.join("out"))?.count(), 1);
    Ok(())
}
