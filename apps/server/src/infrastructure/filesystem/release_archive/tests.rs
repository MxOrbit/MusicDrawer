use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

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
fn rejects_unknown_or_linked_content_in_any_branch() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let extra = root.join("in/Album/Artwork/600dpi/added.png");
    fs::write(root.join("external.png"), b"unrelated")?;
    symlink(root.join("external.png"), &extra)?;
    assert!(matches!(
        inventory(&root, "in/Album")?,
        Inspection::Skipped(UNSAFE)
    ));
    fs::remove_file(&extra)?;
    fs::hard_link(root.join("external.png"), &extra)?;
    assert!(matches!(
        inventory(&root, "in/Album")?,
        Inspection::Skipped(UNSAFE)
    ));
    fs::remove_file(&extra)?;
    let linked_dir = root.join("in/Album/Disc 3");
    symlink(root.join("out"), &linked_dir)?;
    assert!(matches!(
        inventory(&root, "in/Album")?,
        Inspection::Skipped(UNSAFE)
    ));
    fs::remove_file(linked_dir)?;

    for unrelated in ["Disc 2/archive.zip", "Disc 2/lost.lrc"] {
        let unrelated = root.join("in/Album").join(unrelated);
        fs::write(&unrelated, b"unrelated")?;
        assert!(matches!(
            inventory(&root, "in/Album")?,
            Inspection::Skipped(UNSAFE)
        ));
        fs::remove_file(unrelated)?;
    }
    fs::create_dir(root.join("in/Album/unrelated"))?;
    fs::write(root.join("in/Album/unrelated/report.pdf"), b"report")?;
    assert!(matches!(
        inventory(&root, "in/Album")?,
        Inspection::Skipped(UNSAFE)
    ));
    assert!(matches!(inventory(&root, "")?, Inspection::Skipped(UNSAFE)));
    assert_eq!(fs::read(root.join("external.png"))?, b"unrelated");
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
