use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::AtFlags;
use rustix::fs::{self, Dir, FileType, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{
    DirectoryId, FileIdentity, PinnedDirectory, archive::suffix, open_directory, relative_path,
    split_path, stat, valid_name,
};
use crate::domain::{
    music_unit::{is_lyric, language_base, stem, stem_key},
    organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, album_root_for},
};
use crate::infrastructure::audio::is_music;

const UNSAFE: &str = "album_archive_unsafe";
const CONFLICT: &str = "album_archive_conflict";
const CROSS_DEVICE: &str = "cross_device";
pub(crate) const CHANGED: &str = "album_tree_changed";
const INVALID: &str = "invalid_filename";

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
struct Rejected(&'static str, &'static str);

impl fmt::Display for Rejected {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.1)
    }
}

impl std::error::Error for Rejected {}

pub(crate) fn inventory_rejection(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Rejected>().map_or(UNSAFE, |e| e.0)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    album: AlbumIdentity,
    stamp: Stamp,
}

#[derive(Debug)]
struct Tree {
    snapshot: Snapshot,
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

fn scan_contents(
    root: &MusicRoot<'_>,
    album_path: &str,
    directory: &PinnedDirectory,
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
        let entry = stat(&branch.directory, name)
            .and_then(|entry| {
                entry
                    .ok_or_else(|| Rejected(CHANGED, "Entry disappeared during enumeration").into())
            })
            .with_context(|| format!("Inspect album entry {relative:?}"))?;
        match FileType::from_raw_mode(entry.st_mode) {
            FileType::Directory
                if (branch.path.is_empty() && disc_directory(name))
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
                    && ((!branch.artwork && is_music(Path::new(name))) || companion(name)) =>
            {
                root.volume
                    .check_entry(&branch.directory, name, &entry)
                    .with_context(|| format!("Check device of album entry {relative:?}"))?;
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
        snapshot: Snapshot { album, stamp },
        audio,
        companions,
        retained,
        branch_stamps,
    })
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
        let tree = scan_contents(&root, album_root, &directory)?;
        ensure!(
            !require_audio || !tree.audio.is_empty(),
            Rejected(UNSAFE, "Album directory contains no audio")
        );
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

#[cfg(test)]
mod tests;
