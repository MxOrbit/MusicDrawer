use std::{
    fs::{self as stdfs, FileTimes, OpenOptions},
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
};

use tempfile::TempDir;

use super::*;

fn library() -> Result<(TempDir, PathBuf)> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    Ok((tmp, root))
}

#[test]
fn real_flock_is_nonblocking_and_guard_lives_until_drop() -> Result<()> {
    let (_temp, root) = library()?;
    let path = root.join("track.flac");
    stdfs::write(&path, b"track")?;
    let expected = super::super::identity(&root, "track.flac")?;
    let writer = OpenOptions::new().read(true).write(true).open(&path)?;
    fs::flock(&writer, FlockOperation::LockExclusive)?;
    assert!(matches!(
        try_guard(&root, "track.flac", Some(&expected))?,
        GuardResult::Busy
    ));
    fs::flock(&writer, FlockOperation::Unlock)?;

    let GuardResult::Ready(guard) = try_guard(&root, "track.flac", Some(&expected))? else {
        panic!("released file must be ready");
    };
    assert!(guard.recheck()?);
    assert!(matches!(
        fs::flock(&writer, FlockOperation::NonBlockingLockExclusive),
        Err(error) if would_block(error)
    ));
    let inherited = guard.file().try_clone()?;
    drop(guard);
    fs::flock(&writer, FlockOperation::NonBlockingLockExclusive)?;
    drop(inherited);
    Ok(())
}

#[test]
fn detects_real_posix_writer_lock() -> Result<()> {
    let (_temp, root) = library()?;
    let path = root.join("track.flac");
    stdfs::write(&path, b"track")?;
    let writer = OpenOptions::new().read(true).write(true).open(&path)?;
    let mut lock = read_lock();
    lock.l_type = libc::F_WRLCK as libc::c_short;

    // fork/exec this test binary so F_GETLK can see a different process's lock
    // even on a platform without open-file-description locking.
    if let Some(path) = std::env::var_os("MUSICDRAWER_ACTIVITY_TEST_WRITER") {
        let writer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(PathBuf::from(path))?;
        fcntl(&writer, libc::F_SETLK, &mut lock)?;
        println!("activity writer ready");
        std::io::stdout().flush()?;
        std::io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }

    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "infrastructure::filesystem::activity::tests::detects_real_posix_writer_lock",
            "--nocapture",
        ])
        .env("MUSICDRAWER_ACTIVITY_TEST_WRITER", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let ready = output
        .by_ref()
        .lines()
        .any(|line| line.is_ok_and(|line| line.ends_with("activity writer ready")));
    let busy = try_guard(&root, "track.flac", None);
    drop(child.stdin.take());
    // Drain the test harness summary before closing the pipe.
    output.read_to_end(&mut Vec::new())?;
    assert!(child.wait()?.success());
    assert!(ready);
    assert!(matches!(busy?, GuardResult::Busy));

    let GuardResult::Ready(guard) = try_guard(&root, "track.flac", None)? else {
        panic!("released file must be ready");
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut read = read_lock();
        if fcntl(guard.file(), libc::F_OFD_SETLK, &mut read).is_ok() {
            // Another open/close must not silently drop the descriptor's lock.
            drop(File::open(&path)?);
            assert!(matches!(
                fcntl(&writer, libc::F_SETLK, &mut lock),
                Err(error) if would_block(error) || error == Errno::ACCESS
            ));
        }
    }
    let inherited = guard.file().try_clone()?;
    drop(guard);
    fcntl(&writer, libc::F_SETLK, &mut lock)?;
    drop(inherited);
    Ok(())
}

#[test]
fn rechecks_replacements_ancestors_and_restored_mtime() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir(root.join("album"))?;
    let path = root.join("album/track.flac");
    stdfs::write(&path, b"track")?;
    let expected = super::super::identity(&root, "album/track.flac")?;
    let GuardResult::Ready(guard) = try_guard(&root, "album/track.flac", Some(&expected))? else {
        panic!("not ready");
    };
    let modified = stdfs::metadata(&path)?.modified()?;
    stdfs::write(&path, b"other")?;
    File::open(&path)?.set_times(FileTimes::new().set_modified(modified))?;
    assert_eq!(super::super::identity(&root, "album/track.flac")?, expected);
    assert!(!guard.recheck()?);

    let GuardResult::Ready(guard) = try_guard(&root, "album/track.flac", None)? else {
        panic!("not ready");
    };
    stdfs::rename(root.join("album"), root.join("old"))?;
    symlink("old", root.join("album"))?;
    assert!(!guard.recheck()?);
    assert!(matches!(
        try_guard(&root, "album/track.flac", None)?,
        GuardResult::Changed
    ));
    Ok(())
}

#[test]
fn access_errors_are_distinct_and_album_does_not_follow_aliases() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir(root.join("album"))?;
    stdfs::write(root.join("outside.bin"), b"unrelated")?;
    symlink("../outside.bin", root.join("album/alias.flac"))?;
    let outside = File::open(root.join("outside.bin"))?;
    fs::flock(&outside, FlockOperation::LockExclusive)?;
    let observed = snapshot(&root, Scope::Album("album"))?;
    assert!(observed.entry(Path::new("album/alias.flac")).is_some());
    assert!(!observed.busy);
    assert!(matches!(
        try_guard(&root, "album/alias.flac", None)?,
        GuardResult::Changed
    ));

    if !rustix::process::geteuid().is_root() {
        stdfs::write(root.join("album/denied"), b"private")?;
        stdfs::set_permissions(
            root.join("album/denied"),
            stdfs::Permissions::from_mode(0o0),
        )?;
        let result = try_guard(&root, "album/denied", None);
        assert!(
            matches!(result, Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::ACCESS))
        );
        let result = snapshot(&root, Scope::Album("album"));
        assert!(
            matches!(result, Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::ACCESS))
        );
    }
    Ok(())
}

fn observe(
    grace: &mut Grace,
    root: &Path,
    scope: Scope<'_>,
    now: Instant,
    seconds: u64,
) -> Result<Gate> {
    Ok(grace.observe(snapshot(root, scope)?, now, Duration::from_secs(seconds)))
}

#[test]
fn nested_companion_arrival_and_writer_release_restart_album_grace() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir_all(root.join("release/CD2/artwork"))?;
    stdfs::write(root.join("release/CD2/track.flac"), b"track")?;
    let scope = Scope::Album("release");
    let mut grace = Grace::default();
    let start = Instant::now();
    let now = |seconds| start + Duration::from_secs(seconds);
    let until = |seconds| Gate::Grace(Duration::from_secs(seconds));
    assert_eq!(observe(&mut grace, &root, scope, now(0), 5)?, until(5));

    let companion = root.join("release/CD2/artwork/cover.jpg");
    stdfs::write(&companion, b"cover")?;
    assert_eq!(observe(&mut grace, &root, scope, now(3), 5)?, until(5));
    let writer = OpenOptions::new().write(true).open(companion)?;
    fs::flock(&writer, FlockOperation::LockExclusive)?;
    assert_eq!(observe(&mut grace, &root, scope, now(8), 5)?, Gate::Busy);
    drop(writer);
    assert_eq!(observe(&mut grace, &root, scope, now(10), 5)?, until(5));
    assert_eq!(observe(&mut grace, &root, scope, now(15), 5)?, Gate::Ready);
    Ok(())
}

#[test]
fn track_ignores_other_files_but_not_lyrics_or_unverified_write() -> Result<()> {
    let (_temp, root) = library()?;
    let path = "track.flac";
    stdfs::write(root.join(path), b"track")?;
    let scope = Scope::Track(path);
    let mut grace = Grace::default();
    let start = Instant::now();
    let now = |seconds| start + Duration::from_secs(seconds);
    let until = |seconds| Gate::Grace(Duration::from_secs(seconds));
    assert_eq!(observe(&mut grace, &root, scope, now(0), 5)?, until(5));

    stdfs::write(root.join("other.lrc"), b"unrelated")?;
    assert_eq!(observe(&mut grace, &root, scope, now(1), 5)?, until(4));
    stdfs::write(root.join("track.LrC"), b"lyrics")?;
    assert_eq!(observe(&mut grace, &root, scope, now(2), 5)?, until(5));

    let before = entry_stamp(&root, path)?;
    stdfs::write(root.join("replacement"), b"owned tagged track")?;
    stdfs::rename(root.join("replacement"), root.join(path))?;
    let after = entry_stamp(&root, path)?;
    grace.record_own_change(Path::new(path), before.as_ref(), after.as_ref());
    assert_eq!(observe(&mut grace, &root, scope, now(5), 5)?, until(2));

    stdfs::write(root.join(path), b"external edit")?;
    let external = entry_stamp(&root, path)?;
    stdfs::write(root.join(path), b"own tag after external edit")?;
    let after = entry_stamp(&root, path)?;
    grace.record_own_change(Path::new(path), external.as_ref(), after.as_ref());
    assert_eq!(observe(&mut grace, &root, scope, now(6), 5)?, until(5));
    Ok(())
}

#[test]
fn exact_own_change_cannot_hide_other_album_changes() -> Result<()> {
    let (_temp, root) = library()?;
    let directory = "album";
    let path = "album/track.flac";
    stdfs::create_dir(root.join(directory))?;
    stdfs::write(root.join(path), b"track")?;
    let scope = Scope::Album(directory);
    let mut grace = Grace::default();
    let start = Instant::now();
    let now = |seconds| start + Duration::from_secs(seconds);
    let until = |seconds| Gate::Grace(Duration::from_secs(seconds));
    assert_eq!(observe(&mut grace, &root, scope, now(0), 5)?, until(5));

    for elapsed in [1, 2] {
        let before = entry_stamp(&root, path)?;
        let parent_before = entry_stamp(&root, directory)?;
        stdfs::write(root.join("replacement"), elapsed.to_string())?;
        stdfs::rename(root.join("replacement"), root.join(path))?;
        if elapsed == 2 {
            stdfs::write(root.join("album/front.png"), b"new cover")?;
        }
        let after = entry_stamp(&root, path)?;
        let parent_after = entry_stamp(&root, directory)?;
        grace.record_own_change(Path::new(path), before.as_ref(), after.as_ref());
        grace.record_own_change(
            Path::new(directory),
            parent_before.as_ref(),
            parent_after.as_ref(),
        );
        let expected = if elapsed == 1 { until(4) } else { until(5) };
        assert_eq!(
            observe(&mut grace, &root, scope, now(elapsed), 5)?,
            expected
        );
    }
    Ok(())
}

#[test]
fn verifies_a_complete_album_move_and_rejects_an_impostor() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir_all(root.join("Inbox/Record/CD1"))?;
    stdfs::create_dir(root.join("Library"))?;
    stdfs::write(root.join("Inbox/Record/CD1/track.flac"), b"track")?;
    stdfs::write(root.join("Inbox/Record/CD1/track.lrc"), b"lyrics")?;
    let evidence = WriteEvidence::album_move(&root, "Inbox/Record", "Library/Record")?;
    stdfs::rename(root.join("Inbox/Record"), root.join("Library/Record"))?;
    let changes = evidence.confirmed(&root, None)?;
    let changed = |name: &str, before: bool, after: bool| {
        changes.iter().any(|change| {
            change.path == Path::new(name)
                && change.before.is_some() == before
                && change.after.is_some() == after
        })
    };
    assert!(changed("Inbox/Record", true, false));
    assert!(changed("Library/Record", false, true));
    assert!(changed("Inbox/Record/CD1/track.flac", true, false));
    assert!(changed("Library/Record/CD1/track.lrc", false, true));

    let evidence = WriteEvidence::album_move(&root, "Library/Record", "Inbox/Record")?;
    stdfs::rename(root.join("Library/Record"), root.join("Inbox/Record"))?;
    stdfs::write(root.join("replacement"), b"lyrics")?;
    stdfs::rename(
        root.join("replacement"),
        root.join("Inbox/Record/CD1/track.lrc"),
    )?;
    assert!(evidence.confirmed(&root, None)?.is_empty());
    Ok(())
}

#[test]
fn confirms_exact_track_move_including_sidecar_and_exact_tag_replacement() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::write(root.join("track.flac"), b"track")?;
    stdfs::write(root.join("track.lrc"), b"lyrics")?;
    let evidence = WriteEvidence::track_move(
        &root,
        vec![
            ("track.flac".into(), "name.flac".into()),
            ("track.lrc".into(), "name.lrc".into()),
        ],
    )?;
    stdfs::rename(root.join("track.flac"), root.join("name.flac"))?;
    stdfs::rename(root.join("track.lrc"), root.join("name.lrc"))?;
    let changed = evidence.confirmed(&root, None)?;
    assert!(
        changed
            .iter()
            .any(|change| change.path == Path::new("name.lrc") && change.after.is_some())
    );

    let evidence = WriteEvidence::replacement(&root, "name.flac")?;
    stdfs::write(root.join("staged"), b"track with tags")?;
    let verified = FileIdentity::from_file(&File::open(root.join("staged"))?)?;
    stdfs::rename(root.join("staged"), root.join("name.flac"))?;
    let changed = evidence.confirmed(&root, Some(&verified))?;
    assert!(
        changed
            .iter()
            .any(|change| change.path == Path::new("name.flac") && change.before != change.after)
    );

    let evidence = WriteEvidence::replacement(&root, "name.flac")?;
    stdfs::write(root.join("name.flac"), b"external change")?;
    assert!(evidence.confirmed(&root, Some(&verified))?.is_empty());
    Ok(())
}

#[test]
fn directory_flock_blocks_track_and_subtree_observations() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir_all(root.join("album/disc"))?;
    stdfs::write(root.join("album/disc/track.flac"), b"track")?;
    let directory = File::open(root.join("album/disc"))?;
    fs::flock(&directory, FlockOperation::LockExclusive)?;
    assert!(snapshot(&root, Scope::Track("album/disc/track.flac"))?.busy);
    assert!(snapshot(&root, Scope::Album("album"))?.busy);
    fs::flock(&directory, FlockOperation::Unlock)?;
    assert!(!snapshot(&root, Scope::Track("album/disc/track.flac"))?.busy);
    assert!(!snapshot(&root, Scope::Album("album"))?.busy);
    Ok(())
}

#[test]
fn move_directory_lock_is_released_with_an_inherited_descriptor() -> Result<()> {
    let (_temp, root) = library()?;
    stdfs::create_dir(root.join("album"))?;
    for descend in [false, true] {
        let mut directory = open_directory(&root, "")?;
        let next_move = open_directory(&root, "")?;
        lock_move_directory(&directory)?;
        // A child between fork and exec also shares the open file description.
        let inherited = directory.duplicate()?;
        assert!(
            lock_move_directory(&next_move)
                .unwrap_err()
                .is::<MoveBusy>()
        );

        if descend {
            directory.descend(OsStr::new("album"))?;
        } else {
            drop(directory);
        }
        lock_move_directory(&next_move)?;
        drop(inherited);
    }
    Ok(())
}
