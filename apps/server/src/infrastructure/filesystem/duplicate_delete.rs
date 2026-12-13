use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::domain::duplicates::DuplicatePreview;
use crate::infrastructure::audio::is_music;

use super::activity::{FileReader, MoveBusy, guard_for_removal};
use super::directory::{PinnedDirectory, split_path, stat};
use super::{DirectoryId, FileIdentity, denied_path, open_parent, relative_path, reopen};

const SLOT: &str = "file";
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);

#[derive(Debug)]
pub(crate) struct LockedOperands(pub BTreeSet<PathBuf>);

impl std::fmt::Display for LockedOperands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "duplicate removal blocked by {:?}", self.0)
    }
}

struct RemovalGuards {
    current: FileReader,
    _keepers: Vec<FileReader>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    audio: Entry,
    lyrics: Lyrics,
}

impl Evidence {
    pub fn path(&self) -> &str {
        &self.audio.path
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lyrics {
    Absent,
    Paired(Entry),
    Unsafe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    path: String,
    ancestors: Vec<DirectoryId>,
    stamp: Stamp,
    digest: String,
}

impl Entry {
    fn parts(&self) -> Result<(&str, &str)> {
        split_path(&self.path).context("invalid duplicate deletion path")
    }

    fn current(&self, root: &Path, verify_content: bool) -> Result<bool> {
        let (parent, name) = self.parts()?;
        let Some(dir) = reopen(root, parent, &self.ancestors)? else {
            return Ok(false);
        };
        if Stamp::at(&dir, name)?.as_ref() != Some(&self.stamp) {
            return Ok(false);
        }
        Ok(!verify_content || self.stamp.hash_at(&dir, name)?.as_deref() == Some(&self.digest))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    file: FileIdentity,
    changed: (i64, i64),
    born: Option<(i64, i64)>,
}

#[allow(clippy::unnecessary_cast)] // Stat seconds and nanoseconds differ across targets.
fn changed(stat: &Stat) -> (i64, i64) {
    (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
}

fn birth(fd: impl AsFd, name: &OsStr, stat: &Stat) -> Option<(i64, i64)> {
    #[cfg(target_vendor = "apple")]
    {
        let _ = (fd, name);
        Some((stat.st_birthtime, stat.st_birthtime_nsec))
    }
    #[cfg(target_os = "linux")]
    {
        let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::EMPTY_PATH;
        let info = fs::statx(fd, name, flags, fs::StatxFlags::BTIME | fs::StatxFlags::INO).ok()?;
        (info.stx_mask & (fs::StatxFlags::BTIME | fs::StatxFlags::INO).bits()
            == (fs::StatxFlags::BTIME | fs::StatxFlags::INO).bits()
            && info.stx_ino == stat.st_ino)
            .then(|| (info.stx_btime.tv_sec, i64::from(info.stx_btime.tv_nsec)))
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (fd, name, stat);
        None
    }
}

impl Stamp {
    fn at(dir: &PinnedDirectory, name: &str) -> Result<Option<Self>> {
        Ok(stat(dir, name)?.and_then(|entry| {
            Some(Self {
                file: FileIdentity::of(&entry)?,
                changed: changed(&entry),
                born: birth(dir, name.as_ref(), &entry),
            })
        }))
    }

    fn from_file(file: &File) -> Result<Option<Self>> {
        let entry = fs::fstat(file)?;
        Ok(FileIdentity::of(&entry).map(|identity| Self {
            file: identity,
            changed: changed(&entry),
            born: birth(file, OsStr::new(""), &entry),
        }))
    }

    fn pin(&self, dir: &PinnedDirectory, name: &str) -> Result<Option<File>> {
        if Self::at(dir, name)?.as_ref() != Some(self) {
            return Ok(None);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = match fs::openat(dir, name, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok((Self::from_file(&file)?.as_ref() == Some(self)).then_some(file))
    }

    fn hash_at(&self, dir: &PinnedDirectory, name: &str) -> Result<Option<String>> {
        let Some(mut file) = self.pin(dir, name)? else {
            return Ok(None);
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(&mut file)?;
        Ok((Self::from_file(&file)?.as_ref() == Some(self)
            && Self::at(dir, name)?.as_ref() == Some(self))
        .then(|| hasher.finalize().to_hex().to_string()))
    }

    fn after_rename(&self, other: &Self) -> bool {
        self.file == other.file && self.born == other.born
    }
}

fn is_lyric(name: &Path) -> bool {
    name.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("lrc"))
}

fn possible_audio(path: &Path) -> bool {
    is_music(path)
        || path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "aac"
                        | "ac3"
                        | "aif"
                        | "aifc"
                        | "aiff"
                        | "alac"
                        | "amr"
                        | "ape"
                        | "au"
                        | "caf"
                        | "dff"
                        | "dsf"
                        | "m4b"
                        | "mka"
                        | "mp2"
                        | "mp4"
                        | "mpc"
                        | "ra"
                        | "snd"
                        | "spx"
                        | "tta"
                        | "weba"
                        | "webm"
                        | "wma"
                        | "wv"
                )
            })
}

fn folded_stem(name: &Path) -> Option<String> {
    Some(
        name.file_stem()?
            .to_str()?
            .nfc()
            .flat_map(char::to_lowercase)
            .collect(),
    )
}

fn entry_names(dir: &PinnedDirectory) -> Result<impl Iterator<Item = Result<std::ffi::OsString>>> {
    Ok(Dir::read_from(dir)?
        .map(|entry| Ok(OsStr::from_bytes(entry?.file_name().to_bytes()).to_owned())))
}

fn inspect_lyrics(dir: &PinnedDirectory, path: &str, hash_content: bool) -> Result<Lyrics> {
    let (parent, audio) = split_path(path).context("invalid duplicate audio path")?;
    let stem = Path::new(audio)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or(audio);
    let mut exists = false;
    // Avoid enumerating the directory for each track without an LRC.
    for extension in super::LRC_EXTENSIONS {
        match stat(dir, &format!("{stem}.{extension}")) {
            Ok(Some(_)) => {
                exists = true;
                break;
            }
            Ok(None) => {}
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NAMETOOLONG) => {}
            Err(error) => return Err(error),
        }
    }
    if !exists {
        return Ok(Lyrics::Absent);
    }

    let folded = folded_stem(Path::new(audio));
    let mut paired = None;
    for name in entry_names(dir)? {
        let name = name?;
        let candidate = Path::new(&name);
        if !is_lyric(candidate) || folded_stem(candidate) != folded {
            continue;
        }
        let Some(name) = name.to_str() else {
            return Ok(Lyrics::Unsafe);
        };
        if paired.is_some() {
            return Ok(Lyrics::Unsafe);
        }
        let Some(stamp) = Stamp::at(dir, name)? else {
            return Ok(Lyrics::Unsafe);
        };
        let digest = if hash_content {
            let Some(digest) = stamp.hash_at(dir, name)? else {
                return Ok(Lyrics::Unsafe);
            };
            digest
        } else {
            String::new()
        };
        paired = Some(Entry {
            path: relative_path(parent, name),
            ancestors: dir.ancestors.clone(),
            stamp,
            digest,
        });
    }
    Ok(paired.map_or(Lyrics::Unsafe, Lyrics::Paired))
}

/// Capture deletion evidence independently of duplicate matching.
pub fn capture(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    bytes: &str,
) -> Result<Option<Evidence>> {
    if split_path(path).is_none() || !is_music(Path::new(path)) {
        return Ok(None);
    }
    let digest = blake3::Hash::from_hex(bytes).context("invalid scan digest")?;
    let (dir, name) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(stamp) = Stamp::at(&dir, name)?.filter(|stamp| &stamp.file == expected) else {
        return Ok(None);
    };
    let lyrics = inspect_lyrics(&dir, path, true)?;
    if Stamp::at(&dir, name)?.as_ref() != Some(&stamp) {
        return Ok(None);
    }
    let (parent, _) = split_path(path).expect("validated relative path");
    if reopen(root, parent, &dir.ancestors)?.is_none() {
        return Ok(None);
    }
    Ok(Some(Evidence {
        audio: Entry {
            path: path.to_owned(),
            ancestors: dir.ancestors,
            stamp,
            digest: digest.to_hex().to_string(),
        },
        lyrics,
    }))
}

fn surviving_owner(dir: &PinnedDirectory, name: &str, selected: &BTreeSet<&str>) -> Result<bool> {
    let stem = folded_stem(Path::new(name));
    for sibling in entry_names(dir)? {
        let sibling = sibling?;
        let candidate = Path::new(&sibling);
        if !possible_audio(candidate) || folded_stem(candidate) != stem {
            continue;
        }
        if sibling.to_str().is_some_and(|name| selected.contains(name)) {
            continue;
        }
        // A same-stem audio alias can consume the LRC without being a scan candidate.
        match fs::statat(dir, &sibling, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(entry)
                if matches!(
                    FileType::from_raw_mode(entry.st_mode),
                    FileType::RegularFile | FileType::Symlink
                ) =>
            {
                return Ok(true);
            }
            Err(Errno::NOENT) | Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

struct Selection {
    audio: Vec<Entry>,
    lyrics: Vec<Entry>,
    keepers: Vec<Entry>,
}

impl Selection {
    fn preview(&self) -> Result<DuplicatePreview> {
        let evidence = serde_json::to_vec(&(&self.audio, &self.lyrics, &self.keepers))?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"musicdrawer duplicate removal v1\0");
        hash.update(&evidence);
        let paths = |entries: &[Entry]| entries.iter().map(|entry| entry.path.clone()).collect();
        Ok(DuplicatePreview {
            audio: paths(&self.audio),
            lyrics: paths(&self.lyrics),
            affected_links: Vec::new(),
            token: hash.finalize().to_hex().to_string(),
        })
    }
}

fn selection(
    root: &Path,
    selected: &[Evidence],
    keepers: &[Evidence],
) -> Result<Option<Selection>> {
    if selected.is_empty() || keepers.is_empty() {
        return Ok(None);
    }
    let mut paths = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for evidence in selected.iter().chain(keepers) {
        let file = &evidence.audio.stamp.file;
        if !paths.insert(evidence.path())
            || !identities.insert((file.device, file.inode))
            || !evidence
                .audio
                .current(root, false)
                .with_context(|| format!("verify deletion preview audio {:?}", evidence.path()))?
        {
            return Ok(None);
        }
    }

    let mut lyrics = BTreeMap::new();
    let selected_names = selected.iter().try_fold(
        BTreeMap::<DirectoryId, BTreeSet<&str>>::new(),
        |mut names, evidence| -> Result<_> {
            let (_, name) = evidence.audio.parts()?;
            if let Some(parent) = evidence.audio.ancestors.last() {
                names.entry(*parent).or_default().insert(name);
            }
            Ok(names)
        },
    )?;
    for evidence in selected {
        let (parent, name) = evidence.audio.parts()?;
        let Some(dir) = reopen(root, parent, &evidence.audio.ancestors)
            .with_context(|| format!("open deletion preview directory {parent:?}"))?
        else {
            return Ok(None);
        };
        let lyrics_context =
            || format!("inspect deletion preview lyrics for {:?}", evidence.path());
        let current_lyrics =
            inspect_lyrics(&dir, evidence.path(), false).with_context(lyrics_context)?;
        if matches!(
            (&evidence.lyrics, &current_lyrics),
            (Lyrics::Absent, Lyrics::Absent)
        ) || surviving_owner(&dir, name, &selected_names[&dir.id()])
            .with_context(lyrics_context)?
        {
            continue;
        }
        match (&evidence.lyrics, current_lyrics) {
            (Lyrics::Paired(saved), Lyrics::Paired(current))
                if saved.path == current.path && saved.stamp == current.stamp =>
            {
                if lyrics.get(&saved.path).is_some_and(|entry| entry != saved) {
                    return Ok(None);
                }
                lyrics.insert(saved.path.clone(), saved.clone());
            }
            _ => return Ok(None),
        }
    }
    for lyric in lyrics.values() {
        let file = &lyric.stamp.file;
        if !identities.insert((file.device, file.inode)) {
            return Ok(None);
        }
    }

    let sorted = |evidence: &[Evidence]| {
        let mut files = evidence
            .iter()
            .map(|item| item.audio.clone())
            .collect::<Vec<_>>();
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        files
    };
    Ok(Some(Selection {
        audio: sorted(selected),
        lyrics: lyrics.into_values().collect(),
        keepers: sorted(keepers),
    }))
}

pub fn preview(
    root: &Path,
    selected: &[Evidence],
    keepers: &[Evidence],
) -> Result<Option<DuplicatePreview>> {
    selection(root, selected, keepers)?
        .map(|selection| selection.preview())
        .transpose()
}

/// Persist the returned intent before calling `advance`.
pub fn prepare(
    root: &Path,
    selected: &[Evidence],
    keepers: &[Evidence],
    token: &str,
) -> Result<Option<Intent>> {
    let Some(selection) = selection(root, selected, keepers)? else {
        return Ok(None);
    };
    if selection.preview()?.token != token {
        return Ok(None);
    }
    let audio_count = selection.audio.len();
    Ok(Some(Intent {
        version: 1,
        entries: selection
            .audio
            .into_iter()
            .chain(selection.lyrics)
            .collect(),
        keepers: selection.keepers,
        audio_count,
        cursor: 0,
        deleted_audio: Vec::new(),
        stage: new_stage(),
        phase: Phase::Planned,
        stop_reason: None,
    }))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    version: u8,
    entries: Vec<Entry>,
    keepers: Vec<Entry>,
    audio_count: usize,
    cursor: usize,
    deleted_audio: Vec<String>,
    stage: String,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum Phase {
    Planned,
    Reserved {
        workspace: WorkspaceId,
    },
    Staged {
        workspace: WorkspaceId,
        stamp: Stamp,
    },
    Removed {
        workspace: WorkspaceId,
        stop: bool,
    },
    Stopped {
        workspace: WorkspaceId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorkspaceId {
    directory: DirectoryId,
    born: Option<(i64, i64)>,
}

impl WorkspaceId {
    fn of(dir: &PinnedDirectory) -> Result<Self> {
        Ok(Self {
            directory: dir.id(),
            born: birth(dir, OsStr::new(""), &fs::fstat(dir)?),
        })
    }
}

impl Intent {
    /// Only the first, demonstrably unpublished step may return to Open.
    /// A lost rename checkpoint can leave a file in the reserved workspace.
    pub(crate) fn unpublished(&self, root: &Path) -> Result<bool> {
        if self.cursor != 0 {
            return Ok(false);
        }
        match self.phase {
            Phase::Planned => Ok(true),
            Phase::Reserved { workspace: id } => {
                let entry = &self.entries[0];
                let (parent, name) = entry.parts()?;
                let Some(dir) = reopen(root, parent, &entry.ancestors)? else {
                    return Ok(false);
                };
                if Stamp::at(&dir, name)?.as_ref() != Some(&entry.stamp) {
                    return Ok(false);
                }
                let Some(stage) = workspace(&dir, &self.stage, Some(id))? else {
                    return Ok(false);
                };
                Ok(stat(&stage, SLOT)?.is_none())
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn discard_reservation(&self, root: &Path) -> Result<()> {
        if let Phase::Reserved { workspace } = self.phase {
            let entry = &self.entries[0];
            let (parent, _) = entry.parts()?;
            if let Some(dir) = reopen(root, parent, &entry.ancestors)? {
                tidy(&dir, &self.stage, workspace)?;
            }
        }
        Ok(())
    }

    fn guard_removal(
        &self,
        root: &Path,
        entry: &Entry,
        current: File,
    ) -> Result<Option<RemovalGuards>> {
        // Probe the entire set even after finding a busy file. A lock on a
        // retained copy can outlive a lock on the selected file, or vice versa.
        let mut locked = BTreeSet::new();
        let mut acquire = |file, path: &str| match guard_for_removal(file) {
            Ok(guard) => Ok(Some(guard)),
            Err(error) if error.is::<MoveBusy>() => {
                locked.insert(PathBuf::from(path));
                Ok(None)
            }
            Err(error) => Err(error),
        };
        let current = acquire(current, &entry.path)?;
        let mut guards = Vec::with_capacity(self.keepers.len());
        for keeper in &self.keepers {
            let (parent, name) = keeper.parts()?;
            let Some(dir) = reopen(root, parent, &keeper.ancestors)? else {
                return Ok(None);
            };
            let Some(file) = keeper.stamp.pin(&dir, name)? else {
                return Ok(None);
            };
            if let Some(guard) = acquire(file, &keeper.path)? {
                guards.push(guard);
            }
        }
        if !locked.is_empty() {
            return Err(anyhow::Error::new(MoveBusy).context(LockedOperands(locked)));
        }
        Ok(current.map(|current| RemovalGuards {
            current,
            _keepers: guards,
        }))
    }

    pub fn deleted_audio(&self) -> &[String] {
        &self.deleted_audio
    }

    pub fn current_path(&self) -> Option<&str> {
        self.entries
            .get(self.cursor)
            .map(|entry| entry.path.as_str())
    }

    pub fn staging_path(&self) -> Option<String> {
        if matches!(self.phase, Phase::Planned) {
            return None;
        }
        let (parent, _) = split_path(&self.entries.get(self.cursor)?.path)?;
        Some(relative_path(parent, &self.stage))
    }

    fn checkpoint(&self, phase: Phase) -> Step {
        let mut next = self.clone();
        next.phase = phase;
        Step::Checkpoint(Box::new(next))
    }

    fn stopped(&self, workspace: WorkspaceId, reason: String) -> Step {
        let mut next = self.clone();
        next.phase = Phase::Stopped { workspace };
        next.stop_reason = Some(reason);
        Step::Checkpoint(Box::new(next))
    }

    fn removed(&self, workspace: WorkspaceId, stop_reason: Option<String>) -> Step {
        let mut next = self.clone();
        next.phase = Phase::Removed {
            workspace,
            stop: stop_reason.is_some(),
        };
        next.stop_reason = stop_reason;
        if self.cursor < self.audio_count {
            next.deleted_audio
                .push(self.entries[self.cursor].path.clone());
        }
        Step::Checkpoint(Box::new(next))
    }

    fn changed_remaining(
        &self,
        root: &Path,
        skip_current: bool,
        hash: bool,
    ) -> Result<Option<&str>> {
        for entry in self.keepers.iter().chain(
            self.entries
                .iter()
                .skip(self.cursor + usize::from(skip_current)),
        ) {
            if !entry.current(root, hash).with_context(|| {
                format!("verify duplicate deletion evidence for {:?}", entry.path)
            })? {
                return Ok(Some(&entry.path));
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
pub enum Step {
    Checkpoint(Box<Intent>),
    Done,
    Conflict(Option<String>),
    Pending(String),
}

fn new_stage() -> String {
    format!(".musicdrawer-delete-{}", Uuid::new_v4())
}

fn write_denied(error: Errno) -> bool {
    matches!(error, Errno::ACCESS | Errno::PERM | Errno::ROFS)
}

fn private(dir: &PinnedDirectory) -> Result<bool> {
    let entry = fs::fstat(dir)?;
    Ok(entry.st_uid == rustix::process::geteuid().as_raw() && entry.st_mode & 0o777 == 0o700)
}

fn workspace(
    dir: &PinnedDirectory,
    name: &str,
    expected: Option<WorkspaceId>,
) -> Result<Option<PinnedDirectory>> {
    let mut stage = dir.duplicate()?;
    match stage.descend(name.as_ref()) {
        Ok(())
            if private(&stage)?
                && (expected.is_none() || Some(WorkspaceId::of(&stage)?) == expected) =>
        {
            Ok(Some(stage))
        }
        Ok(()) => Ok(None),
        Err(error) if denied_path(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn tidy(dir: &PinnedDirectory, name: &str, id: WorkspaceId) -> Result<bool> {
    if stat(dir, name)?.is_none() {
        return Ok(true);
    }
    if workspace(dir, name, Some(id))?.is_none() {
        return Ok(false);
    }
    match fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => {
            fs::fsync(dir)?;
            Ok(true)
        }
        Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn rollback(
    root: &Path,
    intent: &Intent,
    entry: &Entry,
    dir: &PinnedDirectory,
    stage: &PinnedDirectory,
    reason: String,
) -> Result<Step> {
    let (parent, name) = entry.parts()?;
    let id = WorkspaceId::of(stage)?;
    if reopen(root, parent, &entry.ancestors)?.is_none()
        || workspace(dir, &intent.stage, Some(id))?.is_none()
    {
        return Ok(Step::Pending(format!(
            "cannot restore staged file because its directory or workspace changed: {reason}"
        )));
    }
    // Even if a foreign object was raced into the source, restore it without
    // replacing the current source name. A blocked restoration stays staged.
    match fs::renameat_with(stage, SLOT, dir, name, RenameFlags::NOREPLACE) {
        Ok(()) => {
            fs::fsync(stage).context("sync the workspace after restoring the staged file")?;
            fs::fsync(dir).context("sync the original parent after restoring the staged file")?;
            Ok(intent.stopped(id, reason))
        }
        Err(error @ (Errno::EXIST | Errno::NOENT | Errno::NOSYS | Errno::NOTSUP)) => Ok(
            Step::Pending(format!("restore staged file failed: {error}: {reason}")),
        ),
        Err(error) => Err(error).context("restore staged file"),
    }
}

/// Execute one recoverable transition. Set `verify_content` on the first call
/// of each execution or recovery run, and store every returned checkpoint.
pub fn advance(root: &Path, intent: &Intent, verify_content: bool) -> Result<Step> {
    advance_with(root, intent, verify_content, |dir, name, stage| {
        fs::renameat_with(dir, name, stage, SLOT, RenameFlags::NOREPLACE)
    })
}

fn advance_with(
    root: &Path,
    intent: &Intent,
    verify_content: bool,
    stage_file: impl FnOnce(&PinnedDirectory, &str, &PinnedDirectory) -> rustix::io::Result<()>,
) -> Result<Step> {
    ensure!(intent.version == 1, "unsupported duplicate deletion intent");
    ensure!(
        !intent.keepers.is_empty(),
        "duplicate deletion needs a keeper"
    );
    let Some(entry) = intent.entries.get(intent.cursor) else {
        return Ok(Step::Conflict(Some(
            "deletion checkpoint has no current entry".into(),
        )));
    };
    let (parent, name) = entry.parts()?;
    ensure!(
        intent
            .stage
            .strip_prefix(".musicdrawer-delete-")
            .is_some_and(|token| { Uuid::parse_str(token).is_ok() && token.len() == 36 })
            && if intent.cursor < intent.audio_count {
                is_music(Path::new(name))
            } else {
                is_lyric(Path::new(name))
            },
        "invalid duplicate deletion stage or entry"
    );
    let changed_parent = || {
        let reason = "cannot verify the original parent directory".into();
        match intent.phase {
            Phase::Planned | Phase::Removed { .. } | Phase::Stopped { .. } => {
                Step::Conflict(Some(reason))
            }
            _ => Step::Pending(reason),
        }
    };
    let Some(dir) = reopen(root, parent, &entry.ancestors)? else {
        return Ok(changed_parent());
    };
    super::activity::lock_move_directory(&dir)
        .with_context(|| LockedOperands(BTreeSet::from([parent.into()])))
        .context("lock deletion parent")?;
    if reopen(root, parent, &entry.ancestors)?.is_none() {
        return Ok(changed_parent());
    }

    let stage_name = &intent.stage;
    let cleanup_pending =
        || Step::Pending("cannot verify safe cleanup of the deletion workspace".into());
    if let Phase::Stopped { workspace } = intent.phase {
        return match tidy(&dir, stage_name, workspace) {
            Ok(true) => Ok(Step::Conflict(intent.stop_reason.clone())),
            Ok(false) => Ok(cleanup_pending()),
            // A read-only filesystem can leave the empty reservation behind.
            Err(error)
                if error
                    .downcast_ref::<Errno>()
                    .copied()
                    .is_some_and(write_denied) =>
            {
                let cleanup = format!("clean up deletion workspace: {error}");
                Ok(Step::Conflict(Some(
                    intent
                        .stop_reason
                        .as_ref()
                        .map_or_else(|| cleanup.clone(), |reason| format!("{reason}; {cleanup}")),
                )))
            }
            Err(error) => Err(error).context("clean up deletion workspace"),
        };
    }
    if let Phase::Removed { workspace, stop } = intent.phase {
        if !tidy(&dir, stage_name, workspace).context("clean up deletion workspace")? {
            return Ok(cleanup_pending());
        }
        // A recovery starting at cleanup still verifies every remaining file
        // before a new round of removals.
        if stop {
            return Ok(Step::Conflict(intent.stop_reason.clone()));
        }
        if intent.cursor + 1 == intent.entries.len() {
            return Ok(Step::Done);
        }
        if let Some(path) = intent.changed_remaining(root, true, verify_content)? {
            return Ok(Step::Conflict(Some(format!(
                "scan evidence changed for {path:?}"
            ))));
        }
        let mut next = intent.clone();
        next.cursor += 1;
        next.stage = new_stage();
        next.phase = Phase::Planned;
        return Ok(Step::Checkpoint(Box::new(next)));
    }

    let visible = stat(&dir, name)?;
    let invalid = |skip_current, hash| -> Result<Option<String>> {
        if intent.cursor >= intent.audio_count
            && surviving_owner(&dir, name, &BTreeSet::new())
                .context("check for surviving lyrics owners")?
        {
            return Ok(Some(
                "paired lyrics are now shared by a surviving audio file".into(),
            ));
        }
        Ok(intent
            .changed_remaining(root, skip_current, hash)?
            .map(|path| format!("scan evidence changed for {path:?}")))
    };
    if let Phase::Planned = intent.phase {
        if let Some(reason) = invalid(false, verify_content)? {
            return Ok(Step::Conflict(Some(reason)));
        }
        match fs::mkdirat(&dir, stage_name, PRIVATE) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                // No identity was durably recorded for this directory. It is
                // unsafe to claim it after an interruption.
                let mut next = intent.clone();
                next.stage = new_stage();
                return Ok(Step::Checkpoint(Box::new(next)));
            }
            Err(error) if write_denied(error) => {
                return Ok(Step::Conflict(Some(format!(
                    "create deletion workspace: {error}"
                ))));
            }
            Err(error) => return Err(error).context("create deletion workspace"),
        }
        let Some(stage) = workspace(&dir, stage_name, None)? else {
            return Ok(Step::Conflict(Some(
                "cannot verify the newly created deletion workspace".into(),
            )));
        };
        fs::fsync(&stage).context("sync the new deletion workspace")?;
        fs::fsync(&dir).context("sync the deletion parent")?;
        return Ok(intent.checkpoint(Phase::Reserved {
            workspace: WorkspaceId::of(&stage)?,
        }));
    }

    let id = match intent.phase {
        Phase::Reserved { workspace } | Phase::Staged { workspace, .. } => workspace,
        _ => unreachable!("handled planned and removed phases"),
    };
    let Some(stage) = workspace(&dir, stage_name, Some(id))? else {
        return Ok(Step::Pending(
            "cannot verify the saved deletion workspace".into(),
        ));
    };
    let slot = stat(&stage, SLOT)?;
    if let Phase::Staged { ref stamp, .. } = intent.phase {
        if slot.is_none() {
            if visible.is_none() {
                fs::fsync(&stage).context("sync the deletion workspace after unlink")?;
                return Ok(intent.removed(id, invalid(true, verify_content)?));
            }
            // A rollback can restore the original and stop before returning.
            return Ok(
                if Stamp::at(&dir, name)?.is_some_and(|visible| stamp.after_rename(&visible)) {
                    intent.stopped(
                        id,
                        format!(
                            "recovery found the staged entry at its original path {:?} and the staging slot empty",
                            entry.path
                        ),
                    )
                } else {
                    Step::Pending("the staged slot is empty and the original path is occupied by an unverified entry".into())
                },
            );
        }
        if visible.is_some() {
            return Ok(Step::Pending(
                "the original path is occupied while the selected file is staged".into(),
            ));
        }
        if Stamp::at(&stage, SLOT)?.as_ref() != Some(stamp) {
            return Ok(Step::Pending(
                "the staged entry no longer matches its saved identity".into(),
            ));
        }
        let verified =
            !verify_content || stamp.hash_at(&stage, SLOT)?.as_deref() == Some(&entry.digest);
        if !verified {
            return rollback(
                root,
                intent,
                entry,
                &dir,
                &stage,
                "staged file contents changed".into(),
            );
        }
        if let Some(reason) = invalid(true, verify_content)? {
            return rollback(root, intent, entry, &dir, &stage, reason);
        }
        // Check the private slot and current public location immediately
        // before unlink. The only unlinks of files are inside this workspace.
        if reopen(root, parent, &entry.ancestors)?.is_none()
            || workspace(&dir, stage_name, Some(id))?.is_none()
            || stat(&dir, name)?.is_some()
        {
            return Ok(Step::Pending(
                "the deletion workspace or original path changed before unlink".into(),
            ));
        }
        if let Some(reason) = invalid(true, false)? {
            return rollback(root, intent, entry, &dir, &stage, reason);
        }
        let Some(pinned) = stamp.pin(&stage, SLOT)? else {
            return Ok(Step::Pending(
                "cannot verify the staged file immediately before unlink".into(),
            ));
        };
        let Some(_guards) = intent.guard_removal(root, entry, pinned)? else {
            return rollback(
                root,
                intent,
                entry,
                &dir,
                &stage,
                "retained audio changed during deletion".into(),
            );
        };
        if Stamp::at(&stage, SLOT)?.as_ref() != Some(stamp) {
            return Ok(Step::Pending(
                "staged file changed while acquiring deletion lock".into(),
            ));
        }
        fs::unlinkat(&stage, SLOT, AtFlags::empty()).context("unlink staged duplicate entry")?;
        fs::fsync(&stage).context("sync the deletion workspace after unlink")?;
        return Ok(intent.removed(id, None));
    }

    let pinned = if slot.is_none() {
        if let Some(reason) = invalid(false, verify_content)? {
            return Ok(intent.stopped(id, reason));
        }
        let Some(file) = entry.stamp.pin(&dir, name)? else {
            return Ok(intent.stopped(id, "cannot verify the selected entry before staging".into()));
        };
        let Some(guards) = intent.guard_removal(root, entry, file)? else {
            return Ok(intent.stopped(id, "retained audio changed before staging".into()));
        };
        if reopen(root, parent, &entry.ancestors)?.is_none()
            || workspace(&dir, stage_name, Some(id))?.is_none()
            || Stamp::at(&dir, name)?.as_ref() != Some(&entry.stamp)
        {
            return Ok(Step::Pending(
                "the original parent or deletion workspace changed before staging".into(),
            ));
        }
        match stage_file(&dir, name, &stage) {
            Ok(()) => {}
            Err(error @ Errno::EXIST) => {
                return Ok(Step::Pending(format!(
                    "move selected entry into deletion workspace: {error}"
                )));
            }
            Err(error @ (Errno::NOENT | Errno::NOSYS | Errno::NOTSUP)) => {
                return Ok(intent.stopped(
                    id,
                    format!("move selected entry into deletion workspace: {error}"),
                ));
            }
            Err(error) if write_denied(error) => {
                return Ok(intent.stopped(
                    id,
                    format!("move selected entry into deletion workspace: {error}"),
                ));
            }
            Err(error) => return Err(error).context("move selected entry into deletion workspace"),
        }
        Some(guards.current)
    } else {
        let known =
            Stamp::at(&stage, SLOT)?.is_some_and(|staged| entry.stamp.after_rename(&staged));
        if !known {
            // This slot may contain a foreign replacement staged just before
            // a crash. Preserve both names when its origin is unprovable.
            return Ok(Step::Pending(
                "cannot establish ownership of the staged entry".into(),
            ));
        }
        if let Some(reason) = invalid(true, verify_content)? {
            return rollback(root, intent, entry, &dir, &stage, reason);
        }
        None
    };

    if stat(&dir, name)?.is_some() {
        return Ok(Step::Pending(
            "another entry appeared at the original path during staging".into(),
        ));
    }
    if let Some(staged) = Stamp::at(&stage, SLOT)? {
        let known = if let Some(file) = &pinned {
            Stamp::from_file(file.file())?.is_some_and(|pinned| pinned == staged)
        } else {
            // Across a lost stage checkpoint, a birth timestamp rules out an
            // inode number reused while no live descriptor was held.
            entry.stamp.born.is_some()
        };
        if known
            && entry.stamp.after_rename(&staged)
            && staged.hash_at(&stage, SLOT)?.as_deref() == Some(&entry.digest)
        {
            fs::fsync(&stage).context("sync the workspace after staging")?;
            fs::fsync(&dir).context("sync the original parent after staging")?;
            return Ok(intent.checkpoint(Phase::Staged {
                workspace: id,
                stamp: staged,
            }));
        }
    }
    rollback(
        root,
        intent,
        entry,
        &dir,
        &stage,
        "staged entry does not match the selected file's saved evidence".into(),
    )
}

#[cfg(test)]
mod tests;
