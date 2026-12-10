use std::path::Path;

use anyhow::Result;
use rustix::fs::{FileType, Stat};
use rustix::io::Errno;

use crate::infrastructure::audio::MUSIC_EXTENSIONS;

use super::directory::{PinnedDirectory, stat};

pub(crate) const LRC_EXTENSIONS: [&str; 8] =
    ["lrc", "LRC", "lrC", "lRc", "lRC", "Lrc", "LrC", "LRc"];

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
        let check_sharing = source_lyrics.len() == 1 && destination_lyrics.is_empty();
        Ok(Self {
            source_lyrics,
            destination_lyrics,
            source_shared: check_sharing && has_other_audio(directory, source)?,
            destination_shared: check_sharing
                && target
                    .map(|dir| has_other_audio(dir, destination))
                    .transpose()?
                    .unwrap_or(false),
        })
    }
}

pub(super) fn lyric_names(directory: &PinnedDirectory, audio: &str) -> Result<Vec<String>> {
    let stem = stem(audio);
    let mut names = Vec::new();
    let mut found = Vec::new();
    for extension in LRC_EXTENSIONS {
        let candidate = format!("{stem}.{extension}");
        if let Some(entry) = stat(directory, &candidate)? {
            // Case-insensitive filesystems can resolve several spellings to one entry.
            let identity = (entry.st_dev, entry.st_ino);
            if entry.st_nlink != 1 || !found.contains(&identity) {
                found.push(identity);
                names.push(candidate);
            }
        }
    }
    Ok(names)
}

pub(super) fn has_other_audio(directory: &PinnedDirectory, audio: &str) -> Result<bool> {
    let original = stat(directory, audio)?;
    let stem = stem(audio);
    for extension in MUSIC_EXTENSIONS {
        // There are at most four ASCII letters per supported audio extension.
        for uppercase_mask in 0..(1 << extension.len()) {
            let mut candidate = format!("{stem}.");
            for (index, letter) in extension.bytes().enumerate() {
                let letter = if uppercase_mask & (1 << index) == 0 {
                    letter
                } else {
                    letter.to_ascii_uppercase()
                };
                candidate.push(char::from(letter));
            }
            if candidate == audio {
                continue;
            }
            let entry = match stat(directory, &candidate) {
                Ok(entry) => entry,
                Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NAMETOOLONG) => None,
                Err(error) => return Err(error),
            };
            if let Some(entry) = entry
                && matches!(
                    FileType::from_raw_mode(entry.st_mode),
                    FileType::RegularFile | FileType::Symlink
                )
                && !alias_of_original(&entry, original.as_ref())
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn alias_of_original(entry: &Stat, original: Option<&Stat>) -> bool {
    original.is_some_and(|original| {
        // A single-link inode reached through two names is a case alias.
        original.st_nlink == 1 && entry.st_dev == original.st_dev && entry.st_ino == original.st_ino
    })
}

fn stem(name: &str) -> &str {
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
}

pub(super) fn same_stem(first: &str, second: &str) -> bool {
    stem(first) == stem(second)
}
