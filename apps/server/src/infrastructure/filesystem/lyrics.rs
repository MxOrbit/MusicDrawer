use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rustix::fs::{self, Dir, FileType};

use super::directory::{PinnedDirectory, stat};
use crate::domain::music_unit::{is_lyric, language_base, lyric_suffix, stem, stem_key};
use crate::infrastructure::audio::is_music;

pub(crate) mod archive;

pub(super) struct Sidecars {
    pub(super) source_lyrics: Vec<String>,
    pub(super) destination_lyrics: Vec<String>,
    pub(super) source_shared: bool,
    pub(super) destination_shared: bool,
}

impl Sidecars {
    pub(super) fn inspect(
        directory: &PinnedDirectory,
        source: &str,
        target: Option<&PinnedDirectory>,
        destination: &str,
    ) -> Result<Self> {
        let source_lyrics = lyric_names(directory, source)?;
        let destination_lyrics = target
            .map(|dir| lyric_names(dir, destination))
            .transpose()?
            .unwrap_or_default();
        let check_sharing = !source_lyrics.is_empty() && destination_lyrics.is_empty();
        let destination_shared = if check_sharing && let Some(dir) = target {
            // A literal track named `new.en` would claim `new.en.lrc` after
            // publication, even if there is no other track named `new`.
            let mut keys = HashSet::from([stem_key(stem(destination))]);
            for name in &source_lyrics {
                if let Some(new) = for_target(name, source, destination) {
                    keys.insert(stem_key(stem(&new)));
                }
            }
            !matching_audio(dir, |name| keys.contains(&stem_key(stem(name))))?.is_empty()
        } else {
            false
        };
        Ok(Self {
            source_shared: check_sharing && has_other_audio(directory, source)?,
            destination_shared,
            source_lyrics,
            destination_lyrics,
        })
    }
}

pub(crate) fn matches(audio: &str, lyric: &str) -> bool {
    lyric_suffix(audio, lyric).is_some()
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
