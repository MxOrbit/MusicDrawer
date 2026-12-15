use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::duplicates::DuplicatePreview;
use crate::infrastructure::audio::is_music;

use super::activity::{FileReader, MoveBusy, guard_for_removal};
use super::directory::{PinnedDirectory, split_path, stat};
use super::{DirectoryId, FileIdentity, denied_path, lyrics, open_parent, relative_path, reopen};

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
    _related: Vec<FileReader>,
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

    /// Content comparison uses the same verified bytes as the deletion
    /// preview. It grants no permission to remove either file.
    pub fn music_unit(&self) -> crate::domain::music_unit::MusicUnit {
        let entries = self
            .lyrics
            .entries()
            .iter()
            .map(|entry| (entry.path.as_str(), entry.digest.as_str()));
        crate::domain::music_unit::MusicUnit::from_evidence(
            self.path(),
            &self.audio.digest,
            (self.lyrics != Lyrics::Unsafe).then_some(entries),
        )
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path()).chain(
            self.lyrics
                .entries()
                .iter()
                .map(|entry| entry.path.as_str()),
        )
    }

    pub(crate) fn identity_at(&self, path: &str) -> Option<&FileIdentity> {
        std::iter::once(&self.audio)
            .chain(self.lyrics.entries())
            .find(|entry| entry.path == path)
            .map(|entry| &entry.stamp.file)
    }

    pub(crate) fn shared_for_archive(&self, root: &Path) -> Result<BTreeSet<String>> {
        let (parent, name) = self.audio.parts()?;
        let dir = reopen(root, parent, &self.audio.ancestors)?
            .context("archive loser directory changed")?;
        let names = self
            .lyrics
            .entries()
            .iter()
            .map(|entry| entry.parts().map(|(_, name)| name))
            .collect::<Result<Vec<_>>>()?;
        Ok(shared_lyrics(&dir, &names, &BTreeSet::from([name]))?
            .into_iter()
            .map(|name| relative_path(parent, name))
            .collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lyrics {
    Absent,
    Paired(Entry),
    Multiple(Vec<Entry>),
    Unsafe,
}

impl Lyrics {
    fn entries(&self) -> &[Entry] {
        match self {
            Self::Absent | Self::Unsafe => &[],
            Self::Paired(entry) => std::slice::from_ref(entry),
            Self::Multiple(entries) => entries,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    path: String,
    ancestors: Vec<DirectoryId>,
    stamp: Stamp,
    digest: String,
}

impl Entry {
    fn belongs_to(&self, audio: &Self) -> bool {
        self.ancestors == audio.ancestors && lyrics::matches(&audio.path, &self.path)
    }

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

    fn same_file_at(&self, dir: &PinnedDirectory, name: &str, entry: &Stat) -> bool {
        FileIdentity::of(entry).is_some_and(|file| {
            // A missing birth time cannot disprove a match on the same inode.
            self.file.same_file(&file)
                && self
                    .born
                    .zip(birth(dir, name.as_ref(), entry))
                    .is_none_or(|(saved, observed)| saved == observed)
        })
    }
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

fn inspect_lyrics(dir: &PinnedDirectory, path: &str) -> Result<Lyrics> {
    let (parent, audio) = split_path(path).context("invalid duplicate audio path")?;
    let mut entries = Vec::new();
    for name in lyrics::observed_names(dir, audio)? {
        let Some(stamp) = Stamp::at(dir, &name)? else {
            return Ok(Lyrics::Unsafe);
        };
        let Some(digest) = stamp.hash_at(dir, &name)? else {
            return Ok(Lyrics::Unsafe);
        };
        entries.push(Entry {
            path: relative_path(parent, &name),
            ancestors: dir.ancestors.clone(),
            stamp,
            digest,
        });
    }
    Ok(match entries.len() {
        0 => Lyrics::Absent,
        1 => Lyrics::Paired(entries.pop().unwrap()),
        _ => Lyrics::Multiple(entries),
    })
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
    let lyrics = inspect_lyrics(&dir, path)?;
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

fn shared_lyrics<'a>(
    dir: &PinnedDirectory,
    names: &[&'a str],
    selected: &BTreeSet<&str>,
) -> Result<BTreeSet<&'a str>> {
    let mut shared = BTreeSet::new();
    if names.is_empty() {
        return Ok(shared);
    }
    for sibling in Dir::read_from(dir)? {
        let sibling = sibling?;
        let Ok(name) = sibling.file_name().to_str() else {
            continue;
        };
        if selected.contains(name) || !possible_audio(Path::new(name)) {
            continue;
        }
        let mut matching = names
            .iter()
            .copied()
            .filter(|lyric| lyrics::matches(name, lyric))
            .peekable();
        if matching.peek().is_some()
            && stat(dir, name)?.is_some_and(|entry| {
                matches!(
                    FileType::from_raw_mode(entry.st_mode),
                    FileType::RegularFile | FileType::Symlink
                )
            })
        {
            shared.extend(matching);
        }
    }
    Ok(shared)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct KeeperLyrics {
    owners: BTreeMap<String, BTreeSet<String>>,
    files: BTreeMap<String, Entry>,
}

impl KeeperLyrics {
    fn from_scan<'a>(
        keepers: impl IntoIterator<Item = &'a Evidence>,
        selected: impl IntoIterator<Item = &'a Evidence>,
    ) -> Option<Self> {
        let mut saved = Self::default();
        for keeper in keepers {
            if keeper.lyrics == Lyrics::Unsafe {
                return None;
            }
            let mut paths = BTreeSet::new();
            for lyric in keeper.lyrics.entries() {
                if !lyric.belongs_to(&keeper.audio) || !paths.insert(lyric.path.clone()) {
                    return None;
                }
                saved.remember(lyric)?;
            }
            saved.owners.insert(keeper.path().to_owned(), paths);
        }
        for audio in selected {
            for lyric in audio.lyrics.entries() {
                if saved
                    .owners
                    .keys()
                    .any(|path| lyrics::matches(path, &lyric.path))
                {
                    saved.remember(lyric)?;
                }
            }
        }
        Some(saved)
    }

    fn remember(&mut self, lyric: &Entry) -> Option<()> {
        let saved = self
            .files
            .entry(lyric.path.clone())
            .or_insert_with(|| lyric.clone());
        (saved == lyric).then_some(())
    }

    fn verify(&self, root: &Path, keepers: &[Entry], removed: &[Entry], hash: bool) -> Result<()> {
        for keeper in keepers {
            let (parent, audio) = keeper.parts()?;
            let dir = reopen(root, parent, &keeper.ancestors)?
                .with_context(|| format!("keeper directory changed for {:?}", keeper.path))?;
            let expected = self
                .owners
                .get(&keeper.path)
                .context("missing keeper lyric evidence")?;
            let current = lyrics::lyric_names(&dir, audio)?
                .iter()
                .map(|name| relative_path(parent, name))
                .collect::<BTreeSet<_>>();
            if let Some(path) = expected.difference(&current).next() {
                anyhow::bail!("keeper lyric missing or reassigned: {path:?}");
            }
            for path in current.difference(expected) {
                let inherited = self.files.get(path).is_some_and(|lyric| {
                    lyric.belongs_to(keeper) && removed.iter().any(|audio| lyric.belongs_to(audio))
                });
                ensure!(inherited, "unexpected keeper lyric: {path:?}");
            }
        }
        for lyric in self.files.values() {
            ensure!(
                lyric
                    .current(root, hash)
                    .with_context(|| format!("verify keeper lyric {:?}", lyric.path))?,
                "keeper lyric changed: {:?}",
                lyric.path
            );
        }
        Ok(())
    }
}

struct Selection {
    audio: Vec<Entry>,
    lyrics: Vec<Entry>,
    keepers: Vec<Entry>,
    keeper_lyrics: KeeperLyrics,
}

impl Selection {
    fn preview(&self) -> Result<DuplicatePreview> {
        let evidence = serde_json::to_vec(&(
            &self.audio,
            &self.lyrics,
            &self.keepers,
            &self.keeper_lyrics,
        ))?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"musicdrawer duplicate removal v2\0");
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
        let (parent, audio) = evidence.audio.parts()?;
        let Some(dir) = reopen(root, parent, &evidence.audio.ancestors)
            .with_context(|| format!("open deletion preview directory {parent:?}"))?
        else {
            return Ok(None);
        };
        let lyrics_context =
            || format!("inspect deletion preview lyrics for {:?}", evidence.path());
        let names = lyrics::lyric_names(&dir, audio).with_context(lyrics_context)?;
        let saved = evidence.lyrics.entries();
        if evidence.lyrics == Lyrics::Unsafe {
            if names.is_empty() {
                return Ok(None);
            }
        } else if names.len() != saved.len() {
            return Ok(None);
        }
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        let shared =
            shared_lyrics(&dir, &names, &selected_names[&dir.id()]).with_context(lyrics_context)?;
        for (index, name) in names.into_iter().enumerate() {
            if shared.contains(name) {
                continue;
            }
            let Some(entry) = saved.get(index) else {
                return Ok(None);
            };
            if entry.path != relative_path(parent, name)
                || entry.ancestors != dir.ancestors
                || Stamp::at(&dir, name)?.as_ref() != Some(&entry.stamp)
                || lyrics.get(&entry.path).is_some_and(|other| other != entry)
            {
                return Ok(None);
            }
            lyrics.insert(entry.path.clone(), entry.clone());
        }
    }
    let Some(keeper_lyrics) = KeeperLyrics::from_scan(keepers, selected) else {
        return Ok(None);
    };
    for lyric in lyrics.values().chain(keeper_lyrics.files.values()) {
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
    let keepers = sorted(keepers);
    if keeper_lyrics.verify(root, &keepers, &[], true).is_err() {
        return Ok(None);
    }
    Ok(Some(Selection {
        audio: sorted(selected),
        lyrics: lyrics.into_values().collect(),
        keepers,
        keeper_lyrics,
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
    Ok(Some(Intent::from_selection(
        selection,
        BTreeSet::new(),
        false,
    )))
}

/// Prepare removal for an archive selection that already froze exact
/// participants and the original set of shared lyrics.
pub(crate) fn prepare_archive(
    root: &Path,
    loser: &Evidence,
    winner: &Evidence,
    protected_lyrics: &BTreeSet<String>,
) -> Result<Option<Intent>> {
    let Some(mut selection) = selection(
        root,
        std::slice::from_ref(loser),
        std::slice::from_ref(winner),
    )?
    else {
        return Ok(None);
    };
    selection
        .lyrics
        .retain(|entry| !protected_lyrics.contains(&entry.path));
    Ok(Some(Intent::from_selection(
        selection,
        protected_lyrics.clone(),
        true,
    )))
}

impl Intent {
    fn from_selection(
        selection: Selection,
        protected_lyrics: BTreeSet<String>,
        checkpoint_unlink: bool,
    ) -> Self {
        let audio_count = selection.audio.len();
        Self {
            version: 2,
            entries: selection
                .audio
                .into_iter()
                .chain(selection.lyrics)
                .collect(),
            keepers: selection.keepers,
            keeper_lyrics: Some(selection.keeper_lyrics),
            audio_count,
            cursor: 0,
            deleted_audio: Vec::new(),
            stage: new_stage(),
            phase: Phase::Planned,
            stop_reason: None,
            protected_lyrics,
            checkpoint_unlink,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    version: u8,
    entries: Vec<Entry>,
    keepers: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keeper_lyrics: Option<KeeperLyrics>,
    audio_count: usize,
    cursor: usize,
    deleted_audio: Vec<String>,
    stage: String,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    protected_lyrics: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    checkpoint_unlink: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<StagedAction>,
    },
    Removed {
        workspace: WorkspaceId,
        stop: bool,
    },
    Stopped {
        workspace: WorkspaceId,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StagedAction {
    Unlink,
    Restore { reason: String },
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
    pub(crate) fn stop_archive(&mut self, reason: &str) {
        self.stop_reason.get_or_insert_with(|| reason.to_owned());
    }

    pub(crate) fn stop_for_locked_keeper(&mut self, locked: &LockedOperands, queued: bool) -> bool {
        if queued && self.cursor == 0 && !matches!(self.phase, Phase::Staged { .. }) {
            return false;
        }
        let Some(lyrics) = &self.keeper_lyrics else {
            return false;
        };
        let Some(path) = self
            .keepers
            .iter()
            .chain(lyrics.files.values())
            .map(|entry| &entry.path)
            .find(|path| locked.0.contains(Path::new(path)))
        else {
            return false;
        };
        self.stop_reason = Some(format!("timed out waiting for retained file {path:?}"));
        true
    }

    pub(crate) fn restore_keeper_evidence(&mut self, snapshots: &str) {
        if self.version != 1 {
            return;
        }
        self.version = 2;
        self.keeper_lyrics = None;
        let Ok(evidence) = serde_json::from_str::<Vec<Evidence>>(snapshots) else {
            return;
        };
        let Some(audio) = self.entries.get(..self.audio_count) else {
            return;
        };
        let find = |entry: &Entry| evidence.iter().find(|item| &item.audio == entry);
        let Some(keepers) = self.keepers.iter().map(find).collect::<Option<Vec<_>>>() else {
            return;
        };
        let Some(selected) = audio.iter().map(find).collect::<Option<Vec<_>>>() else {
            return;
        };
        self.keeper_lyrics = KeeperLyrics::from_scan(keepers, selected).filter(|lyrics| {
            self.entries
                .iter()
                .all(|entry| !lyrics.files.contains_key(&entry.path))
        });
    }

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
        let lyrics = self
            .keeper_lyrics
            .as_ref()
            .context("missing keeper lyric evidence")?;
        for related in self
            .keepers
            .iter()
            .chain(lyrics.files.values())
            .chain(self.paired_lyrics(entry))
        {
            let (parent, name) = related.parts()?;
            let Some(dir) = reopen(root, parent, &related.ancestors)? else {
                return Ok(None);
            };
            let Some(file) = related.stamp.pin(&dir, name)? else {
                return Ok(None);
            };
            if let Some(guard) = acquire(file, &related.path)? {
                guards.push(guard);
            }
        }
        if !locked.is_empty() {
            return Err(anyhow::Error::new(MoveBusy).context(LockedOperands(locked)));
        }
        for lyric in lyrics.files.values() {
            if !lyric.current(root, true)? {
                return Ok(None);
            }
        }
        Ok(current.map(|current| RemovalGuards {
            current,
            _related: guards,
        }))
    }

    fn paired_lyrics(&self, audio: &Entry) -> impl Iterator<Item = &Entry> {
        self.entries
            .iter()
            .skip(self.audio_count)
            .filter(move |entry| self.cursor < self.audio_count && entry.belongs_to(audio))
    }

    fn lyrics_changed(&self, dir: &PinnedDirectory, audio: &Entry) -> Result<bool> {
        let (parent, name) = audio.parts()?;
        let mut selected = BTreeSet::new();
        for entry in &self.entries[self.cursor..self.audio_count] {
            if entry.ancestors == audio.ancestors {
                selected.insert(entry.parts()?.1);
            }
        }
        let current = lyrics::lyric_names(dir, name)?;
        let mut planned = BTreeSet::new();
        for lyric in self.paired_lyrics(audio) {
            planned.insert(lyric.parts()?.1);
        }
        let names = current
            .iter()
            .map(String::as_str)
            .filter(|name| !self.protected_lyrics.contains(&relative_path(parent, name)))
            .collect::<BTreeSet<_>>();
        let candidates = names.union(&planned).copied().collect::<Vec<_>>();
        let shared = shared_lyrics(dir, &candidates, &selected)?;
        Ok(!planned.is_disjoint(&shared)
            || names
                .difference(&planned)
                .any(|name| !shared.contains(name)))
    }

    pub fn deleted_audio(&self) -> &[String] {
        &self.deleted_audio
    }

    pub(crate) fn plans_path(&self, path: &str) -> bool {
        self.entries.iter().any(|entry| entry.path == path)
    }

    pub(crate) fn archive_lyric_counts(&self) -> (usize, usize) {
        (
            self.entries.len() - self.audio_count,
            self.removed_entry_count().saturating_sub(self.audio_count),
        )
    }

    fn removed_entry_count(&self) -> usize {
        self.cursor + usize::from(matches!(self.phase, Phase::Removed { .. }))
    }

    /// A staged entry has not been unlinked. Earlier cursor entries and a
    /// current `Removed` checkpoint have durable proof of physical deletion.
    pub(crate) fn removed_path(&self, path: &str) -> bool {
        self.entries
            .iter()
            .take(self.removed_entry_count())
            .any(|entry| entry.path == path)
    }

    pub fn current_path(&self) -> Option<&str> {
        self.entries
            .get(self.cursor)
            .map(|entry| entry.path.as_str())
    }

    pub(crate) fn recovery_paths(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .skip(self.removed_entry_count())
            .chain(&self.keepers)
            .map(|entry| entry.path.as_str())
            .chain(
                self.keeper_lyrics
                    .iter()
                    .flat_map(|lyrics| lyrics.files.keys().map(String::as_str)),
            )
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
    ) -> Result<Option<String>> {
        let start = self.cursor + usize::from(skip_current);
        let Some(lyrics) = &self.keeper_lyrics else {
            return Ok(Some(
                "missing keeper lyric evidence from duplicate scan".into(),
            ));
        };
        let removed = &self.entries[..start.min(self.audio_count)];
        if let Err(error) = lyrics.verify(root, &self.keepers, removed, hash) {
            return Ok(Some(format!("verify retained lyrics: {error:#}")));
        }
        for entry in self.keepers.iter().chain(self.entries.iter().skip(start)) {
            if !entry.current(root, hash).with_context(|| {
                format!("verify duplicate deletion evidence for {:?}", entry.path)
            })? {
                return Ok(Some(format!("scan evidence changed for {:?}", entry.path)));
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
    advance_with(
        root,
        intent,
        verify_content,
        intent.checkpoint_unlink,
        stage_entry,
    )
}

pub(crate) fn advance_archive(root: &Path, intent: &Intent) -> Result<Step> {
    advance_with(root, intent, true, true, stage_entry)
}

fn stage_entry(
    dir: &PinnedDirectory,
    name: &str,
    stage: &PinnedDirectory,
) -> rustix::io::Result<()> {
    fs::renameat_with(dir, name, stage, SLOT, RenameFlags::NOREPLACE)
}

fn advance_with(
    root: &Path,
    intent: &Intent,
    verify_content: bool,
    checkpoint_unlink: bool,
    stage_file: impl FnOnce(&PinnedDirectory, &str, &PinnedDirectory) -> rustix::io::Result<()>,
) -> Result<Step> {
    ensure!(
        matches!(intent.version, 1 | 2),
        "unsupported duplicate deletion intent"
    );
    ensure!(
        (1..=intent.entries.len()).contains(&intent.audio_count),
        "invalid duplicate audio count"
    );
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
                intent.entries[..intent.audio_count]
                    .iter()
                    .any(|audio| entry.belongs_to(audio))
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
        if stop || intent.stop_reason.is_some() {
            return Ok(Step::Conflict(intent.stop_reason.clone()));
        }
        if intent.cursor + 1 == intent.entries.len() {
            return Ok(Step::Done);
        }
        if let Some(reason) = intent.changed_remaining(root, true, verify_content)? {
            return Ok(Step::Conflict(Some(reason)));
        }
        let mut next = intent.clone();
        next.cursor += 1;
        next.stage = new_stage();
        next.phase = Phase::Planned;
        return Ok(Step::Checkpoint(Box::new(next)));
    }

    let visible = stat(&dir, name)?;
    let invalid = |skip_current, hash| -> Result<Option<String>> {
        if let Some(reason) = &intent.stop_reason {
            return Ok(Some(reason.clone()));
        }
        if intent.cursor < intent.audio_count && intent.lyrics_changed(&dir, entry)? {
            return Ok(Some(format!("paired lyrics changed for {:?}", entry.path)));
        }
        if intent.cursor >= intent.audio_count
            && !shared_lyrics(&dir, &[name], &BTreeSet::new())
                .context("check for surviving lyrics owners")?
                .is_empty()
        {
            return Ok(Some(
                "paired lyrics are now shared by a surviving audio file".into(),
            ));
        }
        intent.changed_remaining(root, skip_current, hash)
    };
    if let Phase::Planned = intent.phase {
        if let Some(reason) = invalid(false, verify_content)? {
            return Ok(Step::Conflict(Some(reason)));
        }
        crate::application::queue::check_cancelled()?;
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
    if let Phase::Staged { stamp, action, .. } = &intent.phase {
        if let Some(StagedAction::Restore { reason }) = action {
            if slot.is_none() {
                fs::fsync(&stage).context("sync the workspace after restoring the staged file")?;
                fs::fsync(&dir)
                    .context("sync the original parent after restoring the staged file")?;
                return Ok(intent.stopped(id, reason.clone()));
            }
            if Stamp::at(&stage, SLOT)?.as_ref() != Some(stamp) {
                return Ok(Step::Pending(
                    "cannot verify the staged entry for restoration".into(),
                ));
            }
            return rollback(root, intent, entry, &dir, &stage, reason.clone());
        }
        if slot.is_none() {
            let unlinking = matches!(action, Some(StagedAction::Unlink));
            let stop = if let Some(visible) = &visible {
                let restored = if unlinking {
                    stamp.same_file_at(&dir, name, visible)
                } else {
                    Stamp::at(&dir, name)?.is_some_and(|visible| stamp.after_rename(&visible))
                };
                if restored {
                    return Ok(intent.stopped(
                        id,
                        format!(
                            "recovery found the staged entry at its original path {:?} and the staging slot empty",
                            entry.path
                        ),
                    ));
                }
                if !unlinking {
                    return Ok(Step::Pending(
                        "the staging slot is empty and the original path is occupied by an unverified entry".into(),
                    ));
                }
                // While this checkpoint is current, an unlink is the only
                // action that can empty the slot. Restoring has its own proof.
                Some(format!(
                    "the original path {:?} has a replacement",
                    entry.path
                ))
            } else {
                if intent.checkpoint_unlink && !unlinking {
                    return Ok(Step::Pending(
                        "the empty staging slot has no verified unlink receipt".into(),
                    ));
                }
                invalid(true, verify_content)?
            };
            fs::fsync(&stage).context("sync the deletion workspace after unlink")?;
            return Ok(intent.removed(id, stop));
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
        let restore = |reason| {
            if matches!(action, Some(StagedAction::Unlink)) {
                return Ok(intent.checkpoint(Phase::Staged {
                    workspace: id,
                    stamp: stamp.clone(),
                    action: Some(StagedAction::Restore { reason }),
                }));
            }
            rollback(root, intent, entry, &dir, &stage, reason)
        };
        let verified =
            !verify_content || stamp.hash_at(&stage, SLOT)?.as_deref() == Some(&entry.digest);
        if !verified {
            return restore("staged file contents changed".into());
        }
        if let Some(reason) = invalid(true, verify_content)? {
            return restore(reason);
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
        let Some(pinned) = stamp.pin(&stage, SLOT)? else {
            return Ok(Step::Pending(
                "cannot verify the staged file immediately before unlink".into(),
            ));
        };
        let Some(_guards) = intent.guard_removal(root, entry, pinned)? else {
            return restore("retained audio or paired lyrics changed during deletion".into());
        };
        if let Some(reason) = invalid(true, false)? {
            return restore(reason);
        }
        if Stamp::at(&stage, SLOT)?.as_ref() != Some(stamp) || stat(&dir, name)?.is_some() {
            return Ok(Step::Pending(
                "staged file or original path changed while acquiring deletion lock".into(),
            ));
        }
        crate::application::queue::check_cancelled()?;
        if checkpoint_unlink && action.is_none() {
            let mut next = intent.clone();
            next.checkpoint_unlink = true;
            next.phase = Phase::Staged {
                workspace: id,
                stamp: stamp.clone(),
                action: Some(StagedAction::Unlink),
            };
            return Ok(Step::Checkpoint(Box::new(next)));
        }
        fs::unlinkat(&stage, SLOT, AtFlags::empty()).context("unlink staged duplicate entry")?;
        fs::fsync(&stage).context("sync the deletion workspace after unlink")?;
        return Ok(intent.removed(id, None));
    }

    let guards = if slot.is_none() {
        if let Some(reason) = invalid(false, verify_content)? {
            return Ok(intent.stopped(id, reason));
        }
        let Some(file) = entry.stamp.pin(&dir, name)? else {
            return Ok(intent.stopped(id, "cannot verify the selected entry before staging".into()));
        };
        let Some(guards) = intent.guard_removal(root, entry, file)? else {
            return Ok(intent.stopped(
                id,
                "retained audio or paired lyrics changed before staging".into(),
            ));
        };
        if let Some(reason) = invalid(false, false)? {
            return Ok(intent.stopped(id, reason));
        }
        if reopen(root, parent, &entry.ancestors)?.is_none()
            || workspace(&dir, stage_name, Some(id))?.is_none()
            || Stamp::at(&dir, name)?.as_ref() != Some(&entry.stamp)
        {
            return Ok(Step::Pending(
                "the original parent or deletion workspace changed before staging".into(),
            ));
        }
        crate::application::queue::check_cancelled()?;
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
        Some(guards)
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
        let known = if let Some(guards) = &guards {
            Stamp::from_file(guards.current.file())?.is_some_and(|pinned| pinned == staged)
        } else {
            // Across a lost stage checkpoint, a birth timestamp rules out an
            // inode number reused while no live descriptor was held.
            entry.stamp.born.is_some()
        };
        if known
            && entry.stamp.after_rename(&staged)
            && staged.hash_at(&stage, SLOT)?.as_deref() == Some(&entry.digest)
        {
            if let Some(reason) = invalid(true, false)? {
                return rollback(root, intent, entry, &dir, &stage, reason);
            }
            fs::fsync(&stage).context("sync the workspace after staging")?;
            fs::fsync(&dir).context("sync the original parent after staging")?;
            return Ok(intent.checkpoint(Phase::Staged {
                workspace: id,
                stamp: staged,
                action: None,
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
