use std::fs::{self, File};
use std::os::unix::fs::symlink;

use super::*;
use merge_audio::{Intent, Plan};

fn media() -> Media {
    Media {
        title: Some("Title".into()),
        artist: Some("Artist".into()),
        ..Media::default()
    }
}

fn renamed_target(path: &str) -> String {
    let directory = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let extension = Path::new(path).extension().unwrap().to_str().unwrap();
    relative_path(directory, &format!("Artist - Title.{extension}"))
}

fn prepare(root: &Path, path: &str) -> Result<Plan> {
    merge_audio::prepare(
        root,
        path,
        &media(),
        "",
        &renamed_target(path),
        &identity(root, path)?,
    )
}

fn intent(root: &Path, path: &str) -> Result<Intent> {
    let Plan::Ready(intent) = prepare(root, path)? else {
        anyhow::bail!("expected a move for {path}");
    };
    Ok(*intent)
}

pub(super) fn apply_exclusive(root: &Path, intent: &Intent) -> Result<JobItem> {
    merge_audio::apply(root, intent, None, &mut |_| {
        panic!("unexpected shared lyric stage")
    })
}

pub(super) fn done(plan: Plan) -> JobItem {
    match plan {
        Plan::Done(item) => item,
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
        let item = apply_exclusive(&root, &plan)?;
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
        done(prepare(&root, "album/Artist - Title.FLAC")?).status,
        ItemStatus::Unchanged
    );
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
        let item = apply_exclusive(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(fs::read(root.join("Artist - Title.mp3"))?, b"audio");
        assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"lyrics");
    }
    Ok(())
}

#[test]
fn a_replaced_lyric_after_publication_preserves_the_pair_for_review() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("old.mp3"), b"audio")?;
    fs::write(root.join("old.lrc"), b"lyrics")?;
    let plan = intent(&root, "old.mp3")?;
    fs::rename(root.join("old.mp3"), root.join("Artist - Title.mp3"))?;
    fs::rename(root.join("old.lrc"), root.join("Artist - Title.lrc"))?;
    fs::rename(root.join("Artist - Title.lrc"), root.join("saved.lrc"))?;
    fs::write(root.join("Artist - Title.lrc"), b"external lyrics")?;

    let error = apply_exclusive(&root, &plan).unwrap_err();
    assert!(error.is::<super::PublicationUnverified>(), "{error:#}");
    assert_eq!(fs::read(root.join("Artist - Title.mp3"))?, b"audio");
    assert_eq!(
        fs::read(root.join("Artist - Title.lrc"))?,
        b"external lyrics"
    );
    assert_eq!(fs::read(root.join("saved.lrc"))?, b"lyrics");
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
    let item = apply_exclusive(&root, &plan)
        .unwrap_err()
        .downcast::<merge_audio::Incomplete>()?
        .item;
    assert_eq!(item.status, ItemStatus::Failed);
    assert_eq!(item.reason.as_deref(), Some("archive_incomplete"));
    assert_eq!(item.actual_path, "Artist - Title.mp3");
    assert_eq!(fs::read(root.join("old.lrc"))?, b"lyrics");
    assert_eq!(fs::read(root.join("Artist - Title.lrc"))?, b"other lyrics");

    fs::remove_file(root.join("Artist - Title.lrc"))?;
    assert_eq!(apply_exclusive(&root, &plan)?.status, ItemStatus::Updated);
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
        let replanned = intent(&root, "old.mp3")?;
        assert_eq!(replanned.target_path(), "Artist - Title (2).mp3");
        assert_eq!(
            replanned.lyric_target().as_deref(),
            Some("Artist - Title (2).lrc")
        );
        let item = apply_exclusive(&root, &plan)?;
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
    assert_eq!(plan.affected_paths().len(), 10);
    let locked = File::open(root.join("简单爱.繁体.VTT"))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let error = apply_exclusive(&root, &plan).unwrap_err();
    assert_eq!(activity::busy_path(&error), Some("简单爱.繁体.VTT"));
    assert!(root.join(audio).exists());
    assert!(!root.join(plan.target_path()).exists());
    flock(&locked, FlockOperation::Unlock)?;
    fs::rename(root.join(audio), root.join(plan.target_path()))?;
    fs::rename(root.join("简单爱.lrc"), root.join("Artist - Title.lrc"))?;
    let occupied = root.join("Artist - Title.繁体.VTT");
    fs::write(&occupied, b"external")?;
    let pending = merge_audio::reconcile(&root, &plan, None).unwrap_err();
    assert!(pending.is::<merge_audio::Incomplete>());
    assert!(root.join("简单爱.en.sRt").exists());
    assert!(!plan.retire_unpublished(&root)?);
    let error = merge_audio::apply(&root, &plan, None, &mut |_| unreachable!()).unwrap_err();
    assert!(error.is::<merge_audio::Incomplete>());
    assert!(root.join("简单爱.en.sRt").exists());
    assert_eq!(fs::read(&occupied)?, b"external");
    fs::remove_file(occupied)?;
    assert!(
        merge_audio::reconcile(&root, &plan, None)
            .unwrap_err()
            .is::<merge_audio::Incomplete>()
    );
    assert!(root.join("简单爱.en.sRt").exists());
    assert_eq!(apply_exclusive(&root, &plan)?.status, ItemStatus::Updated);
    assert_eq!(
        merge_audio::reconcile(&root, &plan, None)?.status,
        ItemStatus::Updated
    );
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
        payload["movement"]["lyrics"][0]["destination"] = invalid.into();
        assert!(serde_json::from_value::<Intent>(payload.clone()).is_err());
    }
    fs::write(root.join("Artist - Title.en.flac"), b"external")?;
    assert_eq!(
        apply_exclusive(&root, &plan)?.reason.as_deref(),
        Some("destination_exists")
    );
    fs::remove_file(root.join("Artist - Title.en.flac"))?;
    fs::write(root.join("song.en.flac"), b"literal stem")?;
    assert_eq!(
        apply_exclusive(&root, &plan)?.reason.as_deref(),
        Some("lyrics_conflict")
    );
    let current = intent(&root, "song.wav")?;
    assert_eq!(current.lyric_moves().len(), 1);
    assert_eq!(
        apply_exclusive(&root, &current)?.status,
        ItemStatus::Updated
    );
    assert_eq!(fs::read(root.join("song.en.lrc"))?, b"en");
    assert_eq!(fs::read(root.join("Artist - Title.zh.lrc"))?, b"zh");
    Ok(())
}

#[test]
fn shared_lyric_moves_in_both_layouts_stop_if_audio_changes_during_staging() -> Result<()> {
    for same_directory in [false, true] {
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
        let target = if same_directory {
            "New.wav"
        } else {
            "out/New.wav"
        };
        let anchor = if same_directory { "" } else { "out" };
        let Plan::Ready(mut plan) =
            merge_audio::prepare(&root, "Old.wav", &media(), anchor, target, &original)?
        else {
            anyhow::bail!("expected a move plan");
        };
        let observed = crate::infrastructure::discovery::observe_file(&root, "Old.wav", &original)?;
        plan.require_source_stamp(observed.changed);
        let mut payload = None;
        let result = merge_audio::apply(&root, &plan, None, &mut |next| {
            payload = Some(serde_json::to_vec(next)?);
            edit()
        })?;
        assert_eq!(result.reason.as_deref(), Some("album_archive_conflict"));
        let staged: Intent = serde_json::from_slice(&payload.unwrap())?;
        assert!(staged.still_at_source(&root)?);
        assert_eq!(fs::read_dir(root.join("out"))?.count(), 0);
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
    let result = apply_exclusive(&root, &plan)?;
    assert_eq!(result.reason.as_deref(), Some("archive_conflict"));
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
    let error = merge_audio::apply(&root, &initial, None, &mut |staged| {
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
    let item = apply_exclusive(&root, &exclusive)?;
    assert_eq!(item.status, ItemStatus::Skipped);
    assert_eq!(item.reason.as_deref(), Some("lyrics_conflict"));
    assert_eq!(item.actual_path, "old.mp3");

    let shared = intent(&root, "old.mp3")?;
    let original = identity(&root, "old.lrc")?;
    let mut saved = None;
    assert_eq!(
        merge_audio::apply(&root, &shared, None, &mut |next| {
            saved = Some(serde_json::to_vec(next)?);
            Ok(())
        })?
        .status,
        ItemStatus::Updated
    );
    let checkpoint = serde_json::from_slice(&saved.unwrap())?;
    assert_eq!(
        merge_audio::reconcile(&root, &checkpoint, None)?.status,
        ItemStatus::Updated
    );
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
            done(merge_audio::prepare(
                &root,
                path,
                &media(),
                "",
                "saved/Artist - Title.mp3",
                plan.output_identity(),
            )?)
            .status,
            ItemStatus::Failed,
            "{path:?}",
        );
    }
    for _ in 0..2 {
        let item = apply_exclusive(&root, &plan)?;
        assert_eq!(item.status, ItemStatus::Failed);
        assert_eq!(item.reason.as_deref(), Some("archive_conflict"));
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
    let pending = apply_exclusive(&root, &plan)
        .unwrap_err()
        .downcast::<merge_audio::Incomplete>()?;
    assert_eq!(pending.item.status, ItemStatus::Failed);
    assert_eq!(
        intent(&root, "old.mp3")?.target_path(),
        "Artist - Title (2).mp3"
    );
    assert_eq!(fs::read(&dest)?, b"old audio");
    assert_eq!(fs::read(root.join("old.mp3"))?, b"old audio");
    fs::remove_file(&dest)?;

    fs::rename(root.join("old.mp3"), root.join("saved.mp3"))?;
    fs::write(root.join("old.mp3"), b"new audio")?;
    let checked = done(merge_audio::prepare(
        &root,
        "old.mp3",
        &media(),
        "",
        "Artist - Title.mp3",
        &observed,
    )?);
    assert_eq!(checked.reason.as_deref(), Some("archive_conflict"));
    let replay = apply_exclusive(&root, &plan)?;
    assert_eq!(replay.reason.as_deref(), Some("archive_conflict"));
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
    let Plan::Ready(plan) = merge_audio::prepare(
        &root,
        "old.mp3",
        &media(),
        "",
        "Artist - Title.mp3",
        &original,
    )?
    else {
        anyhow::bail!("a hard link at another name should not block renaming");
    };
    let item = apply_exclusive(&root, &plan)?;
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(identity(&root, "retained.mp3")?, original);
    assert_eq!(identity(&root, &item.actual_path)?, original);
    assert!(!root.join("old.mp3").exists());
    assert_eq!(apply_exclusive(&root, &plan)?.status, ItemStatus::Updated);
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
        assert!(
            apply_exclusive(&root, &plan)
                .unwrap_err()
                .is::<activity::MoveBusy>()
        );
        assert_eq!(fs::read(root.join("album/old.flac"))?, b"audio");
        assert_eq!(fs::read(root.join("album/old.lrc"))?, b"lyrics");
        rustix::fs::flock(&locker, rustix::fs::FlockOperation::Unlock)?;
    }
    assert!(
        merge_audio::reconcile(&root, &plan, None)
            .unwrap_err()
            .is::<UnpublishedMove>()
    );
    assert_eq!(fs::read(root.join("album/old.flac"))?, b"audio");
    assert_eq!(fs::read(root.join("album/old.lrc"))?, b"lyrics");
    assert_eq!(apply_exclusive(&root, &plan)?.status, ItemStatus::Updated);
    assert_eq!(
        merge_audio::reconcile(&root, &plan, None)?.status,
        ItemStatus::Updated
    );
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
