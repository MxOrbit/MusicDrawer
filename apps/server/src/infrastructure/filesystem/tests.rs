use std::fs::{self, File};
use std::os::unix::fs::symlink;

use super::*;
use crate::domain::organization::valid_template;

fn media() -> Media {
    Media {
        title: Some("Title".into()),
        artist: Some("Artist".into()),
        ..Media::default()
    }
}

fn intent(root: &Path, path: &str) -> Result<Intent> {
    let Decision::Move(intent) = prepare(root, path, &media(), &RenameOptions::default())? else {
        anyhow::bail!("expected a move for {path}");
    };
    Ok(intent)
}

fn done(decision: Decision) -> JobItem {
    match decision {
        Decision::Done(item) => item,
        other => panic!("expected a terminal result, got {other:?}"),
    }
}

#[test]
fn renames_pair_and_replays_serialized_intent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("album"))?;
    fs::write(root.join("album/old.FLAC"), b"audio")?;
    fs::write(root.join("album/old.LrC"), b"lyrics")?;
    let plan = intent(&root, "album/old.FLAC")?;
    assert!(root.join("album/old.FLAC").exists());
    let plan: Intent = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
    assert!(plan.activity(&root).is_ok());

    for _ in 0..2 {
        let item = apply(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.actual_path, "album/Artist - Title.FLAC");
        assert_eq!(item.media, Some(media()));
    }
    assert_eq!(fs::read(root.join("album/Artist - Title.FLAC"))?, b"audio");
    assert_eq!(fs::read(root.join("album/Artist - Title.lrc"))?, b"lyrics");
    assert!(!root.join("album/old.FLAC").exists());
    assert!(!root.join("album/old.LrC").exists());
    assert!(plan.activity(&root).is_err());
    assert_eq!(
        done(prepare(
            &root,
            "album/Artist - Title.FLAC",
            &media(),
            &RenameOptions::default()
        )?)
        .status,
        ItemStatus::Unchanged
    );
    Ok(())
}

#[test]
fn reports_missing_tags_and_sanitizes_the_selected_template() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    let mut metadata = Media {
        album: Some("Album".into()),
        title: Some(" ".into()),
        track: Some(0),
        ..Media::default()
    };
    let options = RenameOptions::default();
    let missing = done(prepare(&root, "old.mp3", &metadata, &options)?);
    assert_eq!(missing.status, ItemStatus::Skipped);
    assert_eq!(missing.reason.as_deref(), Some("missing_tags"));
    assert_eq!(missing.missing, ["track", "title"]);
    metadata.title = Some("../A:B/歌?".into());
    metadata.track = Some(7);
    let Decision::Move(plan) = prepare(&root, "old.mp3", &metadata, &options)? else {
        anyhow::bail!("expected a move");
    };
    assert_eq!(apply(&root, &plan)?.actual_path, "07 - .._A_B_歌_.mp3");

    for invalid in [
        "{unknown}",
        "{track",
        "{title}}",
        "{{title}}",
        "../{title}",
        "  .. ",
    ] {
        assert!(!valid_template(invalid), "{invalid:?}");
    }
    for valid in ["{title}", "{album} [{artist}] {track} - {title}", "fixed"] {
        assert!(valid_template(valid), "{valid:?}");
    }
    Ok(())
}

#[test]
fn resumes_either_partial_pair() -> Result<()> {
    for audio_first in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("old.mp3"), b"audio")?;
        fs::write(root.join("old.lrc"), b"lyrics")?;
        let plan = intent(&root, "old.mp3")?;
        if audio_first {
            fs::rename(root.join("old.mp3"), root.join("Artist - Title.mp3"))?;
        } else {
            fs::rename(root.join("old.lrc"), root.join("Artist - Title.lrc"))?;
        }
        let item = apply(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(fs::read(root.join("Artist - Title.mp3"))?, b"audio");
        assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"lyrics");
    }
    Ok(())
}

#[test]
fn reports_partial_collision_and_can_finish_after_it_clears() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    fs::write(root.join("old.lrc"), b"lyrics")?;
    let plan = intent(&root, "old.mp3")?;
    fs::rename(root.join("old.mp3"), root.join("Artist - Title.mp3"))?;
    fs::write(root.join("Artist - Title.lrc"), b"other lyrics")?;
    let item = apply(&root, &plan)?;
    assert_eq!(item.status, ItemStatus::Failed);
    assert_eq!(item.reason.as_deref(), Some("rename_incomplete"));
    assert_eq!(item.actual_path, "Artist - Title.mp3");
    assert_eq!(fs::read(root.join("old.lrc"))?, b"lyrics");
    assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"other lyrics");

    fs::remove_file(root.join("Artist - Title.lrc"))?;
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
    assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"lyrics");
    Ok(())
}

#[test]
fn checks_both_destinations_before_moving_either_entry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    fs::write(root.join("old.lrc"), b"lyrics")?;
    let plan = intent(&root, "old.mp3")?;
    for path in ["Artist - Title.mp3", "Artist - Title.lrc"] {
        symlink("missing", root.join(path))?;
        let planned = done(prepare(
            &root,
            "old.mp3",
            &media(),
            &RenameOptions::default(),
        )?);
        assert_eq!(planned.reason.as_deref(), Some("destination_exists"));
        let item = apply(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Skipped);
        assert_eq!(item.reason.as_deref(), Some("destination_exists"));
        assert_eq!(item.actual_path, "old.mp3");
        assert_eq!(fs::read_link(root.join(path))?, Path::new("missing"));
        assert_eq!(fs::read(root.join("old.lrc"))?, b"lyrics");
        assert_eq!(fs::read(root.join("old.mp3"))?, b"audio");
        fs::remove_file(root.join(path))?;
    }
    Ok(())
}

#[test]
fn multilingual_rename_locks_the_last_lyric_and_recovers_only_remaining_entries() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let audio = "简单爱.flac";
    fs::write(root.join(audio), b"audio")?;
    let suffixes = [".en.sRt", ".lrc", ".zh-Hant.ass", ".繁体.VTT"];
    for suffix in suffixes {
        fs::write(root.join(format!("简单爱{suffix}")), suffix)?;
    }
    fs::write(root.join("简单爱 (Live).lrc"), b"other")?;
    let plan: Intent = serde_json::from_slice(&serde_json::to_vec(&intent(&root, audio)?)?)?;
    assert_eq!(plan.affected_paths("").len(), 10);
    let locked = File::open(root.join("简单爱.繁体.VTT"))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let error = apply(&root, &plan).unwrap_err();
    assert_eq!(activity::busy_path(&error), Some("简单爱.繁体.VTT"));
    assert!(root.join(audio).exists());
    assert!(!root.join(plan.target_path()).exists());
    flock(&locked, FlockOperation::Unlock)?;
    fs::rename(root.join(audio), root.join(plan.target_path()))?;
    fs::rename(root.join("简单爱.lrc"), root.join("Artist - Title.lrc"))?;
    let occupied = root.join("Artist - Title.繁体.VTT");
    fs::write(&occupied, b"external")?;
    let pending = reconcile(&root, &plan).unwrap_err();
    assert!(pending.is::<merge_audio::Incomplete>());
    assert!(root.join("简单爱.en.sRt").exists());
    assert!(!plan.retire_unpublished(&root)?);
    let error = apply_checkpointed(&root, &plan, None, &mut |_| unreachable!()).unwrap_err();
    assert!(error.is::<merge_audio::Incomplete>());
    assert!(root.join("简单爱.en.sRt").exists());
    assert_eq!(fs::read(&occupied)?, b"external");
    fs::remove_file(occupied)?;
    assert_eq!(reconcile(&root, &plan)?.status, ItemStatus::Updated);
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
    for suffix in suffixes {
        assert!(!root.join(format!("简单爱{suffix}")).exists());
        assert_eq!(
            fs::read_to_string(root.join(format!("Artist - Title{suffix}")))?,
            suffix
        );
    }
    assert_eq!(fs::read(root.join("简单爱 (Live).lrc"))?, b"other");
    Ok(())
}

#[test]
fn stale_language_owner_and_untrusted_serialized_suffix_never_move_the_audio() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("song.wav"), b"audio")?;
    fs::write(root.join("song.zh.lrc"), b"zh")?;
    fs::write(root.join("song.en.lrc"), b"en")?;
    let plan = intent(&root, "song.wav")?;
    let mut payload = serde_json::to_value(&plan)?;
    for invalid in [
        "../escape.lrc",
        "Artist - Title.fr.lrc",
        "Artist - Title.en.srt",
    ] {
        payload["lyrics"][0]["destination"] = invalid.into();
        assert!(apply(&root, &serde_json::from_value(payload.clone())?).is_err());
    }
    fs::write(root.join("Artist - Title.en.flac"), b"external")?;
    assert_eq!(
        apply(&root, &plan)?.reason.as_deref(),
        Some("lyrics_conflict")
    );
    fs::remove_file(root.join("Artist - Title.en.flac"))?;
    fs::write(root.join("song.en.flac"), b"literal stem")?;
    assert_eq!(
        apply(&root, &plan)?.reason.as_deref(),
        Some("lyrics_conflict")
    );
    let current = intent(&root, "song.wav")?;
    assert_eq!(current.lyrics.len(), 1);
    assert_eq!(apply(&root, &current)?.status, ItemStatus::Updated);
    assert_eq!(fs::read(root.join("song.en.lrc"))?, b"en");
    assert_eq!(fs::read(root.join("Artist - Title.zh.lrc"))?, b"zh");
    Ok(())
}

#[test]
fn legacy_null_and_single_lyric_records_replay_without_new_evidence() -> Result<()> {
    for attached in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("old.mp3"), b"audio")?;
        if attached {
            fs::write(root.join("old.LRC"), b"lyrics")?;
        }
        let mut old = serde_json::to_value(intent(&root, "old.mp3")?)?;
        if attached {
            old["lyrics"].as_object_mut().unwrap().remove("changed");
            if root.join("old.lrc").exists() {
                old["lyrics"]["source"] = "old.lrc".into();
            }
        } else {
            assert!(old["lyrics"].is_null());
        }
        let plan = serde_json::from_value(old)?;
        fs::rename(root.join("old.mp3"), root.join("Artist - Title.mp3"))?;
        assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
        assert_eq!(root.join("Artist - Title.lrc").exists(), attached);
    }
    Ok(())
}

#[test]
fn published_legacy_pair_recovers_only_the_checkpointed_bare_lyric() -> Result<()> {
    for terminal in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("Old.wav"), b"audio")?;
        fs::write(root.join("Old.lrc"), b"original")?;
        let mut payload = serde_json::to_value(intent(&root, "Old.wav")?)?;
        payload["lyrics"].as_object_mut().unwrap().remove("changed");
        payload["audio"].as_object_mut().unwrap().remove("changed");
        let old: Intent = serde_json::from_value(payload)?;
        fs::write(root.join("Old.en.lrc"), b"translation")?;
        fs::write(root.join("Old.zh.vtt"), b"subtitle")?;
        assert_eq!(
            apply(&root, &old)?.reason.as_deref(),
            Some("lyrics_conflict")
        );
        let original = identity(&root, "Old.lrc")?;
        fs::rename(root.join("Old.wav"), root.join(old.target_path()))?;
        fs::write(root.join("Artist - Title.fr.ass"), b"foreign")?;
        fs::rename(root.join("Old.lrc"), root.join("original"))?;
        fs::write(root.join("Old.lrc"), b"original")?;
        assert!(
            reconcile(&root, &old)
                .unwrap_err()
                .is::<merge_audio::Incomplete>()
        );
        assert!(!root.join("Artist - Title.lrc").exists());
        assert_eq!(fs::read(root.join("Old.lrc"))?, b"original");
        fs::remove_file(root.join("Old.lrc"))?;
        fs::rename(root.join("original"), root.join("Old.lrc"))?;
        let item = if terminal {
            reconcile(&root, &old)?
        } else {
            apply(&root, &old)?
        };
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(identity(&root, "Artist - Title.lrc")?, original);
        assert_eq!(fs::read(root.join("Old.en.lrc"))?, b"translation");
        assert_eq!(fs::read(root.join("Old.zh.vtt"))?, b"subtitle");
        assert_eq!(fs::read(root.join("Artist - Title.fr.ass"))?, b"foreign");
        assert_eq!(reconcile(&root, &old)?.status, ItemStatus::Updated);
    }
    Ok(())
}

#[test]
fn shared_rename_and_archive_replan_if_audio_changes_during_staging() -> Result<()> {
    for archive in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("out"))?;
        let source = root.join("Old.wav");
        fs::write(&source, b"New")?;
        fs::write(root.join("Old.mp3"), b"peer")?;
        fs::write(root.join("Old.en.lrc"), b"translation")?;
        fs::write(root.join("Old.zh.vtt"), b"subtitle")?;
        let original = identity(&root, "Old.wav")?;
        let mtime = fs::metadata(&source)?.modified()?;
        let edit = || -> Result<()> {
            fs::write(&source, b"Bad")?;
            File::options()
                .write(true)
                .open(&source)?
                .set_modified(mtime)?;
            assert_eq!(identity(&root, "Old.wav")?, original);
            Ok(())
        };
        if archive {
            let archive::Decision::Move(plan) = archive::prepare_target(
                &root,
                "Old.wav",
                &media(),
                "out",
                "out/New.wav",
                &original,
            )?
            else {
                anyhow::bail!("expected archive plan");
            };
            let mut payload = None;
            let error = archive::apply_checkpointed(&root, &plan, None, &mut |next| {
                payload = Some(serde_json::to_vec(next)?);
                edit()
            })
            .unwrap_err();
            assert!(error.is::<ReadChanged>(), "{error:#}");
            let staged: archive::Intent = serde_json::from_slice(&payload.unwrap())?;
            assert!(staged.activity(&root)?.1);
            assert!(staged.retire_unpublished(&root)?);
            assert_eq!(fs::read_dir(root.join("out"))?.count(), 0);
        } else {
            let mut tags = media();
            tags.title = Some("New".into());
            let options = RenameOptions {
                loose_template: "{title}".into(),
                ..RenameOptions::default()
            };
            let Decision::Move(plan) =
                prepare_checked(&root, "Old.wav", &tags, &options, &original)?
            else {
                anyhow::bail!("expected rename plan");
            };
            assert_eq!(plan.target_path(), "New.wav");
            let mut payload = None;
            let error = apply_checkpointed(&root, &plan, None, &mut |next| {
                payload = Some(serde_json::to_vec(next)?);
                edit()
            })
            .unwrap_err();
            assert!(error.is::<ReadChanged>(), "{error:#}");
            let staged: Intent = serde_json::from_slice(&payload.unwrap())?;
            assert!(staged.activity(&root)?.1);
            assert!(staged.retire_unpublished(&root)?);
        }
        assert_eq!(fs::read(&source)?, b"Bad");
        assert_eq!(fs::read(root.join("Old.mp3"))?, b"peer");
        assert_eq!(fs::read(root.join("Old.en.lrc"))?, b"translation");
        assert_eq!(fs::read(root.join("Old.zh.vtt"))?, b"subtitle");
        assert_eq!(fs::read_dir(&root)?.count(), 5);
    }
    Ok(())
}

#[test]
fn changed_lyric_with_restored_mtime_and_size_never_moves_other_inputs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("song.wav"), b"audio")?;
    fs::write(root.join("song.zh.lrc"), b"present")?;
    let variant = root.join("song.en.vtt");
    fs::write(&variant, b"old lyrics")?;
    let original_time = fs::metadata(&variant)?.modified()?;
    let original = identity(&root, "song.en.vtt")?;
    let plan = intent(&root, "song.wav")?;
    fs::write(&variant, b"new lyrics")?;
    File::options()
        .write(true)
        .open(&variant)?
        .set_modified(original_time)?;
    assert_eq!(identity(&root, "song.en.vtt")?, original);
    assert!(plan.activity(&root)?.1);
    let result = apply(&root, &plan)?;
    assert_eq!(result.reason.as_deref(), Some("rename_conflict"));
    assert!(root.join("song.wav").exists());
    assert!(!root.join(plan.target_path()).exists());
    assert_eq!(fs::read(&variant)?, b"new lyrics");
    assert_eq!(fs::read(root.join("song.zh.lrc"))?, b"present");
    Ok(())
}

#[test]
fn fresh_plan_retires_only_unpublished_private_lyrics_after_audio_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("song.wav"), b"audio")?;
    fs::write(root.join("song.mp3"), b"peer")?;
    fs::write(root.join("song.zh.lrc"), b"zh")?;
    fs::write(root.join("song.en.vtt"), b"en")?;
    let initial = intent(&root, "song.wav")?;
    let mut checkpoint = None;
    let error = apply_checkpointed(&root, &initial, None, &mut |staged| {
        checkpoint = Some(staged.clone());
        anyhow::bail!("interrupt before publication")
    })
    .unwrap_err();
    assert!(error.is::<merge_audio::CheckpointError>());
    let staged = checkpoint.unwrap();
    assert_eq!(fs::read_dir(&root)?.count(), 6);
    fs::write(root.join("song.wav"), b"edited audio")?;
    assert!(staged.activity(&root)?.1);
    assert!(staged.retire_unpublished(&root)?);
    assert_eq!(fs::read_dir(&root)?.count(), 4);
    assert_eq!(fs::read(root.join("song.wav"))?, b"edited audio");
    assert_eq!(fs::read(root.join("song.zh.lrc"))?, b"zh");
    assert_eq!(fs::read(root.join("song.en.vtt"))?, b"en");
    Ok(())
}

#[test]
fn keeps_shared_lyrics_and_rechecks_ownership_on_replay() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    fs::write(root.join("old.lrc"), b"lyrics")?;
    let exclusive = intent(&root, "old.mp3")?;
    fs::write(root.join("old.m4A"), b"other track")?;
    let item = apply(&root, &exclusive)?;
    assert_eq!(item.status, ItemStatus::Skipped);
    assert_eq!(item.reason.as_deref(), Some("lyrics_conflict"));
    assert_eq!(item.actual_path, "old.mp3");

    let shared = intent(&root, "old.mp3")?;
    let original = identity(&root, "old.lrc")?;
    let mut saved = None;
    assert_eq!(
        apply_checkpointed(&root, &shared, None, &mut |next| {
            saved = Some(serde_json::to_vec(next)?);
            Ok(())
        })?
        .status,
        ItemStatus::Updated
    );
    let checkpoint = serde_json::from_slice(&saved.unwrap())?;
    assert_eq!(reconcile(&root, &checkpoint)?.status, ItemStatus::Updated);
    assert_eq!(fs::read(root.join("old.lrc"))?, b"lyrics");
    assert_eq!(fs::read(root.join("old.m4A"))?, b"other track");
    assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"lyrics");
    assert!(!identity(&root, "Artist - Title.lrc")?.same_file(&original));
    Ok(())
}

#[test]
fn rejects_traversal_symlinks_and_changed_ancestors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("album"))?;
    fs::write(root.join("album/old.mp3"), b"audio")?;
    let plan = intent(&root, "album/old.mp3")?;

    fs::rename(root.join("album"), root.join("saved"))?;
    symlink("saved", root.join("album"))?;
    symlink("saved/old.mp3", root.join("symlink.mp3"))?;
    for path in [
        "/saved/old.mp3",
        "saved//old.mp3",
        "saved/./old.mp3",
        "saved/../old.mp3",
        "saved\\old.mp3",
        "album/old.mp3",
        "symlink.mp3",
    ] {
        assert_eq!(
            done(prepare(&root, path, &media(), &RenameOptions::default())?).status,
            ItemStatus::Failed,
            "{path:?}",
        );
    }
    for _ in 0..2 {
        let item = apply(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Failed);
        assert_eq!(item.reason.as_deref(), Some("rename_conflict"));
        assert!(item.actual_path.is_empty());
        assert_eq!(fs::read(root.join("saved/old.mp3"))?, b"audio");
        if root.join("album").is_symlink() {
            fs::remove_file(root.join("album"))?;
            fs::create_dir(root.join("album"))?;
            fs::rename(root.join("saved/old.mp3"), root.join("album/old.mp3"))?;
            // Leave the original inode accessible at another path too, without a second link.
            fs::write(root.join("saved/old.mp3"), b"audio")?;
        }
    }
    assert_eq!(fs::read(root.join("album/old.mp3"))?, b"audio");
    assert!(!root.join("album/Artist - Title.mp3").exists());
    Ok(())
}

#[test]
fn replay_preserves_same_inode_collision_and_rejects_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"old audio")?;
    let file = File::open(root.join("old.mp3"))?;
    let observed = FileIdentity::from_file(&file)?;
    assert_eq!(identity(&root, "old.mp3")?, observed);
    let plan = intent(&root, "old.mp3")?;
    let dest = root.join("Artist - Title.mp3");
    fs::hard_link(root.join("old.mp3"), &dest)?;
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Failed);
    assert_eq!(
        done(prepare(
            &root,
            "old.mp3",
            &media(),
            &RenameOptions::default()
        )?)
        .reason
        .as_deref(),
        Some("destination_exists")
    );
    assert_eq!(fs::read(&dest)?, b"old audio");
    assert_eq!(fs::read(root.join("old.mp3"))?, b"old audio");
    fs::remove_file(&dest)?;

    fs::rename(root.join("old.mp3"), root.join("saved.mp3"))?;
    fs::write(root.join("old.mp3"), b"new audio")?;
    let checked = done(prepare_checked(
        &root,
        "old.mp3",
        &media(),
        &RenameOptions::default(),
        &observed,
    )?);
    assert_eq!(checked.reason.as_deref(), Some("rename_conflict"));
    let replay = apply(&root, &plan)?;
    assert_eq!(replay.reason.as_deref(), Some("rename_conflict"));
    assert_eq!(fs::read(root.join("old.mp3"))?, b"new audio");
    assert!(!dest.exists());
    Ok(())
}

#[test]
fn renames_one_entry_of_an_existing_hard_link() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    fs::hard_link(root.join("old.mp3"), root.join("retained.mp3"))?;
    let original = identity(&root, "old.mp3")?;
    assert_eq!(
        FileIdentity::from_file(&File::open(root.join("old.mp3"))?)?,
        original
    );
    let Decision::Move(plan) = prepare_checked(
        &root,
        "old.mp3",
        &media(),
        &RenameOptions::default(),
        &original,
    )?
    else {
        anyhow::bail!("a hard link at another name should not block renaming");
    };
    let item = apply(&root, &plan)?;
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(identity(&root, "retained.mp3")?, original);
    assert_eq!(identity(&root, &item.actual_path)?, original);
    assert!(!root.join("old.mp3").exists());
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn rename_yields_without_moving_audio_or_lyrics_when_directory_is_locked() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("album"))?;
    fs::write(root.join("album/old.flac"), b"audio")?;
    fs::write(root.join("album/old.lrc"), b"lyrics")?;
    let plan = intent(&root, "album/old.flac")?;
    for path in ["album", "album/old.flac", "album/old.lrc"] {
        let locker = File::open(root.join(path))?;
        rustix::fs::flock(&locker, rustix::fs::FlockOperation::LockExclusive)?;
        assert!(apply(&root, &plan).unwrap_err().is::<activity::MoveBusy>());
        assert_eq!(fs::read(root.join("album/old.flac"))?, b"audio");
        assert_eq!(fs::read(root.join("album/old.lrc"))?, b"lyrics");
        rustix::fs::flock(&locker, rustix::fs::FlockOperation::Unlock)?;
    }
    assert!(reconcile(&root, &plan).unwrap_err().is::<UnpublishedMove>());
    assert_eq!(fs::read(root.join("album/old.flac"))?, b"audio");
    assert_eq!(fs::read(root.join("album/old.lrc"))?, b"lyrics");
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
    assert_eq!(reconcile(&root, &plan)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn move_can_request_a_new_plan_for_an_in_place_edit_but_not_a_replaced_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let track = root.join("old.flac");
    fs::write(&track, b"audio")?;
    let plan = intent(&root, "old.flac")?;
    assert!(!plan.activity(&root)?.1);
    fs::write(&track, b"edited in place")?;
    assert!(plan.activity(&root)?.1);
    fs::write(root.join("replacement"), b"different file")?;
    fs::rename(root.join("replacement"), track)?;
    assert!(plan.activity(&root).is_err());
    Ok(())
}
