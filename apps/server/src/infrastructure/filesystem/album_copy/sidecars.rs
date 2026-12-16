use std::collections::BTreeSet;

use super::*;
use crate::domain::music_unit::{stem, stem_key};

type SourceInputs = Vec<(String, CheckedFile)>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LyricProof {
    name: String,
    source: String,
    input: CopyFileProof,
    digest: String,
    pub(super) output: CopyFileProof,
}

fn digest(file: &CheckedFile) -> Result<String> {
    let digest = lyrics::guarded_digest(&file.guard)
        .with_context(|| format!("Verify lyric bytes at {:?}", file.path))?;
    Ok(blake3::Hash::from_bytes(digest).to_hex().to_string())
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
        let Some((parent, _)) = split_path(target) else {
            return Vec::new();
        };
        let mut paths = self
            .lyrics
            .iter()
            .flat_map(|lyric| [lyric.source.clone(), relative_path(parent, &lyric.name)])
            .collect::<Vec<_>>();
        if let Some((source, _)) = self
            .lyrics
            .first()
            .and_then(|lyric| split_path(&lyric.source))
        {
            for alias in &self.source_aliases {
                let path = relative_path(source, &alias.name);
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    pub(crate) fn copied_lyric(&self, name: &str, source: &str) -> Option<&CopyFileProof> {
        self.lyrics
            .iter()
            .find(|entry| entry.name == name && entry.source == source)
            .map(|entry| &entry.output)
    }

    pub(super) fn check_names(&self, audio: &str, names: &[String]) -> Result<()> {
        if !self.lyrics.iter().map(|entry| &entry.name).eq(names) {
            let expected = self
                .lyrics
                .iter()
                .map(|entry| &entry.name)
                .collect::<Vec<_>>();
            return Err(CopyConflict(anyhow!(
                "Lyrics for {audio:?} differ from the saved publication proof: expected {expected:?}, found {names:?}"
            )).into());
        }
        Ok(())
    }

    pub(super) fn lyric(&self, index: usize) -> Result<&LyricProof> {
        self.lyrics.get(index).context("missing named lyric proof")
    }

    fn check_published_prefix(&self, audio: &str, names: &[String]) -> Result<()> {
        ensure!(
            names.len() >= self.acknowledged_lyrics.unwrap_or(0)
                && self
                    .lyrics
                    .iter()
                    .take(names.len())
                    .map(|entry| &entry.name)
                    .eq(names),
            CopyConflict(anyhow!(
                "Published lyric set changed at {audio:?}: {names:?}"
            ))
        );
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
            let lyric = self.lyric(index)?;
            let output = &lyric.output;
            let path = relative_path(parent, name);
            let file = CheckedFile::open(root, &path, Some(&output.identity))?;
            ensure!(
                output.matches(&file)?,
                CopyConflict(anyhow!(
                    "Lyric copy {path:?} does not match the saved publication proof"
                ))
            );
            lyric.verify_bytes(&file)?;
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
        source_path: &str,
        target_path: &str,
    ) -> Result<(SourceInputs, Vec<AliasProof>)> {
        let (source_parent, source) = split_path(source_path).context("invalid copy source")?;
        let (target_parent, target) = split_path(target_path).context("invalid copy target")?;
        let directory = open_directory(root, source_parent)?;
        let (selected, aliases) = lyrics::select(root, source_path, &directory, &|_| false)?;
        ensure!(
            Self::inspect(&directory, source)? == *self,
            discovery::ReadChanged
        );
        let mut inputs = Vec::with_capacity(selected.len());
        let mut targets = BTreeSet::new();
        for name in &selected {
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
        Ok((inputs, aliases))
    }
}

pub(super) fn recheck_aliases(root: &Path, parent: &str, aliases: &[AliasProof]) -> Result<()> {
    for alias in aliases {
        let path = relative_path(parent, &alias.name);
        alias
            .verify(root, &path, false)
            .with_context(|| format!("Verify lyric {path:?}"))?;
    }
    Ok(())
}

pub(super) fn inspect_targets(
    root: &Path,
    directory: &PinnedDirectory,
    parent: &str,
    audio: &str,
    mut inputs: SourceInputs,
    previous: Option<&CopyProof>,
    verified_audio: bool,
) -> Result<Vec<CopyEntry>> {
    let existing = lyric_names(directory, audio)?;
    lyrics::select(root, &relative_path(parent, audio), directory, &|_| false)?;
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
            let lyric = proof.lyric(index)?;
            ensure!(
                lyric.source == entry.input.path
                    && lyric.input.matches(&entry.input)?
                    && lyric.digest == digest(&entry.input)?,
                CopyConflict(anyhow!(
                    "Lyric source {:?} changed since staging",
                    entry.input.path
                ))
            );
            if let Some(file) = &entry.output {
                ensure!(
                    lyric.output.matches(file)?,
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
    root: &Path,
    directory: &PinnedDirectory,
    audio_path: &str,
    lyrics: &[CopyEntry],
) -> Result<()> {
    let (_, audio) = split_path(audio_path).context("invalid copy target")?;
    let names = lyric_names(directory, audio)?;
    lyrics::select(root, audio_path, directory, &|_| false)?;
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
    ensure!(
        lyric_names(directory, audio)? == names,
        discovery::ReadChanged
    );
    Ok(())
}
