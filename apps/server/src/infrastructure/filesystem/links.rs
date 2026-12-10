use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    DirectoryId, FileIdentity, PinnedDirectory, archive::suffix, denied_path, open_directory,
    open_parent, relative_path, reopen, split_path, stat,
};
use crate::domain::organization::MAX_PATH_BYTES;
use crate::infrastructure::audio::is_music;

const SLOT: &str = "link";

#[derive(Debug)]
pub enum Preparation {
    Ready(Intent),
    Unchanged(Receipt),
    Conflict,
}

#[derive(Debug)]
pub enum Step {
    Checkpoint(Intent),
    Done(Receipt),
    Conflict,
    /// Keep the persisted checkpoint until the remaining entries can be reconciled.
    Pending,
    Unsupported,
}

/// Persist before calling advance and replace it durably after each checkpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    link_path: String,
    prefix: String,
    ancestors: Vec<DirectoryId>,
    target: Target,
    old: Option<LinkEvidence>,
    token: String,
    phase: Phase,
}

impl Intent {
    pub fn may_have_published(&self) -> bool {
        matches!(self.phase, Phase::Ready { .. })
    }

    /// Root-relative slot used to keep the replacement, or the displaced entry after exchange.
    pub fn staging_path(&self) -> String {
        let parent = self
            .link_path
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        relative_path(&relative_path(parent, &self.staging_name()), SLOT)
    }

    fn staging_name(&self) -> String {
        format!(".musicdrawer-link-{}", self.token)
    }
}

/// Evidence for one application-owned link within the configured root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    link_path: String,
    ancestors: Vec<DirectoryId>,
    target: Target,
    link: LinkEvidence,
}

impl Receipt {
    pub fn link_path(&self) -> &str {
        &self.link_path
    }

    pub fn target_path(&self) -> &str {
        &self.target.path
    }

    pub fn target_identity(&self) -> &FileIdentity {
        &self.target.identity
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Target {
    path: String,
    ancestors: Vec<DirectoryId>,
    identity: FileIdentity,
}

impl Target {
    fn open(&self, root: &Path) -> Result<Option<PinnedDirectory>> {
        let (parent, _) = split_path(&self.path).context("invalid link target")?;
        reopen(root, parent, &self.ancestors)
    }

    fn matches(&self, dir: &PinnedDirectory) -> Result<bool> {
        let (_, name) = split_path(&self.path).context("invalid link target")?;
        self.identity.matches(dir, name)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Phase {
    Planned,
    Ready {
        staging: DirectoryId,
        replacement: LinkEvidence,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LinkEvidence {
    inode: LinkInode,
    changed: (i64, i64),
    relative: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LinkInode {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    born: Option<(i64, i64)>,
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Absent,
    Link(LinkEvidence),
    Other,
}

impl Entry {
    fn exact(&self, evidence: &LinkEvidence) -> bool {
        matches!(self, Self::Link(link) if link == evidence)
    }

    fn moved(&self, evidence: &LinkEvidence) -> bool {
        // The rename can change ctime on both inodes. The other symlink
        // metadata and the link contents survive a rename.
        matches!(self, Self::Link(link) if link.inode == evidence.inode && link.relative == evidence.relative)
    }

    fn may_be_displaced(&self, replacement: &LinkEvidence) -> bool {
        *self != Self::Absent && !self.moved(replacement)
    }
}

fn valid_path(root: &Path, path: &str) -> bool {
    split_path(path).is_some()
        && is_music(Path::new(path))
        && path.split('/').all(|part| part.len() <= 255)
        && root.join(path).as_os_str().len() <= MAX_PATH_BYTES
}

fn relative_target(parent: &str, target: &str) -> String {
    let mut parent = parent.split('/').filter(|part| !part.is_empty()).peekable();
    let mut target = target.split('/').peekable();
    while parent.peek().is_some() && parent.peek() == target.peek() {
        parent.next();
        target.next();
    }
    parent
        .map(|_| "..")
        .chain(target)
        .collect::<Vec<_>>()
        .join("/")
}

fn open_target(root: &Path, path: &str, expected: &FileIdentity) -> Result<Option<Target>> {
    if !valid_path(root, path) {
        return Ok(None);
    }
    let (dir, name) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(expected.matches(&dir, name)?.then(|| Target {
        path: path.to_owned(),
        ancestors: dir.ancestors,
        identity: expected.clone(),
    }))
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn link_inode(dir: &PinnedDirectory, name: &str, stat: &Stat) -> LinkInode {
    #[cfg(target_vendor = "apple")]
    let born = {
        let _ = (dir, name);
        Some((stat.st_birthtime, stat.st_birthtime_nsec))
    };
    #[cfg(target_os = "linux")]
    let born = fs::statx(dir, name, AtFlags::SYMLINK_NOFOLLOW, fs::StatxFlags::BTIME)
        .ok()
        .filter(|extra| extra.stx_mask & fs::StatxFlags::BTIME.bits() != 0)
        .map(|extra| (extra.stx_btime.tv_sec, i64::from(extra.stx_btime.tv_nsec)));
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    let born = {
        let _ = (dir, name);
        None
    };
    LinkInode {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
        born,
    }
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn change_time(stat: &Stat) -> (i64, i64) {
    (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
}

fn observe(dir: &PinnedDirectory, name: &str) -> Result<Entry> {
    let Some(before) = stat(dir, name)? else {
        return Ok(Entry::Absent);
    };
    if FileType::from_raw_mode(before.st_mode) != FileType::Symlink || before.st_nlink != 1 {
        return Ok(Entry::Other);
    }
    let relative = match fs::readlinkat(dir, name, Vec::new()) {
        Ok(value) => match value.into_string() {
            Ok(value) => value,
            Err(_) => return Ok(Entry::Other),
        },
        Err(Errno::NOENT | Errno::INVAL) => return Ok(Entry::Other),
        Err(error) => return Err(error.into()),
    };
    let evidence = LinkEvidence {
        inode: link_inode(dir, name, &before),
        changed: change_time(&before),
        relative,
    };
    if !stat(dir, name)?.is_some_and(|after| {
        FileType::from_raw_mode(after.st_mode) == FileType::Symlink
            && after.st_nlink == 1
            && after.st_dev == before.st_dev
            && after.st_ino == before.st_ino
            && after.st_mtime == before.st_mtime
            && after.st_mtime_nsec == before.st_mtime_nsec
            && change_time(&after) == evidence.changed
    }) {
        return Ok(Entry::Other);
    }
    Ok(Entry::Link(evidence))
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn pin_link(dir: &PinnedDirectory, name: &str, expected: &LinkEvidence) -> Result<Option<OwnedFd>> {
    #[cfg(target_vendor = "apple")]
    let flags = OFlags::SYMLINK | OFlags::NONBLOCK;
    #[cfg(target_os = "linux")]
    let flags = OFlags::PATH | OFlags::NOFOLLOW;
    let fd = match fs::openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fs::fstat(&fd)?;
    Ok((FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
        && stat.st_nlink == 1
        && stat.st_dev as u64 == expected.inode.device
        && stat.st_ino as u64 == expected.inode.inode
        && change_time(&stat) == expected.changed
        && observe(dir, name)?.exact(expected))
    .then_some(fd))
}

fn pinned_prefix(
    root: &Path,
    anchor: &str,
    parent: &str,
) -> Result<Option<(String, PinnedDirectory)>> {
    let Ok(parts) = suffix(anchor, parent) else {
        return Ok(None);
    };
    let mut prefix = anchor.to_owned();
    let mut dir = match open_directory(root, anchor) {
        Ok(dir) => dir,
        Err(error) if denied_path(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    for part in parts {
        match dir.descend(OsStr::new(part)) {
            Ok(()) => prefix = relative_path(&prefix, part),
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => break,
            Err(error) if denied_path(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(Some((prefix, dir)))
}

pub fn prepare_create(
    root: &Path,
    link_path: &str,
    destination_anchor: &str,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Preparation> {
    if !valid_path(root, link_path) || link_path == target_path {
        return Ok(Preparation::Conflict);
    }
    let (parent, name) = split_path(link_path).expect("validated link path");
    let Some(target) = open_target(root, target_path, expected)? else {
        return Ok(Preparation::Conflict);
    };
    let Some((prefix, dir)) = pinned_prefix(root, destination_anchor, parent)? else {
        return Ok(Preparation::Conflict);
    };
    if relative_target(parent, target_path).len() > MAX_PATH_BYTES
        || (prefix == parent && observe(&dir, name)? != Entry::Absent)
    {
        return Ok(Preparation::Conflict);
    }
    Ok(Preparation::Ready(Intent {
        link_path: link_path.into(),
        prefix,
        ancestors: dir.ancestors,
        target,
        old: None,
        token: Uuid::new_v4().to_string(),
        phase: Phase::Planned,
    }))
}

fn owned_link(root: &Path, receipt: &Receipt) -> Result<Option<PinnedDirectory>> {
    if !valid_path(root, &receipt.link_path) || !valid_path(root, receipt.target_path()) {
        return Ok(None);
    }
    let (parent, name) = split_path(&receipt.link_path).expect("validated receipt path");
    if relative_target(parent, receipt.target_path()) != receipt.link.relative {
        return Ok(None);
    }
    let Some(dir) = reopen(root, parent, &receipt.ancestors)? else {
        return Ok(None);
    };
    Ok(observe(&dir, name)?.exact(&receipt.link).then_some(dir))
}

pub fn prepare_retarget(
    root: &Path,
    receipt: &Receipt,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Preparation> {
    if receipt.link_path == target_path {
        return Ok(Preparation::Conflict);
    }
    let Some(dir) = owned_link(root, receipt)? else {
        return Ok(Preparation::Conflict);
    };
    let Some(target) = open_target(root, target_path, expected)? else {
        return Ok(Preparation::Conflict);
    };
    let (parent, _) = split_path(&receipt.link_path).expect("validated receipt path");
    if relative_target(parent, target_path).len() > MAX_PATH_BYTES {
        return Ok(Preparation::Conflict);
    }
    if receipt.target_path() == target_path {
        return Ok(Preparation::Unchanged(Receipt {
            target,
            ..receipt.clone()
        }));
    }
    Ok(Preparation::Ready(Intent {
        link_path: receipt.link_path.clone(),
        prefix: parent.to_owned(),
        ancestors: dir.ancestors,
        target,
        old: Some(receipt.link.clone()),
        token: Uuid::new_v4().to_string(),
        phase: Phase::Planned,
    }))
}

/// Check the managed symlink and the requested version of its physical target.
pub fn verify(
    root: &Path,
    receipt: &Receipt,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<bool> {
    if receipt.target_path() != target_path || owned_link(root, receipt)?.is_none() {
        return Ok(false);
    }
    let Some(target) = receipt.target.open(root)? else {
        return Ok(false);
    };
    let (_, name) = split_path(target_path).context("invalid link target")?;
    expected.matches(&target, name)
}

/// The directory (and its contents) is only adopted from a persisted identity.
enum Workspace {
    Missing,
    Changed,
    Owned(PinnedDirectory),
}

fn workspace(dir: &PinnedDirectory, name: &str, expected: DirectoryId) -> Result<Workspace> {
    let mut stage = dir.duplicate()?;
    match stage.descend(OsStr::new(name)) {
        Ok(()) if stage.id() == expected => Ok(Workspace::Owned(stage)),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            Ok(Workspace::Missing)
        }
        Ok(()) => Ok(Workspace::Changed),
        Err(error) if denied_path(&error) => Ok(Workspace::Changed),
        Err(error) => Err(error),
    }
}

fn stage_link(dir: &PinnedDirectory, intent: &Intent, relative: &str, temp: &str) -> Result<Step> {
    let mut next = intent.clone();
    match fs::mkdirat(dir, temp, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            // A crash before checkpointing may leave a stage whose identity we
            // never recorded. Preserve it and create a fresh reservation.
            next.token = Uuid::new_v4().to_string();
            return Ok(Step::Checkpoint(next));
        }
        Err(error) => return Err(error.into()),
    }
    let mut stage = dir.duplicate()?;
    stage.descend(OsStr::new(temp))?;
    fs::symlinkat(relative, &stage, SLOT)?;
    let Entry::Link(replacement) = observe(&stage, SLOT)? else {
        return Ok(Step::Conflict);
    };
    if replacement.relative != relative {
        return Ok(Step::Conflict);
    }
    fs::fsync(&stage)?;
    fs::fsync(dir)?;
    next.phase = Phase::Ready {
        staging: stage.id(),
        replacement,
    };
    Ok(Step::Checkpoint(next))
}

fn current_parent(root: &Path, path: &str, dir: &PinnedDirectory) -> Result<bool> {
    Ok(reopen(root, path, &dir.ancestors)?.is_some())
}

/// Advance one durable step. Replay the last stored checkpoint after a crash.
pub fn advance(root: &Path, intent: &Intent) -> Result<Step> {
    advance_with(root, intent, |from, source, to, dest, flags| {
        fs::renameat_with(from, source, to, dest, flags)
    })
}

fn unsupported(error: Errno) -> bool {
    [Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error)
}

fn advance_with(
    root: &Path,
    intent: &Intent,
    rename: impl Fn(
        &PinnedDirectory,
        &str,
        &PinnedDirectory,
        &str,
        RenameFlags,
    ) -> rustix::io::Result<()>,
) -> Result<Step> {
    let (parent, name) = split_path(&intent.link_path).context("invalid link intent path")?;
    let relative = relative_target(parent, &intent.target.path);
    if !valid_path(root, &intent.link_path)
        || !valid_path(root, &intent.target.path)
        || intent.link_path == intent.target.path
        || relative.len() > MAX_PATH_BYTES
    {
        return Ok(Step::Conflict);
    }
    let unresolved_parent = || {
        if intent.may_have_published() {
            Step::Pending
        } else {
            Step::Conflict
        }
    };
    let Some(dir) = reopen(root, &intent.prefix, &intent.ancestors)? else {
        return Ok(unresolved_parent());
    };
    let target = intent.target.open(root)?;
    // Repository file moves and tag writes also lock the affected directories.
    if let Some(target) = target.as_ref().filter(|target| dir.id() != target.id()) {
        let (first, second) = if dir.id() <= target.id() {
            (&dir, target)
        } else {
            (target, &dir)
        };
        fs::flock(first, FlockOperation::LockExclusive)?;
        fs::flock(second, FlockOperation::LockExclusive)?;
    } else {
        fs::flock(&dir, FlockOperation::LockExclusive)?;
    }
    if !current_parent(root, &intent.prefix, &dir)? {
        return Ok(unresolved_parent());
    }
    let target_matches = || -> Result<bool> {
        let Some(target) = &target else {
            return Ok(false);
        };
        Ok(intent.target.open(root)?.is_some() && intent.target.matches(target)?)
    };
    Uuid::parse_str(&intent.token).context("invalid link staging token")?;
    let temp = intent.staging_name();
    if let Some(part) = suffix(&intent.prefix, parent)?.next() {
        if !matches!(intent.phase, Phase::Planned) || !target_matches()? {
            return Ok(Step::Conflict);
        }
        match fs::mkdirat(&dir, part, Mode::from_raw_mode(0o777)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        fs::fsync(&dir)?;
        let mut next = intent.clone();
        next.prefix = relative_path(&intent.prefix, part);
        let mut dir = dir;
        match dir.descend(OsStr::new(part)) {
            Ok(()) => next.ancestors = dir.ancestors,
            Err(error) if denied_path(&error) => return Ok(Step::Conflict),
            Err(error) => return Err(error),
        }
        return Ok(Step::Checkpoint(next));
    }

    let visible = observe(&dir, name)?;
    let original = |entry: &Entry| match &intent.old {
        Some(old) => entry.exact(old),
        None => *entry == Entry::Absent,
    };
    let Phase::Ready {
        staging,
        replacement,
    } = &intent.phase
    else {
        if !original(&visible) || !target_matches()? {
            return Ok(Step::Conflict);
        }
        return stage_link(&dir, intent, &relative, &temp);
    };
    if replacement.relative != relative {
        return Ok(Step::Conflict);
    }
    let stage = match workspace(&dir, &temp, *staging)? {
        Workspace::Missing => None,
        Workspace::Changed => return Ok(Step::Pending),
        Workspace::Owned(dir) => Some(dir),
    };
    let staged = || match &stage {
        Some(stage) => observe(stage, SLOT),
        None => Ok(Entry::Absent),
    };
    let discard_replacement = |outcome| -> Result<Step> {
        if staged()?.moved(replacement) {
            cleanup(&dir, &temp, stage.as_ref(), Some(replacement))?;
        }
        if staged()?.may_be_displaced(replacement) {
            return Ok(Step::Pending);
        }
        Ok(outcome)
    };
    let mut visible = visible;
    // Keep both verified inodes live until reconciliation. If some writer
    // removes one of the names, its inode cannot be reused during exchange.
    let _pins = if !visible.moved(replacement) {
        let staged_link = staged()?;
        if !original(&visible) || !staged_link.exact(replacement) || !target_matches()? {
            return discard_replacement(Step::Conflict);
        }
        let staged_dir = stage.as_ref().expect("observed staged symlink");
        if !current_parent(root, parent, &dir)?
            || !matches!(workspace(&dir, &temp, *staging)?, Workspace::Owned(_))
        {
            return Ok(Step::Pending);
        }
        let Some(replacement_fd) = pin_link(staged_dir, SLOT, replacement)? else {
            return discard_replacement(Step::Conflict);
        };
        let old_fd = if let Some(old) = &intent.old {
            let Some(fd) = pin_link(&dir, name, old)? else {
                return discard_replacement(Step::Conflict);
            };
            Some(fd)
        } else {
            None
        };
        let flags = if intent.old.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        match rename(staged_dir, SLOT, &dir, name, flags) {
            Ok(()) => {
                fs::fsync(staged_dir)?;
                fs::fsync(&dir)?;
            }
            Err(Errno::EXIST | Errno::NOENT) => return discard_replacement(Step::Conflict),
            Err(error) if unsupported(error) => return discard_replacement(Step::Unsupported),
            Err(error) => return Err(error.into()),
        }
        visible = observe(&dir, name)?;
        Some((replacement_fd, old_fd))
    } else {
        None
    };
    if !visible.moved(replacement) {
        return discard_replacement(Step::Conflict);
    }
    let displaced = staged()?;
    let cleaned = match (&intent.old, &displaced) {
        (_, Entry::Absent) => cleanup(&dir, &temp, stage.as_ref(), None)?,
        (Some(old), displaced) if displaced.moved(old) => {
            if !target_matches()?
                || !current_parent(root, parent, &dir)?
                || !observe(&dir, name)?.moved(replacement)
            {
                return Ok(Step::Pending);
            }
            cleanup(&dir, &temp, stage.as_ref(), Some(old))?
        }
        (Some(_), _) => {
            // Exchange preserves an occupant that arrived after the ownership
            // check. Restore it even on replay, and never unlink that occupant.
            let stage = stage.as_ref().expect("observed displaced entry");
            if !current_parent(root, parent, &dir)?
                || !matches!(workspace(&dir, &temp, *staging)?, Workspace::Owned(_))
                || !observe(&dir, name)?.moved(replacement)
            {
                return Ok(Step::Pending);
            }
            match rename(stage, SLOT, &dir, name, RenameFlags::EXCHANGE) {
                Ok(()) => {
                    fs::fsync(stage)?;
                    fs::fsync(&dir)?;
                }
                Err(Errno::EXIST | Errno::NOENT) => return Ok(Step::Pending),
                Err(error) if unsupported(error) => return Ok(Step::Pending),
                Err(error) => return Err(error.into()),
            }
            return discard_replacement(Step::Conflict);
        }
        (None, _) => return Ok(Step::Pending),
    };
    if !cleaned {
        return Ok(Step::Pending);
    }
    if !target_matches()? || !current_parent(root, parent, &dir)? {
        return Ok(Step::Conflict);
    }
    let Entry::Link(link) = observe(&dir, name)? else {
        return Ok(Step::Conflict);
    };
    if !Entry::Link(link.clone()).moved(replacement) {
        return Ok(Step::Conflict);
    }
    fs::fsync(&dir)?;
    Ok(Step::Done(Receipt {
        link_path: intent.link_path.clone(),
        ancestors: dir.ancestors.clone(),
        target: intent.target.clone(),
        link,
    }))
}

fn cleanup(
    dir: &PinnedDirectory,
    temp: &str,
    stage: Option<&PinnedDirectory>,
    remove: Option<&LinkEvidence>,
) -> Result<bool> {
    let Some(stage) = stage else {
        return Ok(true);
    };
    match workspace(dir, temp, stage.id())? {
        Workspace::Owned(_) => {}
        Workspace::Missing => return Ok(true),
        Workspace::Changed => return Ok(false),
    }
    if let Some(expected) = remove {
        match observe(stage, SLOT)? {
            Entry::Absent => {}
            entry if entry.moved(expected) => {
                fs::unlinkat(stage, SLOT, AtFlags::empty())?;
                fs::fsync(stage)?;
            }
            _ => return Ok(false),
        }
    }
    match workspace(dir, temp, stage.id())? {
        Workspace::Owned(_) => {
            match fs::unlinkat(dir, temp, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(Errno::NOTEMPTY) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            fs::fsync(dir)?;
        }
        Workspace::Missing => {}
        Workspace::Changed => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
