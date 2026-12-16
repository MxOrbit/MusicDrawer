use std::path::Path;

use anyhow::{Result, ensure};
use rustix::fs::{AtFlags, statat};
use serde::{Deserialize, Serialize};

use super::Input;
use crate::{
    domain::media::MediaCache,
    infrastructure::{
        discovery::ReadChanged,
        filesystem::{FileIdentity, activity::EntryStamp, lyrics, open_parent},
    },
};

pub(super) const INPUT: &str = "input";
pub(super) const PAGE: usize = 128;

#[derive(Serialize, Deserialize)]
pub(super) struct ObservedInput {
    input: Input,
    native: Option<Box<MediaCache>>,
}

impl ObservedInput {
    pub(super) fn encode(mut input: Input) -> Result<String> {
        let native = input.member.media.cache.take();
        Ok(serde_json::to_string(&Self { input, native })?)
    }

    pub(super) fn decode(payload: &str) -> Result<Input> {
        let Self { mut input, native } = serde_json::from_str(payload)?;
        input.member.media.cache = native;
        Ok(input)
    }
}

pub(super) fn input_version(
    root: &Path,
    input: &Input,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<String> {
    version(root, &input.member.path, &input.member.identity, ignored)
}

// This read set detects changes to cached computations. Publication still
// checks content, ownership and pinned identities with its normal guards.
pub(super) fn version(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let (parent, name) = open_parent(root, path)?;
    let stamp = |name: &str| statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW);
    let audio = stamp(name)?;
    ensure!(
        FileIdentity::of(&audio).as_ref() == Some(expected),
        ReadChanged
    );
    let audio = EntryStamp::of(&audio);
    let directory = Path::new(path).parent().expect("music file parent");
    let names = lyrics::observed_names(&parent, name)?;
    let mut related = Vec::with_capacity(names.len());
    for lyric in &names {
        // Include excluded entries too. Their presence can change which names
        // the physical audio owns even when the file cannot be published.
        related.push((
            lyric,
            EntryStamp::of(&stamp(lyric)?),
            lyrics::owners(&parent, lyric)?,
            ignored(&directory.join(lyric).to_string_lossy()),
        ));
    }
    ensure!(
        open_parent(root, path)?.0.ancestors == parent.ancestors
            && EntryStamp::of(&stamp(name)?) == audio
            && lyrics::observed_names(&parent, name)? == names,
        ReadChanged
    );
    let versions = serde_json::to_vec(&(audio, related))?;
    Ok(blake3::hash(&versions).to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn version_tracks_lyric_edits_and_ownership_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "Song.wav";
        fs::write(root.join(path), b"synthetic audio")?;
        fs::write(root.join("Song.en.lrc"), b"[00:01.00]First")?;
        let expected = crate::infrastructure::filesystem::identity(&root, path)?;
        let read = || version(&root, path, &expected, &|_| false);
        let original = read()?;
        fs::write(root.join("Unrelated.wav"), b"other audio")?;
        assert_eq!(read()?, original);
        fs::write(root.join("Song.en.lrc"), b"[00:01.00]Changed")?;
        let edited = read()?;
        assert_ne!(edited, original);
        fs::write(root.join("Song.en.flac"), b"literal language suffix")?;
        assert_ne!(read()?, edited);
        Ok(())
    }
}
