use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::Destination::*;
use super::*;

fn fixture(root: &Path) -> Result<()> {
    fs::create_dir(root.join("out"))?;
    write_album(&root.join("in/Album"))
}

fn write_album(album: &Path) -> Result<()> {
    fs::create_dir_all(album.join("Disc 1"))?;
    fs::create_dir_all(album.join("Disc 2"))?;
    fs::create_dir_all(album.join("Artwork/600dpi"))?;
    for (file, bytes) in [
        ("Disc 1/01.WAV", "first track"),
        ("Disc 1/01.LRC", "lyrics"),
        ("Disc 2/02.flac", "second track"),
        ("cover.JPG", "cover"),
        ("album.cue", "cue"),
        ("album.log", "log"),
        ("release.nfo", "info"),
        ("Artwork/600dpi/back.png", "back"),
        ("Artwork/booklet.PDF", "booklet"),
        ("Artwork/notes.txt", "notes"),
    ] {
        fs::write(album.join(file), bytes)?;
    }
    Ok(())
}

fn inspect(root: &Path) -> Result<Inventory> {
    match inventory(root, "in/Album")? {
        Inspection::Ready(inventory) => Ok(inventory),
        skipped => panic!("expected inventory, got {skipped:?}"),
    }
}

fn ready(root: &Path, target: &str) -> Result<Intent> {
    match prepare(root, &inspect(root)?, "out", target)? {
        Plan::Ready(intent) => Ok(intent),
        skipped => panic!("expected intent, got {skipped:?}"),
    }
}

fn short_album_intent(root: &Path, target: &str) -> Result<Intent> {
    fs::create_dir_all(root.join("in/Album"))?;
    fs::create_dir(root.join("out"))?;
    fs::write(root.join("in/Album/01.wav"), b"track")?;
    match prepare(root, &inspect(root)?, "", target)? {
        Plan::Ready(intent) => Ok(intent),
        skipped => panic!("expected intent, got {skipped:?}"),
    }
}

#[test]
fn inventories_multidisc_album_and_recovers_after_publication() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let inventory = inspect(&root)?;
    assert_eq!(
        inventory
            .audio()
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["in/Album/Disc 1/01.WAV", "in/Album/Disc 2/02.flac"]
    );
    assert_eq!(
        inventory
            .companions()
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "in/Album/Artwork/600dpi/back.png",
            "in/Album/Artwork/booklet.PDF",
            "in/Album/Artwork/notes.txt",
            "in/Album/Disc 1/01.LRC",
            "in/Album/album.cue",
            "in/Album/album.log",
            "in/Album/cover.JPG",
            "in/Album/release.nfo"
        ]
    );
    assert!(matches!(
        prepare(&root, &inventory, "", "in/Album")?,
        Plan::Unchanged
    ));
    let target = "out/Artist/Album";
    let intent = ready(&root, target)?;
    let persisted = serde_json::to_vec(&intent)?;
    assert!(!root.join("out/Artist").exists());
    assert!(intent.activity(&root).is_ok());

    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    assert!(intent.activity(&root).is_err());
    assert_eq!(
        apply(&root, &serde_json::from_slice(&persisted)?)?,
        Outcome::Moved
    );
    assert!(!root.join("in/Album").exists());
    for (path, expected) in inventory.audio().iter().chain(inventory.companions()) {
        let child = path.strip_prefix("in/Album/").unwrap();
        assert_eq!(
            &super::super::identity(&root, &format!("{target}/{child}"))?,
            expected
        );
    }
    Ok(())
}

#[test]
fn publication_replay_reports_changed_tree_and_leaves_foreign_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Artist/Album";
    let intent = ready(&root, target)?;
    let serialized = serde_json::to_vec(&intent)?;
    // Simulate process interruption between the real directory rename and acknowledging the intent.
    fs::create_dir(root.join("out/Artist"))?;
    let source_parent = open_directory(&root, "in")?;
    let target_parent = open_directory(&root, "out/Artist")?;
    rustix::fs::renameat_with(
        source_parent,
        "Album",
        target_parent,
        "Album",
        RenameFlags::NOREPLACE,
    )?;

    fs::create_dir(root.join("in/Album"))?;
    fs::write(root.join("in/Album/foreign.wav"), b"foreign")?;
    assert_eq!(
        apply(&root, &serde_json::from_slice(&serialized)?)?,
        Outcome::Moved
    );
    fs::write(root.join(target).join("Disc 2/arrived.wav"), b"external")?;
    assert_eq!(
        apply(&root, &serde_json::from_slice(&serialized)?)?,
        Outcome::AtTarget(CHANGED)
    );
    assert_eq!(
        fs::read(root.join(target).join("Disc 2/arrived.wav"))?,
        b"external"
    );
    assert_eq!(fs::read(root.join("in/Album/foreign.wav"))?, b"foreign");
    Ok(())
}

#[test]
fn legacy_published_checkpoint_can_verify_previously_recognized_artwork_tree() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Album";
    let mut intent = ready(&root, target)?;
    let source = root.join("in/Album");
    fs::create_dir(source.join("Artwork/Front photos"))?;
    fs::write(source.join("Artwork/Front photos/cover.jpg"), b"artwork")?;
    assert!(inspect(&root)?.needs_merge());

    let music = MusicRoot::open(&root)?;
    let album = music.directory("in/Album")?;
    intent.snapshot = scan_tree(&music, "in/Album", &album, true)?.snapshot;
    let mut saved = serde_json::to_value(intent)?;
    saved
        .as_object_mut()
        .unwrap()
        .remove("has_member_inventory");
    let intent = serde_json::from_value(saved)?;
    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(CHANGED));
    fs::rename(&source, root.join(target))?;
    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    assert_eq!(
        fs::read(root.join(target).join("Artwork/Front photos/cover.jpg"))?,
        b"artwork"
    );
    Ok(())
}

#[test]
fn publication_replay_accepts_root_size_change_only_across_parents() -> Result<()> {
    for (target, remove_old_parent, across_parents) in [
        ("out/Album", false, true),
        ("out/Album", true, true),
        ("in/Renamed", false, false),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let mut intent = short_album_intent(&root, target)?;
        fs::rename(root.join("in/Album"), root.join(target))?;
        if remove_old_parent {
            fs::remove_dir(root.join("in"))?;
        }
        // Model the XFS shortform `..` size change on any test filesystem.
        let published_size = Stamp::read(&open_directory(&root, target)?)?.size;
        intent.snapshot.stamp.size = published_size + 4;
        let saved = serde_json::to_vec(&intent)?;
        let replay = apply_observed(&root, &serde_json::from_slice(&saved)?, true, None)?;
        if across_parents {
            assert_eq!(replay.result, Outcome::Moved);
            assert!(replay.diagnostic.is_none());
        } else {
            assert_target_mismatch(&intent, replay, "st_size");
        }
        assert_eq!(fs::read(root.join(target).join("01.wav"))?, b"track");
    }
    Ok(())
}

#[test]
fn publication_replay_detects_member_and_root_mode_changes_with_size_drift() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let target = "out/Album";
    let mut intent = short_album_intent(&root, target)?;
    let album = root.join(target);
    fs::rename(root.join("in/Album"), &album)?;
    let directory = open_directory(&root, target)?;
    let published_stamp = Stamp::read(&directory)?;
    intent.snapshot.stamp.size = published_stamp.size + 4;

    fs::write(album.join("01.wav"), b"edited track")?;
    assert_eq!(Stamp::read(&directory)?, published_stamp);
    let replay = apply_observed(&root, &intent, true, None)?;
    assert_target_mismatch(&intent, replay, "member metadata hash");
    assert_eq!(fs::read(album.join("01.wav"))?, b"edited track");

    let mode = fs::metadata(&album)?.permissions().mode();
    fs::set_permissions(&album, fs::Permissions::from_mode(mode ^ 0o020))?;
    let replay = apply_observed(&root, &intent, true, None);
    fs::set_permissions(&album, fs::Permissions::from_mode(mode))?;
    assert_target_mismatch(&intent, replay?, "member metadata hash, st_mode");
    Ok(())
}

fn assert_target_mismatch(intent: &Intent, report: Report<Outcome>, fields: &str) {
    let expected = if intent.snapshot.album.birth.is_some() {
        Outcome::AtTarget(CHANGED)
    } else {
        Outcome::Conflict
    };
    assert_eq!(report.result, expected);
    let (stage, error) = report.diagnostic.expect("published mismatch diagnostic");
    assert_eq!(stage, FileErrorStage::Verify);
    assert_eq!(
        error.to_string(),
        format!("Published album contents differ from the archive checkpoint ({fields})")
    );
}

#[test]
fn root_size_mismatch_before_cross_parent_move_keeps_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let target = "out/Album";
    let mut intent = short_album_intent(&root, target)?;
    intent.snapshot.stamp.size += 4;

    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(CHANGED));
    assert!(root.join("in/Album/01.wav").is_file());
    assert!(!root.join(target).exists());
    Ok(())
}

#[test]
fn detects_nested_arrival_and_changed_audio_before_moving() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Artist/Album";
    let intent = ready(&root, target)?;
    fs::write(root.join("in/Album/Disc 2/new.wav"), b"unselected")?;
    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(CHANGED));
    assert!(!root.join("out/Artist").exists());
    assert_eq!(
        fs::read(root.join("in/Album/Disc 2/new.wav"))?,
        b"unselected"
    );

    let intent = ready(&root, target)?;
    fs::write(root.join("in/Album/Disc 1/01.WAV"), b"edited")?;
    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(CHANGED));
    assert!(!root.join(target).exists());
    Ok(())
}

#[test]
fn retains_unknown_or_linked_content_and_keeps_safe_members_visible() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    fs::write(root.join("external.png"), b"unrelated")?;
    let album = root.join("in/Album");
    symlink(
        root.join("external.png"),
        album.join("Artwork/600dpi/added.png"),
    )?;
    fs::hard_link(
        root.join("external.png"),
        album.join("hard-linked-cover.png"),
    )?;
    symlink(root.join("out"), album.join("Disc 3"))?;
    for unrelated in ["Disc 2/archive.zip", "Disc 2/lost.lrc"] {
        fs::write(album.join(unrelated), b"unrelated")?;
    }
    fs::create_dir(album.join("unrelated"))?;
    fs::write(album.join("unrelated/other.wav"), b"other album")?;
    fs::create_dir(album.join("Artwork/private"))?;
    fs::write(album.join("Artwork/private/something.png"), b"unrelated")?;
    let observed = inspect(&root)?;
    assert!(observed.needs_merge());
    assert_eq!(
        observed.retained(),
        [
            "in/Album/Artwork/600dpi/added.png",
            "in/Album/Artwork/private",
            "in/Album/Disc 2/archive.zip",
            "in/Album/Disc 2/lost.lrc",
            "in/Album/Disc 3",
            "in/Album/hard-linked-cover.png",
            "in/Album/unrelated",
        ]
    );
    assert_eq!(observed.audio().len(), 2);
    assert_eq!(observed.companions().len(), 8);
    assert!(matches!(
        prepare(&root, &observed, "out", "out/Album")?,
        Plan::Skipped(UNSAFE)
    ));
    assert!(matches!(
        prepare(&root, &observed, "", "in/Album")?,
        Plan::Unchanged
    ));
    assert!(matches!(inventory(&root, "")?, Inspection::Skipped(UNSAFE)));
    assert!(!root.join("out/Album").exists());
    assert_eq!(fs::read(root.join("external.png"))?, b"unrelated");
    Ok(())
}

#[test]
fn entries_arriving_after_preparation_stay_at_the_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    for name in ["added.zip", "linked-cover.jpg"] {
        let target = "out/Generated/Album";
        let intent = ready(&root, target)?;
        let entry = root.join("in/Album/Artwork/600dpi").join(name);
        if name.ends_with(".jpg") {
            symlink("back.png", &entry)?;
        } else {
            fs::write(&entry, b"new unknown file")?;
        }
        assert_eq!(apply(&root, &intent)?, Outcome::AtSource(CHANGED));
        assert!(fs::symlink_metadata(&entry).is_ok());
        assert!(!root.join("out/Generated").exists());
        fs::remove_file(entry)?;
    }
    Ok(())
}

#[test]
fn destination_probe_uses_observed_components_without_following_links() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("out/ＡRTIST/Released/CD 01"))?;
    fs::create_dir_all(root.join("out/ＡRTIST/Released/Subalbum"))?;
    fs::write(root.join("out/ＡRTIST/Released/CD 01/track.wav"), b"music")?;
    fs::write(
        root.join("out/ＡRTIST/Released/Subalbum/unknown.wav"),
        b"opaque",
    )?;
    symlink(
        "CD 01/track.wav",
        root.join("out/ＡRTIST/Released/alias.wav"),
    )?;
    symlink("Released", root.join("out/ＡRTIST/Linked"))?;
    fs::write(root.join("out/ＡRTIST/Regular"), b"unknown")?;

    let Directory(dir) = probe_destination(&root, "out", "out/artist/released")? else {
        panic!("expected actual album listing");
    };
    assert_eq!(dir.path, "out/ＡRTIST/Released");
    assert!(!dir.is_empty);
    assert_eq!(
        dir.audio,
        [(
            "out/ＡRTIST/Released/CD 01/track.wav".into(),
            super::super::identity(&root, "out/ＡRTIST/Released/CD 01/track.wav")?
        )]
    );
    assert_eq!(dir.symlinks, ["out/ＡRTIST/Released/alias.wav"]);
    for (proposed, occupied) in [
        ("out/artist/linked/child", "out/ＡRTIST/Linked"),
        ("out/artist/regular/child", "out/ＡRTIST/Regular"),
    ] {
        assert!(
            matches!(probe_destination(&root, "", proposed)?, Occupied(path) if path == occupied)
        );
    }
    assert!(matches!(
        probe_destination(&root, "out", "out/artist/new/Release")?,
        Missing(path) if path == "out/ＡRTIST/new/Release"
    ));
    Ok(())
}

#[test]
fn destination_probe_distinguishes_unknown_empty_and_inaccessible() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("out/Empty"))?;
    fs::create_dir(root.join("out/Opaque"))?;
    fs::write(root.join("out/Opaque/foreign.zip"), b"opaque")?;
    for (path, empty) in [("out/Empty", true), ("out/Opaque", false)] {
        let Directory(dir) = probe_destination(&root, "", path)? else {
            panic!("expected existing target");
        };
        assert_eq!(dir.is_empty, empty);
        assert!(dir.audio.is_empty());
    }
    let error = probe_destination(&root, "absent", "absent/Album").unwrap_err();
    assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::NOENT));
    assert!(error.to_string().contains("literal destination anchor"));
    assert!(probe_destination(&root, "", "").is_err());
    assert!(probe_destination(&root, "out", "other/Album").is_err());

    let denied = root.join("out");
    let old = fs::metadata(&denied)?.permissions();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000))?;
    let inaccessible = probe_destination(&root, "out", "out/Album");
    fs::set_permissions(denied, old)?;
    if !rustix::process::geteuid().is_root() {
        let error = inaccessible.unwrap_err();
        assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::ACCESS));
        assert!(error.to_string().contains("literal destination anchor"));
    }
    let denied = root.join("out/Opaque");
    let old = fs::metadata(&denied)?.permissions();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000))?;
    let inaccessible = probe_destination(&root, "out", "out/opaque");
    fs::set_permissions(denied, old)?;
    if !rustix::process::geteuid().is_root() {
        let error = inaccessible.unwrap_err();
        assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::ACCESS));
        assert!(error.to_string().contains("out/Opaque"));
    }
    Ok(())
}

#[test]
fn normalized_probe_rechecks_changed_indexes_and_promotion() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Album";
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Missing(_)
    ));
    let intent = ready(&root, target)?;
    fs::create_dir(root.join("out/Ａlbum"))?;
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Directory(dir) if dir.path == "out/Ａlbum"
    ));
    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(OCCUPIED));
    assert!(root.join("in/Album").is_dir());
    assert!(!root.join(target).exists());

    fs::create_dir(root.join(target))?;
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Ambiguous(paths) if paths == ["out/Album", "out/Ａlbum"]
    ));
    Ok(())
}

#[test]
fn never_overwrites_empty_or_foreign_destination() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Album";
    let intent = ready(&root, target)?;
    fs::create_dir(root.join(target))?;
    assert_eq!(apply(&root, &intent)?, Outcome::AtSource(OCCUPIED));
    assert!(matches!(
        prepare(&root, &inspect(&root)?, "out", target)?,
        Plan::Skipped(OCCUPIED)
    ));
    assert_eq!(fs::read_dir(root.join(target))?.count(), 0);

    fs::rename(root.join("in/Album"), root.join("in/original"))?;
    write_album(&root.join(target))?;
    assert_eq!(apply(&root, &intent)?, Outcome::Conflict);
    assert_eq!(
        fs::read(root.join(target).join("Disc 1/01.WAV"))?,
        b"first track"
    );
    assert!(root.join("in/original/cover.JPG").is_file());
    Ok(())
}

#[test]
fn replay_checks_original_destination_ancestry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    fs::create_dir(root.join("out/Artist"))?;
    let intent = ready(&root, "out/Artist/Album")?;
    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    fs::rename(root.join("out/Artist"), root.join("out/previous"))?;
    fs::create_dir(root.join("out/Artist"))?;
    fs::rename(
        root.join("out/previous/Album"),
        root.join("out/Artist/Album"),
    )?;
    assert_eq!(apply(&root, &intent)?, Outcome::Conflict);
    assert!(root.join("out/Artist/Album/cover.JPG").is_file());
    Ok(())
}

#[test]
fn rejects_descendant_and_swapped_destination_ancestors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let inventory = inspect(&root)?;
    assert!(matches!(
        prepare(&root, &inventory, "", "in/Album/Disc 1/child/Album")?,
        Plan::Skipped(CONFLICT)
    ));
    symlink(root.join("in/Album"), root.join("alias"))?;
    assert!(matches!(
        prepare(&root, &inventory, "", "alias/child/Album")?,
        Plan::Skipped(UNSAFE)
    ));
    assert!(!root.join("in/Album/Disc 1/child").exists());

    let intent = ready(&root, "out/Artist/Album")?;
    let outside = tempfile::tempdir()?;
    fs::rename(root.join("out"), root.join("old-out"))?;
    symlink(outside.path(), root.join("out"))?;
    assert!(matches!(apply(&root, &intent)?, Outcome::AtSource(_)));
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    Ok(())
}

#[test]
fn permission_error_before_rename_keeps_verified_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let intent = ready(&root, "out/Artist/Album")?;
    let target = root.join("out");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o500))?;
    // A privileged test runner can bypass the read-only directory mode.
    if fs::create_dir(target.join("probe")).is_ok() {
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
        return Ok(());
    }
    let outcome = apply(&root, &intent);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
    assert_eq!(outcome?, Outcome::AtSource(CONFLICT));
    assert!(!target.join("Artist").exists());
    assert!(root.join("in/Album/cover.JPG").is_file());
    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    Ok(())
}

#[test]
fn rejects_a_mount_below_the_music_root() -> Result<()> {
    let root = MusicRoot::open(Path::new("/"))?;
    let dev = open_directory(Path::new("/"), "dev")?;
    if root.directory.id().device != dev.id().device {
        assert!(matches!(
            inventory(Path::new("/"), "dev")?,
            Inspection::Skipped(CROSS_DEVICE)
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn detects_same_device_bind_mount_when_proc_sys_is_a_bind() -> Result<()> {
    let root = MusicRoot::open(Path::new("/proc"))?;
    let sys = open_directory(Path::new("/proc"), "sys")?;
    if root.directory.id().device == sys.id().device
        && root.volume.mount != mount_id(&sys, "", AtFlags::EMPTY_PATH)?
    {
        assert!(matches!(
            inventory(Path::new("/proc"), "sys")?,
            Inspection::Skipped(CROSS_DEVICE)
        ));
    }
    Ok(())
}

#[test]
fn locked_album_or_destination_defers_before_moving_and_replays() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let intent = ready(&root, "out/Artist/Album")?;

    for path in ["in/Album", "out"] {
        let lock = fs::File::open(root.join(path))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
        assert!(
            apply(&root, &intent)
                .unwrap_err()
                .is::<activity::MoveBusy>()
        );
        assert!(!root.join("out/Artist").exists());
        assert_eq!(
            fs::read(root.join("in/Album/Disc 1/01.WAV"))?,
            b"first track"
        );
    }

    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    assert_eq!(apply(&root, &intent)?, Outcome::Moved);
    Ok(())
}
