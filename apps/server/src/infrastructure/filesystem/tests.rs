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
    assert_eq!(apply(&root, &shared)?.status, ItemStatus::Updated);
    assert_eq!(fs::read(root.join("old.lrc"))?, b"lyrics");
    assert_eq!(fs::read(root.join("old.m4A"))?, b"other track");
    assert!(!root.join("Artist - Title.lrc").exists());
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
