use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, AtFlags, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct DirectoryId {
    device: u64,
    inode: u64,
}

pub(crate) struct PinnedDirectory {
    fd: OwnedFd,
    pub(crate) ancestors: Vec<DirectoryId>,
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

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = fs::open("/", flags, Mode::empty())?;
    let mut ancestors = vec![directory_id(&fd)?];
    for component in root.iter().skip(1).chain(
        parent
            .split('/')
            .filter(|part| !part.is_empty())
            .map(OsStr::new),
    ) {
        fd = fs::openat(&fd, component, flags, Mode::empty())
            .with_context(|| format!("open music directory component {component:?}"))?;
        ancestors.push(directory_id(&fd)?);
    }
    Ok(PinnedDirectory { fd, ancestors })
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
