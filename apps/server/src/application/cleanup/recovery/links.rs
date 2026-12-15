use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, AtFlags, FileType};
use rustix::io::Errno;

use crate::domain::cleanup::{CleanupFindingKind as Finding, CleanupLink};
use crate::infrastructure::filesystem::{
    DirectoryId, PinnedDirectory, cleanup::stamp, open_parent,
};

#[derive(Clone, Copy)]
pub(in crate::application::cleanup) enum LinkTarget {
    Resolved(FileType),
    Unresolved(Finding),
}

impl LinkTarget {
    pub(in crate::application::cleanup) fn finding(self) -> Option<Finding> {
        match self {
            Self::Resolved(_) => None,
            Self::Unresolved(finding) => Some(finding),
        }
    }
}

pub(in crate::application::cleanup) struct LinkObservation {
    pub(in crate::application::cleanup) link: CleanupLink,
    pub(in crate::application::cleanup) target: LinkTarget,
    parent_ancestors: Vec<DirectoryId>,
    stamp: String,
}

impl LinkObservation {
    pub(in crate::application::cleanup) fn matches(
        &self,
        directory: &PinnedDirectory,
        expected_stamp: &str,
    ) -> bool {
        self.parent_ancestors == directory.ancestors && self.stamp == expected_stamp
    }
}

pub(in crate::application::cleanup) fn inspect_link(
    root: &Path,
    path: &str,
    managed: bool,
) -> Result<(CleanupLink, Option<Finding>)> {
    let observed = observe_link(root, path, managed)?;
    Ok((observed.link, observed.target.finding()))
}

pub(in crate::application::cleanup) fn observe_link(
    root: &Path,
    path: &str,
    managed: bool,
) -> Result<LinkObservation> {
    let (directory, name) = open_parent(root, path)?;
    let observe = |parent: &PinnedDirectory| fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW);
    let before = observe(&directory)?;
    ensure!(
        FileType::from_raw_mode(before.st_mode) == FileType::Symlink,
        "Cleanup entry is no longer a symlink"
    );
    let raw = fs::readlinkat(&directory, name, Vec::new()).context("Read cleanup symlink")?;
    let (link, target) = resolve_link(root, path, &directory, raw.as_bytes(), managed);

    let (current, _) = open_parent(root, path)?;
    let before = stamp(&before);
    ensure!(
        current.ancestors == directory.ancestors && stamp(&observe(&current)?) == before,
        "Symlink changed during cleanup inspection"
    );
    Ok(LinkObservation {
        link,
        target,
        parent_ancestors: current.ancestors,
        stamp: before,
    })
}

pub(in crate::application::cleanup) fn inspect_staged_link(
    root: &Path,
    path: &str,
    parent: &PinnedDirectory,
    stage: &PinnedDirectory,
    slot: &str,
    managed: bool,
) -> Result<(CleanupLink, Option<Finding>)> {
    let initial = fs::statat(stage, slot, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        FileType::from_raw_mode(initial.st_mode) == FileType::Symlink,
        "staged cleanup link changed"
    );
    let raw = fs::readlinkat(stage, slot, Vec::new())?;
    // Relative targets keep their original basis after the link enters staging.
    let (link, target) = resolve_link(root, path, parent, raw.as_bytes(), managed);
    ensure!(
        stamp(&fs::statat(stage, slot, AtFlags::SYMLINK_NOFOLLOW)?) == stamp(&initial)
            && open_parent(root, path)?.0.ancestors == parent.ancestors,
        "staged cleanup link changed during inspection"
    );
    Ok((link, target.finding()))
}

fn resolve_link(
    root: &Path,
    path: &str,
    directory: &PinnedDirectory,
    raw: &[u8],
    managed: bool,
) -> (CleanupLink, LinkTarget) {
    let parent = root.join(path.rsplit_once('/').map_or("", |(parent, _)| parent));
    let mut target = Target {
        directory,
        lookup: PathBuf::new(),
        display: parent.clone(),
        active: Vec::new(),
        remaining_links: 64,
    };

    // Ask the filesystem to resolve the original spelling in one lookup. When
    // it fails, resolving individual components distinguishes a missing leaf
    // from a missing parent and a cycle from an acyclic chain beyond its limit.
    let raw_path = Path::new(OsStr::from_bytes(raw));
    let metadata = fs::statat(directory, raw_path, AtFlags::empty());
    let (state, detail) = match metadata {
        Ok(stat) => {
            if target.resolve(raw_path, false).is_err() {
                target.display = parent.join(raw_path);
            }
            (
                LinkTarget::Resolved(FileType::from_raw_mode(stat.st_mode)),
                None,
            )
        }
        Err(error @ (Errno::NOENT | Errno::NOTDIR | Errno::LOOP)) => {
            let resolved = target.resolve(raw_path, false);
            let finding = match (error, resolved) {
                (Errno::NOENT, Err(Finding::TargetMissing)) => Finding::TargetMissing,
                (Errno::NOENT | Errno::NOTDIR, Err(Finding::TargetParentMissing)) => {
                    Finding::TargetParentMissing
                }
                (Errno::LOOP, Err(Finding::LinkLoop)) => Finding::LinkLoop,
                _ => Finding::LinkUnverifiable,
            };
            (
                LinkTarget::Unresolved(finding),
                (finding == Finding::LinkUnverifiable).then(|| error.to_string()),
            )
        }
        Err(error) => {
            target.display = parent.join(raw_path);
            (
                LinkTarget::Unresolved(Finding::LinkUnverifiable),
                Some(error.to_string()),
            )
        }
    };

    (
        CleanupLink {
            raw_target: raw_path.to_string_lossy().into_owned(),
            resolved_target: target.display.to_string_lossy().into_owned(),
            managed,
            detail,
        },
        state,
    )
}

struct Target<'a> {
    directory: &'a PinnedDirectory,
    lookup: PathBuf,
    display: PathBuf,
    active: Vec<PathBuf>,
    remaining_links: usize,
}

impl Target<'_> {
    fn resolve(&mut self, raw: &Path, directory: bool) -> std::result::Result<(), Finding> {
        let bytes = raw.as_os_str().as_bytes();
        if raw.is_absolute() {
            self.lookup = PathBuf::from("/");
            self.display = PathBuf::from("/");
        }
        let mut parts = bytes
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .map(OsStr::from_bytes)
            .peekable();
        let directory = directory || bytes.ends_with(b"/");
        while let Some(part) = parts.next() {
            if let Err(finding) = self.step(part, directory || parts.peek().is_some()) {
                self.display.extend(parts);
                return Err(finding);
            }
        }
        Ok(())
    }

    fn step(&mut self, part: &OsStr, directory: bool) -> std::result::Result<(), Finding> {
        let lookup = self.lookup.join(part);
        let display = self.display.join(part);
        let kind = match fs::statat(self.directory, &lookup, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => FileType::from_raw_mode(stat.st_mode),
            Err(error) => {
                self.display = display;
                return Err(match error {
                    Errno::NOENT if !directory => Finding::TargetMissing,
                    Errno::NOENT | Errno::NOTDIR => Finding::TargetParentMissing,
                    _ => Finding::LinkUnverifiable,
                });
            }
        };
        if kind == FileType::Symlink {
            let failure = if self.active.contains(&display) {
                Finding::LinkLoop
            } else if self.remaining_links == 0 {
                Finding::LinkUnverifiable
            } else {
                match fs::readlinkat(self.directory, &lookup, Vec::new()) {
                    Ok(raw) => {
                        self.remaining_links -= 1;
                        self.active.push(display);
                        let result =
                            self.resolve(Path::new(OsStr::from_bytes(raw.as_bytes())), directory);
                        self.active.pop();
                        return result;
                    }
                    Err(_) => Finding::LinkUnverifiable,
                }
            };
            self.display = display;
            return Err(failure);
        }
        self.lookup = lookup;
        match part.as_bytes() {
            b"." => (),
            b".." => {
                self.display.pop();
            }
            _ => self.display = display,
        }
        if directory && kind != FileType::Directory {
            return Err(Finding::TargetParentMissing);
        }
        Ok(())
    }
}
