use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::activity::{EntryStamp, publishing};
use super::{
    DirectoryId, FileIdentity, PinnedDirectory, archive::suffix, denied_path, directory_path,
    open_directory, open_parent, relative_path, release_archive::directory_names, reopen,
    reopen_observed, split_path, stat, sync_move_directory,
};
use crate::domain::organization::MAX_PATH_BYTES;
use crate::infrastructure::audio::is_music;

mod removal;
pub(crate) use removal::preflight_remove;
pub(crate) use removal::reconcile_remove;
pub use removal::{Removal, RemovalStep, advance_remove, prepare_remove};

const SLOT: &str = "link";

#[derive(Debug)]
pub enum Preparation {
    Ready(Intent),
    Unchanged(Receipt),
    Conflict(anyhow::Error),
}

#[derive(Debug)]
pub enum Step {
    Checkpoint(Intent),
    Done(Receipt),
    Conflict(anyhow::Error),
    /// Keep the persisted checkpoint until the remaining entries can be reconciled.
    Pending(anyhow::Error),
    Unsupported(anyhow::Error),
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
    pub(crate) fn refresh_target(&mut self, current: &FileIdentity) -> Result<()> {
        anyhow::ensure!(
            self.target.identity.same_file(current),
            "Managed link target was replaced"
        );
        self.target.identity.clone_from(current);
        Ok(())
    }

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
pub(crate) struct Target {
    path: String,
    ancestors: Vec<DirectoryId>,
    identity: FileIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    born: Option<(i64, i64)>,
}

impl Target {
    fn open(&self, root: &Path) -> Result<Option<PinnedDirectory>> {
        let (parent, _) = split_path(&self.path).context("invalid link target")?;
        reopen(root, parent, &self.ancestors)
    }

    fn matches(&self, dir: &PinnedDirectory) -> Result<bool> {
        let (_, name) = split_path(&self.path).context("invalid link target")?;
        let Some(actual) = target_evidence(dir, name)? else {
            return Ok(false);
        };
        Ok(actual.identity == self.identity && self.birth_matches(actual.born)?)
    }

    fn birth_matches(&self, actual: Option<(i64, i64)>) -> Result<bool> {
        match self.born {
            Some(expected) => {
                Ok(actual.context("Cannot read recorded target birth time")? == expected)
            }
            None => Ok(true),
        }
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

impl LinkEvidence {
    fn same_link(&self, other: &Self) -> bool {
        self.inode == other.inode && self.relative == other.relative
    }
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
    Unverified(Errno),
}

impl Entry {
    fn exact(&self, evidence: &LinkEvidence) -> bool {
        matches!(self, Self::Link(link) if link == evidence)
    }

    fn moved(&self, evidence: &LinkEvidence) -> bool {
        // The rename can change ctime on both inodes. The other symlink
        // metadata and the link contents survive a rename.
        matches!(self, Self::Link(link) if link.same_link(evidence))
    }

    fn may_be_displaced(&self, replacement: &LinkEvidence) -> bool {
        *self != Self::Absent && !self.moved(replacement)
    }

    fn conflict(&self, message: String) -> anyhow::Error {
        match self {
            Self::Unverified(errno) => anyhow::Error::from(*errno).context(message),
            _ => anyhow::anyhow!(message),
        }
    }
}

fn valid_path(root: &Path, path: &str) -> bool {
    split_path(path).is_some()
        && (is_music(Path::new(path)) || super::release_archive::companion(path))
        && path.split('/').all(|part| part.len() <= 255)
        && root.join(path).as_os_str().len() <= MAX_PATH_BYTES
}

fn valid_pair(root: &Path, path: &str, target: &str) -> bool {
    path != target
        && valid_path(root, path)
        && valid_path(root, target)
        && ((is_music(Path::new(path)) && is_music(Path::new(target)))
            || super::release_archive::extension(path) == super::release_archive::extension(target))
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

fn open_target(root: &Path, path: &str, expected: &FileIdentity) -> Result<Result<Target>> {
    let (dir, name) = match open_parent(root, path)
        .with_context(|| format!("Open parent of link target {path:?}"))
    {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return Ok(Err(error)),
        Err(error) => return Err(error),
    };
    let evidence =
        target_evidence(&dir, name).with_context(|| format!("Verify link target {path:?}"))?;
    let Some(evidence) = evidence.filter(|evidence| &evidence.identity == expected) else {
        return Ok(Err(anyhow::anyhow!(
            "Link target {path:?} is missing or changed"
        )));
    };
    Ok(Ok(Target {
        path: path.to_owned(),
        ancestors: dir.ancestors,
        identity: evidence.identity,
        born: evidence.born,
    }))
}

struct TargetEvidence {
    identity: FileIdentity,
    born: Option<(i64, i64)>,
    single_name: bool,
}

fn target_evidence(dir: &PinnedDirectory, name: &str) -> Result<Option<TargetEvidence>> {
    let Some(before) = stat(dir, name)? else {
        return Ok(None);
    };
    let Some(identity) = FileIdentity::of(&before) else {
        return Ok(None);
    };
    let born = birth(dir, name, &before);
    anyhow::ensure!(
        stat(dir, name)?.is_some_and(|after| {
            FileIdentity::of(&after).as_ref() == Some(&identity)
                && change_time(&after) == change_time(&before)
        }),
        "Link target {name:?} changed during verification"
    );
    Ok(Some(TargetEvidence {
        identity,
        born,
        single_name: before.st_nlink == 1,
    }))
}

fn birth(dir: &PinnedDirectory, name: &str, stat: &Stat) -> Option<(i64, i64)> {
    #[cfg(target_vendor = "apple")]
    {
        let _ = (dir, name);
        Some((stat.st_birthtime, stat.st_birthtime_nsec))
    }
    #[cfg(target_os = "linux")]
    {
        let mask = fs::StatxFlags::BTIME | fs::StatxFlags::INO;
        let extra = fs::statx(dir, name, AtFlags::SYMLINK_NOFOLLOW, mask).ok()?;
        (extra.stx_mask & mask.bits() == mask.bits() && extra.stx_ino == stat.st_ino)
            .then(|| (extra.stx_btime.tv_sec, i64::from(extra.stx_btime.tv_nsec)))
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (dir, name);
        None
    }
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn link_inode(dir: &PinnedDirectory, name: &str, stat: &Stat) -> LinkInode {
    LinkInode {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
        born: birth(dir, name, stat),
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
        Err(errno @ (Errno::NOENT | Errno::INVAL)) => return Ok(Entry::Unverified(errno)),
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
        return Ok(Entry::Unverified(Errno::AGAIN));
    }
    Ok(Entry::Link(evidence))
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn pin_link(dir: &PinnedDirectory, name: &str, expected: &LinkEvidence) -> Result<Result<OwnedFd>> {
    #[cfg(target_vendor = "apple")]
    let flags = OFlags::SYMLINK | OFlags::NONBLOCK;
    #[cfg(target_os = "linux")]
    let flags = OFlags::PATH | OFlags::NOFOLLOW;
    let fd = match fs::openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(errno @ (Errno::NOENT | Errno::LOOP | Errno::NOTDIR)) => return Ok(Err(errno.into())),
        Err(error) => return Err(error.into()),
    };
    let stat = fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
        && stat.st_nlink == 1
        && stat.st_dev as u64 == expected.inode.device
        && stat.st_ino as u64 == expected.inode.inode
        && change_time(&stat) == expected.changed
    {
        let observed = observe(dir, name)?;
        if observed.exact(expected) {
            return Ok(Ok(fd));
        }
        return Ok(Err(observed.conflict(
            "Symlink no longer matches its recorded identity".into(),
        )));
    }
    Ok(Err(anyhow::anyhow!(
        "Open symlink does not match its recorded identity"
    )))
}

fn pinned_prefix(
    root: &Path,
    anchor: &str,
    parent: &str,
) -> Result<Result<(String, PinnedDirectory)>> {
    let parts = match suffix(anchor, parent).with_context(|| {
        format!(
            "Resolve link directory {parent:?} below {:?}",
            directory_path(anchor)
        )
    }) {
        Ok(parts) => parts,
        Err(error) => return Ok(Err(error)),
    };
    let mut prefix = anchor.to_owned();
    let mut dir = match open_directory(root, anchor)
        .with_context(|| format!("Open link anchor {:?}", directory_path(anchor)))
    {
        Ok(dir) => dir,
        Err(error) if denied_path(&error) => return Ok(Err(error)),
        Err(error) => return Err(error),
    };
    for part in parts {
        let next = relative_path(&prefix, part);
        match dir
            .descend(OsStr::new(part))
            .with_context(|| format!("Open link destination directory {next:?}"))
        {
            Ok(()) => prefix = next,
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => break,
            Err(error) if denied_path(&error) => return Ok(Err(error)),
            Err(error) => return Err(error),
        }
    }
    Ok(Ok((prefix, dir)))
}

pub fn prepare_create(
    root: &Path,
    link_path: &str,
    destination_anchor: &str,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Preparation> {
    if !valid_pair(root, link_path, target_path) {
        return Ok(Preparation::Conflict(anyhow::anyhow!(
            "Invalid link path {link_path:?} for target {target_path:?}"
        )));
    }
    let (parent, name) = split_path(link_path).expect("validated link path");
    let target = match open_target(root, target_path, expected)? {
        Ok(target) => target,
        Err(error) => return Ok(Preparation::Conflict(error)),
    };
    let (prefix, dir) = match pinned_prefix(root, destination_anchor, parent)? {
        Ok(prefix) => prefix,
        Err(error) => return Ok(Preparation::Conflict(error)),
    };
    if relative_target(parent, target_path).len() > MAX_PATH_BYTES {
        return Ok(Preparation::Conflict(anyhow::anyhow!(
            "Relative target of link {link_path:?} exceeds the path length limit"
        )));
    }
    if prefix == parent {
        let entry = observe(&dir, name)
            .with_context(|| format!("Inspect link destination {link_path:?}"))?;
        if entry != Entry::Absent {
            return Ok(Preparation::Conflict(entry.conflict(format!(
                "Link destination {link_path:?} already exists"
            ))));
        }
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

fn receipt_parts<'a>(root: &Path, receipt: &'a Receipt) -> Result<(&'a str, &'a str)> {
    let path = &receipt.link_path;
    anyhow::ensure!(
        valid_pair(root, path, receipt.target_path()),
        "Invalid stored paths for link {path:?}"
    );
    let (parent, name) = split_path(path).expect("validated receipt path");
    anyhow::ensure!(
        relative_target(parent, receipt.target_path()) == receipt.link.relative,
        "Stored target of link {path:?} does not match its receipt"
    );
    Ok((parent, name))
}

fn owned_link(root: &Path, receipt: &Receipt) -> Result<Result<PinnedDirectory>> {
    let path = &receipt.link_path;
    let (parent, name) = match receipt_parts(root, receipt) {
        Ok(parts) => parts,
        Err(error) => return Ok(Err(error)),
    };
    let dir = match reopen_observed(root, parent, &receipt.ancestors)? {
        Ok(dir) => dir,
        Err(error) => return Ok(Err(error)),
    };
    let entry =
        observe(&dir, name).with_context(|| format!("Verify existing managed link {path:?}"))?;
    if let Entry::Unverified(errno) = entry {
        return Err(anyhow::Error::from(errno)
            .context(format!("Managed link {path:?} changed during verification")));
    }
    if !entry.exact(&receipt.link) {
        return Ok(Err(entry.conflict(format!(
            "Managed link {path:?} is missing or no longer matches its receipt"
        ))));
    }
    Ok(Ok(dir))
}

/// Check the symlink itself, independently of the current target.
pub fn owns_alias(root: &Path, receipt: &Receipt) -> Result<bool> {
    Ok(owned_link(root, receipt)?.is_ok())
}

/// Check the target's ancestry and physical identity, allowing in-place edits.
pub fn owns_target(root: &Path, receipt: &Receipt) -> Result<bool> {
    let target = &receipt.target;
    if !valid_path(root, &target.path) {
        return Ok(false);
    }
    let Some(dir) = target.open(root)? else {
        return Ok(false);
    };
    let (_, name) = split_path(&target.path).expect("validated target path");
    let Some(actual) = target_evidence(&dir, name)? else {
        return Ok(false);
    };
    if !target.identity.same_file(&actual.identity) || !target.birth_matches(actual.born)? {
        return Ok(false);
    }
    anyhow::ensure!(
        cfg!(target_vendor = "apple")
            || target.born.is_some()
            || target.identity == actual.identity,
        "Cannot verify an edited link target without a recorded birth time"
    );
    Ok(true)
}

/// Match an older spelling only when both spellings open the same directory
/// entry. Case-sensitive directories can contain two distinct hardlink names.
pub(crate) fn owns_target_at_spelling(root: &Path, receipt: &Receipt, path: &str) -> Result<bool> {
    let owned = owns_target(root, receipt)?;
    if !owned || receipt.target_path() == path {
        return Ok(owned);
    }
    let (directory, name) = match open_parent(root, path) {
        Ok(parent) => parent,
        Err(error) if denied_path(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    let target = &receipt.target;
    let (_, old_name) = split_path(&target.path).context("Invalid receipt target path")?;
    let Some(actual) = target_evidence(&directory, name)? else {
        return Ok(false);
    };
    if directory.ancestors != target.ancestors
        || !target.identity.same_file(&actual.identity)
        || !target.birth_matches(actual.born)?
    {
        return Ok(false);
    }
    Ok(actual.single_name
        || old_name == name
        || !directory_names(&directory)?
            .iter()
            .any(|entry| entry == old_name))
}

/// Check that the verified file now at a different path is the original target.
pub fn owns_relocated_target(
    root: &Path,
    receipt: &Receipt,
    new_path: &str,
    expected: &FileIdentity,
) -> Result<bool> {
    let original = &receipt.target;
    if !valid_path(root, new_path) || !original.identity.same_file(expected) {
        return Ok(false);
    }
    let Ok(moved) = open_target(root, new_path, expected)? else {
        return Ok(false);
    };
    anyhow::ensure!(
        cfg!(target_vendor = "apple") || original.born.is_some(),
        "Cannot verify a relocated link target without a recorded birth time"
    );
    original.birth_matches(moved.born)
}

/// Capture the target before a verified archive exchange displaces its inode.
pub(crate) fn observe_target(root: &Path, path: &str, expected: &FileIdentity) -> Result<Target> {
    open_target(root, path, expected)?
}

/// Match a prior alias receipt against the target observed before exchange.
pub(crate) fn owns_replaced_target(receipt: &Receipt, before: &Target) -> Result<bool> {
    let original = &receipt.target;
    if !original.identity.same_file(&before.identity)
        || (original.path == before.path && original.ancestors != before.ancestors)
        || (original.born.is_none()
            && original.identity != before.identity
            && !cfg!(target_vendor = "apple"))
    {
        return Ok(false);
    }
    original.birth_matches(before.born)
}

pub(crate) fn lyric_target(lyric: &str, audio: &str, target: &str) -> Option<String> {
    super::lyrics::for_target(lyric, audio, target)
}

pub(crate) fn points_to(root: &Path, path: &str, target: &str) -> Result<bool> {
    if !valid_pair(root, path, target) {
        return Ok(false);
    }
    let (parent, name) = split_path(path).expect("validated link path");
    let (target_parent, target_name) = split_path(target).expect("validated target path");
    let open = |parent| match open_directory(root, parent) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if denied_path(&error) => Ok(None),
        Err(error) => Err(error),
    };
    let Some(dir) = open(parent)? else {
        return Ok(false);
    };
    let Entry::Link(link) = observe(&dir, name)? else {
        return Ok(false);
    };
    if link.relative.starts_with('/')
        || link.relative.ends_with('/')
        || link.relative.ends_with("/.")
        || !link
            .relative
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .eq(relative_target(parent, target).split('/'))
    {
        return Ok(false);
    }
    let Some(target_dir) = open(target_parent)? else {
        return Ok(false);
    };
    Ok(stat(&target_dir, target_name)?
        .as_ref()
        .and_then(FileIdentity::of)
        .is_some()
        && reopen(root, target_parent, &target_dir.ancestors)?.is_some()
        && reopen(root, parent, &dir.ancestors)?.is_some()
        && observe(&dir, name)?.exact(&link))
}

pub fn prepare_retarget(
    root: &Path,
    receipt: &Receipt,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Preparation> {
    let path = &receipt.link_path;
    if !valid_pair(root, path, target_path) {
        return Ok(Preparation::Conflict(anyhow::anyhow!(
            "Invalid link path {path:?} for target {target_path:?}"
        )));
    }
    let dir = match owned_link(root, receipt)? {
        Ok(dir) => dir,
        Err(error) => return Ok(Preparation::Conflict(error)),
    };
    let target = match open_target(root, target_path, expected)? {
        Ok(target) => target,
        Err(error) => return Ok(Preparation::Conflict(error)),
    };
    let (parent, _) = split_path(path).expect("validated receipt path");
    if relative_target(parent, target_path).len() > MAX_PATH_BYTES {
        return Ok(Preparation::Conflict(anyhow::anyhow!(
            "Relative target of link {path:?} exceeds the path length limit"
        )));
    }
    if receipt.target_path() == target_path {
        if receipt.target.ancestors != target.ancestors || !owns_alias(root, receipt)? {
            return Ok(Preparation::Conflict(anyhow::anyhow!(
                "Managed link or target directory changed for {path:?}"
            )));
        }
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
    if receipt.target_path() != target_path
        || receipt.target_identity() != expected
        || !owns_alias(root, receipt)?
    {
        return Ok(false);
    }
    let Some(target) = receipt.target.open(root)? else {
        return Ok(false);
    };
    receipt.target.matches(&target)
}

/// The directory (and its contents) is only adopted from a persisted identity.
enum Workspace {
    Missing,
    Changed(anyhow::Error),
    Owned(PinnedDirectory),
}

fn private_stage(stage: &PinnedDirectory) -> Result<bool> {
    let entry = fs::fstat(stage)?;
    Ok(entry.st_uid == rustix::process::geteuid().as_raw() && entry.st_mode & 0o777 == 0o700)
}

fn workspace(dir: &PinnedDirectory, name: &str, expected: DirectoryId) -> Result<Workspace> {
    let mut stage = dir.duplicate()?;
    match stage.descend(OsStr::new(name)) {
        Ok(()) if stage.id() == expected && private_stage(&stage)? => Ok(Workspace::Owned(stage)),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            Ok(Workspace::Missing)
        }
        Ok(()) => Ok(Workspace::Changed(anyhow::anyhow!(
            "Staging directory identity changed"
        ))),
        Err(error) if denied_path(&error) => Ok(Workspace::Changed(error)),
        Err(error) => Err(error),
    }
}

fn stage_link(dir: &PinnedDirectory, intent: &Intent, relative: &str, temp: &str) -> Result<Step> {
    let path = &intent.link_path;
    let staged = intent.staging_path();
    let mut next = intent.clone();
    match fs::mkdirat(dir, temp, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            // A crash before checkpointing may leave a stage whose identity we
            // never recorded. Preserve it and create a fresh reservation.
            next.token = Uuid::new_v4().to_string();
            return Ok(Step::Checkpoint(next));
        }
        Err(error) => {
            return Err(anyhow::Error::from(error).context(format!(
                "Create staging directory for link {path:?} at {staged:?}"
            )));
        }
    }
    let mut stage = dir
        .duplicate()
        .with_context(|| format!("Pin staging parent for link {path:?}"))?;
    stage
        .descend(OsStr::new(temp))
        .with_context(|| format!("Open staging directory for link {path:?} at {staged:?}"))?;
    anyhow::ensure!(
        private_stage(&stage)?,
        "Link stage {staged:?} is not private"
    );
    fs::symlinkat(relative, &stage, SLOT)
        .with_context(|| format!("Create staged symlink {staged:?} for {path:?}"))?;
    let observed =
        observe(&stage, SLOT).with_context(|| format!("Verify staged symlink {staged:?}"))?;
    let Entry::Link(replacement) = observed else {
        return Ok(Step::Conflict(observed.conflict(format!(
            "Staged entry {staged:?} is missing or is not a verified symlink"
        ))));
    };
    if replacement.relative != relative {
        return Ok(Step::Conflict(anyhow::anyhow!(
            "Staged symlink {staged:?} has an unexpected target"
        )));
    }
    sync_staging(&stage, dir, &staged, &intent.prefix)?;
    next.phase = Phase::Ready {
        staging: stage.id(),
        replacement,
    };
    Ok(Step::Checkpoint(next))
}

fn current_parent(
    root: &Path,
    path: &str,
    dir: &PinnedDirectory,
) -> Result<Result<PinnedDirectory>> {
    reopen_observed(root, path, &dir.ancestors)
}

fn sync_staging(
    stage: &PinnedDirectory,
    parent: &PinnedDirectory,
    staging_path: &str,
    parent_path: &str,
) -> Result<()> {
    fs::fsync(stage).with_context(|| format!("Sync the staging directory for {staging_path:?}"))?;
    sync_move_directory(parent, parent_path)
}

/// Advance one durable step. Replay the last stored checkpoint after a crash.
pub fn advance(root: &Path, intent: &Intent) -> Result<Step> {
    advance_verified(root, intent, || Ok(()))
}

pub(crate) fn advance_verified(
    root: &Path,
    intent: &Intent,
    verify: impl Fn() -> Result<()>,
) -> Result<Step> {
    advance_with_verification(
        root,
        intent,
        false,
        |from, source, to, dest, flags| fs::renameat_with(from, source, to, dest, flags),
        verify,
    )
}

/// Finish a witnessed publication without starting an unpublished one.
pub fn reconcile(root: &Path, intent: &Intent) -> Result<Option<Step>> {
    if !intent.may_have_published() {
        return Ok(None);
    }
    match advance_with(root, intent, true, |from, source, to, dest, flags| {
        fs::renameat_with(from, source, to, dest, flags)
    }) {
        Err(error) if error.is::<super::UnpublishedMove>() => Ok(None),
        result => result.map(Some),
    }
}

fn unsupported(error: Errno) -> bool {
    [Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error)
}

fn lock_parents(
    dir: &PinnedDirectory,
    parent: &str,
    target: Option<&PinnedDirectory>,
    target_parent: &str,
    path: &str,
) -> Result<()> {
    let lock = |dir: &PinnedDirectory, parent: &str| {
        super::activity::lock_move_directory_at(dir, parent).with_context(|| {
            format!(
                "Lock directory {:?} for link {path:?}",
                directory_path(parent)
            )
        })
    };
    if let Some(target) = target.filter(|target| dir.id() != target.id()) {
        let (first, second) = if dir.id() < target.id() {
            ((dir, parent), (target, target_parent))
        } else {
            ((target, target_parent), (dir, parent))
        };
        lock(first.0, first.1)?;
        lock(second.0, second.1)
    } else {
        lock(dir, parent)
    }
}

fn advance_with(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    rename: impl Fn(
        &PinnedDirectory,
        &str,
        &PinnedDirectory,
        &str,
        RenameFlags,
    ) -> rustix::io::Result<()>,
) -> Result<Step> {
    advance_with_verification(root, intent, published_only, rename, || Ok(()))
}

fn advance_with_verification(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    rename: impl Fn(
        &PinnedDirectory,
        &str,
        &PinnedDirectory,
        &str,
        RenameFlags,
    ) -> rustix::io::Result<()>,
    verify: impl Fn() -> Result<()>,
) -> Result<Step> {
    let path = &intent.link_path;
    let target_path = &intent.target.path;
    let (parent, name) =
        split_path(path).with_context(|| format!("Invalid link intent path {path:?}"))?;
    let relative = relative_target(parent, target_path);
    if !valid_pair(root, path, target_path) || relative.len() > MAX_PATH_BYTES {
        return Ok(Step::Conflict(anyhow::anyhow!(
            "Invalid link intent from {path:?} to {target_path:?}"
        )));
    }
    let unresolved_parent = |error| {
        if intent.may_have_published() {
            Step::Pending(error)
        } else {
            Step::Conflict(error)
        }
    };
    let dir = match reopen_observed(root, &intent.prefix, &intent.ancestors)? {
        Ok(dir) => dir,
        Err(error) => return Ok(unresolved_parent(error)),
    };
    let (target_parent, _) = split_path(target_path).expect("validated target");
    let (target, mut target_error) =
        match reopen_observed(root, target_parent, &intent.target.ancestors)? {
            Ok(target) => (Some(target), None),
            Err(error) => (None, Some(error)),
        };
    lock_parents(&dir, &intent.prefix, target.as_ref(), target_parent, path)?;
    if let Err(error) = current_parent(root, &intent.prefix, &dir)? {
        return Ok(unresolved_parent(error));
    }
    let mut check_target = || -> Result<Result<()>> {
        let Some(target) = &target else {
            let error = target_error
                .take()
                .expect("failed target check returns immediately");
            return Ok(Err(
                error.context(format!("Verify link target {target_path:?}"))
            ));
        };
        if let Err(error) = reopen_observed(root, target_parent, &intent.target.ancestors)? {
            return Ok(Err(
                error.context(format!("Verify link target {target_path:?}"))
            ));
        }
        if intent
            .target
            .matches(target)
            .with_context(|| format!("Verify link target {target_path:?}"))?
        {
            return Ok(Ok(()));
        }
        Ok(Err(anyhow::anyhow!(
            "Link target {target_path:?} is missing or changed"
        )))
    };
    Uuid::parse_str(&intent.token).context("invalid link staging token")?;
    let temp = intent.staging_name();
    let staging_path = intent.staging_path();
    if let Some(part) = suffix(&intent.prefix, parent)?.next() {
        if !matches!(intent.phase, Phase::Planned) {
            return Ok(Step::Conflict(anyhow::anyhow!(
                "Ready checkpoint for link {path:?} is missing a destination directory"
            )));
        }
        if let Err(error) = check_target()? {
            return Ok(Step::Conflict(error));
        }
        if let Err(error) = verify() {
            if error.is::<super::activity::MoveBusy>() {
                return Err(error);
            }
            return Ok(Step::Conflict(error));
        }
        let next_path = relative_path(&intent.prefix, part);
        let publication = publishing(&next_path);
        let created = match fs::mkdirat(&dir, part, Mode::from_raw_mode(0o777)) {
            Ok(()) => stat(&dir, part).ok().flatten(),
            Err(Errno::EXIST) => None,
            Err(error) => {
                return Err(anyhow::Error::from(error)
                    .context(format!("Create link destination directory {next_path:?}")));
            }
        };
        sync_move_directory(&dir, &intent.prefix)?;
        let mut next = intent.clone();
        next.prefix = next_path.clone();
        let mut dir = dir;
        match dir
            .descend(OsStr::new(part))
            .with_context(|| format!("Open link destination directory {next_path:?}"))
        {
            Ok(()) => {
                if let Some(entry) = created
                    && let Ok(opened) = fs::fstat(&dir)
                    && EntryStamp::of(&entry).same_directory(&EntryStamp::of(&opened))
                {
                    publication.confirm(None, Some(EntryStamp::of(&entry)));
                }
                next.ancestors = dir.ancestors;
            }
            Err(error) if denied_path(&error) => return Ok(Step::Conflict(error)),
            Err(error) => return Err(error),
        }
        return Ok(Step::Checkpoint(next));
    }

    let observe_visible =
        || observe(&dir, name).with_context(|| format!("Observe link entry {path:?}"));
    let staging_workspace = |staging| {
        workspace(&dir, &temp, staging)
            .with_context(|| format!("Reopen staging directory for {staging_path:?}"))
    };
    let visible = observe_visible()?;
    let check_original = |entry: &Entry| {
        let error = match &intent.old {
            Some(old) if !entry.exact(old) => {
                Some(format!("Managed link {path:?} changed before retargeting"))
            }
            None if *entry != Entry::Absent => {
                Some(format!("Link destination {path:?} already exists"))
            }
            _ => None,
        };
        error.map_or(Ok(()), |message| Err(entry.conflict(message)))
    };
    let Phase::Ready {
        staging,
        replacement,
    } = &intent.phase
    else {
        if let Err(error) = check_original(&visible) {
            return Ok(Step::Conflict(error));
        }
        if let Err(error) = check_target()? {
            return Ok(Step::Conflict(error));
        }
        if let Err(error) = verify() {
            if error.is::<super::activity::MoveBusy>() {
                return Err(error);
            }
            return Ok(Step::Conflict(error));
        }
        return stage_link(&dir, intent, &relative, &temp);
    };
    if replacement.relative != relative {
        return Ok(Step::Conflict(anyhow::anyhow!(
            "Staged symlink {staging_path:?} has an unexpected target"
        )));
    }
    let stage = match staging_workspace(*staging)? {
        Workspace::Missing => None,
        Workspace::Changed(error) => {
            return Ok(Step::Pending(error.context(format!(
                "Verify staging directory for {staging_path:?}"
            ))));
        }
        Workspace::Owned(dir) => Some(dir),
    };
    let staged = || match &stage {
        Some(stage) => {
            observe(stage, SLOT).with_context(|| format!("Observe staged link {staging_path:?}"))
        }
        None => Ok(Entry::Absent),
    };
    let check_workspace = || -> Result<Result<()>> {
        Ok(match staging_workspace(*staging)? {
            Workspace::Owned(_) => Ok(()),
            Workspace::Missing => Err(anyhow::anyhow!(
                "Staging directory for {staging_path:?} is missing"
            )),
            Workspace::Changed(error) => {
                Err(error.context(format!("Verify staging directory for {staging_path:?}")))
            }
        })
    };
    let discard_replacement = |error: anyhow::Error, unsupported| -> Result<Step> {
        let mut error = error;
        if staged()?.moved(replacement) {
            // Preserve the existing classification when cleanup leaves only the
            // unpublished replacement. An unrelated staged entry stays pending.
            if let Err(cleanup_error) = cleanup(
                &dir,
                &temp,
                stage.as_ref(),
                Some(replacement),
                &staging_path,
            )
            .with_context(|| format!("Reconcile link {path:?} after {error:#}"))?
            {
                error = error.context(format!("Staging cleanup stopped: {cleanup_error:#}"));
            }
        }
        if staged()?.may_be_displaced(replacement) {
            return Ok(Step::Pending(
                error.context(format!("Retain displaced entry at {staging_path:?}")),
            ));
        }
        Ok(if unsupported {
            Step::Unsupported(error)
        } else {
            Step::Conflict(error)
        })
    };
    let mut visible = visible;
    let publication = publishing(path);
    // Keep both verified inodes live until reconciliation. If some writer
    // removes one of the names, its inode cannot be reused during exchange.
    let pins = if !visible.moved(replacement) {
        let staged_link = staged()?;
        if published_only {
            if staged_link.may_be_displaced(replacement) {
                return Ok(Step::Pending(anyhow::anyhow!(
                    "Retain displaced entry at {staging_path:?} while link {path:?} is unverified"
                )));
            }
            return Err(super::UnpublishedMove.into());
        }
        if let Err(error) = check_original(&visible) {
            return discard_replacement(error, false);
        }
        if !staged_link.exact(replacement) {
            if staged_link != Entry::Absent {
                return Ok(Step::Pending(staged_link.conflict(format!(
                    "Preserve changed entry at {staging_path:?} before publishing link {path:?}"
                ))));
            }
            return discard_replacement(
                staged_link.conflict(format!(
                    "Replacement symlink {staging_path:?} is missing or changed"
                )),
                false,
            );
        }
        if let Err(error) = check_target()? {
            return discard_replacement(error, false);
        }
        let staged_dir = stage.as_ref().expect("observed staged symlink");
        if let Err(error) = current_parent(root, parent, &dir)? {
            return Ok(Step::Pending(error));
        }
        if let Err(error) = check_workspace()? {
            return Ok(Step::Pending(error));
        }
        let replacement_fd = match pin_link(staged_dir, SLOT, replacement)
            .with_context(|| format!("Pin replacement symlink {staging_path:?}"))?
        {
            Ok(fd) => fd,
            Err(error) => {
                return discard_replacement(
                    error.context(format!(
                        "Replacement symlink {staging_path:?} changed before publication"
                    )),
                    false,
                );
            }
        };
        let old_fd = if let Some(old) = &intent.old {
            match pin_link(&dir, name, old).with_context(|| format!("Pin managed link {path:?}"))? {
                Ok(fd) => Some(fd),
                Err(error) => {
                    return discard_replacement(
                        error.context(format!("Managed link {path:?} changed before exchange")),
                        false,
                    );
                }
            }
        } else {
            None
        };
        let flags = if intent.old.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        if let Err(error) = verify() {
            if error.is::<super::activity::MoveBusy>() {
                return Err(error);
            }
            return discard_replacement(error, false);
        }
        match rename(staged_dir, SLOT, &dir, name, flags) {
            Ok(()) => sync_staging(staged_dir, &dir, &staging_path, parent)?,
            Err(errno) => {
                let operation = if intent.old.is_some() {
                    "Exchange"
                } else {
                    "Publish"
                };
                let error = anyhow::Error::from(errno).context(format!(
                    "{operation} link {path:?} using staged symlink {staging_path:?}"
                ));
                if matches!(errno, Errno::EXIST | Errno::NOENT) || unsupported(errno) {
                    return discard_replacement(error, unsupported(errno));
                }
                return Err(error);
            }
        }
        visible = observe_visible()?;
        Some((replacement_fd, old_fd))
    } else {
        None
    };
    if !visible.moved(replacement) {
        return discard_replacement(
            anyhow::anyhow!("Published link {path:?} was replaced during reconciliation"),
            false,
        );
    }
    let displaced = staged()?;
    let check_visible = || -> Result<Result<()>> {
        Ok(if observe_visible()?.moved(replacement) {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "Published link {path:?} changed during reconciliation"
            ))
        })
    };
    let cleaned = match (&intent.old, &displaced) {
        (_, Entry::Absent) => cleanup(&dir, &temp, stage.as_ref(), None, &staging_path)?,
        (Some(old), displaced) if displaced.moved(old) => {
            if let Err(error) = check_target()? {
                return Ok(Step::Pending(error));
            }
            if let Err(error) = current_parent(root, parent, &dir)? {
                return Ok(Step::Pending(error));
            }
            if let Err(error) = check_visible()? {
                return Ok(Step::Pending(error));
            }
            cleanup(&dir, &temp, stage.as_ref(), Some(old), &staging_path)?
        }
        (Some(_), _) => {
            // Exchange preserves an occupant that arrived after the ownership
            // check. Restore it even on replay, and never unlink that occupant.
            let stage = stage.as_ref().expect("observed displaced entry");
            if let Err(error) = current_parent(root, parent, &dir)? {
                return Ok(Step::Pending(error));
            }
            if let Err(error) = check_workspace()? {
                return Ok(Step::Pending(error));
            }
            if let Err(error) = check_visible()? {
                return Ok(Step::Pending(error));
            }
            match rename(stage, SLOT, &dir, name, RenameFlags::EXCHANGE) {
                Ok(()) => sync_staging(stage, &dir, &staging_path, parent)?,
                Err(errno) => {
                    let error = anyhow::Error::from(errno).context(format!(
                        "Restore displaced entry at {path:?} from {staging_path:?}"
                    ));
                    if matches!(errno, Errno::EXIST | Errno::NOENT) || unsupported(errno) {
                        return Ok(Step::Pending(error));
                    }
                    return Err(error);
                }
            }
            return discard_replacement(
                anyhow::anyhow!(
                    "Restored an unrelated entry that occupied managed link path {path:?} during exchange"
                ),
                false,
            );
        }
        (None, _) => {
            return Ok(Step::Pending(anyhow::anyhow!(
                "Found an unexpected staged entry at {staging_path:?} after publishing link {path:?}"
            )));
        }
    };
    if let Err(error) = cleaned {
        return Ok(Step::Pending(error));
    }
    if let Err(error) = check_target()? {
        return Ok(Step::Conflict(error));
    }
    if let Err(error) = current_parent(root, parent, &dir)? {
        return Ok(Step::Conflict(error));
    }
    let observed = observe_visible()?;
    let Entry::Link(link) = observed else {
        return Ok(Step::Conflict(observed.conflict(format!(
            "Published entry {path:?} is missing or is not a verified symlink"
        ))));
    };
    if !link.same_link(replacement) {
        return Ok(Step::Conflict(anyhow::anyhow!(
            "Published link {path:?} differs from the staged replacement"
        )));
    }
    if let Some((installed, old)) = pins.as_ref()
        && let Ok(after) = fs::fstat(installed)
        && change_time(&after) == link.changed
    {
        let before = old.as_ref().and_then(|fd| fs::fstat(fd).ok());
        publication.confirm(
            before.as_ref().map(EntryStamp::of),
            Some(EntryStamp::of(&after)),
        );
    }
    sync_move_directory(&dir, parent)?;
    Ok(Step::Done(Receipt {
        link_path: path.clone(),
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
    staging_path: &str,
) -> Result<Result<()>> {
    let Some(stage) = stage else {
        return Ok(Ok(()));
    };
    let workspace = || {
        workspace(dir, temp, stage.id()).with_context(|| {
            format!("Reopen staging directory for {staging_path:?} during cleanup")
        })
    };
    match workspace()? {
        Workspace::Owned(_) => {}
        Workspace::Missing => return Ok(Ok(())),
        Workspace::Changed(error) => {
            return Ok(Err(error.context(format!(
                "Verify staging directory for {staging_path:?} during cleanup"
            ))));
        }
    }
    if let Some(expected) = remove {
        match observe(stage, SLOT)
            .with_context(|| format!("Verify staged entry {staging_path:?} before removing it"))?
        {
            Entry::Absent => {}
            Entry::Link(evidence) if evidence.same_link(expected) => {
                let _pin = match pin_link(stage, SLOT, &evidence)? {
                    Ok(pin) => pin,
                    Err(error) => return Ok(Err(error)),
                };
                fs::unlinkat(stage, SLOT, AtFlags::empty())
                    .with_context(|| format!("Remove owned staged entry {staging_path:?}"))?;
                fs::fsync(stage).with_context(|| {
                    format!("Sync staging directory after removing {staging_path:?}")
                })?;
            }
            _ => {
                return Ok(Err(anyhow::anyhow!(
                    "Staged entry {staging_path:?} changed before cleanup"
                )));
            }
        }
    }
    match workspace()? {
        Workspace::Owned(_) => {
            match fs::unlinkat(dir, temp, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(errno) => {
                    let error = anyhow::Error::from(errno)
                        .context(format!("Remove staging directory for {staging_path:?}"));
                    if errno == Errno::NOTEMPTY {
                        return Ok(Err(error));
                    }
                    return Err(error);
                }
            }
            fs::fsync(dir).with_context(|| {
                format!("Sync link directory after cleaning up {staging_path:?}")
            })?;
        }
        Workspace::Missing => {}
        Workspace::Changed(error) => {
            return Ok(Err(error.context(format!(
                "Verify staging directory for {staging_path:?} after cleanup"
            ))));
        }
    }
    Ok(Ok(()))
}

#[cfg(test)]
mod tests;
