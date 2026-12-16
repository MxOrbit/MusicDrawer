use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, Dir, FileType};
use serde::{Deserialize, Serialize};

use super::activity::{self, EntryStamp, FileGuard, GuardResult, MoveBusy};
use super::directory::{PinnedDirectory, stat};
use super::{FileIdentity, open_parent, relative_path, split_path};
use crate::domain::music_unit::{
    is_lyric, language_base, lyric_suffix, lyric_suffix_key, stem, stem_key,
};
use crate::infrastructure::audio::is_music;
use crate::infrastructure::discovery::{ReadChanged, physical_identity};

pub(crate) mod archive;

#[derive(Debug)]
pub(crate) struct Conflict {
    pub(crate) paths: Vec<String>,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Conflicting lyric contents in {:?}", self.paths)
    }
}

impl std::error::Error for Conflict {}

pub(crate) type Groups = BTreeMap<String, Vec<String>>;

/// Group paths already associated by the ownership index. Each group is
/// ordered by its physical name to make publication choices repeatable.
pub(crate) fn groups(audio: &str, paths: impl IntoIterator<Item = String>) -> Result<Groups> {
    let mut groups = Groups::new();
    for path in paths {
        let suffix = lyric_suffix_key(audio, &path)
            .with_context(|| format!("Unrecognized lyric suffix for {path:?}"))?;
        groups.entry(suffix).or_default().push(path);
    }
    for group in groups.values_mut() {
        group.sort_unstable();
    }
    Ok(groups)
}

pub(crate) fn check_groups(groups: &Groups, equal: impl Fn(&str, &str) -> bool) -> Result<()> {
    let mut paths = Vec::new();
    for group in groups.values() {
        if group[1..].iter().any(|path| !equal(&group[0], path)) {
            paths.extend(group.iter().cloned());
        }
    }
    paths.sort_unstable();
    ensure!(paths.is_empty(), Conflict { paths });
    Ok(())
}

pub(crate) fn matches(audio: &str, lyric: &str) -> bool {
    lyric_suffix(audio, lyric).is_some()
}

/// Once a literal language-stem owner moves away, its bare lyrics would be
/// claimed as translations by the shorter stem.
pub(super) fn literal_bare_lyric(audio: &str, lyric: &str) -> bool {
    let audio = stem(audio);
    language_base(audio).is_some() && stem_key(stem(lyric)) == stem_key(audio)
}

pub(super) fn for_target(lyric: &str, audio: &str, target: &str) -> Option<String> {
    let suffix = lyric_suffix(audio, lyric)?;
    let suffix = if suffix.eq_ignore_ascii_case(".lrc") {
        ".lrc"
    } else {
        suffix
    };
    Some(format!("{}{suffix}", stem(target)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AliasProof {
    pub(super) name: String,
    pub(super) identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
    ancestors: Vec<super::DirectoryId>,
    digest: [u8; 32],
}

impl AliasProof {
    pub(super) fn verify(&self, root: &Path, path: &str, moved: bool) -> Result<FileGuard> {
        let guard = open_guard(root, path, &self.identity)?;
        ensure!(
            (moved
                || (guard.stamp().change_time() == self.changed
                    && open_parent(root, path)?.0.ancestors == self.ancestors))
                && physical_identity(guard.file(), &self.identity)? == self.physical
                && guarded_digest(&guard)? == self.digest,
            ReadChanged
        );
        Ok(guard)
    }
}

fn open_guard(root: &Path, path: &str, identity: &FileIdentity) -> Result<FileGuard> {
    match activity::try_guard(root, path, Some(identity))? {
        GuardResult::Ready(guard) => Ok(guard),
        GuardResult::Changed => Err(ReadChanged.into()),
        GuardResult::Busy => Err(MoveBusy::at(path)),
    }
}

pub(crate) fn guarded_digest(guard: &FileGuard) -> Result<[u8; 32]> {
    let size = guard.file().metadata()?.len();
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let limit = size.saturating_add(1);
    while hash.count() < limit {
        crate::application::queue::check_cancelled()?;
        let length = (limit - hash.count()).min(buffer.len() as u64) as usize;
        let read = match guard.file().read_at(&mut buffer[..length], hash.count()) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    ensure!(hash.count() == size && guard.recheck()?, ReadChanged);
    Ok(*hash.finalize().as_bytes())
}

/// Choose one physical input per suffix for publication. Build proofs for all
/// members of repeated groups, including names which will stay at the source.
pub(crate) fn select(
    root: &Path,
    path: &str,
    directory: &PinnedDirectory,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<(Vec<String>, Vec<AliasProof>)> {
    let (parent, audio) = split_path(path).context("Invalid lyric owner path")?;
    let before = EntryStamp::of(&fs::fstat(directory)?);
    let names = lyric_names(directory, audio)?;
    let groups = groups(audio, names.iter().cloned())?;
    let mut guarded = BTreeMap::new();
    for name in groups.values().filter(|group| group.len() > 1).flatten() {
        let relative = relative_path(parent, name);
        let entry = stat(directory, name)?.ok_or(ReadChanged)?;
        let identity = FileIdentity::of(&entry)
            .with_context(|| format!("Expected a regular lyric file at {relative:?}"))?;
        let guard = open_guard(root, &relative, &identity)
            .with_context(|| format!("Inspect lyric {relative:?}"))?;
        ensure!(*guard.stamp() == EntryStamp::of(&entry), ReadChanged);
        guarded.insert(name.clone(), (identity, guard));
    }
    ensure!(
        EntryStamp::of(&fs::fstat(directory)?) == before && attached(root, path, directory)?,
        ReadChanged
    );
    let mut proofs = BTreeMap::new();
    for (name, (identity, guard)) in &guarded {
        let physical = physical_identity(guard.file(), identity)?;
        let digest = guarded_digest(guard)
            .with_context(|| format!("Read lyric {:?}", relative_path(parent, name)))?;
        proofs.insert(
            name.clone(),
            AliasProof {
                name: name.clone(),
                changed: guard.stamp().change_time(),
                ancestors: directory.ancestors.clone(),
                identity: identity.clone(),
                physical,
                digest,
            },
        );
    }
    for (_, guard) in guarded.values() {
        ensure!(guard.recheck()?, ReadChanged);
    }
    if !proofs.is_empty() {
        ensure!(
            lyric_names(directory, audio)? == names
                && EntryStamp::of(&fs::fstat(directory)?) == before
                && attached(root, path, directory)?,
            ReadChanged
        );
    }
    if let Err(error) = check_groups(&groups, |a, b| proofs[a].digest == proofs[b].digest) {
        let mut conflict = error.downcast::<Conflict>()?;
        for name in &mut conflict.paths {
            *name = relative_path(parent, name);
        }
        return Err(conflict.into());
    }

    let mut selected = groups
        .values()
        .filter_map(|group| {
            group
                .iter()
                .filter(|name| !ignored(&relative_path(parent, name)))
                .min_by_key(|name| (for_target(name, audio, audio).as_ref() != Some(name), *name))
                .cloned()
        })
        .collect::<Vec<_>>();
    selected.sort_unstable();
    Ok((selected, proofs.into_values().collect()))
}

fn attached(root: &Path, path: &str, directory: &PinnedDirectory) -> Result<bool> {
    match open_parent(root, path) {
        Ok((current, _)) => Ok(current.ancestors == directory.ancestors),
        Err(error) if super::denied_path(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn representatives(
    root: &Path,
    audio: &str,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<Vec<String>> {
    let (directory, _) = open_parent(root, audio)?;
    Ok(select(root, audio, &directory, ignored)?.0)
}

pub(crate) fn verify_aliases(root: &Path, audio: &str, saved: &[AliasProof]) -> Result<()> {
    let (directory, _) = open_parent(root, audio)?;
    let (_, current) = select(root, audio, &directory, &|_| false)?;
    ensure!(current == saved, ReadChanged);
    Ok(())
}

fn matching_audio(
    directory: &PinnedDirectory,
    include: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
    let mut audio = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().to_str()
            && is_music(Path::new(name))
            && include(name)
            && stat(directory, name)?.is_some_and(|st| {
                matches!(
                    FileType::from_raw_mode(st.st_mode),
                    FileType::RegularFile | FileType::Symlink
                )
            })
        {
            audio.push(name.to_owned());
        }
    }
    Ok(audio)
}

/// Also works on a removal notification where the lyric itself is already gone.
pub(crate) fn owners(directory: &PinnedDirectory, lyric: &str) -> Result<Vec<String>> {
    let Some((exact, alternate)) = owner_stems(lyric) else {
        return Ok(Vec::new());
    };
    let mut owners = matching_audio(directory, |audio| {
        let key = stem_key(stem(audio));
        key == exact || alternate.as_ref() == Some(&key)
    })?;
    if alternate.is_some() {
        for name in &owners {
            if stem_key(stem(name)) == exact && literal_owner(directory, name)? {
                owners.retain(|name| stem_key(stem(name)) == exact);
                break;
            }
        }
    }
    owners.sort_unstable();
    Ok(owners)
}

fn owner_stems(lyric: &str) -> Option<(String, Option<String>)> {
    if !is_lyric(lyric) || Path::new(lyric).file_name()? != lyric {
        return None;
    }
    let name = stem(lyric);
    Some((stem_key(name), language_base(name).map(stem_key)))
}

/// When only presence matters, use the audio stems in the caller's complete
/// directory snapshot. Literal ownership changes which track claims the lyric.
pub(crate) fn has_owner(lyric: &str, audio_stems: &HashSet<String>) -> bool {
    owner_stems(lyric).is_some_and(|(exact, alternate)| {
        audio_stems.contains(&exact) || alternate.is_some_and(|key| audio_stems.contains(&key))
    })
}

/// A literal language-suffixed audio path can take a lyric from a shorter
/// stem on arrival, or give it back on removal. Notify both sets of owners.
pub(crate) fn displaced_owners(directory: &PinnedDirectory, audio: &str) -> Result<Vec<String>> {
    let Some(base) = language_base(stem(audio)) else {
        return Ok(Vec::new());
    };
    if !observed_names(directory, audio)?
        .iter()
        .any(|name| stem_key(stem(name)) == stem_key(stem(audio)))
    {
        return Ok(Vec::new());
    }
    let key = stem_key(base);
    matching_audio(directory, |name| stem_key(stem(name)) == key)
}

pub(super) fn has_other_audio(directory: &PinnedDirectory, audio: &str) -> Result<bool> {
    let key = stem_key(stem(audio));
    let original = stat(directory, audio)?;
    let others = matching_audio(directory, |name| {
        name != audio && stem_key(stem(name)) == key
    })?;
    for name in others {
        if let Some(original) = original
            && original.st_nlink == 1
            && stat(directory, &name)?.is_some_and(|entry| {
                original.st_dev == entry.st_dev && original.st_ino == entry.st_ino
            })
        {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

/// A directory or link with an audio-looking name cannot claim a translation.
pub(super) fn literal_owner(directory: &PinnedDirectory, name: &str) -> Result<bool> {
    Ok(is_music(Path::new(name))
        && language_base(stem(name)).is_some()
        && stat(directory, name)?
            .is_some_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::RegularFile))
}

type Names = HashMap<String, Vec<String>>;

fn read_names(directory: &PinnedDirectory) -> Result<Names> {
    let mut audio = HashSet::new();
    let mut sidecars = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if is_lyric(name) {
            sidecars.push(name.to_owned());
        } else if literal_owner(directory, name)? {
            audio.insert(stem_key(stem(name)));
        }
    }
    let mut names = Names::new();
    sidecars.sort_unstable();
    for name in sidecars {
        let literal = stem(&name);
        let key = stem_key(literal);
        if !audio.contains(&key)
            && let Some(base) = language_base(literal)
        {
            // Include potential new owners for destination conflict checks.
            names.entry(stem_key(base)).or_default().push(name.clone());
        }
        names.entry(key).or_default().push(name);
    }
    Ok(names)
}

/// Mutations and previews always enumerate again under their own guards.
pub(crate) fn lyric_names(directory: &PinnedDirectory, audio: &str) -> Result<Vec<String>> {
    Ok(read_names(directory)?
        .remove(&stem_key(stem(audio)))
        .unwrap_or_default())
}

/// Scanning a large flat directory repeatedly reads the same directory names.
/// Reuse only the last immutable name index; file identity, locks and bytes
/// are still checked on every read. Discard races and coarse timestamps.
pub(crate) fn observed_names(directory: &PinnedDirectory, audio: &str) -> Result<Vec<String>> {
    use super::activity::EntryStamp;
    static LAST: Mutex<Option<(EntryStamp, Names)>> = Mutex::new(None);
    let before = fs::fstat(directory)?;
    let stamp = EntryStamp::of(&before);
    let key = stem_key(stem(audio));
    let cacheable = before.st_ctime_nsec != 0 && before.st_mtime_nsec != 0;
    if cacheable
        && let Some((saved, index)) = LAST.lock().unwrap().as_ref()
        && saved == &stamp
    {
        return Ok(index.get(&key).cloned().unwrap_or_default());
    }
    let index = read_names(directory)?;
    let matching = index.get(&key).cloned().unwrap_or_default();
    if cacheable && index.len() <= 32_768 && EntryStamp::of(&fs::fstat(directory)?) == stamp {
        *LAST.lock().unwrap() = Some((stamp, index));
    }
    Ok(matching)
}
