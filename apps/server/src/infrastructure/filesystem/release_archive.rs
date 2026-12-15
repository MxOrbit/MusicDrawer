use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::AtFlags;
use rustix::fs::{self, Dir, FileType, Mode, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{
    DirectoryId, FileIdentity, PinnedDirectory, activity, archive::suffix, denied_path,
    open_directory, relative_path, split_path, stat, valid_name,
};
use crate::domain::{
    diagnostics::FileErrorStage,
    music_unit::{is_lyric, language_base, stem, stem_key},
    organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, album_root_for},
};
use crate::infrastructure::audio::is_music;

const UNSAFE: &str = "album_archive_unsafe";
const CONFLICT: &str = "album_archive_conflict";
const UNSUPPORTED: &str = "album_archive_unsupported";
const CROSS_DEVICE: &str = "cross_device";
pub(crate) const CHANGED: &str = "album_tree_changed";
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

    /// Entries that must remain at the source, including opaque directories.
    pub fn retained(&self) -> &[String] {
        &self.tree.retained
    }

    pub fn needs_merge(&self) -> bool {
        !self.retained().is_empty()
    }

    pub(super) fn verified_directories<T>(
        &self,
        root: &MusicRoot<'_>,
        capture: impl Fn(&str, &PinnedDirectory) -> Result<T>,
    ) -> Result<Vec<T>> {
        let directory = root.directory(&self.album_root)?;
        ensure!(
            directory.ancestors[..directory.ancestors.len() - 1] == self.ancestors
                && AlbumIdentity::read(&directory)? == self.tree.snapshot.album
                && Stamp::read(&directory)? == self.tree.snapshot.stamp,
            "Album directory changed since inventory: {:?}",
            self.album_root
        );
        let mut paths = Vec::new();
        for (path, expected) in &self.tree.branch_stamps {
            let branch = root.directory(path)?;
            ensure!(
                Stamp::read(&branch)? == *expected,
                "Album subdirectory changed since inventory: {path:?}"
            );
            paths.push(capture(path, &branch)?);
        }
        paths.push(capture(&self.album_root, &directory)?);
        Ok(paths)
    }
}

mod destination;
pub(crate) use destination::{Destination, disc_directories, probe_destination};

pub(super) fn lookup_attachment(
    directory: &PinnedDirectory,
    parent: &str,
    proposed: &str,
) -> Result<Option<(String, Stat)>> {
    use destination::Component;
    match destination::lookup_component(directory, parent, proposed)? {
        Component::Missing => Ok(None),
        Component::Found(name, entry) => Ok(Some((name, entry))),
        Component::Occupied(path) => Err(anyhow!("Attachment path is occupied: {path:?}")),
        Component::Ambiguous(paths) => Err(anyhow!("Ambiguous attachment paths: {paths:?}")),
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
    #[serde(default)]
    has_member_inventory: bool,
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
            matches!(
                location.album(&music, &self.snapshot.album)?,
                Located::Found(_)
            ),
            Rejected(CONFLICT, "Source is no longer the planned album directory")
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
struct Rejected(&'static str, &'static str);

impl fmt::Display for Rejected {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.1)
    }
}

impl std::error::Error for Rejected {}

pub(crate) fn inventory_rejection(error: &anyhow::Error) -> &'static str {
    rejected(error, UNSAFE)
}

fn rejected(error: &anyhow::Error, fallback: &'static str) -> &'static str {
    error.downcast_ref::<Rejected>().map_or(fallback, |e| e.0)
}

pub(crate) struct Report<T> {
    pub result: T,
    pub diagnostic: Option<(FileErrorStage, anyhow::Error)>,
}

impl<T> Report<T> {
    fn clean(result: T) -> Self {
        Self {
            result,
            diagnostic: None,
        }
    }

    fn with_error(result: T, stage: FileErrorStage, error: anyhow::Error) -> Self {
        Self {
            result,
            diagnostic: Some((stage, error)),
        }
    }
}

#[derive(Debug, Default)]
struct Verify(Option<anyhow::Error>);

impl fmt::Display for Verify {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(error) => write!(
                out,
                "Verify the album archive after the source could not be located: {error:#}"
            ),
            None => out.write_str("Verify the album archive"),
        }
    }
}

pub(crate) fn apply_error_stage(error: &anyhow::Error) -> FileErrorStage {
    if error.is::<Verify>() {
        FileErrorStage::Verify
    } else {
        FileErrorStage::Move
    }
}

/// On Linux, mount IDs distinguish a bind mount from its source, even on the same device.
pub(super) struct Volume {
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
    pub(super) fn check_entry(
        &self,
        _dir: &PinnedDirectory,
        _name: &str,
        entry: &Stat,
    ) -> Result<()> {
        ensure!(
            entry.st_dev as u64 == self.device,
            Rejected(CROSS_DEVICE, "Entry is on another device")
        );
        #[cfg(target_os = "linux")]
        ensure!(
            mount_id(_dir, _name, AtFlags::SYMLINK_NOFOLLOW)? == self.mount,
            Rejected(CROSS_DEVICE, "Entry is on another mount")
        );
        Ok(())
    }

    pub(super) fn descend(
        &self,
        dir: &mut PinnedDirectory,
        name: &str,
        entry: &Stat,
    ) -> Result<()> {
        self.check_entry(dir, name, entry)?;
        ensure!(
            FileType::from_raw_mode(entry.st_mode) == FileType::Directory,
            Rejected(UNSAFE, "Expected a real directory")
        );
        dir.descend(name.as_ref())?;
        let opened = Self::read(dir)?;
        ensure!(
            opened.device == self.device,
            Rejected(CROSS_DEVICE, "Opened directory is on another device")
        );
        #[cfg(target_os = "linux")]
        ensure!(
            opened.mount == self.mount,
            Rejected(CROSS_DEVICE, "Opened directory is on another mount")
        );
        #[cfg(target_vendor = "apple")]
        ensure!(
            opened.mount_point == self.mount_point,
            Rejected(CROSS_DEVICE, "Opened directory is on another mount")
        );
        ensure!(
            Stamp::read(dir)? == Stamp::of(entry),
            Rejected(CHANGED, "Directory changed while opening it")
        );
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &PinnedDirectory, name: &str, flags: AtFlags) -> Result<u64> {
    let found = fs::statx(dir, name, flags, fs::StatxFlags::MNT_ID)?;
    ensure!(
        fs::StatxFlags::from_bits_truncate(found.stx_mask).contains(fs::StatxFlags::MNT_ID),
        Rejected(UNSAFE, "The filesystem did not report a mount ID")
    );
    Ok(found.stx_mnt_id)
}

pub(super) struct MusicRoot<'a> {
    pub(super) path: &'a Path,
    directory: PinnedDirectory,
    pub(super) volume: Volume,
}

impl<'a> MusicRoot<'a> {
    pub(super) fn open(path: &'a Path) -> Result<Self> {
        let directory = open_directory(path, "")?;
        let volume = Volume::read(&directory)?;
        Ok(Self {
            path,
            directory,
            volume,
        })
    }

    pub(super) fn directory(&self, path: &str) -> Result<PinnedDirectory> {
        let mut directory = self.directory.duplicate()?;
        let mut current = String::new();
        for name in suffix("", path)? {
            current = relative_path(&current, name);
            let entry = stat(&directory, name)
                .and_then(|entry| entry.ok_or_else(|| Errno::NOENT.into()))
                .with_context(|| format!("Inspect directory {current:?}"))?;
            self.volume
                .descend(&mut directory, name, &entry)
                .with_context(|| format!("Open directory {current:?}"))?;
        }
        Ok(directory)
    }

    pub(super) fn pinned(&self, path: &str, expected: &[DirectoryId]) -> Result<PinnedDirectory> {
        // Start at / again to detect replacement of the configured root or its ancestors.
        let directory = Self::open(self.path)?.directory(path)?;
        ensure!(
            directory.ancestors == expected,
            Rejected(
                CONFLICT,
                "Directory ancestry no longer matches the archive checkpoint"
            )
        );
        Ok(directory)
    }

    pub(super) fn fits(&self, path: &str, longest_branch: usize) -> bool {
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

    fn differing_fields(self, observed: Self) -> impl Iterator<Item = &'static str> {
        [
            (self.device != observed.device, "st_dev"),
            (self.inode != observed.inode, "st_ino"),
            (self.mode != observed.mode, "st_mode"),
            (self.links != observed.links, "st_nlink"),
            (self.size != observed.size, "st_size"),
            (self.modified != observed.modified, "st_mtime"),
            (self.changed != observed.changed, "st_ctime"),
        ]
        .into_iter()
        .filter_map(|(differs, field)| differs.then_some(field))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct AlbumIdentity {
    directory: DirectoryId,
    birth: Option<(i64, u32)>,
}

impl AlbumIdentity {
    pub(super) fn read(dir: &PinnedDirectory) -> Result<Self> {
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
    fn verify_after_move(&self, observed: &Self, parent_changed: bool) -> Result<()> {
        let mut stamp = observed.stamp;
        // Rename can update the album root's ctime. On XFS, rewriting `..`
        // across parents can also change the size of the shortform directory.
        stamp.changed = self.stamp.changed;
        if parent_changed {
            stamp.size = self.stamp.size;
        }
        let fields = [
            (self.album.directory != observed.album.directory).then_some("directory identity"),
            (self.album.birth != observed.album.birth).then_some("directory birth time"),
            (self.contents != observed.contents).then_some("member metadata hash"),
        ]
        .into_iter()
        .flatten()
        .chain(self.stamp.differing_fields(stamp))
        .collect::<Vec<_>>();
        ensure!(
            fields.is_empty(),
            "Published album contents differ from the archive checkpoint ({})",
            fields.join(", ")
        );
        Ok(())
    }
}

#[derive(Debug)]
struct Tree {
    snapshot: Box<Snapshot>,
    audio: Vec<(String, FileIdentity)>,
    companions: Vec<(String, FileIdentity)>,
    retained: Vec<String>,
    branch_stamps: Vec<(String, Stamp)>,
}

struct Branch {
    directory: PinnedDirectory,
    path: String,
    stamp: Stamp,
    names: std::vec::IntoIter<OsString>,
    artwork: bool,
}

pub(super) fn directory_names(directory: &PinnedDirectory) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if !matches!(name, b"." | b"..") {
            names.push(OsString::from_vec(name.to_vec()));
        }
    }
    Ok(names)
}

impl Branch {
    fn read(directory: PinnedDirectory, path: String, artwork: bool) -> Result<Self> {
        let stamp = Stamp::read(&directory)?;
        let mut names = directory_names(&directory)?;
        names.sort_unstable();
        Ok(Self {
            directory,
            path,
            stamp,
            names: names.into_iter(),
            artwork,
        })
    }
}

pub(super) fn disc_directory(name: &str) -> bool {
    album_root_for(&relative_path(name, "track")).is_empty()
}

pub(super) fn artwork_directory(name: &str) -> bool {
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

pub(super) fn scan_resolution_directory(name: &str) -> bool {
    name.to_ascii_lowercase()
        .strip_suffix("dpi")
        .is_some_and(|resolution| {
            !resolution.is_empty() && resolution.bytes().all(|byte| byte.is_ascii_digit())
        })
}

pub(super) fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn companion(path: &str) -> bool {
    is_lyric(path)
        || matches!(
            extension(path).as_str(),
            "jpg"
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
    scan_tree(root, album_path, directory, false)
}

fn scan_tree(
    root: &MusicRoot<'_>,
    album_path: &str,
    directory: &PinnedDirectory,
    replay_legacy: bool,
) -> Result<Tree> {
    let tree = scan_contents(root, album_path, directory, replay_legacy)?;
    ensure!(
        !tree.audio.is_empty(),
        Rejected(UNSAFE, "Album directory contains no audio")
    );
    Ok(tree)
}

fn scan_contents(
    root: &MusicRoot<'_>,
    album_path: &str,
    directory: &PinnedDirectory,
    replay_legacy: bool,
) -> Result<Tree> {
    let album = AlbumIdentity::read(directory)
        .with_context(|| format!("Read album directory identity {album_path:?}"))?;
    let mut stack = vec![
        Branch::read(directory.duplicate()?, String::new(), false)
            .with_context(|| format!("Enumerate album directory {album_path:?}"))?,
    ];
    let mut audio = Vec::new();
    let mut companions = Vec::new();
    let mut retained = Vec::new();
    let mut branch_stamps = Vec::new();
    let mut contents = blake3::Hasher::new();
    let mut longest_branch = 0;

    let stamp = loop {
        let branch = stack
            .last_mut()
            .expect("root branch remains until scan ends");
        let Some(name) = branch.names.next() else {
            let branch = stack.pop().expect("a branch was just inspected");
            let path = if branch.path.is_empty() {
                album_path.to_owned()
            } else {
                relative_path(album_path, &branch.path)
            };
            let stamp = Stamp::read(&branch.directory)
                .with_context(|| format!("Inspect enumerated directory {path:?}"))?;
            if stamp != branch.stamp {
                return Err(anyhow!(Rejected(
                    CHANGED,
                    "Directory changed during enumeration"
                )))
                .with_context(|| format!("Verify enumerated directory {path:?}"));
            }
            if stack.is_empty() {
                break branch.stamp;
            }
            branch_stamps.push((path, branch.stamp));
            branch.stamp.hash(&branch.path, &mut contents);
            continue;
        };

        let Some(name) = name
            .to_str()
            .filter(|name| valid_name(name) && name.len() <= MAX_COMPONENT_BYTES)
        else {
            let display = format!("{name:?}");
            retained.push(relative_path(
                album_path,
                &relative_path(&branch.path, &display),
            ));
            continue;
        };
        let path = relative_path(&branch.path, name);
        let relative = relative_path(album_path, &path);
        let branch_len = path.len() + 1; // Includes the separator between album and child.
        if !root.fits(album_path, branch_len) {
            retained.push(relative);
            continue;
        }
        longest_branch = longest_branch.max(branch_len);
        let entry = stat(&branch.directory, name)
            .and_then(|entry| {
                entry
                    .ok_or_else(|| Rejected(CHANGED, "Entry disappeared during enumeration").into())
            })
            .with_context(|| format!("Inspect album entry {relative:?}"))?;
        match FileType::from_raw_mode(entry.st_mode) {
            FileType::Directory
                if replay_legacy
                    || (branch.path.is_empty() && disc_directory(name))
                    || artwork_directory(name)
                    || (branch.artwork && scan_resolution_directory(name)) =>
            {
                let mut child = branch.directory.duplicate()?;
                root.volume
                    .descend(&mut child, name, &entry)
                    .with_context(|| format!("Open album subdirectory {relative:?}"))?;
                let artwork = branch.artwork || artwork_directory(name);
                stack.push(
                    Branch::read(child, path, artwork)
                        .with_context(|| format!("Enumerate album subdirectory {relative:?}"))?,
                );
            }
            FileType::RegularFile
                if entry.st_nlink == 1
                    && (((replay_legacy || !branch.artwork) && is_music(Path::new(name)))
                        || companion(name)) =>
            {
                root.volume
                    .check_entry(&branch.directory, name, &entry)
                    .with_context(|| format!("Check device of album entry {relative:?}"))?;
                Stamp::of(&entry).hash(&path, &mut contents);
                let identity = FileIdentity::of(&entry).expect("regular file identity");
                if is_music(Path::new(name)) {
                    audio.push((relative, identity));
                } else {
                    companions.push((relative, identity));
                }
            }
            _ => retained.push(relative),
        }
    };
    let audio_stems: BTreeSet<_> = audio
        .iter()
        .map(|(file, _)| (Path::new(file).parent(), stem_key(stem(file))))
        .collect();
    companions.retain(|(path, _)| {
        let known = |base: &str| audio_stems.contains(&(Path::new(path).parent(), stem_key(base)));
        let belongs =
            !is_lyric(path) || known(stem(path)) || language_base(stem(path)).is_some_and(known);
        if !belongs {
            retained.push(path.clone());
        }
        belongs
    });

    audio.sort_unstable_by(|first, second| first.0.cmp(&second.0));
    companions.sort_unstable_by(|first, second| first.0.cmp(&second.0));
    retained.sort_unstable();
    Ok(Tree {
        snapshot: Box::new(Snapshot {
            album,
            stamp,
            contents: *contents.finalize().as_bytes(),
            longest_branch,
        }),
        audio,
        companions,
        retained,
        branch_stamps,
    })
}

pub fn inventory(root: &Path, album_root: &str) -> Result<Inspection> {
    Ok(match inventory_observed(root, album_root) {
        Ok(inventory) => Inspection::Ready(inventory),
        Err(error) => Inspection::Skipped(inventory_rejection(&error)),
    })
}

pub(crate) fn inventory_observed(root: &Path, album_root: &str) -> Result<Inventory> {
    ensure!(
        valid_path(album_root),
        Rejected(UNSAFE, "Album path is invalid")
    );
    inventory_with_root(root, album_root, true)
}

pub(super) fn inventory_with_root(
    root: &Path,
    album_root: &str,
    require_audio: bool,
) -> Result<Inventory> {
    let inspect = || {
        ensure!(
            album_root.is_empty() || valid_path(album_root),
            Rejected(UNSAFE, "Album path is invalid")
        );
        let root = MusicRoot::open(root).context("Open music root")?;
        let directory = root.directory(album_root)?;
        let tree = if require_audio {
            read_tree(&root, album_root, &directory)?
        } else {
            scan_contents(&root, album_root, &directory, false)?
        };
        let current = root.pinned(album_root, &directory.ancestors)?;
        ensure!(
            Stamp::read(&current)? == tree.snapshot.stamp,
            Rejected(CHANGED, "Album directory changed during inventory")
        );
        Ok(Inventory {
            album_root: album_root.into(),
            ancestors: directory.ancestors[..directory.ancestors.len() - 1].to_vec(),
            tree,
        })
    };
    inspect().with_context(|| format!("Inventory album {album_root:?}"))
}

pub(super) fn valid_path(path: &str) -> bool {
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
    Ok(prepare_observed(root, inventory, destination_anchor, target_folder)?.result)
}

pub(crate) fn prepare_observed(
    root: &Path,
    inventory: &Inventory,
    destination_anchor: &str,
    target_folder: &str,
) -> Result<Report<Plan>> {
    let source = inventory.album_root();
    let skipped = |reason, error: anyhow::Error| {
        Report::with_error(
            Plan::Skipped(reason),
            FileErrorStage::Plan,
            error.context(format!(
                "Prepare archive from {source:?} to {target_folder:?}"
            )),
        )
    };
    let Some((target_parent, target_name)) =
        split_path(target_folder).filter(|_| valid_path(target_folder))
    else {
        return Ok(skipped(INVALID, anyhow!("Destination path is invalid")));
    };
    let snapshot = &inventory.tree.snapshot;
    let root = MusicRoot::open(root).with_context(|| {
        format!("Open music root to prepare archive from {source:?} to {target_folder:?}")
    })?;
    if !root.fits(target_folder, snapshot.longest_branch) {
        return Ok(skipped(
            INVALID,
            anyhow!("Destination and its contents exceed the filesystem path limit"),
        ));
    }
    let (source_parent, source_name) = split_path(source).expect("inventory has a valid path");
    let plan = || -> Result<Plan> {
        let source_dir = root.pinned(source_parent, &inventory.ancestors)?;
        let album = match locate(&root, &source_dir, source_name, &snapshot.album)? {
            Located::Found(album) => album,
            Located::Unavailable(error) => {
                return Err(error.context(Rejected(
                    CHANGED,
                    "Source is no longer the inventoried album directory",
                )));
            }
        };
        ensure!(
            Stamp::read(&album)? == snapshot.stamp,
            Rejected(CHANGED, "Source directory changed after inventory")
        );

        let mut anchor = destination_anchor.to_owned();
        let mut dest = root.directory(&anchor)?;
        let parts = suffix(destination_anchor, target_parent)?;
        if source == target_folder {
            ensure!(
                read_tree(&root, source, &album)?.snapshot == *snapshot,
                Rejected(CHANGED, "Album contents changed after inventory")
            );
            return Ok(Plan::Unchanged);
        }
        if let Some(path) = inventory.retained().first() {
            return Err(anyhow!("Entry {path:?} must stay at the source")
                .context(Rejected(UNSAFE, "Album needs a per-member merge")));
        }
        ensure!(
            !dest.ancestors.contains(&album.id())
                && !target_folder.starts_with(&format!("{source}/")),
            Rejected(CONFLICT, "The destination is inside the source album")
        );
        for part in parts {
            let path = relative_path(&anchor, part);
            let Some(entry) = destination::exact_component(&dest, &anchor, part)
                .with_context(|| format!("Inspect destination parent {path:?}"))?
            else {
                break;
            };
            root.volume
                .descend(&mut dest, part, &entry)
                .with_context(|| format!("Open destination parent {path:?}"))?;
            ensure!(
                !dest.ancestors.contains(&album.id()),
                Rejected(
                    CONFLICT,
                    "The destination parent is inside the source album"
                )
            );
            anchor = path;
        }
        if anchor == target_parent {
            ensure!(
                destination::exact_component(&dest, target_parent, target_name)?.is_none(),
                Rejected(OCCUPIED, "Destination already exists")
            );
        }
        Ok(Plan::Ready(Intent {
            source: source.into(),
            target: target_folder.into(),
            source_ancestors: inventory.ancestors.clone(),
            destination_anchor: anchor,
            destination_ancestors: dest.ancestors,
            snapshot: snapshot.clone(),
            has_member_inventory: true,
        }))
    };
    Ok(match plan() {
        Ok(plan) => Report::clean(plan),
        Err(error) => skipped(rejected(&error, UNSAFE), error),
    })
}

enum Located {
    Found(PinnedDirectory),
    Unavailable(anyhow::Error),
}

/// Finds the planned album by identity. A foreign occupant is left untouched and never scanned.
fn locate(
    root: &MusicRoot<'_>,
    parent: &PinnedDirectory,
    name: &str,
    expected: &AlbumIdentity,
) -> Result<Located> {
    let Some(entry) = stat(parent, name)? else {
        return Ok(Located::Unavailable(Errno::NOENT.into()));
    };
    let stamp = Stamp::of(&entry);
    if FileType::from_raw_mode(entry.st_mode) != FileType::Directory
        || stamp.device != expected.directory.device
        || stamp.inode != expected.directory.inode
    {
        return Ok(Located::Unavailable(anyhow!(
            "Entry is not the planned album directory"
        )));
    }
    let mut album = parent.duplicate()?;
    if let Err(error) = root.volume.descend(&mut album, name, &entry) {
        if denied_path(&error) || error.is::<Rejected>() {
            return Ok(Located::Unavailable(error));
        }
        return Err(error);
    }
    Ok(if AlbumIdentity::read(&album)? == *expected {
        Located::Found(album)
    } else {
        Located::Unavailable(anyhow!(
            "Directory identity differs from the archive checkpoint"
        ))
    })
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
        let child = relative_path(&path, name);
        ensure!(
            !directory
                .ancestors
                .contains(&intent.snapshot.album.directory),
            Rejected(CONFLICT, "Destination parent is inside the source album")
        );
        let entry = match if locked_source.is_some() {
            destination::exact_component(&directory, &path, name)
        } else {
            stat(&directory, name)
        }
        .with_context(|| format!("Inspect destination parent {child:?}"))?
        {
            Some(entry) => entry,
            None if locked_source.is_some() => {
                root.pinned(&path, &directory.ancestors)?;
                if locked_source != Some(directory.id()) {
                    activity::lock_move_directory_at(&directory, &path)
                        .with_context(|| format!("Lock destination directory {path:?}"))?;
                }
                let before = evidence.as_ref().and_then(|_| fs::fstat(&directory).ok());
                let created = match fs::mkdirat(&directory, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) => true,
                    Err(Errno::EXIST) => false,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("Create destination directory {child:?}"));
                    }
                };
                let entry = stat(&directory, name)
                    .and_then(|entry| entry.ok_or_else(|| Errno::NOENT.into()))
                    .with_context(|| format!("Inspect created destination directory {child:?}"))?;
                if created
                    && let Some(evidence) = &mut evidence
                    && let Some(before) = before
                {
                    evidence.created_directory(child.clone(), &path, &before, &entry);
                }
                entry
            }
            None => {
                return Err(Errno::NOENT)
                    .with_context(|| format!("Open destination directory {child:?}"));
            }
        };
        // Includes a mkdir left behind by an interrupted attempt.
        fs::fsync(&directory).with_context(|| format!("Sync destination directory {path:?}"))?;
        root.volume
            .descend(&mut directory, name, &entry)
            .with_context(|| format!("Open destination directory {child:?}"))?;
        path = child;
    }
    ensure!(
        !directory
            .ancestors
            .contains(&intent.snapshot.album.directory),
        Rejected(CONFLICT, "Destination parent is inside the source album")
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

    fn album(&self, root: &MusicRoot<'_>, expected: &AlbumIdentity) -> Result<Located> {
        let directory = match root.pinned(self.parent, &self.directory.ancestors) {
            Ok(directory) => directory,
            Err(error) if path_conflict(&error) => return Ok(Located::Unavailable(error)),
            Err(error) => return Err(error),
        };
        locate(root, &directory, self.name, expected)
    }

    fn verify(
        &self,
        root: &MusicRoot<'_>,
        album: &PinnedDirectory,
        snapshot: &Snapshot,
    ) -> Result<Vec<(String, Stamp)>> {
        let observed = read_tree(root, self.path, album)?;
        ensure!(
            observed.retained.is_empty() && *observed.snapshot == *snapshot,
            "Album contents changed after preparation"
        );
        Ok(observed.branch_stamps)
    }
}

fn path_conflict(error: &anyhow::Error) -> bool {
    denied_path(error) || error.is::<Rejected>()
}

fn published(
    root: &MusicRoot<'_>,
    intent: &Intent,
    source: Option<&Location<'_>>,
    target: &Location<'_>,
) -> Result<Report<Outcome>> {
    let identity = &intent.snapshot.album;
    let conflict = |error| Report::with_error(Outcome::Conflict, FileErrorStage::Verify, error);
    let album = match target.album(root, identity)? {
        Located::Found(album) => album,
        Located::Unavailable(error) => return Ok(conflict(error)),
    };
    // A case or normalization alias can resolve both names to one directory.
    if let Some(source) = source
        && matches!(source.album(root, identity)?, Located::Found(_))
    {
        return Ok(conflict(anyhow!(
            "The same album directory is visible at both archive paths"
        )));
    }
    fs::fsync(&target.directory)
        .with_context(|| format!("Sync archive destination parent {:?}", target.parent))?;
    if let Some(source) = source
        && source.directory.id() != target.directory.id()
    {
        fs::fsync(&source.directory)
            .with_context(|| format!("Sync archive source parent {:?}", source.parent))?;
    }
    let observed = read_tree(root, target.path, &album).and_then(|observed| {
        if observed.retained.is_empty() || intent.has_member_inventory {
            return Ok(observed);
        }
        // Previously persisted moves could include any subfolder under an
        // artwork directory. Verify that tree only at the proven output inode.
        scan_tree(root, target.path, &album, true)
    });
    let current = match target.album(root, identity)? {
        Located::Found(album) => album,
        Located::Unavailable(error) => return Ok(conflict(error)),
    };
    let current_stamp = Stamp::read(&current)
        .with_context(|| format!("Inspect published album {:?}", target.path))?;
    // The recorded source parent is available even if it is gone on replay.
    let parent_changed = intent
        .source_ancestors
        .last()
        .is_some_and(|parent| *parent != target.directory.id());
    let verified = observed.and_then(|observed| {
        if let Some(path) = observed.retained.first() {
            return Err(anyhow!(
                "Published album contains an entry outside the archive checkpoint: {path:?}"
            ));
        }
        intent
            .snapshot
            .verify_after_move(&observed.snapshot, parent_changed)?;
        let fields = observed
            .snapshot
            .stamp
            .differing_fields(current_stamp)
            .collect::<Vec<_>>();
        ensure!(
            fields.is_empty(),
            "Published album directory changed during verification ({})",
            fields.join(", ")
        );
        Ok(())
    });
    Ok(match verified {
        Ok(()) => Report::clean(Outcome::Moved),
        Err(error) if identity.birth.is_some() => {
            Report::with_error(Outcome::AtTarget(CHANGED), FileErrorStage::Verify, error)
        }
        // A recycled inode with altered contents cannot prove publication without birth time.
        Err(error) => conflict(error),
    })
}

pub fn apply(root: &Path, intent: &Intent) -> Result<Outcome> {
    Ok(apply_observed(root, intent, false, None)?.result)
}

pub(crate) fn apply_observed(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    evidence: Option<&mut activity::WriteEvidence>,
) -> Result<Report<Outcome>> {
    ensure!(
        valid_path(&intent.source)
            && valid_path(&intent.target)
            && intent.source != intent.target
            && !intent.target.starts_with(&format!("{}/", intent.source)),
        "invalid album archive intent"
    );
    let root = MusicRoot::open(root).context("Open music root for archive move")?;
    let (source_parent, _) = split_path(&intent.source).expect("validated source");
    let (target_parent, _) = split_path(&intent.target).expect("validated target");
    let _parts = suffix(&intent.destination_anchor, target_parent)?;
    let mut source_error = None;
    let source = match root.pinned(source_parent, &intent.source_ancestors) {
        Ok(dir) => Some(Location::new(&intent.source, dir)),
        Err(error) if path_conflict(&error) => {
            source_error =
                Some(error.context(format!("Open archive source parent {source_parent:?}")));
            None
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Open archive source parent {source_parent:?}"))
                .context(Verify::default());
        }
    };
    let identity = &intent.snapshot.album;
    let conflict = |error| Report::with_error(Outcome::Conflict, FileErrorStage::Verify, error);
    let source_album = || match &source {
        Some(source) => source
            .album(&root, identity)
            .with_context(|| format!("Locate original album {:?}", intent.source))
            .context(Verify::default()),
        None => Ok(Located::Unavailable(anyhow!(
            "Could not open source parent {source_parent:?}: {:#}",
            source_error.as_ref().expect("missing source has a cause"),
        ))),
    };
    let original = |reason, stage, error: anyhow::Error, retain_unexpected: bool| {
        let located =
            source_album().with_context(|| format!("After archive operation failed: {error:#}"))?;
        match located {
            Located::Found(_) => Ok(Report::with_error(Outcome::AtSource(reason), stage, error)),
            Located::Unavailable(location_error) if retain_unexpected => {
                Err(error.context(Verify(Some(location_error))))
            }
            Located::Unavailable(location_error) => Ok(Report::with_error(
                Outcome::Conflict,
                stage,
                error.context(format!(
                    "Could not verify the album at the source: {location_error:#}"
                )),
            )),
        }
    };
    let before_move_error = |error: anyhow::Error| {
        if error.is::<activity::MoveBusy>() {
            return Err(error);
        }
        let retain_unexpected = !path_conflict(&error);
        original(
            rejected(&error, CONFLICT),
            FileErrorStage::Move,
            error,
            retain_unexpected,
        )
    };
    if !root.fits(&intent.target, intent.snapshot.longest_branch) {
        return original(
            INVALID,
            FileErrorStage::Move,
            anyhow!("Destination and its contents exceed the filesystem path limit"),
            false,
        );
    }

    let mut locked_album = None;
    let destination = match destination_parent(&root, intent, target_parent, None, None) {
        Err(error) if published_only && error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            return match source_album()? {
                Located::Found(_) => Err(super::UnpublishedMove.into()),
                Located::Unavailable(source_error) => Ok(conflict(error.context(format!(
                    "Could not verify the source album: {source_error:#}"
                )))),
            };
        }
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            let album = match source_album()? {
                Located::Found(album) => album,
                Located::Unavailable(error) => return Ok(conflict(error)),
            };
            let source = source
                .as_ref()
                .expect("located original has a source parent");
            if let Err(error) = source.verify(&root, &album, &intent.snapshot) {
                return original(CHANGED, FileErrorStage::Verify, error, false);
            }
            for (directory, path) in [(&source.directory, source.parent), (&album, source.path)] {
                if let Err(error) = activity::lock_move_directory_at(directory, path)
                    .with_context(|| format!("Lock archive source directory {path:?}"))
                {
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
        .filter(|source| source.directory.id() != target.directory.id())
        .map(|source| (&source.directory, source.parent));
    let target_parent = (&target.directory, target.parent);
    let (first, second) = match other {
        Some(pair) if pair.0.id() < target.directory.id() => (pair, Some(target_parent)),
        _ => (target_parent, other),
    };
    for (directory, path) in std::iter::once(first).chain(second) {
        let already_locked = locked_album.is_some()
            && source
                .as_ref()
                .is_some_and(|source| source.directory.id() == directory.id());
        if !already_locked
            && let Err(error) = activity::lock_move_directory_at(directory, path)
                .with_context(|| format!("Lock archive parent {path:?}"))
        {
            return before_move_error(error);
        }
    }

    let verify_published =
        || published(&root, intent, source.as_ref(), &target).context(Verify::default());
    let target_unavailable = match target.album(&root, identity) {
        Ok(Located::Found(_)) => return verify_published(),
        Ok(Located::Unavailable(error)) => error,
        Err(error) => return before_move_error(error.context("Inspect possible published album")),
    };
    let album = match source_album()? {
        Located::Found(album) => album,
        Located::Unavailable(error) => {
            return Ok(conflict(error.context(format!(
                "Could not verify the album at the destination: {target_unavailable:#}"
            ))));
        }
    };
    let source = source
        .as_ref()
        .expect("located original has a source parent");
    if published_only {
        return Err(super::UnpublishedMove.into());
    }
    if locked_album.is_none()
        && let Err(error) = activity::lock_move_directory_at(&album, source.path)
            .with_context(|| format!("Lock original album {:?}", source.path))
    {
        return before_move_error(error);
    }
    let branch_stamps = match source.verify(&root, &album, &intent.snapshot) {
        Ok(stamps) => stamps,
        Err(error) => return original(CHANGED, FileErrorStage::Verify, error, false),
    };

    let verify_target = || {
        let occupied = destination::exact_component(&target.directory, target.parent, target.name)
            .with_context(|| {
                format!(
                    "Check whether archive destination {:?} is occupied",
                    target.path
                )
            })?;
        ensure!(
            occupied.is_none(),
            Rejected(OCCUPIED, "Archive destination already exists")
        );
        Ok(())
    };
    let target_stamp = match Stamp::read(&target.directory) {
        Ok(stamp) => stamp,
        Err(error) => return before_move_error(error),
    };
    if let Err(error) = verify_target() {
        return before_move_error(error);
    }
    let album = match source_album()? {
        Located::Found(album) => album,
        Located::Unavailable(error) => return Ok(conflict(error)),
    };
    if Stamp::read(&album).context(Verify::default())? != intent.snapshot.stamp {
        return original(
            CHANGED,
            FileErrorStage::Verify,
            anyhow!("Source directory changed after preparation"),
            false,
        );
    }
    for (path, stamp) in branch_stamps {
        let stable = root.directory(&path).and_then(|directory| {
            ensure!(
                Stamp::read(&directory)? == stamp,
                "Source subdirectory changed"
            );
            Ok(())
        });
        if let Err(error) = stable {
            return original(
                CHANGED,
                FileErrorStage::Verify,
                error.context(format!("Recheck source subdirectory {path:?}")),
                false,
            );
        }
    }
    if let Err(error) = root.pinned(target.parent, &target.directory.ancestors) {
        let reason = rejected(&error, CONFLICT);
        return original(
            reason,
            FileErrorStage::Verify,
            error.context(format!(
                "Recheck archive destination parent {:?}",
                target.parent
            )),
            false,
        );
    }
    let current_target_stamp = match Stamp::read(&target.directory) {
        Ok(stamp) => stamp,
        Err(error) => return before_move_error(error),
    };
    if current_target_stamp != target_stamp {
        if let Err(error) = verify_target() {
            return before_move_error(error);
        }
        return original(
            CHANGED,
            FileErrorStage::Verify,
            anyhow!("Destination parent changed during final verification"),
            false,
        );
    }
    match fs::renameat_with(
        &source.directory,
        source.name,
        &target.directory,
        target.name,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => verify_published(),
        Err(errno) => {
            let error =
                anyhow::Error::new(errno).context("Rename album directory without replacement");
            let reason = match errno {
                Errno::EXIST | Errno::NOTEMPTY => OCCUPIED,
                Errno::XDEV | Errno::BUSY => CROSS_DEVICE,
                Errno::NOSYS | Errno::INVAL | Errno::NOTSUP => UNSUPPORTED,
                Errno::ACCESS
                | Errno::PERM
                | Errno::ROFS
                | Errno::NOENT
                | Errno::NOTDIR
                | Errno::LOOP => CONFLICT,
                _ if errno == Errno::OPNOTSUPP => UNSUPPORTED,
                _ => return Err(error),
            };
            original(reason, FileErrorStage::Move, error, false)
        }
    }
}

#[cfg(test)]
mod tests;
