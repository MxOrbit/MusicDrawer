use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct DirectoryId {
    pub(super) device: u64,
    pub(super) inode: u64,
}

pub(crate) struct PinnedDirectory {
    fd: DirectoryFd,
    pub(crate) ancestors: Vec<DirectoryId>,
}

struct DirectoryFd {
    fd: OwnedFd,
    locked: AtomicBool,
}

impl DirectoryFd {
    fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            locked: AtomicBool::new(false),
        }
    }
}

impl AsFd for DirectoryFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for DirectoryFd {
    fn drop(&mut self) {
        if *self.locked.get_mut() {
            // A forked child can share the open file description until exec.
            let _ = fs::flock(&self.fd, FlockOperation::Unlock);
        }
    }
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl PinnedDirectory {
    pub(super) fn id(&self) -> DirectoryId {
        *self
            .ancestors
            .last()
            .expect("opened directory has an identity")
    }

    pub(super) fn descend(&mut self, name: &OsStr) -> Result<()> {
        let fd = fs::openat(&self.fd, name, DIR_FLAGS, Mode::empty())
            .with_context(|| format!("open music directory component {name:?}"))?;
        self.ancestors.push(directory_id(&fd)?);
        self.fd = DirectoryFd::new(fd);
        Ok(())
    }

    pub(crate) fn open_child(&self, name: &OsStr) -> Result<Self> {
        let mut child = self.duplicate()?;
        child.descend(name)?;
        Ok(child)
    }

    pub(super) fn try_lock_exclusive(&self) -> rustix::io::Result<()> {
        self.lock(FlockOperation::NonBlockingLockExclusive)
    }

    pub(super) fn try_lock_shared(&self) -> rustix::io::Result<()> {
        self.lock(FlockOperation::NonBlockingLockShared)
    }

    fn lock(&self, operation: FlockOperation) -> rustix::io::Result<()> {
        fs::flock(&self.fd, operation)?;
        self.fd.locked.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            fd: DirectoryFd::new(rustix::io::fcntl_dupfd_cloexec(&self.fd, 0)?),
            ancestors: self.ancestors.clone(),
        })
    }
}

impl AsFd for PinnedDirectory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0'])
}

pub(super) fn split_path(path: &str) -> Option<(&str, &str)> {
    if !path.split('/').all(valid_name) {
        return None;
    }
    Some(path.rsplit_once('/').unwrap_or(("", path)))
}

/// Open every directory component without following symlinks and pin the file's parent.
pub(crate) fn open_parent<'a>(root: &Path, path: &'a str) -> Result<(PinnedDirectory, &'a str)> {
    let (parent, name) = split_path(path).context("invalid relative music path")?;
    Ok((open_directory(root, parent)?, name))
}

pub(crate) fn open_directory(root: &Path, parent: &str) -> Result<PinnedDirectory> {
    ensure!(
        parent.is_empty() || split_path(parent).is_some(),
        "invalid relative music directory"
    );
    let root_bytes = root.as_os_str().as_encoded_bytes();
    ensure!(
        root_bytes == b"/"
            || root_bytes
                .strip_prefix(b"/")
                .is_some_and(|relative| relative
                    .split(|byte| *byte == b'/')
                    .all(|part| !part.is_empty() && !matches!(part, b"." | b".."))),
        "music root must be a canonical absolute directory"
    );

    let fd = fs::open("/", DIR_FLAGS, Mode::empty())?;
    let ancestors = vec![directory_id(&fd)?];
    let mut directory = PinnedDirectory {
        fd: DirectoryFd::new(fd),
        ancestors,
    };
    for component in root.iter().skip(1).chain(
        parent
            .split('/')
            .filter(|part| !part.is_empty())
            .map(OsStr::new),
    ) {
        directory.descend(component)?;
    }
    Ok(directory)
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn directory_id(fd: &OwnedFd) -> Result<DirectoryId> {
    let stat = fs::fstat(fd)?;
    Ok(DirectoryId {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
    })
}

pub(super) fn stat(directory: &PinnedDirectory, name: &str) -> Result<Option<Stat>> {
    match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect music entry {name:?}")),
    }
}
