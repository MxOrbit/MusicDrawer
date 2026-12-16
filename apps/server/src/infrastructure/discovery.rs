use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Stat, statat};
use rustix::io::Errno;
use walkdir::WalkDir;

use super::audio::{is_music, open_regular_file};
use super::filesystem::{
    DirectoryId, FileIdentity, PinnedDirectory, activity, open_directory, open_parent,
};
use super::{audio, monitor};
use crate::{
    application::diagnostics::error_message,
    domain::{
        inventory::CachedMedia,
        media::{Media, PreferredLyrics},
    },
};

const MAX_OPEN_DIRECTORIES: usize = 16;

pub fn resolve_directory(root: &Path, directory: &str) -> Result<PathBuf> {
    open_directory(root, directory)?;
    Ok(if directory.is_empty() {
        root.to_owned()
    } else {
        root.join(directory)
    })
}

pub(crate) fn valid_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['\\', '\0'])
}

#[derive(Debug, PartialEq, Eq)]
pub struct WalkError {
    pub path: String,
    pub detail: String,
}

impl WalkError {
    pub(crate) fn new(path: String, error: anyhow::Error) -> Self {
        Self {
            path,
            detail: error_message(&error),
        }
    }
}

/// Walk on a blocking worker. Sorted sibling entries are buffered by WalkDir.
/// The callback receives each result as soon as it is available.
pub fn walk(
    root: &Path,
    directory: &str,
    visit: impl FnMut(Result<String, WalkError>) -> bool,
) -> Result<()> {
    walk_filtered(root, directory, |_| false, visit)
}

/// The filter receives library-root-relative paths. Matching a directory
/// skips its subtree. The visitor can stop the walk by returning false.
pub fn walk_filtered(
    root: &Path,
    directory: &str,
    mut should_ignore: impl FnMut(&str) -> bool,
    visit: impl FnMut(Result<String, WalkError>) -> bool,
) -> Result<()> {
    walk_scoped(root, directory, |path, _| should_ignore(path), visit)
}

pub(crate) fn walk_scoped(
    root: &Path,
    directory: &str,
    mut should_ignore: impl FnMut(&str, bool) -> bool,
    mut visit: impl FnMut(Result<String, WalkError>) -> bool,
) -> Result<()> {
    if should_ignore(directory, true) {
        return Ok(());
    }
    let selected = resolve_directory(root, directory).context("open discovery directory")?;
    let mut walker = WalkDir::new(&selected)
        .follow_links(false)
        .follow_root_links(false)
        .max_open(MAX_OPEN_DIRECTORIES)
        .sort_by_file_name()
        .into_iter();
    let mut parents = Vec::new();

    while let Some(next) = walker.next() {
        let entry = match next {
            Ok(entry) => entry,
            Err(error) => {
                let relative = error
                    .path()
                    .and_then(|path| path.strip_prefix(root).ok())
                    .or_else(|| {
                        error
                            .depth()
                            .checked_sub(1)
                            .and_then(|depth| parents.get(depth).map(PathBuf::as_path))
                    })
                    .unwrap_or(Path::new(directory))
                    .to_string_lossy()
                    .into_owned();
                if should_ignore(&relative, true) && should_ignore(&relative, false) {
                    continue;
                }
                let cause = match error.into_io_error() {
                    Some(error) => anyhow::Error::new(error).context("enumerate directory entry"),
                    None => anyhow::anyhow!("directory traversal encountered a loop"),
                };
                if !visit(Err(WalkError::new(relative, cause))) {
                    break;
                }
                continue;
            }
        };

        let relative = entry.path().strip_prefix(root)?;
        let file_type = entry.file_type();
        if entry.depth() != 0
            && relative
                .to_str()
                .is_some_and(|path| should_ignore(path, file_type.is_dir()))
        {
            if file_type.is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let opened = relative
                .to_str()
                .context("directory name is not valid UTF-8")
                .and_then(|path| open_directory(root, path).context("open discovery directory"));
            if let Err(error) = opened {
                walker.skip_current_dir();
                if !visit(Err(WalkError::new(
                    relative.to_string_lossy().into_owned(),
                    error,
                ))) {
                    break;
                }
                continue;
            }
            parents.truncate(entry.depth());
            parents.push(relative.to_owned());
        } else if file_type.is_file() && is_music(relative) {
            let result = readable_music(root, relative)
                .map_err(|error| WalkError::new(relative.to_string_lossy().into_owned(), error));
            if !visit(result) {
                break;
            }
        }
    }
    Ok(())
}

fn readable_music(root: &Path, relative: &Path) -> Result<String> {
    let path = relative
        .to_str()
        .context("audio filename is not valid UTF-8")?;
    let (parent, name) = open_parent(root, path).context("open audio parent during discovery")?;
    open_regular_file(&parent, name).context("open audio during discovery")?;
    Ok(path.to_owned())
}

pub fn directories(root: &Path, directory: &str) -> Result<Vec<String>> {
    let selected = open_directory(root, directory)?;
    let mut children = Vec::new();
    for entry in Dir::read_from(&selected)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !valid_segment(name) {
            continue;
        }
        match statat(&selected, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
                children.push(join_entry(directory, name));
            }
            Ok(_) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    children.sort_unstable();
    Ok(children)
}

fn join_entry(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileObservation {
    pub identity: String,
    pub version: String,
    pub changed: (i64, i64),
    pub lyrics: Option<PreferredLyrics>,
}

impl CachedMedia {
    pub(crate) fn matches(&self, observed: &FileObservation, path: &str) -> bool {
        self.identity == observed.identity
            && self.version == observed.version
            && self.media.cache.as_ref().is_some_and(|cache| {
                audio::music_extension(Path::new(path)).is_some_and(|extension| {
                    cache.matches(observed.changed, extension, observed.lyrics.as_ref())
                })
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioStamp {
    file: FileIdentity,
    birth: Option<(i64, i64)>,
    changed: (i64, i64),
    links: u64,
}

impl AudioStamp {
    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn new(stat: &Stat, birth: Option<(i64, i64)>) -> Result<Self> {
        Ok(Self {
            file: FileIdentity::of(stat).context("expected a regular music file")?,
            birth,
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            links: stat.st_nlink as u64,
        })
    }

    pub(crate) fn physical_identity(&self) -> String {
        let (device, inode) = self.file.inode_key();
        match self.birth {
            Some((seconds, nanos)) => format!("{device}:{inode}:{seconds}:{nanos}"),
            None => format!("{device}:{inode}:-"),
        }
    }

    pub(crate) fn file_identity(&self) -> &FileIdentity {
        &self.file
    }

    pub(crate) fn changed(&self) -> (i64, i64) {
        self.changed
    }

    pub(crate) fn unique_for_move(&self) -> bool {
        // Without birth evidence an old catalog row may name a recycled inode.
        self.birth.is_some() && self.links == 1
    }

    pub(crate) fn different_inode(&self, other: &Self) -> bool {
        self.file.inode_key() != other.file.inode_key()
    }
}

#[cfg(target_vendor = "apple")]
pub(crate) fn birth(
    _fd: impl AsFd,
    _name: &str,
    _flags: AtFlags,
    stat: &Stat,
) -> Option<(i64, i64)> {
    let stamp = (stat.st_birthtime, stat.st_birthtime_nsec);
    (stamp != (0, 0)).then_some(stamp)
}

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast)] // Stat inode widths vary by platform.
pub(crate) fn birth(fd: impl AsFd, name: &str, flags: AtFlags, stat: &Stat) -> Option<(i64, i64)> {
    let requested = fs::StatxFlags::BTIME | fs::StatxFlags::INO | fs::StatxFlags::CTIME;
    let found = fs::statx(fd, name, flags, requested).ok()?;
    let valid = fs::StatxFlags::from_bits_truncate(found.stx_mask).contains(requested)
        && found.stx_ino == stat.st_ino as u64
        && fs::makedev(found.stx_dev_major, found.stx_dev_minor) as u64 == stat.st_dev as u64
        && found.stx_ctime.tv_sec == stat.st_ctime as i64
        && i64::from(found.stx_ctime.tv_nsec) == stat.st_ctime_nsec as i64;
    valid.then_some((found.stx_btime.tv_sec, i64::from(found.stx_btime.tv_nsec)))
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
pub(crate) fn birth(
    _fd: impl AsFd,
    _name: &str,
    _flags: AtFlags,
    _stat: &Stat,
) -> Option<(i64, i64)> {
    None
}

pub(crate) fn physical_identity(file: &impl AsFd, expected: &FileIdentity) -> Result<String> {
    let stat = fs::fstat(file)?;
    let stamp = AudioStamp::new(&stat, fd_birth(file, &stat))?;
    ensure!(
        stamp.file == *expected && FileIdentity::from_file(file)? == *expected,
        "audio changed while reading physical identity"
    );
    Ok(stamp.physical_identity())
}

fn fd_birth(file: &impl AsFd, stat: &Stat) -> Option<(i64, i64)> {
    #[cfg(target_os = "linux")]
    let flags = AtFlags::EMPTY_PATH;
    #[cfg(not(target_os = "linux"))]
    let flags = AtFlags::empty();
    birth(file, "", flags, stat)
}

pub(crate) fn observe_file(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
) -> Result<FileObservation> {
    let scan = ScanRoot::open(root)?;
    let initial = scan.audio(path)?;
    ensure!(initial.file == *expected, ReadChanged);
    scan.observe(path, &initial)
}

pub(crate) fn read_cached(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    cached: Option<&CachedMedia>,
) -> Result<(Media, FileObservation)> {
    let scan = ScanRoot::open(root)?;
    let initial = scan.audio(path)?;
    ensure!(initial.file == *expected, ReadChanged);
    scan.read_cached(path, &initial, cached)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryStamp {
    ancestry: Vec<DirectoryId>,
    device: u64,
    birth: Option<(i64, i64)>,
}

impl DirectoryStamp {
    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn new(directory: &PinnedDirectory) -> Result<Self> {
        let stat = fs::fstat(directory)?;
        Ok(Self {
            ancestry: directory.ancestors.clone(),
            device: stat.st_dev as u64,
            birth: fd_birth(directory, &stat),
        })
    }

    pub(crate) fn on_device(&self, identity: &str) -> bool {
        identity
            .split_once(':')
            .and_then(|(device, _)| device.parse::<u64>().ok())
            == Some(self.device)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Absence {
    /// Nearest existing directory through which absence was proved.
    pub directory: String,
    pub stamp: DirectoryStamp,
    pub absent_entry: String,
}

#[derive(Debug)]
pub(crate) enum ScanPath {
    Audio(AudioStamp),
    Directory(DirectoryStamp),
    Missing(Absence),
    Excluded,
    Other,
}

pub(crate) enum ScanEvent {
    Audio(String),
    Covered(String, DirectoryStamp),
    Missing(String, Absence),
    Excluded(String),
    Problem(WalkError),
}

pub(crate) struct ScanRoot {
    root: PathBuf,
    pin: PinnedDirectory,
}

#[derive(Debug)]
pub(crate) struct ScanReadBusy;

impl std::fmt::Display for ScanReadBusy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("audio file is in use")
    }
}

impl std::error::Error for ScanReadBusy {}

#[derive(Debug)]
pub(crate) struct ReadChanged;

impl std::fmt::Display for ReadChanged {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("audio or lyrics changed during observation")
    }
}

impl std::error::Error for ReadChanged {}

fn read_path_error(error: anyhow::Error) -> anyhow::Error {
    if super::filesystem::denied_path(&error) {
        error.context(ReadChanged)
    } else {
        error
    }
}

impl ScanRoot {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.to_owned(),
            pin: open_directory(root, "")?,
        })
    }

    fn directory(&self, path: &str) -> Result<PinnedDirectory> {
        let directory = open_directory(&self.root, path)?;
        ensure!(
            directory.ancestors.starts_with(&self.pin.ancestors),
            "music root changed during scan"
        );
        Ok(directory)
    }

    pub(crate) fn recheck(&self) -> Result<()> {
        self.directory("")?;
        Ok(())
    }

    pub(crate) fn probe(&self, path: &str) -> Result<ScanPath> {
        self.lookup(path, false)
    }

    pub(crate) fn exact(&self, path: &str) -> Result<ScanPath> {
        self.lookup(path, true)
    }

    fn lookup(&self, path: &str, exact: bool) -> Result<ScanPath> {
        if path.is_empty() {
            return Ok(ScanPath::Directory(DirectoryStamp::new(
                &self.directory("")?,
            )?));
        }
        ensure!(path.split('/').all(valid_segment), "invalid scan path");
        let mut entry = path;
        loop {
            let (directory, name) = split_entry(entry);
            let parent = match self.directory(directory) {
                Ok(parent) => parent,
                Err(error)
                    if !directory.is_empty()
                        && error.downcast_ref::<Errno>() == Some(&Errno::NOENT) =>
                {
                    entry = directory;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let flags = AtFlags::SYMLINK_NOFOLLOW;
            let stat = match statat(&parent, name, flags) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => {
                    return Ok(ScanPath::Missing(absence(directory, name, &parent)?));
                }
                Err(error) => return Err(error).context("inspect scan entry"),
            };
            if exact && let Some(absent) = self.missing_spelling(entry)? {
                return Ok(ScanPath::Missing(absent));
            }
            ensure!(entry == path, "directory changed during lookup");
            return match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => Ok(ScanPath::Directory(DirectoryStamp::new(
                    &self.directory(path)?,
                )?)),
                FileType::RegularFile if is_music(Path::new(path)) => {
                    let stamp = AudioStamp::new(&stat, birth(&parent, name, flags, &stat))?;
                    Ok(ScanPath::Audio(stamp))
                }
                FileType::RegularFile => Ok(ScanPath::Other),
                _ => Ok(ScanPath::Excluded),
            };
        }
    }

    fn missing_spelling(&self, path: &str) -> Result<Option<Absence>> {
        // On case-insensitive filesystems, stat can resolve a renamed entry
        // under its old spelling. Readdir is authoritative for literal paths.
        for (end, _) in path
            .match_indices('/')
            .chain(std::iter::once((path.len(), "")))
        {
            let (directory, name) = split_entry(&path[..end]);
            let parent = self.directory(directory)?;
            let mut found = false;
            for entry in Dir::read_from(&parent)? {
                if entry?.file_name().to_bytes() == name.as_bytes() {
                    found = true;
                    break;
                }
            }
            if !found {
                return Ok(Some(absence(directory, name, &parent)?));
            }
        }
        Ok(None)
    }

    fn audio(&self, path: &str) -> Result<AudioStamp> {
        match self.probe(path).map_err(read_path_error)? {
            ScanPath::Audio(stamp) => Ok(stamp),
            _ => Err(ReadChanged.into()),
        }
    }

    pub(crate) fn observe(&self, path: &str, initial: &AudioStamp) -> Result<FileObservation> {
        let (version, file, lyrics) = monitor::fingerprint_with_lyrics(&self.root, path)
            .map_err(read_path_error)
            .context("read audio and lyrics version")?;
        ensure!(
            initial.file == file && *initial == self.audio(path)?,
            ReadChanged
        );
        Ok(FileObservation {
            identity: initial.physical_identity(),
            version,
            changed: initial.changed,
            lyrics,
        })
    }

    pub(crate) fn read(
        &self,
        path: &str,
        initial: &AudioStamp,
    ) -> Result<(Media, FileObservation)> {
        self.read_cached(path, initial, None)
    }

    pub(crate) fn read_cached(
        &self,
        path: &str,
        initial: &AudioStamp,
        cached: Option<&CachedMedia>,
    ) -> Result<(Media, FileObservation)> {
        use activity::GuardResult;
        let guard = match activity::try_guard(&self.root, path, Some(&initial.file))
            .context("open audio for a guarded scan read")?
        {
            GuardResult::Ready(guard) => guard,
            GuardResult::Busy => return Err(ScanReadBusy.into()),
            GuardResult::Changed => return Err(ReadChanged.into()),
        };
        let before = self.observe(path, initial)?;
        let cached = cached.filter(|cached| cached.matches(&before, path));
        let read = match cached {
            Some(cached) => Ok(cached.media.clone()),
            None => audio::read_opened(guard.file(), path, before.lyrics.clone())
                .context("read audio tags")
                .and_then(|(media, actual)| {
                    ensure!(actual == initial.file, ReadChanged);
                    Ok(media)
                }),
        };
        ensure!(
            guard.recheck()? && before == self.observe(path, initial)? && guard.recheck()?,
            ReadChanged
        );
        Ok((read?, before))
    }

    /// Read tags for candidate matching when the complete audio and lyrics
    /// observation failed. There is no inventory version for this read.
    pub(crate) fn read_audio_tags(&self, path: &str, initial: &AudioStamp) -> Result<Media> {
        use activity::GuardResult;
        ensure!(self.audio(path)? == *initial, ReadChanged);
        let guard = match activity::try_guard(&self.root, path, Some(&initial.file))? {
            GuardResult::Ready(guard) => guard,
            GuardResult::Busy => return Err(ScanReadBusy.into()),
            GuardResult::Changed => return Err(ReadChanged.into()),
        };
        let read = audio::read_opened(guard.file(), path, None);
        ensure!(
            guard.recheck()? && self.audio(path)? == *initial,
            ReadChanged
        );
        let (media, actual) = read?;
        ensure!(actual == initial.file, ReadChanged);
        Ok(media)
    }

    pub(crate) fn walk(
        &self,
        directory: &str,
        candidates: Option<&[String]>,
        should_ignore: impl Fn(&str) -> bool,
        ignore_directory: impl Fn(&str) -> bool,
        mut visit: impl FnMut(ScanEvent) -> bool,
        running: impl Fn() -> bool,
    ) {
        let mut requested =
            candidates.map_or_else(|| vec![directory.to_owned()], <[String]>::to_vec);
        requested.sort_unstable_by(|a, b| Path::new(a).components().cmp(Path::new(b).components()));
        requested.dedup();
        let mut last_recursive = None::<String>;
        for path in requested {
            if !running() {
                break;
            }
            if !in_scope(directory, &path)
                || last_recursive
                    .as_ref()
                    .is_some_and(|last| in_scope(last, &path))
            {
                continue;
            }
            if should_ignore(&path) && ignore_directory(&path) {
                if !visit(ScanEvent::Excluded(path)) {
                    break;
                }
                continue;
            }
            let selection = if candidates.is_some() {
                self.exact(&path)
            } else {
                self.probe(&path)
            };
            let continue_walk = match selection {
                Ok(ScanPath::Directory(_)) if ignore_directory(&path) => {
                    visit(ScanEvent::Excluded(path))
                }
                Ok(ScanPath::Directory(stamp)) => {
                    let walked = self.walk_directory(
                        path.clone(),
                        stamp,
                        &should_ignore,
                        &ignore_directory,
                        &mut visit,
                        &running,
                    );
                    last_recursive = Some(path);
                    walked
                }
                Ok(ScanPath::Missing(proof)) if candidates.is_some() => {
                    last_recursive = Some(path.clone());
                    visit(ScanEvent::Missing(path, proof))
                }
                Ok(ScanPath::Audio(_)) if candidates.is_some() && !should_ignore(&path) => {
                    visit(ScanEvent::Audio(path))
                }
                Ok(ScanPath::Excluded) if candidates.is_some() => visit(ScanEvent::Excluded(path)),
                Ok(ScanPath::Other) if candidates.is_some() => true,
                Err(error) => visit(ScanEvent::Problem(WalkError::new(
                    path,
                    error.context("inspect scan selection"),
                ))),
                Ok(selection) => {
                    let detail = match selection {
                        ScanPath::Missing(_) => "scan directory is missing",
                        ScanPath::Excluded => "scan directory is a symlink or special entry",
                        _ => "scan selection is not a directory",
                    };
                    visit(ScanEvent::Problem(WalkError::new(
                        path,
                        anyhow::anyhow!(detail),
                    )))
                }
            };
            if !continue_walk {
                break;
            }
        }
    }

    fn walk_directory(
        &self,
        path: String,
        stamp: DirectoryStamp,
        should_ignore: &impl Fn(&str) -> bool,
        ignore_directory: &impl Fn(&str) -> bool,
        visit: &mut impl FnMut(ScanEvent) -> bool,
        running: &impl Fn() -> bool,
    ) -> bool {
        let mut pending = Vec::new();
        if !self.add_directory(path, stamp, &mut pending, visit, running) {
            return false;
        }
        while running() {
            let Some(entry) = pending.pop() else {
                return true;
            };
            let proceed = match entry {
                ScanEntry::Covered(path, stamp) => match self.probe(&path) {
                    Ok(ScanPath::Directory(current)) if current == stamp => {
                        visit(ScanEvent::Covered(path, stamp))
                    }
                    Err(error) => visit(ScanEvent::Problem(WalkError::new(
                        path,
                        error.context("verify directory coverage"),
                    ))),
                    Ok(_) => visit(ScanEvent::Problem(WalkError::new(
                        path,
                        anyhow::anyhow!("directory changed before coverage could be verified"),
                    ))),
                },
                ScanEntry::Child(path) if should_ignore(&path) && ignore_directory(&path) => {
                    visit(ScanEvent::Excluded(path))
                }
                ScanEntry::Child(path) => match self.probe(&path) {
                    Ok(ScanPath::Directory(_)) if ignore_directory(&path) => {
                        visit(ScanEvent::Excluded(path))
                    }
                    Ok(ScanPath::Directory(stamp)) => {
                        self.add_directory(path, stamp, &mut pending, visit, running)
                    }
                    Ok(ScanPath::Audio(_)) if should_ignore(&path) => {
                        visit(ScanEvent::Excluded(path))
                    }
                    Ok(ScanPath::Audio(_)) => visit(ScanEvent::Audio(path)),
                    Ok(ScanPath::Excluded) => visit(ScanEvent::Excluded(path)),
                    Ok(ScanPath::Other | ScanPath::Missing(_)) => true,
                    Err(error) => visit(ScanEvent::Problem(WalkError::new(
                        path,
                        error.context("inspect discovered entry"),
                    ))),
                },
            };
            if !proceed {
                return false;
            }
        }
        false
    }

    fn add_directory(
        &self,
        path: String,
        stamp: DirectoryStamp,
        pending: &mut Vec<ScanEntry>,
        visit: &mut impl FnMut(ScanEvent) -> bool,
        running: &impl Fn() -> bool,
    ) -> bool {
        match self.children(&path, &stamp, running) {
            Ok((children, problem)) => {
                if let Some(error) = problem {
                    if !visit(ScanEvent::Problem(WalkError::new(path, error))) {
                        return false;
                    }
                } else {
                    pending.push(ScanEntry::Covered(path, stamp));
                }
                pending.extend(children.into_iter().rev().map(ScanEntry::Child));
                true
            }
            Err(error) if running() => visit(ScanEvent::Problem(WalkError::new(path, error))),
            Err(_) => false,
        }
    }

    fn children(
        &self,
        path: &str,
        stamp: &DirectoryStamp,
        running: &impl Fn() -> bool,
    ) -> Result<(Vec<String>, Option<anyhow::Error>)> {
        let directory = self
            .directory(path)
            .context("open directory for enumeration")?;
        ensure!(
            DirectoryStamp::new(&directory)? == *stamp,
            "directory changed"
        );
        let mut paths = Vec::new();
        let mut problem = None;
        for entry in Dir::read_from(&directory).context("open directory listing")? {
            ensure!(running(), "scan stopped");
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    problem = Some(anyhow::Error::new(error).context("enumerate directory entry"));
                    break;
                }
            };
            let Ok(name) = entry.file_name().to_str() else {
                problem.get_or_insert_with(|| {
                    anyhow::anyhow!("directory contains a filename that is not valid UTF-8")
                });
                continue;
            };
            if valid_segment(name) {
                paths.push(join_entry(path, name));
            }
        }
        paths.sort_unstable();
        Ok((paths, problem))
    }
}

enum ScanEntry {
    Child(String),
    Covered(String, DirectoryStamp),
}

fn split_entry(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn absence(directory: &str, name: &str, parent: &PinnedDirectory) -> Result<Absence> {
    Ok(Absence {
        directory: directory.to_owned(),
        absent_entry: name.to_owned(),
        stamp: DirectoryStamp::new(parent)?,
    })
}

pub(crate) fn in_scope(directory: &str, path: &str) -> bool {
    directory.is_empty()
        || path == directory
        || path
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::tagging::TagField;
    use crate::infrastructure::audio::tests::write_wav;
    use lofty::{
        config::WriteOptions,
        tag::{Accessor, Tag, TagExt, TagType},
    };
    #[cfg(target_os = "linux")]
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{Seek, SeekFrom, Write};
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn cached_reads_reuse_media_under_the_file_guard() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        write_wav(&root.join(path))?;
        let identity = super::super::filesystem::identity(&root, path)?;
        let (mut media, observed) = read_cached(&root, path, &identity, None)?;
        media.title = Some("cached display title".into());
        let cache = CachedMedia {
            identity: observed.identity.clone(),
            version: observed.version.clone(),
            media,
        };
        let (reused, latest) = read_cached(&root, path, &identity, Some(&cache))?;
        assert_eq!(reused, cache.media);
        assert_eq!(latest, observed);

        let writer = fs::OpenOptions::new().write(true).open(root.join(path))?;
        rustix::fs::flock(&writer, rustix::fs::FlockOperation::LockExclusive)?;
        let locked = read_cached(&root, path, &identity, Some(&cache)).unwrap_err();
        rustix::fs::flock(&writer, rustix::fs::FlockOperation::Unlock)?;
        assert!(locked.is::<ScanReadBusy>(), "{locked:#}");
        Ok(())
    }

    #[test]
    fn inaccessible_audio_is_not_reported_as_busy_or_changed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        let file = root.join(path);
        write_wav(&file)?;
        let identity = super::super::filesystem::identity(&root, path)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000))?;
        if rustix::process::geteuid().is_root() {
            return Ok(());
        }
        let denied = read_cached(&root, path, &identity, None).unwrap_err();
        assert_eq!(denied.downcast_ref::<Errno>(), Some(&Errno::ACCESS));
        assert!(!denied.is::<ScanReadBusy>() && !denied.is::<ReadChanged>());
        Ok(())
    }

    #[test]
    fn audio_ctime_invalidates_cache_with_unchanged_size_and_mtime() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        let filename = root.join(path);
        write_wav(&filename)?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Before".into());
        tag.save_to_path(&filename, WriteOptions::default())?;
        let scan = ScanRoot::open(&root)?;
        let initial = scan.audio(path)?;
        let (media, observed) = scan.read(path, &initial)?;
        assert_eq!(media.title.as_deref(), Some("Before"));
        let cache = CachedMedia {
            identity: observed.identity.clone(),
            version: observed.version.clone(),
            media,
        };

        let mut file = fs::OpenOptions::new().write(true).open(&filename)?;
        let modified = file.metadata()?.modified()?;
        let contents = fs::read(&filename)?;
        let offset = contents
            .windows(6)
            .position(|text| text == b"Before")
            .unwrap();
        file.seek(SeekFrom::Start(offset.try_into()?))?;
        file.write_all(b"After!")?;
        file.set_times(fs::FileTimes::new().set_modified(modified))?;
        let stale = scan.read_cached(path, &initial, Some(&cache)).unwrap_err();
        assert!(stale.is::<ReadChanged>(), "{stale:#}");

        let (actual, after) = read_cached(&root, path, initial.file_identity(), Some(&cache))?;
        assert_eq!(after.identity, observed.identity);
        assert_eq!(after.version, observed.version);
        assert_ne!(after.changed, observed.changed);
        assert_eq!(actual.title.as_deref(), Some("After!"));
        assert_ne!(
            actual.cache.unwrap().changed,
            cache.media.cache.unwrap().changed
        );
        Ok(())
    }

    #[test]
    fn cached_read_observes_external_lyrics_without_marking_them_embedded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        write_wav(&root.join(path))?;
        let identity = super::super::filesystem::identity(&root, path)?;
        let lrc = root.join("song.lrc");
        fs::write(&lrc, "old")?;
        let (mut media, before) = read_cached(&root, path, &identity, None)?;
        assert_eq!(media.lyrics_bytes, Some(3));
        assert!(
            !media
                .cache
                .as_ref()
                .unwrap()
                .present
                .contains(&TagField::Lyrics)
        );
        media.title = Some("cached display title".into());
        let cache = CachedMedia {
            identity: before.identity.clone(),
            version: before.version.clone(),
            media,
        };

        let mut file = fs::OpenOptions::new().write(true).open(&lrc)?;
        let modified = file.metadata()?.modified()?;
        file.write_all(b"new")?;
        file.set_times(fs::FileTimes::new().set_modified(modified))?;
        let (actual, after) = read_cached(&root, path, &identity, Some(&cache))?;
        assert_eq!(after.identity, before.identity);
        assert_ne!(after.version, before.version);
        assert_eq!(actual.lyrics_bytes, Some(3));
        assert!(actual.title.is_none());
        Ok(())
    }

    #[test]
    fn cached_read_checks_the_preferred_lyrics_beyond_the_version() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        write_wav(&root.join(path))?;
        let lower = root.join("song.lrc");
        let upper = root.join("song.LRC");
        fs::write(&lower, "old")?;
        let identity = super::super::filesystem::identity(&root, path)?;
        if upper.exists() {
            // A case-insensitive volume cannot host both spellings. Supply a
            // different recorded choice against the same valid version instead.
            let (mut media, seen) = read_cached(&root, path, &identity, None)?;
            let cache = *media.cache.take().unwrap();
            media.lyrics_bytes = Some(8);
            media.cache = Some(Box::new(crate::domain::media::MediaCache::new(
                cache.albums,
                cache.changed,
                cache.present,
                "wav",
                None,
            )));
            let cached = CachedMedia {
                identity: seen.identity,
                version: seen.version,
                media,
            };
            assert_eq!(
                read_cached(&root, path, &identity, Some(&cached))?
                    .0
                    .lyrics_bytes,
                Some(3)
            );
            return Ok(());
        }

        fs::write(&upper, "new text")?;
        let (media, before) = read_cached(&root, path, &identity, None)?;
        assert_eq!(media.lyrics_bytes, Some(11));
        let cache = CachedMedia {
            identity: before.identity.clone(),
            version: before.version.clone(),
            media,
        };
        let temporary = root.join("swap");
        fs::rename(&lower, &temporary)?;
        fs::rename(&upper, &lower)?;
        fs::rename(temporary, upper)?;
        let (actual, after) = read_cached(&root, path, &identity, Some(&cache))?;
        assert_eq!(after.identity, before.identity);
        assert_eq!(after.version, before.version);
        assert_ne!(after.lyrics, before.lyrics);
        assert_eq!(actual.lyrics_bytes, Some(11));
        Ok(())
    }

    #[test]
    fn discovers_music_in_order_and_can_stop_early() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        fs::create_dir_all(root.join("records/album"))?;
        fs::create_dir(root.join("records/bonus"))?;
        fs::write(root.join("records/z.WAV"), [])?;
        fs::write(root.join("records/album/song.flac"), [])?;
        fs::write(root.join("records/song.lrc"), [])?;
        fs::write(root.join("outside.mp3"), [])?;
        symlink("album", root.join("records/link"))?;
        symlink("../outside.mp3", root.join("records/link.mp3"))?;
        symlink("records", root.join("alias"))?;

        let mut files = Vec::new();
        walk(root, "records", |item| {
            files.push(item);
            true
        })?;
        assert_eq!(
            files,
            [
                Ok("records/album/song.flac".into()),
                Ok("records/z.WAV".into())
            ]
        );
        assert_eq!(
            directories(root, "records")?,
            ["records/album", "records/bonus"]
        );
        files.clear();
        walk(root, "", |item| {
            files.push(item);
            false
        })?;
        assert_eq!(files, [Ok("outside.mp3".into())]);
        assert!(
            walk(root, "alias", |_| panic!(
                "invalid selection yielded an item"
            ))
            .is_err()
        );
        assert!(walk(&root.join("alias"), "", |_| true).is_err());
        Ok(())
    }

    #[test]
    fn validates_each_directory_component() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        fs::create_dir_all(root.join("real/child"))?;
        symlink("real", root.join("link"))?;
        assert_eq!(resolve_directory(root, "")?, root.as_path());
        assert_eq!(
            resolve_directory(root, "real/child")?,
            root.join("real/child")
        );
        for invalid in [
            "../real",
            "real/../real",
            "/real",
            "real/./child",
            "real//child",
            "real/",
            "link/child",
            "missing",
        ] {
            assert!(resolve_directory(root, invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn reports_a_file_removed_during_the_walk_and_continues() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            fs::write(root.join(name), [])?;
        }

        let mut files = Vec::new();
        walk(root, "", |item| {
            if item.as_deref() == Ok("a.mp3") {
                fs::remove_file(root.join("b.mp3")).unwrap();
            }
            files.push(item);
            true
        })?;
        let [Ok(first), Err(error), Ok(last)] = files.as_slice() else {
            panic!("unexpected walk results: {files:?}");
        };
        assert_eq!(
            (first.as_str(), error.path.as_str(), last.as_str()),
            ("a.mp3", "b.mp3", "c.mp3")
        );
        assert!(error.detail.contains(&Errno::NOENT.to_string()));
        Ok(())
    }

    #[test]
    fn skips_children_when_a_directory_is_replaced_by_a_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        let outside = tempfile::tempdir()?;
        fs::create_dir(root.join("b"))?;
        fs::write(root.join("a.mp3"), [])?;
        fs::write(outside.path().join("unrelated.mp3"), [])?;

        let mut files = Vec::new();
        walk(root, "", |item| {
            if item.as_deref() == Ok("a.mp3") {
                fs::remove_dir(root.join("b")).unwrap();
                symlink(outside.path(), root.join("b")).unwrap();
            }
            files.push(item);
            true
        })?;
        let [Ok(first), Err(error)] = files.as_slice() else {
            panic!("unexpected walk results: {files:?}");
        };
        assert_eq!((first.as_str(), error.path.as_str()), ("a.mp3", "b"));
        assert!(error.detail.contains("open discovery directory"));
        Ok(())
    }

    #[test]
    fn scan_reports_only_completed_directories_and_respects_exclusions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir_all(root.join("a/nested"))?;
        fs::create_dir(root.join("b"))?;
        fs::write(root.join("a/visible.wav"), [])?;
        fs::write(root.join("a/nested/private.wav"), [])?;
        fs::write(root.join("b/next.wav"), [])?;
        symlink("b", root.join("alias"))?;
        let scan = ScanRoot::open(&root)?;
        let mut states = Vec::new();
        scan.walk(
            "",
            None,
            |path| in_scope("a/nested", path),
            |path| in_scope("a/nested", path),
            |event| {
                match event {
                    ScanEvent::Audio(path) => states.push(("audio", path)),
                    ScanEvent::Covered(path, _) => states.push(("covered", path)),
                    ScanEvent::Excluded(path) => states.push(("excluded", path)),
                    _ => panic!("unexpected event"),
                }
                true
            },
            || true,
        );
        assert_eq!(
            states
                .iter()
                .map(|(kind, path)| (*kind, path.as_str()))
                .collect::<Vec<_>>(),
            [
                ("excluded", "a/nested"),
                ("audio", "a/visible.wav"),
                ("covered", "a"),
                ("excluded", "alias"),
                ("audio", "b/next.wav"),
                ("covered", "b"),
                ("covered", ""),
            ]
        );
        let mut completed = 0;
        scan.walk(
            "",
            None,
            |_| false,
            |_| false,
            |event| {
                completed += usize::from(matches!(event, ScanEvent::Covered(..)));
                !matches!(event, ScanEvent::Audio(_))
            },
            || true,
        );
        assert_eq!(completed, 0);
        Ok(())
    }

    #[test]
    fn watcher_absence_requires_a_rooted_missing_entry_and_cannot_follow_symlinks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("root");
        fs::create_dir_all(root.join("inbox/alive"))?;
        fs::write(root.join("inbox/alive/found.wav"), [])?;
        symlink("alive", root.join("inbox/alias"))?;
        let scan = ScanRoot::open(&root)?;
        let mut missing = Vec::new();
        let mut found = Vec::new();
        scan.walk(
            "inbox",
            Some(&[
                "inbox/gone".into(),
                "inbox/gone/disc/lost.wav".into(),
                "inbox/now-missing.wav".into(),
                "inbox/alive".into(),
                "inbox/alive/found.wav".into(),
                "outside.wav".into(),
            ]),
            |_| false,
            |_| false,
            |event| {
                match event {
                    ScanEvent::Missing(path, proof) => missing.push((path, proof)),
                    ScanEvent::Audio(path) => found.push(path),
                    ScanEvent::Covered(..) => {}
                    _ => panic!("unexpected event"),
                }
                true
            },
            || true,
        );
        assert_eq!(found, ["inbox/alive/found.wav"]);
        assert_eq!(missing.len(), 2);
        let (path, proof) = &missing[0];
        assert_eq!(path, "inbox/gone");
        assert_eq!(proof.directory, "inbox");
        assert_eq!(proof.absent_entry, "gone");
        assert!(
            matches!(scan.exact("inbox/gone/disc/lost.wav")?, ScanPath::Missing(ref same) if same == proof)
        );
        assert!(scan.exact("inbox/alias/lost.wav").is_err());
        fs::rename(&root, base.join("original"))?;
        fs::create_dir(&root)?;
        assert!(scan.exact("inbox/gone/disc/lost.wav").is_err());
        Ok(())
    }

    #[test]
    fn exact_probe_uses_directory_entry_spelling() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("Album"))?;
        fs::write(root.join("Album/Track.wav"), [])?;
        let scan = ScanRoot::open(&root)?;
        assert!(matches!(scan.exact("Album/Track.wav")?, ScanPath::Audio(_)));
        assert!(matches!(
            scan.exact("album/Track.wav")?,
            ScanPath::Missing(_)
        ));
        assert!(matches!(
            scan.exact("Album/track.wav")?,
            ScanPath::Missing(_)
        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reports_a_filename_that_cannot_be_represented_and_keeps_walking() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        let invalid = OsStr::from_bytes(b"a\xff.mp3");
        fs::write(root.join(invalid), [])?;
        fs::write(root.join("b.mp3"), [])?;
        let mut files = Vec::new();
        walk(root, "", |item| {
            files.push(item);
            true
        })?;
        let [Err(error), Ok(last)] = files.as_slice() else {
            panic!("unexpected walk results: {files:?}");
        };
        assert_eq!(
            (error.path.as_str(), last.as_str()),
            ("a\u{fffd}.mp3", "b.mp3")
        );
        assert!(error.detail.contains("not valid UTF-8"));
        Ok(())
    }
}
