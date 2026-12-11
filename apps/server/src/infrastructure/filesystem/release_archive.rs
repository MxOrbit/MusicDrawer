use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use anyhow::{Result, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::AtFlags;
use rustix::fs::{self, Dir, FileType, Mode, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{
    DirectoryId, FileIdentity, PinnedDirectory, activity, archive::suffix, denied_path,
    open_directory, relative_path, split_path, stat, valid_name,
};
use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};
use crate::infrastructure::audio::is_music;

const UNSAFE: &str = "album_archive_unsafe";
const CONFLICT: &str = "album_archive_conflict";
const UNSUPPORTED: &str = "album_archive_unsupported";
const CROSS_DEVICE: &str = "cross_device";
const CHANGED: &str = "source_changed";
const OCCUPIED: &str = "destination_exists";
const INVALID: &str = "invalid_filename";

#[derive(Debug)]
pub enum Inspection {
    Ready(Inventory),
    Skipped(&'static str),
}

#[derive(Debug)]
pub struct Inventory {
    album_root: String,
    ancestors: Vec<DirectoryId>,
    tree: Tree,
}

impl Inventory {
    pub fn album_root(&self) -> &str {
        &self.album_root
    }

    pub fn audio(&self) -> &[(String, FileIdentity)] {
        &self.tree.audio
    }

    pub fn companions(&self) -> &[(String, FileIdentity)] {
        &self.tree.companions
    }
}

#[derive(Debug)]
pub enum Plan {
    Ready(Intent),
    Unchanged,
    Skipped(&'static str),
}

/// The complete directory move. Persist this before calling `apply`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Intent {
    source: String,
    target: String,
    source_ancestors: Vec<DirectoryId>,
    destination_anchor: String,
    destination_ancestors: Vec<DirectoryId>,
    snapshot: Box<Snapshot>,
}

impl Intent {
    pub fn source_path(&self) -> &str {
        &self.source
    }

    pub fn target_path(&self) -> &str {
        &self.target
    }

    pub(crate) fn activity(&self, root: &Path) -> Result<activity::WriteEvidence> {
        let music = MusicRoot::open(root)?;
        let (parent, _) = split_path(&self.source).ok_or(Errno::INVAL)?;
        let location = Location::new(&self.source, music.pinned(parent, &self.source_ancestors)?);
        ensure!(
            location.album(&music, &self.snapshot.album)?.is_some(),
            Rejected(CONFLICT)
        );
        activity::WriteEvidence::album_move(root, &self.source, &self.target)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Moved,
    AtSource(&'static str),
    AtTarget(&'static str),
    Conflict,
}

#[derive(Debug)]
struct Rejected(&'static str);

impl fmt::Display for Rejected {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.0)
    }
}

impl std::error::Error for Rejected {}

fn rejected(error: &anyhow::Error, fallback: &'static str) -> &'static str {
    error.downcast_ref::<Rejected>().map_or(fallback, |e| e.0)
}

/// On Linux, mount IDs distinguish a bind mount from its source, even on the same device.
struct Volume {
    device: u64,
    #[cfg(target_os = "linux")]
    mount: u64,
    #[cfg(target_vendor = "apple")]
    mount_point: [std::ffi::c_char; 1024],
}

impl Volume {
    fn read(dir: &PinnedDirectory) -> Result<Self> {
        Ok(Self {
            device: dir.id().device,
            #[cfg(target_os = "linux")]
            mount: mount_id(dir, "", AtFlags::EMPTY_PATH)?,
            #[cfg(target_vendor = "apple")]
            mount_point: fs::fstatfs(dir)?.f_mntonname,
        })
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn check_entry(&self, _dir: &PinnedDirectory, _name: &str, entry: &Stat) -> Result<()> {
        ensure!(entry.st_dev as u64 == self.device, Rejected(CROSS_DEVICE));
        #[cfg(target_os = "linux")]
        ensure!(
            mount_id(_dir, _name, AtFlags::SYMLINK_NOFOLLOW)? == self.mount,
            Rejected(CROSS_DEVICE)
        );
        Ok(())
    }

    fn descend(&self, dir: &mut PinnedDirectory, name: &str, entry: &Stat) -> Result<()> {
        self.check_entry(dir, name, entry)?;
        ensure!(
            FileType::from_raw_mode(entry.st_mode) == FileType::Directory,
            Rejected(UNSAFE)
        );
        dir.descend(name.as_ref())?;
        let opened = Self::read(dir)?;
        ensure!(opened.device == self.device, Rejected(CROSS_DEVICE));
        #[cfg(target_os = "linux")]
        ensure!(opened.mount == self.mount, Rejected(CROSS_DEVICE));
        #[cfg(target_vendor = "apple")]
        ensure!(
            opened.mount_point == self.mount_point,
            Rejected(CROSS_DEVICE)
        );
        ensure!(Stamp::read(dir)? == Stamp::of(entry), Rejected(CHANGED));
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &PinnedDirectory, name: &str, flags: AtFlags) -> Result<u64> {
    let found = fs::statx(dir, name, flags, fs::StatxFlags::MNT_ID)?;
    ensure!(
        fs::StatxFlags::from_bits_truncate(found.stx_mask).contains(fs::StatxFlags::MNT_ID),
        Rejected(UNSAFE)
    );
    Ok(found.stx_mnt_id)
}

struct MusicRoot<'a> {
    path: &'a Path,
    directory: PinnedDirectory,
    volume: Volume,
}

impl<'a> MusicRoot<'a> {
    fn open(path: &'a Path) -> Result<Self> {
        let directory = open_directory(path, "")?;
        let volume = Volume::read(&directory)?;
        Ok(Self {
            path,
            directory,
            volume,
        })
    }

    fn directory(&self, path: &str) -> Result<PinnedDirectory> {
        let mut directory = self.directory.duplicate()?;
        for name in suffix("", path)? {
            let entry = stat(&directory, name)?.ok_or(Errno::NOENT)?;
            self.volume.descend(&mut directory, name, &entry)?;
        }
        Ok(directory)
    }

    fn pinned(&self, path: &str, expected: &[DirectoryId]) -> Result<PinnedDirectory> {
        // Start at / again to detect replacement of the configured root or its ancestors.
        let directory = Self::open(self.path)?.directory(path)?;
        ensure!(directory.ancestors == expected, Rejected(CONFLICT));
        Ok(directory)
    }

    fn fits(&self, path: &str, longest_branch: usize) -> bool {
        self.path
            .join(path)
            .as_os_str()
            .len()
            .checked_add(longest_branch)
            .is_some_and(|size| size <= MAX_PATH_BYTES)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Stamp {
    device: u64,
    inode: u64,
    mode: u64,
    links: u64,
    size: u64,
    modified: (i64, u32),
    changed: (i64, u32),
}

impl Stamp {
    fn read(dir: &PinnedDirectory) -> Result<Self> {
        Ok(Self::of(&fs::fstat(dir)?))
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn of(entry: &Stat) -> Self {
        Self {
            device: entry.st_dev as u64,
            inode: entry.st_ino as u64,
            mode: entry.st_mode as u64,
            links: entry.st_nlink as u64,
            size: entry.st_size as u64,
            modified: (entry.st_mtime as i64, entry.st_mtime_nsec as u32),
            changed: (entry.st_ctime as i64, entry.st_ctime_nsec as u32),
        }
    }

    fn hash(self, path: &str, hash: &mut blake3::Hasher) {
        hash.update(&(path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        for value in [self.device, self.inode, self.mode, self.links, self.size] {
            hash.update(&value.to_le_bytes());
        }
        for (seconds, nanos) in [self.modified, self.changed] {
            hash.update(&seconds.to_le_bytes());
            hash.update(&nanos.to_le_bytes());
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct AlbumIdentity {
    directory: DirectoryId,
    birth: Option<(i64, u32)>,
}

impl AlbumIdentity {
    fn read(dir: &PinnedDirectory) -> Result<Self> {
        #[cfg(target_vendor = "apple")]
        let birth = {
            let entry = fs::fstat(dir)?;
            Some((entry.st_birthtime, entry.st_birthtime_nsec as u32))
        };
        #[cfg(target_os = "linux")]
        let birth = {
            let found = fs::statx(dir, "", AtFlags::EMPTY_PATH, fs::StatxFlags::BTIME)?;
            fs::StatxFlags::from_bits_truncate(found.stx_mask)
                .contains(fs::StatxFlags::BTIME)
                .then_some((found.stx_btime.tv_sec, found.stx_btime.tv_nsec))
        };
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let birth = None;
        Ok(Self {
            directory: dir.id(),
            birth,
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Snapshot {
    album: AlbumIdentity,
    stamp: Stamp,
    contents: [u8; 32],
    longest_branch: usize,
}

impl Snapshot {
    fn matches_after_move(&self, observed: &Self) -> bool {
        // The rename changes ctime on the album directory itself.
        self.album == observed.album
            && self.contents == observed.contents
            && self.stamp
                == Stamp {
                    changed: self.stamp.changed,
                    ..observed.stamp
                }
    }
}

#[derive(Debug)]
struct Tree {
    snapshot: Box<Snapshot>,
    audio: Vec<(String, FileIdentity)>,
    companions: Vec<(String, FileIdentity)>,
}

struct Branch {
    directory: PinnedDirectory,
    path: String,
    stamp: Stamp,
    names: std::vec::IntoIter<String>,
    has_audio: bool,
    artwork: bool,
}

impl Branch {
    fn read(directory: PinnedDirectory, path: String, artwork: bool) -> Result<Self> {
        let stamp = Stamp::read(&directory)?;
        let mut names = Vec::new();
        for entry in Dir::read_from(&directory)? {
            let entry = entry?;
            let name = entry.file_name().to_str().map_err(|_| Rejected(UNSAFE))?;
            if matches!(name, "." | "..") {
                continue;
            }
            ensure!(valid_name(name), Rejected(UNSAFE));
            names.push(name.to_owned());
        }
        names.sort_unstable();
        Ok(Self {
            directory,
            path,
            stamp,
            names: names.into_iter(),
            has_audio: false,
            artwork,
        })
    }
}

fn artwork_directory(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "art"
            | "artwork"
            | "booklet"
            | "booklets"
            | "cover"
            | "covers"
            | "image"
            | "images"
            | "photo"
            | "photos"
            | "scan"
            | "scans"
    )
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn companion(path: &str) -> bool {
    matches!(
        extension(path).as_str(),
        "lrc"
            | "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "avif"
            | "heic"
            | "pdf"
            | "cue"
            | "log"
            | "nfo"
            | "txt"
    )
}

fn read_tree(root: &MusicRoot<'_>, album_path: &str, directory: &PinnedDirectory) -> Result<Tree> {
    let album = AlbumIdentity::read(directory)?;
    let mut stack = vec![Branch::read(directory.duplicate()?, String::new(), false)?];
    let mut audio = Vec::new();
    let mut companions = Vec::new();
    let mut contents = blake3::Hasher::new();
    let mut longest_branch = 0;

    let stamp = loop {
        let branch = stack
            .last_mut()
            .expect("root branch remains until scan ends");
        let Some(name) = branch.names.next() else {
            let branch = stack.pop().expect("a branch was just inspected");
            ensure!(
                Stamp::read(&branch.directory)? == branch.stamp,
                Rejected(CHANGED)
            );
            let Some(parent) = stack.last_mut() else {
                break branch.stamp;
            };
            ensure!(branch.has_audio || branch.artwork, Rejected(UNSAFE));
            parent.has_audio |= branch.has_audio;
            branch.stamp.hash(&branch.path, &mut contents);
            continue;
        };

        let path = relative_path(&branch.path, &name);
        let branch_len = path.len() + 1; // Includes the separator between album and child.
        ensure!(root.fits(album_path, branch_len), Rejected(INVALID));
        longest_branch = longest_branch.max(branch_len);
        let entry = stat(&branch.directory, &name)?.ok_or(Rejected(CHANGED))?;
        match FileType::from_raw_mode(entry.st_mode) {
            FileType::Directory => {
                let mut child = branch.directory.duplicate()?;
                root.volume.descend(&mut child, &name, &entry)?;
                let artwork = branch.artwork || artwork_directory(&name);
                stack.push(Branch::read(child, path, artwork)?);
            }
            FileType::RegularFile => {
                root.volume.check_entry(&branch.directory, &name, &entry)?;
                ensure!(entry.st_nlink == 1, Rejected(UNSAFE));
                Stamp::of(&entry).hash(&path, &mut contents);
                let identity = FileIdentity::of(&entry).expect("regular file identity");
                let absolute_relative = relative_path(album_path, &path);
                if is_music(Path::new(&name)) {
                    branch.has_audio = true;
                    audio.push((absolute_relative, identity));
                } else {
                    ensure!(companion(&name), Rejected(UNSAFE));
                    companions.push((absolute_relative, identity));
                }
            }
            _ => return Err(Rejected(UNSAFE).into()),
        }
    };
    ensure!(!audio.is_empty(), Rejected(UNSAFE));
    let audio_stems: BTreeSet<_> = audio
        .iter()
        .map(|(file, _)| Path::new(file).with_extension(""))
        .collect();
    for (path, _) in &companions {
        if extension(path) == "lrc" {
            ensure!(
                audio_stems.contains(&Path::new(path).with_extension("")),
                Rejected(UNSAFE)
            );
        }
    }

    audio.sort_unstable_by(|first, second| first.0.cmp(&second.0));
    companions.sort_unstable_by(|first, second| first.0.cmp(&second.0));
    Ok(Tree {
        snapshot: Box::new(Snapshot {
            album,
            stamp,
            contents: *contents.finalize().as_bytes(),
            longest_branch,
        }),
        audio,
        companions,
    })
}

pub fn inventory(root: &Path, album_root: &str) -> Result<Inspection> {
    if !valid_path(album_root) {
        return Ok(Inspection::Skipped(UNSAFE));
    }
    let inspect = || -> Result<Inventory> {
        let root = MusicRoot::open(root)?;
        let directory = root.directory(album_root)?;
        let tree = read_tree(&root, album_root, &directory)?;
        let current = root.pinned(album_root, &directory.ancestors)?;
        ensure!(
            Stamp::read(&current)? == tree.snapshot.stamp,
            Rejected(CHANGED)
        );
        Ok(Inventory {
            album_root: album_root.into(),
            ancestors: directory.ancestors[..directory.ancestors.len() - 1].to_vec(),
            tree,
        })
    };
    Ok(match inspect() {
        Ok(inventory) => Inspection::Ready(inventory),
        Err(error) => Inspection::Skipped(rejected(&error, UNSAFE)),
    })
}

fn valid_path(path: &str) -> bool {
    split_path(path).is_some()
        && path
            .split('/')
            .all(|part| part.len() <= MAX_COMPONENT_BYTES)
}

pub fn prepare(
    root: &Path,
    inventory: &Inventory,
    destination_anchor: &str,
    target_folder: &str,
) -> Result<Plan> {
    let source = inventory.album_root();
    let Some((target_parent, target_name)) =
        split_path(target_folder).filter(|_| valid_path(target_folder))
    else {
        return Ok(Plan::Skipped(INVALID));
    };
    let snapshot = &inventory.tree.snapshot;
    let root = MusicRoot::open(root)?;
    if !root.fits(target_folder, snapshot.longest_branch) {
        return Ok(Plan::Skipped(INVALID));
    }
    let (source_parent, source_name) = split_path(source).expect("inventory has a valid path");
    let plan = || -> Result<Plan> {
        let source_dir = root.pinned(source_parent, &inventory.ancestors)?;
        let album =
            locate(&root, &source_dir, source_name, &snapshot.album)?.ok_or(Rejected(CHANGED))?;
        ensure!(Stamp::read(&album)? == snapshot.stamp, Rejected(CHANGED));

        let mut anchor = destination_anchor.to_owned();
        let mut dest = root.directory(&anchor)?;
        let parts = suffix(destination_anchor, target_parent)?;
        if source == target_folder {
            ensure!(
                read_tree(&root, source, &album)?.snapshot == *snapshot,
                Rejected(CHANGED)
            );
            return Ok(Plan::Unchanged);
        }
        ensure!(
            !dest.ancestors.contains(&album.id())
                && !target_folder.starts_with(&format!("{source}/")),
            Rejected(CONFLICT)
        );
        for part in parts {
            let Some(entry) = stat(&dest, part)? else {
                break;
            };
            root.volume.descend(&mut dest, part, &entry)?;
            ensure!(!dest.ancestors.contains(&album.id()), Rejected(CONFLICT));
            anchor = relative_path(&anchor, part);
        }
        if anchor == target_parent {
            ensure!(stat(&dest, target_name)?.is_none(), Rejected(OCCUPIED));
        }
        Ok(Plan::Ready(Intent {
            source: source.into(),
            target: target_folder.into(),
            source_ancestors: inventory.ancestors.clone(),
            destination_anchor: anchor,
            destination_ancestors: dest.ancestors,
            snapshot: snapshot.clone(),
        }))
    };
    Ok(match plan() {
        Ok(plan) => plan,
        Err(error) => Plan::Skipped(rejected(&error, UNSAFE)),
    })
}

/// Finds the planned album by identity. A foreign occupant is left untouched and never scanned.
fn locate(
    root: &MusicRoot<'_>,
    parent: &PinnedDirectory,
    name: &str,
    expected: &AlbumIdentity,
) -> Result<Option<PinnedDirectory>> {
    let Some(entry) = stat(parent, name)? else {
        return Ok(None);
    };
    let stamp = Stamp::of(&entry);
    if FileType::from_raw_mode(entry.st_mode) != FileType::Directory
        || stamp.device != expected.directory.device
        || stamp.inode != expected.directory.inode
    {
        return Ok(None);
    }
    let mut album = parent.duplicate()?;
    if let Err(error) = root.volume.descend(&mut album, name, &entry) {
        if denied_path(&error) || error.is::<Rejected>() {
            return Ok(None);
        }
        return Err(error);
    }
    Ok((AlbumIdentity::read(&album)? == *expected).then_some(album))
}

fn destination_parent(
    root: &MusicRoot<'_>,
    intent: &Intent,
    parent: &str,
    locked_source: Option<DirectoryId>,
    mut evidence: Option<&mut activity::WriteEvidence>,
) -> Result<PinnedDirectory> {
    let mut path = intent.destination_anchor.clone();
    let mut directory = root.pinned(&path, &intent.destination_ancestors)?;
    for name in suffix(&intent.destination_anchor, parent)? {
        ensure!(
            !directory
                .ancestors
                .contains(&intent.snapshot.album.directory),
            Rejected(CONFLICT)
        );
        let entry = match stat(&directory, name)? {
            Some(entry) => entry,
            None if locked_source.is_some() => {
                root.pinned(&path, &directory.ancestors)?;
                if locked_source != Some(directory.id()) {
                    activity::lock_move_directory(&directory)?;
                }
                let before = evidence.as_ref().and_then(|_| fs::fstat(&directory).ok());
                let created = match fs::mkdirat(&directory, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) => true,
                    Err(Errno::EXIST) => false,
                    Err(error) => return Err(error.into()),
                };
                let entry = stat(&directory, name)?.ok_or(Errno::NOENT)?;
                if created
                    && let Some(evidence) = &mut evidence
                    && let Some(before) = before
                {
                    evidence.created_directory(relative_path(&path, name), &path, &before, &entry);
                }
                entry
            }
            None => return Err(Errno::NOENT.into()),
        };
        // Includes a mkdir left behind by an interrupted attempt.
        fs::fsync(&directory)?;
        root.volume.descend(&mut directory, name, &entry)?;
        path = relative_path(&path, name);
    }
    ensure!(
        !directory
            .ancestors
            .contains(&intent.snapshot.album.directory),
        Rejected(CONFLICT)
    );
    Ok(directory)
}

struct Location<'a> {
    path: &'a str,
    parent: &'a str,
    name: &'a str,
    directory: PinnedDirectory,
}

impl<'a> Location<'a> {
    fn new(path: &'a str, directory: PinnedDirectory) -> Self {
        let (parent, name) = split_path(path).expect("valid album intent");
        Self {
            path,
            parent,
            name,
            directory,
        }
    }

    fn album(
        &self,
        root: &MusicRoot<'_>,
        expected: &AlbumIdentity,
    ) -> Result<Option<PinnedDirectory>> {
        let directory = match root.pinned(self.parent, &self.directory.ancestors) {
            Ok(directory) => directory,
            Err(error) if path_conflict(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        locate(root, &directory, self.name, expected)
    }

    fn matches(&self, root: &MusicRoot<'_>, album: &PinnedDirectory, snapshot: &Snapshot) -> bool {
        read_tree(root, self.path, album).is_ok_and(|tree| *tree.snapshot == *snapshot)
    }
}

fn path_conflict(error: &anyhow::Error) -> bool {
    denied_path(error) || error.is::<Rejected>()
}

fn at_source(
    root: &MusicRoot<'_>,
    source: Option<&Location<'_>>,
    identity: &AlbumIdentity,
    reason: &'static str,
) -> Result<Outcome> {
    if let Some(source) = source
        && source.album(root, identity)?.is_some()
    {
        return Ok(Outcome::AtSource(reason));
    }
    Ok(Outcome::Conflict)
}

fn published(
    root: &MusicRoot<'_>,
    intent: &Intent,
    source: Option<&Location<'_>>,
    target: &Location<'_>,
) -> Result<Outcome> {
    let identity = &intent.snapshot.album;
    let Some(album) = target.album(root, identity)? else {
        return Ok(Outcome::Conflict);
    };
    // A case or normalization alias can resolve both names to one directory.
    if let Some(source) = source
        && source.album(root, identity)?.is_some()
    {
        return Ok(Outcome::Conflict);
    }
    fs::fsync(&target.directory)?;
    if let Some(source) = source
        && source.directory.id() != target.directory.id()
    {
        fs::fsync(&source.directory)?;
    }
    let observed = read_tree(root, target.path, &album);
    let Some(current) = target.album(root, identity)? else {
        return Ok(Outcome::Conflict);
    };
    let current_stamp = Stamp::read(&current)?;
    let complete = observed.is_ok_and(|observed| {
        intent.snapshot.matches_after_move(&observed.snapshot)
            && observed.snapshot.stamp == current_stamp
    });
    if complete {
        Ok(Outcome::Moved)
    } else if identity.birth.is_some() {
        Ok(Outcome::AtTarget(CHANGED))
    } else {
        // A recycled inode with altered contents cannot prove publication without birth time.
        Ok(Outcome::Conflict)
    }
}

pub fn apply(root: &Path, intent: &Intent) -> Result<Outcome> {
    apply_observed(root, intent, false, None)
}

pub(crate) fn apply_observed(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    evidence: Option<&mut activity::WriteEvidence>,
) -> Result<Outcome> {
    ensure!(
        valid_path(&intent.source)
            && valid_path(&intent.target)
            && intent.source != intent.target
            && !intent.target.starts_with(&format!("{}/", intent.source)),
        "invalid album archive intent"
    );
    let root = MusicRoot::open(root)?;
    let (source_parent, _) = split_path(&intent.source).expect("validated source");
    let (target_parent, _) = split_path(&intent.target).expect("validated target");
    let _parts = suffix(&intent.destination_anchor, target_parent)?;
    let source = match root.pinned(source_parent, &intent.source_ancestors) {
        Ok(dir) => Some(Location::new(&intent.source, dir)),
        Err(error) if path_conflict(&error) => None,
        Err(error) => return Err(error),
    };
    let identity = &intent.snapshot.album;
    let original = |reason| at_source(&root, source.as_ref(), identity, reason);
    let before_move_error = |error: anyhow::Error| {
        if error.is::<activity::MoveBusy>() {
            return Err(error);
        }
        let observed = original(rejected(&error, CONFLICT))?;
        if observed != Outcome::Conflict || path_conflict(&error) {
            Ok(observed)
        } else {
            Err(error)
        }
    };
    if !root.fits(&intent.target, intent.snapshot.longest_branch) {
        return original(INVALID);
    }

    let mut locked_album = None;
    let destination = match destination_parent(&root, intent, target_parent, None, None) {
        Err(error) if published_only && error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            if source
                .as_ref()
                .map(|source| source.album(&root, identity))
                .transpose()?
                .flatten()
                .is_some()
            {
                return Err(super::UnpublishedMove.into());
            }
            return Ok(Outcome::Conflict);
        }
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            let Some(source) = &source else {
                return Ok(Outcome::Conflict);
            };
            let Some(album) = source.album(&root, identity)? else {
                return Ok(Outcome::Conflict);
            };
            if !source.matches(&root, &album, &intent.snapshot) {
                return original(CHANGED);
            }
            for directory in [&source.directory, &album] {
                if let Err(error) = activity::lock_move_directory(directory) {
                    return before_move_error(error);
                }
            }
            locked_album = Some(album);
            destination_parent(
                &root,
                intent,
                target_parent,
                Some(source.directory.id()),
                evidence,
            )
        }
        result => result,
    };
    let target = match destination {
        Ok(dir) => Location::new(&intent.target, dir),
        Err(error) => return before_move_error(error),
    };
    let other = source
        .as_ref()
        .map(|source| &source.directory)
        .filter(|dir| dir.id() != target.directory.id());
    let (first, second) = match other {
        Some(dir) if dir.id() < target.directory.id() => (dir, Some(&target.directory)),
        _ => (&target.directory, other),
    };
    for directory in std::iter::once(first).chain(second) {
        let already_locked = locked_album.is_some()
            && source
                .as_ref()
                .is_some_and(|source| source.directory.id() == directory.id());
        if !already_locked && let Err(error) = activity::lock_move_directory(directory) {
            return before_move_error(error);
        }
    }

    match target.album(&root, identity) {
        Ok(Some(_)) => return published(&root, intent, source.as_ref(), &target),
        Ok(None) => (),
        Err(error) => return before_move_error(error),
    }
    let Some(source) = &source else {
        return Ok(Outcome::Conflict);
    };
    let Some(album) = source.album(&root, identity)? else {
        return Ok(Outcome::Conflict);
    };
    if published_only {
        return Err(super::UnpublishedMove.into());
    }
    if locked_album.is_none()
        && let Err(error) = activity::lock_move_directory(&album)
    {
        return before_move_error(error);
    }
    match stat(&target.directory, target.name) {
        Ok(Some(_)) => return original(OCCUPIED),
        Ok(None) => (),
        Err(error) => return before_move_error(error),
    }
    if !source.matches(&root, &album, &intent.snapshot) {
        return original(CHANGED);
    }

    if let Err(error) = root.pinned(target.parent, &target.directory.ancestors) {
        return original(rejected(&error, CONFLICT));
    }
    let Some(album) = source.album(&root, identity)? else {
        return Ok(Outcome::Conflict);
    };
    if Stamp::read(&album)? != intent.snapshot.stamp {
        return original(CHANGED);
    }
    match fs::renameat_with(
        &source.directory,
        source.name,
        &target.directory,
        target.name,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => published(&root, intent, Some(source), &target),
        Err(Errno::EXIST | Errno::NOTEMPTY) => original(OCCUPIED),
        Err(Errno::XDEV | Errno::BUSY) => original(CROSS_DEVICE),
        Err(error)
            if [Errno::NOSYS, Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error) =>
        {
            original(UNSUPPORTED)
        }
        Err(
            Errno::ACCESS | Errno::PERM | Errno::ROFS | Errno::NOENT | Errno::NOTDIR | Errno::LOOP,
        ) => original(CONFLICT),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests;
