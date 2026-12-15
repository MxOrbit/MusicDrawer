use std::collections::BTreeSet;
use std::os::unix::fs::FileExt;

use super::*;
use crate::domain::music_unit::{stem, stem_key};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum LyricsProof {
    Legacy(CopyFileProof),
    Named(Vec<LyricProof>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LyricProof {
    name: String,
    source: String,
    input: CopyFileProof,
    digest: String,
    output: CopyFileProof,
}

fn digest(file: &CheckedFile) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut offset = 0;
    let mut buffer = [0; 16 * 1024];
    while offset < file.identity.size {
        let length = (file.identity.size - offset).min(buffer.len() as u64) as usize;
        file.guard
            .file()
            .read_exact_at(&mut buffer[..length], offset)
            .with_context(|| format!("Verify lyric bytes at {:?}", file.path))?;
        hasher.update(&buffer[..length]);
        offset += length as u64;
    }
    file.recheck()?;
    Ok(hasher.finalize().to_hex().to_string())
}

impl LyricProof {
    pub(super) fn capture(entry: &CopyEntry, output: CopyFileProof) -> Result<Self> {
        let input = &entry.input;
        Ok(Self {
            name: entry.name.clone(),
            source: input.path.clone(),
            input: CopyFileProof::from_file(input.guard.file(), input.identity.clone())?,
            digest: digest(input)?,
            output,
        })
    }

    pub(super) fn verify_bytes(&self, file: &CheckedFile) -> Result<()> {
        ensure!(
            digest(file)? == self.digest,
            CopyConflict(anyhow!("Lyric content changed at {:?}", file.path))
        );
        Ok(())
    }
}

fn bare_lrc(audio: &str, name: &str) -> bool {
    let path = Path::new(name);
    stem_key(stem(name)) == stem_key(stem(audio))
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
}

impl CopyProof {
    pub(crate) fn recovery_lyrics(&self, target: &str) -> Vec<String> {
        let Some((parent, name)) = split_path(target) else {
            return Vec::new();
        };
        match &self.lyrics {
            None => Vec::new(),
            Some(LyricsProof::Legacy(_)) => {
                vec![relative_path(parent, &format!("{}.lrc", stem(name)))]
            }
            Some(LyricsProof::Named(lyrics)) => lyrics
                .iter()
                .flat_map(|lyric| [lyric.source.clone(), relative_path(parent, &lyric.name)])
                .collect(),
        }
    }

    pub(crate) fn copied_lyric(&self, name: &str, source: &str) -> Option<&CopyFileProof> {
        let Some(LyricsProof::Named(entries)) = &self.lyrics else {
            return None;
        };
        entries
            .iter()
            .find(|entry| entry.name == name && entry.source == source)
            .map(|entry| &entry.output)
    }

    pub(super) fn check_names(&self, audio: &str, names: &[String]) -> Result<()> {
        let matches = match &self.lyrics {
            None => names.is_empty(),
            Some(LyricsProof::Legacy(_)) => matches!(names, [name] if bare_lrc(audio, name)),
            Some(LyricsProof::Named(entries)) => entries.iter().map(|entry| &entry.name).eq(names),
        };
        if !matches {
            let expected = match &self.lyrics {
                None => Vec::new(),
                Some(LyricsProof::Legacy(_)) => vec![format!("{}.lrc", stem(audio))],
                Some(LyricsProof::Named(entries)) => {
                    entries.iter().map(|entry| entry.name.clone()).collect()
                }
            };
            return Err(CopyConflict(anyhow!(
                "Lyrics for {audio:?} differ from the saved publication proof: expected {expected:?}, found {names:?}"
            )).into());
        }
        Ok(())
    }

    pub(super) fn lyric(&self, index: usize) -> Result<(&CopyFileProof, Option<&LyricProof>)> {
        match &self.lyrics {
            Some(LyricsProof::Legacy(file)) if index == 0 => Ok((file, None)),
            Some(LyricsProof::Named(entries)) => {
                let entry = entries.get(index).context("missing named lyric proof")?;
                Ok((&entry.output, Some(entry)))
            }
            _ => anyhow::bail!("missing lyric proof"),
        }
    }

    fn check_published_prefix(&self, audio: &str, names: &[String]) -> Result<()> {
        if let Some(LyricsProof::Named(entries)) = &self.lyrics {
            ensure!(
                names.len() >= self.acknowledged_lyrics.unwrap_or(0)
                    && entries
                        .iter()
                        .take(names.len())
                        .map(|entry| &entry.name)
                        .eq(names),
                CopyConflict(anyhow!(
                    "Published lyric set changed at {audio:?}: {names:?}"
                ))
            );
        } else if !names.is_empty() {
            self.check_names(audio, names)?;
        }
        Ok(())
    }

    pub(super) fn verify_lyrics(
        &self,
        root: &Path,
        parent: &str,
        audio: &str,
        names: &[String],
    ) -> Result<Vec<CheckedFile>> {
        self.check_published_prefix(audio, names)?;
        let mut files = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let (output, named) = self.lyric(index)?;
            let path = relative_path(parent, name);
            let file = CheckedFile::open(root, &path, Some(&output.identity))?;
            ensure!(
                output.matches(&file)?,
                CopyConflict(anyhow!(
                    "Lyric copy {path:?} does not match the saved publication proof"
                ))
            );
            if let Some(named) = named {
                named.verify_bytes(&file)?;
            }
            files.push(file);
        }
        Ok(files)
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct SourceLyrics {
    names: Vec<String>,
    shared: bool,
}

impl SourceLyrics {
    pub(super) fn inspect(dir: &PinnedDirectory, audio: &str) -> Result<Self> {
        let names = lyric_names(dir, audio)?;
        let shared = !names.is_empty() && has_other_audio(dir, audio)?;
        Ok(Self { names, shared })
    }

    pub(super) fn open(
        &self,
        root: &Path,
        source_parent: &str,
        source: &str,
        target_parent: &str,
        target: &str,
    ) -> Result<Vec<(String, CheckedFile)>> {
        let mut inputs = Vec::with_capacity(self.names.len());
        let mut targets = BTreeSet::new();
        for name in &self.names {
            let destination = for_target(name, source, target)
                .ok_or_else(|| CopyConflict(anyhow!("Cannot map lyric {name:?} to {target:?}")))?;
            ensure!(
                valid_name(&destination)
                    && path_fits(root, &relative_path(target_parent, &destination))
                    && targets.insert(stem_key(&destination)),
                CopyConflict(anyhow!(
                    "Invalid or ambiguous lyric destination {destination:?}"
                ))
            );
            let file = CheckedFile::open(root, &relative_path(source_parent, name), None)?;
            inputs.push((destination, file));
        }
        Ok(inputs)
    }
}

pub(super) fn inspect_targets(
    root: &Path,
    directory: &PinnedDirectory,
    parent: &str,
    audio: &str,
    mut inputs: Vec<(String, CheckedFile)>,
    previous: Option<&CopyProof>,
    verified_audio: bool,
) -> Result<Vec<CopyEntry>> {
    let existing = lyric_names(directory, audio)?;
    if let Some(bare) = existing.iter().find(|name| bare_lrc(audio, name))
        && let Some((name, _)) = inputs.iter_mut().find(|(name, _)| bare_lrc(audio, name))
    {
        name.clone_from(bare);
    }
    inputs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    if let Some(proof) = previous {
        let names = inputs
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        proof.check_names(audio, &names)?;
        proof.check_published_prefix(audio, &existing)?;
    }
    let mut entries = Vec::with_capacity(inputs.len());
    for (index, (name, input)) in inputs.into_iter().enumerate() {
        let entry = CopyEntry::inspect(root, directory, parent, &name, input)?;
        if let Some(proof) = previous {
            let (output, named) = proof.lyric(index)?;
            if let Some(named) = named {
                ensure!(
                    named.source == entry.input.path
                        && named.input.matches(&entry.input)?
                        && named.digest == digest(&entry.input)?,
                    CopyConflict(anyhow!(
                        "Lyric source {:?} changed since staging",
                        entry.input.path
                    ))
                );
            }
            if let Some(file) = &entry.output {
                ensure!(
                    output.matches(file)?,
                    CopyConflict(anyhow!(
                        "Existing lyrics at {:?} have no matching copy proof",
                        file.path
                    ))
                );
            }
        } else {
            ensure!(
                entry.output.is_none() || verified_audio,
                CopyConflict(anyhow!("Unowned lyric destination {:?}", entry.path))
            );
        }
        entries.push(entry);
    }
    Ok(entries)
}

pub(super) fn recheck(
    directory: &PinnedDirectory,
    audio: &str,
    lyrics: &[CopyEntry],
) -> Result<()> {
    let names = lyric_names(directory, audio)?;
    let visible = lyrics
        .iter()
        .filter(|entry| entry.output.is_some())
        .map(|entry| &entry.name);
    ensure!(
        !has_other_audio(directory, audio)? && visible.eq(&names),
        CopyConflict(anyhow!(
            "Audio or lyric stem already in use at {audio:?}: {names:?}"
        ))
    );
    for lyric in lyrics {
        lyric.recheck()?;
        if stem_key(stem(&lyric.name)) != stem_key(stem(audio)) {
            ensure!(
                !has_other_audio(directory, &lyric.name)?,
                CopyConflict(anyhow!(
                    "A different audio owns lyric destination {:?}",
                    lyric.path
                ))
            );
        }
    }
    Ok(())
}
