use std::{collections::HashSet, path::Path};

use anyhow::{Result, anyhow};
use rustix::fs::{self, Dir, Stat};
use unicode_normalization::UnicodeNormalization;

use super::super::lyrics;
use super::super::{PinnedDirectory, stat, valid_name};
use crate::domain::music_unit::{stem, stem_key};
use crate::infrastructure::audio::is_music;

pub(in crate::infrastructure::filesystem) fn normalized(name: &str) -> String {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        name.nfkc().flat_map(char::to_lowercase).collect()
    }
}

pub(super) struct Names {
    names: Vec<String>,
    literal_owners: HashSet<String>,
}

impl Names {
    pub(super) fn read(directory: &PinnedDirectory) -> Result<Self> {
        let before = fs::fstat(directory)?;
        let mut names = Vec::new();
        let mut literal_owners = HashSet::new();
        for entry in Dir::read_from(directory)? {
            if let Ok(name) = entry?.file_name().to_str()
                && !matches!(name, "." | "..")
            {
                if lyrics::literal_owner(directory, name)? {
                    literal_owners.insert(stem_key(stem(name)));
                }
                names.push(name.to_owned());
            }
        }
        let after = fs::fstat(directory)?;
        if stamp(&before) != stamp(&after) {
            return Err(crate::infrastructure::discovery::ReadChanged.into());
        }
        names.sort_unstable();
        Ok(Self {
            names,
            literal_owners,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.names.len()
    }

    pub(super) fn normalized_entry(&self, proposed: &str) -> bool {
        self.normalized_entry_outside(proposed, &[])
    }

    pub(super) fn normalized_entry_outside(&self, proposed: &str, allowed: &[&String]) -> bool {
        let key = normalized(proposed);
        self.names
            .iter()
            .any(|name| normalized(name) == key && !allowed.contains(&name))
    }

    pub(super) fn lyrics(&self, audio: &str) -> Vec<String> {
        self.names
            .iter()
            .filter(|name| lyrics::matches(audio, name) && !self.shadows(audio, name))
            .cloned()
            .collect()
    }

    pub(super) fn shadows(&self, audio: &str, lyric: &str) -> bool {
        let key = stem_key(stem(lyric));
        stem_key(stem(audio)) != key && self.literal_owners.contains(&key)
    }

    pub(super) fn other_audio(&self, audio: &str, allowed: &str) -> Option<&str> {
        self.audio_with_stem(audio).find(|name| *name != allowed)
    }

    fn audio_with_stem<'a>(&'a self, audio: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        let key = normalized(stem(audio));
        self.names
            .iter()
            .filter(move |name| is_music(Path::new(name)) && normalized(stem(name)) == key)
            .map(String::as_str)
    }
}

fn stamp(entry: &Stat) -> ((i64, i64), (i64, i64)) {
    #[allow(clippy::unnecessary_cast)]
    (
        (entry.st_mtime as i64, entry.st_mtime_nsec as i64),
        (entry.st_ctime as i64, entry.st_ctime_nsec as i64),
    )
}

/// Accept a unique on-disk spelling. Two normalized matches are ambiguous
/// even when one has the requested spelling.
pub(in crate::infrastructure::filesystem) fn component(
    directory: &PinnedDirectory,
    parent: &str,
    proposed: &str,
) -> Result<Result<String>> {
    let names = Names::read(directory)?;
    let key = normalized(proposed);
    let mut matches = names.names.iter().filter(|name| normalized(name) == key);
    let Some(first) = matches.next() else {
        if stat(directory, proposed)?.is_some() {
            return Ok(Err(anyhow!(
                "Unrecognized native spelling for {proposed:?} in {parent:?}"
            )));
        }
        return Ok(Ok(proposed.to_owned()));
    };
    if let Some(second) = matches.next() {
        return Ok(Err(anyhow!(
            "Directory spellings {first:?} and {second:?} are ambiguous in {parent:?}"
        )));
    }
    if !valid_name(first) {
        return Ok(Err(anyhow!(
            "Invalid on-disk directory spelling {first:?} in {parent:?}"
        )));
    }
    if stat(directory, first)?.is_none() {
        return Err(crate::infrastructure::discovery::ReadChanged.into());
    }
    Ok(Ok(first.clone()))
}

pub(super) fn numbered(proposed: &str, index: usize, limit: usize) -> Option<String> {
    let ext = Path::new(proposed).extension()?.to_str()?;
    let stem = stem(proposed);
    let budget = limit.checked_sub(1 + ext.len().max(3))?;
    if index == 1 {
        return (stem.len() <= budget).then(|| proposed.to_owned());
    }
    let suffix = format!(" ({index})");
    let available = budget.checked_sub(suffix.len())?;
    let end = stem.floor_char_boundary(available.min(stem.len()));
    (end > 0).then(|| format!("{}{suffix}.{ext}", &stem[..end]))
}

pub(super) fn is_candidate(source: &str, proposed: &str, limit: usize) -> bool {
    if normalized(source) == normalized(proposed) {
        return true;
    }
    let Some((_, suffix)) = stem(source).rsplit_once(" (") else {
        return false;
    };
    let Some(index) = suffix
        .strip_suffix(')')
        .and_then(|n| n.parse::<usize>().ok())
    else {
        return false;
    };
    index >= 2
        && numbered(proposed, index, limit)
            .is_some_and(|candidate| normalized(&candidate) == normalized(source))
}
