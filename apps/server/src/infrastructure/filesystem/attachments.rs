use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, AtFlags, Mode, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::activity::{EntryStamp, Publication, entry_stamp, lock_move_directory, publishing};
use super::archive::suffix;
use super::release_archive::{
    self, AlbumIdentity, Inventory, MusicRoot, artwork_directory, companion, directory_names,
    disc_directory, extension, lookup_attachment, scan_resolution_directory, valid_path,
};
use super::{DirectoryId, FileIdentity, PinnedDirectory, relative_path, split_path, stat};
use crate::domain::diagnostics::{AttachmentAction, AttachmentResult};
use crate::domain::organization::AttachmentPolicy;

mod copy;
mod operation;
pub(crate) mod output;
mod proof;
mod target;

use operation::Operation;
pub(crate) use operation::is_rescue_workspace_name;
use proof::{Checked, Proof, Stamp};
pub(crate) use target::{DiscLayout, TargetGuard};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Input {
    parent: Directory,
    name: String,
    stamp: Stamp,
    proof: Option<Proof>,
}

impl Input {
    pub(crate) fn verify_readable(&self, root: &Path, path: &str) -> Result<()> {
        self.verify(root, path)?;
        let music = MusicRoot::open(root)?;
        let directory = self.parent.open(&music)?;
        let checked = Checked::open(&music, &directory, &self.name)?;
        ensure!(
            self.proof.as_ref().map_or_else(
                || checked.proof.stamp == self.stamp,
                |prior| checked.proof.same_object(prior)
            ),
            "Original attachment changed at {path:?}"
        );
        Ok(())
    }

    pub(crate) fn capture(root: &Path, path: &str, expected: &FileIdentity) -> Result<Self> {
        ensure!(
            ordinary(path) && valid_path(path),
            "Invalid ordinary attachment {path:?}"
        );
        let music = MusicRoot::open(root)?;
        let (parent, name) = split_path(path).context("Invalid attachment path")?;
        let directory = music.directory(parent)?;
        let stamp = Stamp::at(&music, &directory, name)?.context("Attachment missing")?;
        ensure!(stamp.matches(expected), "Attachment changed: {path:?}");
        let proof = Checked::open(&music, &directory, name)
            .ok()
            .filter(|checked| checked.proof.stamp == stamp)
            .map(|checked| checked.proof);
        Ok(Self {
            parent: Directory::capture(parent, &directory)?,
            name: name.to_owned(),
            stamp,
            proof,
        })
    }

    pub(crate) fn verify(&self, root: &Path, path: &str) -> Result<()> {
        ensure!(
            path == relative_path(&self.parent.path, &self.name),
            "Attachment path changed"
        );
        let music = MusicRoot::open(root)?;
        let directory = self.parent.open(&music)?;
        if Stamp::at(&music, &directory, &self.name)?.as_ref() != Some(&self.stamp) {
            let expected = self
                .proof
                .as_ref()
                .context("Attachment changed without a saved digest")?;
            let current = Checked::open(&music, &directory, &self.name)?;
            ensure!(
                current.proof.same_object(expected),
                "Attachment changed: {path:?}"
            );
        }
        Ok(())
    }
}

pub(crate) fn inventory(root: &Path, directory: &str) -> Result<Inventory> {
    release_archive::inventory_with_root(root, directory, true)
}

pub(crate) fn album_inventories(
    root: &Path,
    album: &str,
    discs: &[String],
) -> Result<Vec<Inventory>> {
    let mut inventories = Vec::with_capacity(discs.len() + 1);
    for disc in discs {
        ensure!(valid_path(disc), "Invalid registered disc path");
        if disc_directory(disc) || artwork_directory(disc) {
            continue;
        }
        let directory = relative_path(album, disc);
        match release_archive::inventory_with_root(root, &directory, false) {
            Ok(inventory) => inventories.push(inventory),
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {}
            Err(error) => return Err(error),
        }
    }
    inventories.push(release_archive::inventory_with_root(root, album, false)?);
    Ok(inventories)
}

#[allow(clippy::unnecessary_cast)]
pub(crate) fn file_change_time(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
) -> Result<(i64, i64)> {
    let (parent, name) = super::open_parent(root, path)?;
    let entry = stat(&parent, name)?.with_context(|| format!("Missing file {path:?}"))?;
    ensure!(
        entry.st_nlink == 1 && FileIdentity::of(&entry).as_ref() == Some(expected),
        "File identity changed: {path:?}"
    );
    Ok((entry.st_ctime as i64, entry.st_ctime_nsec as i64))
}

pub(crate) fn ordinary(path: &str) -> bool {
    companion(path) && !crate::domain::music_unit::is_lyric(path) && extension(path) != "cue"
}

type Record<'a> = dyn FnMut(&str, Option<EntryStamp>, Option<EntryStamp>) + 'a;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Intent {
    source: String,
    source_parent: Directory,
    input: Stamp,
    target: String,
    target_parent: Directory,
    occupant: Option<Stamp>,
    policy: AttachmentPolicy,
    operation: Option<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy: Option<Box<copy::CopyState>>,
    #[serde(skip)]
    guard: Option<TargetGuard>,
}

impl Intent {
    pub(crate) fn published_identity(&self) -> Option<&FileIdentity> {
        self.operation.as_ref().map(Operation::output_identity)
    }

    pub(crate) fn source_path(&self) -> &str {
        &self.source
    }

    pub(crate) fn target_path(&self) -> &str {
        &self.target
    }

    pub(crate) fn preserve_occupant(&mut self) {
        self.occupant = None;
    }

    pub(crate) fn guard_target(&mut self, guard: Option<TargetGuard>) {
        self.guard = guard;
    }

    fn check_target(&self, music: &MusicRoot<'_>) -> Result<()> {
        if let Some(guard) = &self.guard {
            guard.verify(music.path)?;
        }
        Ok(())
    }

    pub(crate) fn preserve_source(&mut self) {
        self.copy = Some(Box::new(copy::CopyState::new(self)));
    }

    /// A later run may narrow the permission to discard different contents.
    /// Keep the original collision proof when reconsidering an unstarted step.
    pub(crate) fn respect_policy(&mut self, policy: AttachmentPolicy) -> Result<bool> {
        if self.policy == policy || policy != AttachmentPolicy::KeepAll {
            return Ok(false);
        }
        if let Some(operation) = &self.operation {
            if !operation.discards_different_content() {
                return Ok(false);
            }
            ensure!(
                operation.before_staging(),
                "A previous merge staged a competing attachment. Kept both files for review at {:?} and {:?}",
                self.source,
                self.target
            );
            self.operation = None;
        }
        self.policy = policy;
        Ok(true)
    }
}

#[derive(Debug)]
pub(crate) enum Step {
    Checkpoint(Box<Intent>),
    Done(AttachmentResult),
}

pub(crate) fn prepare(
    root: &Path,
    source_album: &str,
    target_album: &str,
    path: &str,
    expected: &FileIdentity,
    policy: AttachmentPolicy,
) -> Result<Intent> {
    let music = MusicRoot::open(root)?;
    ensure!(
        (source_album.is_empty() || valid_path(source_album))
            && (target_album.is_empty() || valid_path(target_album))
            && source_album != target_album
            && valid_path(path)
            && ordinary(path),
        "Invalid ordinary attachment {path:?} from {source_album:?} to {target_album:?}"
    );
    let (parent, name) = split_path(path).context("Invalid attachment path")?;
    let mut artwork = false;
    let mut destination = target_album.to_owned();
    for (index, component) in suffix(source_album, parent)?.enumerate() {
        ensure!(
            (index == 0 && disc_directory(component))
                || artwork_directory(component)
                || (artwork && scan_resolution_directory(component)),
            "Unrecognized attachment directory {component:?} at {path:?}"
        );
        artwork |= artwork_directory(component);
        destination = relative_path(&destination, component);
    }
    let source = music.directory(parent)?;
    let input = Stamp::at(&music, &source, name)?
        .with_context(|| format!("Missing attachment {path:?}"))?;
    ensure!(input.matches(expected), "Attachment changed: {path:?}");
    let (target_parent, destination) = destination_parent(&music, &destination)?;
    let occupant = if target_parent.path == destination {
        let directory = target_parent.open(&music)?;
        match lookup_attachment(&directory, &destination, name)? {
            Some((actual, entry))
                if ordinary(&actual)
                    && entry.st_nlink == 1
                    && FileIdentity::of(&entry).is_some() =>
            {
                Stamp::at(&music, &directory, &actual)?
            }
            _ => None,
        }
    } else {
        None
    };
    let target = relative_path(&destination, name);
    ensure!(
        music.fits(&target, 0),
        "Attachment path too long: {target:?}"
    );
    Ok(Intent {
        source: path.to_owned(),
        source_parent: Directory::capture(parent, &source)?,
        input,
        target,
        target_parent,
        occupant,
        policy,
        operation: None,
        copy: None,
        guard: None,
    })
}

pub(crate) fn advance(root: &Path, intent: &Intent, record: &mut Record<'_>) -> Result<Step> {
    let music = MusicRoot::open(root)?;
    let step = match &intent.copy {
        Some(state) => state.advance(&music, intent, record),
        None => operation::advance(&music, intent, record),
    };
    step.with_context(|| {
        format!(
            "Merge ordinary attachment {:?} into {:?}",
            intent.source_path(),
            intent.target_path()
        )
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Cleanup(Vec<Directory>);

impl Cleanup {
    pub(crate) fn combine(plans: Vec<Self>) -> Self {
        Self(plans.into_iter().flat_map(|plan| plan.0).collect())
    }

    pub(crate) fn protect(&mut self, paths: &[String]) {
        self.0.retain(|directory| {
            !paths
                .iter()
                .any(|path| Path::new(path).starts_with(&directory.path))
        });
    }
}

pub(crate) fn cleanup_plan(root: &Path, inventory: &Inventory) -> Result<Cleanup> {
    let music = MusicRoot::open(root)?;
    let mut directories = inventory.verified_directories(&music, Directory::capture)?;
    directories.retain(|directory| !directory.path.is_empty());
    Ok(Cleanup(directories))
}

pub(crate) fn cleanup(root: &Path, plan: &Cleanup, record: &mut Record<'_>) -> Result<()> {
    let music = MusicRoot::open(root)?;
    for directory in &plan.0 {
        directory
            .remove_empty(&music, record)
            .with_context(|| format!("Remove empty album directory {:?}", directory.path))?;
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Directory {
    path: String,
    ancestors: Vec<DirectoryId>,
    identity: AlbumIdentity,
}

impl Directory {
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn capture_at(root: &Path, path: &str) -> Result<Self> {
        Self::capture(path, &MusicRoot::open(root)?.directory(path)?)
    }

    pub(crate) fn verify(&self, root: &Path) -> Result<()> {
        self.open(&MusicRoot::open(root)?)?;
        Ok(())
    }

    pub(crate) fn is_empty(&self, root: &Path) -> Result<bool> {
        let directory = self.open(&MusicRoot::open(root)?)?;
        Ok(directory_names(&directory)?.is_empty())
    }

    fn capture(path: &str, directory: &PinnedDirectory) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            ancestors: directory.ancestors.clone(),
            identity: AlbumIdentity::read(directory)?,
        })
    }

    fn open(&self, music: &MusicRoot<'_>) -> Result<PinnedDirectory> {
        // A checkpoint can outlive its container. Compare from the library
        // mount down, including the mount itself, then pin the live chain.
        let depth = Path::new(&self.path).components().count() + 1;
        let current = music.directory(&self.path)?;
        let saved = self
            .ancestors
            .len()
            .checked_sub(depth)
            .context("Incomplete attachment directory checkpoint")?;
        ensure!(
            current.ancestors.ends_with(&self.ancestors[saved..]),
            "Directory ancestry no longer matches the archive checkpoint"
        );
        let directory = music.pinned(&self.path, &current.ancestors)?;
        ensure!(
            AlbumIdentity::read(&directory)? == self.identity,
            "Attachment directory was replaced: {:?}",
            self.path
        );
        Ok(directory)
    }

    fn remove_empty(&self, music: &MusicRoot<'_>, record: &mut Record<'_>) -> Result<()> {
        let (parent, name) = split_path(&self.path).context("Unsafe cleanup path")?;
        let directory = match self.open(music) {
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(()),
            result => result?,
        };
        if !directory_names(&directory)?.is_empty() {
            return Ok(());
        }
        let parent_dir = music.directory(parent)?;
        lock_move_directory(&parent_dir)?;
        lock_move_directory(&directory)?;
        let changes = Changes::capture(music, &[&self.path, parent])?;
        self.open(music)?;
        ensure!(
            directory.ancestors[..directory.ancestors.len() - 1] == parent_dir.ancestors,
            "Cleanup parent changed: {parent:?}"
        );
        if !directory_names(&directory)?.is_empty() {
            return Ok(());
        }
        match fs::unlinkat(&parent_dir, name, AtFlags::REMOVEDIR) {
            Ok(()) => {
                fs::fsync(&parent_dir)?;
                if stat(&parent_dir, name)?.is_none() {
                    changes.record(music, record)?;
                }
            }
            Err(Errno::NOTEMPTY | Errno::EXIST) => (),
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}

fn destination_parent(music: &MusicRoot<'_>, proposed: &str) -> Result<(Directory, String)> {
    let mut directory = music.directory("")?;
    let mut path = String::new();
    let mut components = suffix("", proposed)?;
    while let Some(name) = components.next() {
        let Some((actual, entry)) = lookup_attachment(&directory, &path, name)? else {
            let parent = Directory::capture(&path, &directory)?;
            path = relative_path(&path, name);
            for child in components {
                path = relative_path(&path, child);
            }
            return Ok((parent, path));
        };
        music.volume.descend(&mut directory, &actual, &entry)?;
        path = relative_path(&path, &actual);
    }
    Ok((Directory::capture(&path, &directory)?, path))
}

struct Changes(Vec<(Publication, Option<EntryStamp>)>);

impl Changes {
    fn capture(music: &MusicRoot<'_>, paths: &[&str]) -> Result<Self> {
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            entries.push((publishing(path), entry_stamp(music.path, path)?));
        }
        Ok(Self(entries))
    }

    fn record(self, music: &MusicRoot<'_>, record: &mut Record<'_>) -> Result<()> {
        for (publication, before) in self.0 {
            let path = publication.path();
            let after = entry_stamp(music.path, path)?;
            if before != after {
                record(path, before, after);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
