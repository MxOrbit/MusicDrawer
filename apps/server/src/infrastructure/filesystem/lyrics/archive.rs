use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::*;
use crate::infrastructure::filesystem::{
    DirectoryId, FileIdentity, PublicationUnverified,
    album_copy::CopyProof,
    open_parent,
    publication::{
        FileProof as Proof, MAX_BYTES, Outcome, Placement, Target, open_exact, read_text,
        write_stage,
    },
    relative_path,
};
use crate::{
    domain::lyrics::{LyricAnalysis, LyricCarrier, LyricGroup, analyze_bytes},
    infrastructure::{discovery::ReadChanged, filesystem::activity},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Input {
    pub path: String,
    pub suffix: String,
    #[serde(with = "base64_bytes")]
    bytes: Vec<u8>,
    proof: Proof,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<AliasProof>,
}

impl Input {
    pub(crate) fn analyze(&self) -> (LyricAnalysis, Option<LyricGroup>) {
        let extension = self.suffix.rsplit('.').next().unwrap_or_default();
        let language = self.suffix[1..].rsplit_once('.').map(|(lang, _)| lang);
        let analysis = analyze_bytes(&self.bytes, extension);
        let group = analysis.group(LyricCarrier::Sidecar, language, None);
        (analysis, group)
    }

    pub(crate) fn source_proof(&self) -> SourceProof {
        SourceProof {
            path: self.path.clone(),
            suffix: self.suffix.clone(),
            proof: self.proof.clone(),
            aliases: self.aliases.clone(),
        }
    }

    pub(crate) fn in_scope(&self, ignored: &dyn Fn(&str) -> bool) -> bool {
        let parent = self.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        !ignored(&self.path)
            && self
                .aliases
                .iter()
                .all(|alias| !ignored(&relative_path(parent, &alias.name)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SourceProof {
    path: String,
    suffix: String,
    proof: Proof,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<AliasProof>,
}

impl SourceProof {
    pub(crate) fn verify(&self, root: &Path, audio: &str, relocated: bool) -> Result<()> {
        let (directory, audio_name) = open_parent(root, audio)?;
        let (source_parent, source) = split_path(&self.path).ok_or(ReadChanged)?;
        let (names, aliases) = select(root, audio, &directory, &|_| false)?;
        let suffix = stem_key(&self.suffix);
        let aliases = aliases_for(audio_name, &suffix, &aliases);
        let name = if relocated {
            if aliases.is_empty() {
                for alias in self.aliases.iter().filter(|alias| alias.name != source) {
                    alias.verify(root, &relative_path(source_parent, &alias.name), false)?;
                }
                names
                    .into_iter()
                    .find(|name| lyric_suffix_key(audio_name, name).as_ref() == Some(&suffix))
                    .ok_or(ReadChanged)?
            } else {
                ensure!(aliases.len() == self.aliases.len(), ReadChanged);
                let parent = split_path(audio).ok_or(ReadChanged)?.0;
                for saved in &self.aliases {
                    let current = aliases
                        .iter()
                        .find(|alias| alias.identity == saved.identity)
                        .ok_or(ReadChanged)?;
                    saved.verify(root, &relative_path(parent, &current.name), true)?;
                }
                aliases
                    .iter()
                    .find(|alias| &alias.identity == self.proof.identity())
                    .map(|alias| alias.name.clone())
                    .ok_or(ReadChanged)?
            }
        } else {
            ensure!(aliases == self.aliases, ReadChanged);
            source.to_owned()
        };
        ensure!(owners(&directory, &name)? == [audio_name], ReadChanged);
        ensure!(
            open_exact(&directory, &name, &self.proof, relocated)?.is_some(),
            ReadChanged
        );
        Ok(())
    }
}

/// Only exact, exclusively owned lyrics can be sourced by archive assembly.
pub(crate) fn observe(root: &Path, path: &str) -> Result<(Vec<Input>, bool)> {
    let (directory, audio) = open_parent(root, path)?;
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let names = lyric_names(&directory, audio)?;
    let (representatives, aliases) = select(root, path, &directory, &|_| false)?;
    let mut inputs = Vec::new();
    let mut protected = false;
    for name in &representatives {
        let Some(entry) = stat(&directory, name)? else {
            return Err(ReadChanged.into());
        };
        if FileIdentity::of(&entry).is_none()
            || entry.st_nlink != 1
            || entry.st_size as u64 > MAX_BYTES as u64
            || owners(&directory, name)? != [audio]
        {
            protected = true;
            continue;
        }
        let (opened, bytes) = read_text(&directory, name)?;
        let suffix = lyric_suffix(audio, name)
            .context("invalid archive lyric suffix")?
            .to_owned();
        let aliases = aliases_for(audio, &stem_key(&suffix), &aliases);
        inputs.push(Input {
            path: relative_path(parent, name),
            suffix,
            bytes,
            proof: opened.proof,
            aliases,
        });
    }
    ensure!(
        open_parent(root, path)?.0.ancestors == directory.ancestors
            && lyric_names(&directory, audio)? == names,
        ReadChanged
    );
    for alias in &aliases {
        alias.verify(root, &relative_path(parent, &alias.name), false)?;
    }
    Ok((inputs, protected))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WriteLyric {
    name: String,
    input: Input,
    state: State,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<AliasProof>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum State {
    Planned(Option<Proof>),
    Staged {
        prior: Option<Proof>,
        name: String,
        staged: Proof,
    },
    Published {
        output: Proof,
        name: String,
        displaced: Option<Proof>,
    },
    Present(Proof),
}

pub(crate) enum LockedWrite {
    Reconcile,
    Skip,
    Discard(LyricStage),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct LyricStage {
    name: String,
    staged: Proof,
}

impl LyricStage {
    /// Only called after the withdrawal checkpoint is durable. The audio
    /// stays in place and anchors cleanup even when the lyric target is vacant.
    pub(crate) fn discard(
        &self,
        root: &Path,
        audio: &str,
        ancestors: &[DirectoryId],
        verify_audio: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let token = self
            .name
            .strip_prefix(".musicdrawer-")
            .and_then(|name| name.strip_suffix(".tmp"))
            .context("invalid archive lyric stage")?;
        Uuid::parse_str(token)?;
        let (directory, audio_name) = open_parent(root, audio)?;
        activity::lock_move_directory(&directory)?;
        ensure!(directory.ancestors == ancestors, ReadChanged);
        let file = crate::infrastructure::audio::open_regular_file(&directory, audio_name)?;
        let proof = Proof::from_file(&file)?;
        let installed = open_exact(&directory, audio_name, &proof, false)?.ok_or(ReadChanged)?;
        let placement = Placement {
            directory: &directory,
            target: audio_name,
            stage: &directory,
            slot: &self.name,
        };
        ensure!(
            placement.cleanup(&installed, &self.staged, verify_audio)?,
            ReadChanged
        );
        Ok(())
    }
}

impl WriteLyric {
    pub(crate) fn contribution(&self) -> (&str, &str) {
        (&self.input.suffix, &self.input.path)
    }

    pub(crate) fn locked_write(
        &self,
        root: &Path,
        audio: &str,
        ancestors: &[DirectoryId],
    ) -> Result<LockedWrite> {
        match &self.state {
            State::Planned(_) => Ok(LockedWrite::Skip),
            State::Published { .. } | State::Present(_) => Ok(LockedWrite::Reconcile),
            State::Staged { name, staged, .. } => {
                let (directory, _) = open_parent(root, audio)?;
                activity::lock_move_directory(&directory)?;
                ensure!(directory.ancestors == ancestors, ReadChanged);
                // The exchange may have completed before its acknowledgement.
                // Let published-only advance prove both names in that case.
                if open_exact(&directory, name, staged, false)?.is_none() {
                    return Ok(LockedWrite::Reconcile);
                }
                Ok(LockedWrite::Discard(LyricStage {
                    name: name.clone(),
                    staged: staged.clone(),
                }))
            }
        }
    }

    pub(crate) fn prepare(
        root: &Path,
        audio: &str,
        suffix: &str,
        selected: &Input,
        replaced: Option<&Input>,
        copied: Option<&CopyProof>,
    ) -> Result<Self> {
        let (directory, audio_name) = open_parent(root, audio)?;
        let name = format!("{}{suffix}", stem(audio_name));
        ensure!(
            matches(audio_name, &name) && super::super::valid_name(&name),
            "invalid archive lyric output"
        );
        ensure!(
            owners(&directory, &name)? == [audio_name],
            "archive lyric destination is shared"
        );
        let (name, aliases) = existing_name(root, &directory, audio, audio_name, &name)?;
        let state = match stat(&directory, &name)? {
            None => State::Planned(None),
            Some(entry) => {
                ensure!(
                    entry.st_nlink == 1,
                    "archive lyric destination has another hard link"
                );
                let current = read_text(&directory, &name)?.0.proof;
                if current.digest == selected.proof.digest {
                    State::Present(current)
                } else {
                    ensure!(
                        aliases.is_empty(),
                        "A lyric replacement would leave other physical names with the old content"
                    );
                    let old = replaced.context("archive lyric destination is occupied")?;
                    let authorized = if let Some(copy) = copied {
                        copy.copied_lyric(&name, &old.path).is_some_and(|output| {
                            output.identity == current.identity
                                && !output.identity.same_file(&old.proof.identity)
                                && current.digest == old.proof.digest
                                && current.physical == output.physical_identity
                        })
                    } else {
                        old.proof.matches(&current, true)
                    };
                    ensure!(
                        authorized,
                        "archive lyric destination is occupied by an unverified file"
                    );
                    State::Planned(Some(current))
                }
            }
        };
        Ok(Self {
            name,
            input: selected.clone(),
            state,
            aliases,
        })
    }

    pub(crate) fn advance(
        &mut self,
        root: &Path,
        audio: &str,
        audio_identity: &FileIdentity,
        ancestors: &[DirectoryId],
        published_only: bool,
        before_publish: &impl Fn() -> Result<()>,
    ) -> Result<bool> {
        let (directory, audio_name) = open_parent(root, audio)?;
        activity::lock_move_directory(&directory)?;
        let current_output = || -> Result<()> {
            ensure!(
                directory.ancestors == ancestors
                    && open_parent(root, audio)?.0.ancestors == ancestors
                    && stat(&directory, audio_name)?
                        .as_ref()
                        .and_then(FileIdentity::of)
                        .as_ref()
                        == Some(audio_identity)
                    && owners(&directory, &self.name)? == [audio_name]
                    && existing_name(root, &directory, audio, audio_name, &self.name)?
                        == (self.name.clone(), self.aliases.clone()),
                ReadChanged
            );
            Ok(())
        };
        current_output()?;
        let placement = |slot| Placement {
            directory: &directory,
            target: &self.name,
            stage: &directory,
            slot,
        };
        match &self.state {
            State::Present(proof) => {
                ensure!(
                    open_exact(&directory, &self.name, proof, false)?.is_some(),
                    ReadChanged
                );
                Ok(true)
            }
            State::Published {
                output,
                name,
                displaced,
            } => {
                let installed =
                    open_exact(&directory, &self.name, output, false)?.ok_or(ReadChanged)?;
                if let Some(old) = displaced {
                    ensure!(
                        placement(name).cleanup(&installed, old, current_output)?,
                        ReadChanged
                    );
                }
                Ok(true)
            }
            State::Planned(prior) => {
                ensure!(!published_only, "archive lyric has not been published");
                ensure!(
                    self.input.proof.matches_content(&self.input.bytes),
                    ReadChanged
                );
                let name = format!(".musicdrawer-{}.tmp", Uuid::new_v4());
                let staged = write_stage(&directory, &name, &self.input.bytes, None)?;
                self.state = State::Staged {
                    prior: prior.clone(),
                    name,
                    staged,
                };
                Ok(false)
            }
            State::Staged {
                prior,
                name,
                staged,
            } => {
                let path = relative_path(
                    audio.rsplit_once('/').map_or("", |(parent, _)| parent),
                    &self.name,
                );
                let result = placement(name).publish(
                    staged,
                    prior.as_ref().map_or(Target::Vacant, Target::Replace),
                    published_only,
                    before_publish,
                    current_output,
                    Some(activity::publishing(&path)),
                )?;
                match result {
                    Outcome::Published { output, displaced } => {
                        // Persist both post-exchange versions before removing the old lyric.
                        self.state = State::Published {
                            name: name.clone(),
                            output: output.proof,
                            displaced: displaced.map(|file| file.proof),
                        };
                        Ok(false)
                    }
                    Outcome::Unpublished => anyhow::bail!("archive lyric has not been published"),
                    Outcome::Unverified(reason) => Err(PublicationUnverified(reason).into()),
                    Outcome::Pending(reason) => {
                        Err(anyhow::Error::new(ReadChanged).context(reason))
                    }
                    _ => Err(ReadChanged.into()),
                }
            }
        }
    }

    pub(crate) fn receipt(&self) -> Result<Receipt> {
        let (proof, changed, replaced) = match &self.state {
            State::Published {
                output, displaced, ..
            } => (
                output,
                true,
                displaced.as_ref().map(|old| old.identity.clone()),
            ),
            State::Present(proof) => (proof, false, None),
            _ => anyhow::bail!("archive lyric has not been confirmed"),
        };
        Ok(Receipt {
            name: self.name.clone(),
            proof: proof.clone(),
            changed,
            replaced,
            aliases: self.aliases.clone(),
        })
    }
}

fn aliases_for(audio: &str, suffix: &str, aliases: &[AliasProof]) -> Vec<AliasProof> {
    aliases
        .iter()
        .filter(|alias| lyric_suffix_key(audio, &alias.name).as_deref() == Some(suffix))
        .cloned()
        .collect()
}

fn existing_name(
    root: &Path,
    directory: &PinnedDirectory,
    path: &str,
    audio: &str,
    proposed: &str,
) -> Result<(String, Vec<AliasProof>)> {
    let suffix = lyric_suffix_key(audio, proposed).context("invalid archive lyric suffix")?;
    let (names, aliases) = select(root, path, directory, &|_| false)?;
    let name = names
        .into_iter()
        .find(|name| lyric_suffix_key(audio, name).as_ref() == Some(&suffix))
        .unwrap_or_else(|| proposed.to_owned());
    Ok((name, aliases_for(audio, &suffix, &aliases)))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Receipt {
    name: String,
    proof: Proof,
    pub changed: bool,
    replaced: Option<FileIdentity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<AliasProof>,
}

impl Receipt {
    pub(crate) fn replacement(
        &self,
        audio: &str,
        target: &str,
        original: &FileIdentity,
    ) -> Option<&FileIdentity> {
        let parent = audio.rsplit_once('/').map_or("", |(parent, _)| parent);
        (self.replaced.as_ref() == Some(original) && relative_path(parent, &self.name) == target)
            .then_some(&self.proof.identity)
    }

    pub(crate) fn verify(&self, root: &Path, audio: &str) -> Result<()> {
        let (directory, audio_name) = open_parent(root, audio)?;
        ensure!(
            owners(&directory, &self.name)? == [audio_name]
                && existing_name(root, &directory, audio, audio_name, &self.name)?
                    == (self.name.clone(), self.aliases.clone())
                && open_exact(&directory, &self.name, &self.proof, false)?.is_some(),
            ReadChanged
        );
        Ok(())
    }
}

mod base64_bytes {
    use base64::{Engine, display::Base64Display, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Base64Display::new(bytes, &STANDARD))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD
            .decode(encoded.as_bytes())
            .map_err(D::Error::custom)
    }
}
