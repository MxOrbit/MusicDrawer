use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
};

use super::{
    DirectoryId, FileIdentity, PinnedDirectory, denied_path, lyrics, open_directory, open_parent,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EntryStamp {
    inode: DirectoryId,
    mode: u32,
    owner: (u32, u32),
    links: u64,
    size: i64,
    modified: (i64, i64),
    changed: (i64, i64),
    #[cfg(target_vendor = "apple")]
    birth: (i64, i64),
}

impl EntryStamp {
    #[allow(clippy::unnecessary_cast)] // Stat field widths differ by architecture.
    pub(crate) fn of(stat: &Stat) -> Self {
        Self {
            inode: DirectoryId {
                device: stat.st_dev as u64,
                inode: stat.st_ino as u64,
            },
            mode: stat.st_mode as u32,
            owner: (stat.st_uid as u32, stat.st_gid as u32),
            links: stat.st_nlink as u64,
            size: stat.st_size as i64,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            #[cfg(target_vendor = "apple")]
            birth: (stat.st_birthtime, stat.st_birthtime_nsec),
        }
    }

    pub(crate) fn same_after_move(&self, found: &Self) -> bool {
        self == &Self {
            changed: self.changed,
            ..found.clone()
        }
    }

    pub(crate) fn directory(&self) -> bool {
        FileType::from_raw_mode(self.mode as _) == FileType::Directory
    }

    pub(crate) fn same_directory(&self, other: &Self) -> bool {
        self.directory()
            && self
                == &Self {
                    links: self.links,
                    size: self.size,
                    modified: self.modified,
                    changed: self.changed,
                    ..other.clone()
                }
    }

    pub(super) fn change_time(&self) -> (i64, i64) {
        self.changed
    }
}

pub fn entry_stamp(root: &Path, path: &str) -> Result<Option<EntryStamp>> {
    if path.is_empty() {
        return Ok(Some(EntryStamp::of(&fs::fstat(open_directory(root, "")?)?)));
    }
    let (parent, name) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(stat(&parent, name.as_ref())?.as_ref().map(EntryStamp::of))
}

mod writes;
pub(crate) use writes::{OwnChange, WriteEvidence};
mod publications;
pub(crate) use publications::{Publication, Publications, publishing};

pub enum GuardResult {
    Ready(FileGuard),
    Busy,
    Changed,
}

pub struct FileGuard {
    reader: FileReader,
    stamp: EntryStamp,
    root: PathBuf,
    path: String,
    parent: PinnedDirectory,
}

impl FileGuard {
    pub(crate) fn stamp(&self) -> &EntryStamp {
        &self.stamp
    }

    pub fn file(&self) -> &File {
        &self.reader.file
    }

    /// Recheck against the original observation immediately before publication.
    pub fn recheck(&self) -> Result<bool> {
        let (visible, name) = match open_parent(&self.root, &self.path) {
            Ok(opened) => opened,
            Err(error) if denied_path(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(visible.ancestors == self.parent.ancestors
            && same_entry(&visible, name.as_ref(), self.file(), &self.stamp)?
            && self.reader.writer_absent()?)
    }
}

/// Acquire a read lock against cooperative writers without waiting. Keep the
/// returned descriptor alive through publication of the replacement.
pub fn try_guard(root: &Path, path: &str, expected: Option<&FileIdentity>) -> Result<GuardResult> {
    let (parent, name) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return Ok(GuardResult::Changed),
        Err(error) => return Err(error),
    };
    let Some(initial) = stat(&parent, name.as_ref())? else {
        return Ok(GuardResult::Changed);
    };
    let Some(identity) = FileIdentity::of(&initial) else {
        return Ok(GuardResult::Changed);
    };
    if expected.is_some_and(|expected| *expected != identity) {
        return Ok(GuardResult::Changed);
    }
    let stamp = EntryStamp::of(&initial);
    let Some(file) = open_observed(&parent, name.as_ref(), &stamp)? else {
        return Ok(GuardResult::Changed);
    };
    let guard = FileGuard {
        reader: lock_reader(file)?,
        stamp,
        root: root.to_owned(),
        path: path.to_owned(),
        parent,
    };
    if !guard.recheck()? {
        Ok(GuardResult::Changed)
    } else if guard.reader.busy() {
        Ok(GuardResult::Busy)
    } else {
        Ok(GuardResult::Ready(guard))
    }
}

fn stat(parent: &PinnedDirectory, name: &OsStr) -> Result<Option<Stat>> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(entry) => Ok(Some(entry)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect activity for {name:?}")),
    }
}

fn same_entry(
    parent: &PinnedDirectory,
    name: &OsStr,
    file: &File,
    stamp: &EntryStamp,
) -> Result<bool> {
    Ok(&EntryStamp::of(&fs::fstat(file)?) == stamp
        && stat(parent, name)?.as_ref().map(EntryStamp::of).as_ref() == Some(stamp))
}

fn open_observed(
    parent: &PinnedDirectory,
    name: &OsStr,
    stamp: &EntryStamp,
) -> Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match fs::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open observed file {name:?}")),
    };
    Ok(same_entry(parent, name, &file, stamp)?.then_some(file))
}

fn would_block(error: Errno) -> bool {
    error == Errno::AGAIN || error == Errno::WOULDBLOCK
}

#[derive(Debug)]
pub(crate) struct MoveBusy;

impl std::fmt::Display for MoveBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("move input is locked by another writer")
    }
}

impl std::error::Error for MoveBusy {}

#[derive(Debug)]
struct LockedPath(String);

impl std::fmt::Display for LockedPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Locked path {:?}", self.0)
    }
}

impl MoveBusy {
    pub(crate) fn at(path: &str) -> anyhow::Error {
        anyhow::Error::new(Self).context(LockedPath(path.to_owned()))
    }
}

pub(crate) fn busy_path(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<LockedPath>()
        .map(|entry| entry.0.as_str())
}

pub(super) fn lock_move_directory_at(dir: &PinnedDirectory, path: &str) -> Result<()> {
    lock_move_directory(dir).map_err(|error| {
        if error.is::<MoveBusy>() {
            error.context(LockedPath(path.to_owned()))
        } else {
            error
        }
    })
}

pub(crate) fn lock_move_directory(dir: &PinnedDirectory) -> Result<()> {
    match dir.try_lock_exclusive() {
        Ok(()) => Ok(()),
        Err(error) if would_block(error) => Err(MoveBusy.into()),
        Err(error) => Err(error).context("acquire exclusive flock for directory move"),
    }
}

fn shared_lock_acquired(result: rustix::io::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if would_block(error) => Ok(false),
        Err(error) => Err(error).context("acquire shared flock for filesystem activity"),
    }
}

enum ReaderLock {
    FlockBusy,
    PosixBusy,
    Held,
    ObservePosix,
}

pub(crate) struct FileReader {
    file: File,
    lock: ReaderLock,
}

impl FileReader {
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    fn busy(&self) -> bool {
        matches!(self.lock, ReaderLock::FlockBusy | ReaderLock::PosixBusy)
    }

    pub(super) fn writer_absent(&self) -> Result<bool> {
        Ok(!matches!(self.lock, ReaderLock::ObservePosix) || posix_writer_absent(self.file())?)
    }
}

pub(crate) fn guard_for_removal(file: File) -> Result<FileReader> {
    let reader = lock_reader(file)?;
    if reader.busy() {
        return Err(MoveBusy.into());
    }
    Ok(reader)
}

impl Drop for FileReader {
    fn drop(&mut self) {
        // Release locks even if a child still holds an inherited descriptor.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if matches!(self.lock, ReaderLock::Held) {
            let mut lock = read_lock();
            lock.l_type = libc::F_UNLCK as libc::c_short;
            let _ = fcntl(&self.file, libc::F_OFD_SETLK, &mut lock);
        }
        if !matches!(self.lock, ReaderLock::FlockBusy) {
            let _ = fs::flock(&self.file, FlockOperation::Unlock);
        }
    }
}

fn lock_reader(file: File) -> Result<FileReader> {
    let mut reader = FileReader {
        file,
        lock: ReaderLock::FlockBusy,
    };
    if !shared_lock_acquired(fs::flock(
        &reader.file,
        FlockOperation::NonBlockingLockShared,
    ))? {
        return Ok(reader);
    }
    reader.lock = ReaderLock::PosixBusy;

    // Linux and current macOS support descriptor-owned byte-range locks.
    // A process-owned F_SETLK would be released by another reader closing
    // any descriptor for this inode, even with our guard still alive.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut lock = read_lock();
        match fcntl(&reader.file, libc::F_OFD_SETLK, &mut lock) {
            Ok(()) => {
                reader.lock = ReaderLock::Held;
                return Ok(reader);
            }
            Err(error) if would_block(error) || error == Errno::ACCESS => return Ok(reader),
            Err(error)
                if error == Errno::INVAL
                    || error == Errno::NOSYS
                    || error == Errno::NOTSUP
                    || error == Errno::OPNOTSUPP => {}
            Err(error) => return Err(error).context("acquire shared fcntl lock for file activity"),
        }
    }

    // Older kernels/filesystems can still report existing POSIX writer locks.
    // Along this path only flock is held for the guard's lifetime.
    if posix_writer_absent(&reader.file)? {
        reader.lock = ReaderLock::ObservePosix;
    }
    Ok(reader)
}

fn posix_writer_absent(file: &File) -> Result<bool> {
    let mut lock = read_lock();
    fcntl(file, libc::F_GETLK, &mut lock).context("check POSIX file writer lock")?;
    Ok(lock.l_type == libc::F_UNLCK as libc::c_short)
}

fn read_lock() -> libc::flock {
    // SAFETY: flock is a C integer struct, and its reserved fields start zero.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_RDLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock
}

fn fcntl(file: &File, cmd: libc::c_int, lock: &mut libc::flock) -> rustix::io::Result<()> {
    // SAFETY: the live descriptor and initialized flock match both lock commands.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), cmd, lock as *mut libc::flock) };
    if result < 0 {
        Err(Errno::from_io_error(&std::io::Error::last_os_error()).expect("OS error"))
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Scope<'a> {
    Track(&'a str),
    Album(&'a str),
}

#[derive(Debug)]
pub struct Snapshot {
    path: PathBuf,
    album: bool,
    ancestry: Vec<DirectoryId>,
    entries: BTreeMap<PathBuf, EntryStamp>,
    busy: bool,
    changing: bool,
    blockers: BTreeSet<PathBuf>,
}

impl Snapshot {
    pub fn entry(&self, path: &Path) -> Option<&EntryStamp> {
        self.entries.get(path)
    }

    pub fn unavailable(&self) -> bool {
        self.busy || self.changing
    }

    fn probe_directory(&mut self, dir: &PinnedDirectory, path: &Path) -> Result<()> {
        if !shared_lock_acquired(dir.try_lock_shared())? {
            self.busy = true;
            self.blockers.insert(path.to_owned());
        }
        Ok(())
    }

    fn changed(&mut self, path: &Path) {
        self.changing = true;
        self.blockers.insert(path.to_owned());
    }

    pub(crate) fn blockers(&self) -> BTreeSet<PathBuf> {
        let mut blockers = self.blockers.clone();
        if self.changing && blockers.is_empty() {
            blockers.insert(self.path.clone());
        }
        blockers
    }

    fn visit(
        &mut self,
        parent: &PinnedDirectory,
        name: &OsStr,
        path: PathBuf,
        stat: &Stat,
        probe: bool,
    ) -> Result<()> {
        let stamp = EntryStamp::of(stat);
        if probe && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
            if let Some(file) = open_observed(parent, name, &stamp)? {
                let reader = lock_reader(file)?;
                if reader.busy() {
                    self.busy = true;
                    self.blockers.insert(path.clone());
                }
                if !same_entry(parent, name, &reader.file, &stamp)? {
                    self.changed(&path);
                }
            } else {
                self.changed(&path);
            }
        }
        self.entries.insert(path, stamp);
        Ok(())
    }

    fn covers(&self, path: &Path) -> bool {
        if self.album {
            return path.starts_with(&self.path);
        }
        path == self.path
            || self
                .path
                .to_str()
                .zip(path.to_str())
                .is_some_and(|(audio, lyric)| lyrics::matches(audio, lyric))
    }
}

/// Observe all entries relevant to a pending move. Running this on a blocking
/// worker avoids tying up the async executor on a slow filesystem.
pub fn snapshot(root: &Path, scope: Scope<'_>) -> Result<Snapshot> {
    observe_scope(root, scope, true)
}

fn observe_scope(root: &Path, scope: Scope<'_>, probe: bool) -> Result<Snapshot> {
    let (path, album) = match scope {
        Scope::Track(path) => (path, false),
        Scope::Album(path) => (path, true),
    };
    let (parent, name) = if album {
        (open_directory(root, path)?, "")
    } else {
        open_parent(root, path)?
    };
    let mut observed = Snapshot {
        path: path.into(),
        album,
        ancestry: parent.ancestors.clone(),
        entries: BTreeMap::new(),
        busy: false,
        changing: false,
        blockers: BTreeSet::new(),
    };
    if album {
        if probe && !path.is_empty() {
            let (source_parent, _) = open_parent(root, path)?;
            observed.probe_directory(&source_parent, Path::new(path).parent().unwrap())?;
        }
        album_entries(&mut observed, parent, probe)?;
    } else {
        if probe {
            observed.probe_directory(&parent, Path::new(path).parent().unwrap())?;
        }
        let audio = stat(&parent, name.as_ref())?.ok_or(Errno::NOENT)?;
        ensure!(
            FileIdentity::of(&audio).is_some(),
            "expected regular audio for {path:?}"
        );
        observed.visit(&parent, name.as_ref(), path.into(), &audio, probe)?;
        let sidecars = lyrics::lyric_names(&parent, name)?;
        for sidecar in &sidecars {
            if let Some(entry) = stat(&parent, sidecar.as_ref())? {
                observed.visit(
                    &parent,
                    sidecar.as_ref(),
                    Path::new(path).with_file_name(sidecar),
                    &entry,
                    probe,
                )?;
            } else {
                observed.changing = true;
            }
        }
        observed.changing |= lyrics::lyric_names(&parent, name)? != sidecars
            || stat(&parent, name.as_ref())?.as_ref().map(EntryStamp::of)
                != Some(EntryStamp::of(&audio));
    }
    let visible = if album {
        open_directory(root, path)
    } else {
        open_parent(root, path).map(|(dir, _)| dir)
    };
    match visible {
        Ok(visible) => observed.changing |= visible.ancestors != observed.ancestry,
        Err(error) if denied_path(&error) => observed.changing = true,
        Err(error) => return Err(error),
    }
    Ok(observed)
}

struct Branch {
    directory: PinnedDirectory,
    path: PathBuf,
    initial: EntryStamp,
    entries: Dir,
}

impl Branch {
    fn read(dir: PinnedDirectory, path: PathBuf) -> Result<Self> {
        let initial = EntryStamp::of(&fs::fstat(&dir)?);
        let entries = Dir::read_from(&dir)?;
        Ok(Self {
            directory: dir,
            path,
            initial,
            entries,
        })
    }
}

fn album_entries(observed: &mut Snapshot, album: PinnedDirectory, probe: bool) -> Result<()> {
    if probe {
        let path = observed.path.clone();
        observed.probe_directory(&album, &path)?;
    }
    let mut stack = vec![Branch::read(album, observed.path.clone())?];
    while let Some(branch) = stack.last_mut() {
        let Some(entry) = branch.entries.next() else {
            let current = EntryStamp::of(&fs::fstat(&branch.directory)?);
            if branch.initial != current {
                observed.changed(&branch.path);
            }
            let branch = stack.pop().expect("active album branch");
            observed.entries.insert(branch.path, branch.initial);
            continue;
        };
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let name = OsStr::from_bytes(bytes);
        let Some(found) = stat(&branch.directory, name)? else {
            observed.changed(&branch.path.join(name));
            continue;
        };
        let path = branch.path.join(name);
        if FileType::from_raw_mode(found.st_mode) == FileType::Directory {
            let mut child = branch.directory.duplicate()?;
            match child.descend(name) {
                Ok(()) => (),
                Err(error) if denied_path(&error) => {
                    observed.changed(&path);
                    continue;
                }
                Err(error) => return Err(error),
            }
            ensure!(
                !branch.directory.ancestors.contains(&child.id()),
                "directory cycle in album activity"
            );
            let child = Branch::read(child, path)?;
            if child.initial != EntryStamp::of(&found) {
                observed.changed(&child.path);
            }
            if probe {
                observed.probe_directory(&child.directory, &child.path)?;
            }
            stack.push(child);
        } else {
            observed.visit(&branch.directory, name, path, &found, probe)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Ready,
    Busy,
    Grace(Duration),
}

#[derive(Default)]
pub struct Grace {
    previous: Option<Snapshot>,
    last_external: Option<Instant>,
    writes: BTreeMap<PathBuf, (Instant, Instant)>,
}

impl Grace {
    pub(crate) fn external_activity(
        &mut self,
        observed: &Snapshot,
        now: Instant,
        delay: Duration,
    ) -> (BTreeSet<PathBuf>, Duration) {
        let mut paths = observed.blockers();
        if observed.unavailable() {
            self.writes.clear();
            return (paths, Duration::ZERO);
        }
        self.writes
            .retain(|_, (_, last)| now.saturating_duration_since(*last) <= delay);
        if let Some(previous) = &self.previous
            && !previous.busy
        {
            for (path, entry) in &observed.entries {
                if previous.entry(path) != Some(entry) {
                    paths.insert(path.clone());
                }
            }
            for path in previous.entries.keys() {
                if observed.entry(path).is_none() {
                    paths.insert(path.clone());
                }
            }
        }
        let mut elapsed = Duration::ZERO;
        for path in &paths {
            let (start, last) = self.writes.entry(path.clone()).or_insert((now, now));
            *last = now;
            elapsed = elapsed.max(now.saturating_duration_since(*start));
        }
        (paths, elapsed)
    }

    /// Replace one baseline entry only when the exact pre-mutation observation
    /// is still known. This preserves the timer across a series of own writes.
    pub fn record_own_change(
        &mut self,
        path: &Path,
        before: Option<&EntryStamp>,
        after: Option<&EntryStamp>,
    ) {
        let Some(previous) = self.previous.as_mut() else {
            return;
        };
        if !previous.covers(path) || previous.entry(path) != before {
            return;
        }
        if let Some(after) = after {
            previous.entries.insert(path.to_owned(), after.clone());
        } else {
            previous.entries.remove(path);
        }
    }

    pub fn observe(&mut self, observed: Snapshot, now: Instant, delay: Duration) -> Gate {
        if observed.changing {
            self.last_external = Some(now);
            return Gate::Busy;
        }
        let busy = observed.busy;
        if busy
            || self.previous.as_ref().is_none_or(|previous| {
                previous.busy
                    || previous.ancestry != observed.ancestry
                    || previous.path != observed.path
                    || previous.album != observed.album
                    || previous.entries != observed.entries
            })
        {
            self.last_external = Some(now);
        }
        self.previous = Some(observed);
        if busy {
            return Gate::Busy;
        }
        let elapsed = now.saturating_duration_since(self.last_external.unwrap_or(now));
        match delay.saturating_sub(elapsed) {
            remaining if remaining.is_zero() => Gate::Ready,
            remaining => Gate::Grace(remaining),
        }
    }
}

#[cfg(test)]
mod tests;
