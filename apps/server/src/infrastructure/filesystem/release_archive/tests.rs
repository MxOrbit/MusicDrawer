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
    let observed = inventory_with_root(&root, "in/Album", true)?;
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
    assert_eq!(fs::read(root.join("external.png"))?, b"unrelated");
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
fn normalized_probe_rechecks_changed_indexes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fixture(&root)?;
    let target = "out/Album";
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Missing(_)
    ));
    fs::create_dir(root.join("out/Ａlbum"))?;
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Directory(dir) if dir.path == "out/Ａlbum"
    ));

    fs::create_dir(root.join(target))?;
    assert!(matches!(
        probe_destination(&root, "out", target)?,
        Ambiguous(paths) if paths == ["out/Album", "out/Ａlbum"]
    ));
    Ok(())
}

#[test]
fn rejects_a_mount_below_the_music_root() -> Result<()> {
    let root = MusicRoot::open(Path::new("/"))?;
    let dev = open_directory(Path::new("/"), "dev")?;
    if root.directory.id().device != dev.id().device {
        let error = inventory_with_root(Path::new("/"), "dev", true).unwrap_err();
        assert_eq!(inventory_rejection(&error), CROSS_DEVICE);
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
        let error = inventory_with_root(Path::new("/proc"), "sys", true).unwrap_err();
        assert_eq!(inventory_rejection(&error), CROSS_DEVICE);
    }
    Ok(())
}
