use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
};

use anyhow::{Context, ensure};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::*;
use crate::infrastructure::filesystem::{
    DirectoryId, FileIdentity, album_copy::CopyProof, open_parent, relative_path,
};
use crate::{
    domain::lyrics::{LyricAnalysis, LyricCarrier, LyricGroup, analyze_bytes},
    infrastructure::{
        discovery::{self, ReadChanged},
        filesystem::activity,
    },
};

const TEXT_LIMIT: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Proof {
    identity: FileIdentity,
    changed: (i64, i64),
    digest: [u8; 32],
}

impl Proof {
    fn same_content(&self, other: &Self) -> bool {
        self.identity == other.identity && self.digest == other.digest
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Input {
    pub path: String,
    pub suffix: String,
    #[serde(with = "base64_bytes")]
    bytes: Vec<u8>,
    proof: Proof,
    #[serde(default)]
    physical: String,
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
            physical: self.physical.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SourceProof {
    path: String,
    suffix: String,
    proof: Proof,
    physical: String,
}

impl SourceProof {
    pub(crate) fn verify(&self, root: &Path, audio: &str, relocated: bool) -> Result<()> {
        let (directory, audio_name) = open_parent(root, audio)?;
        let name = if relocated {
            lyric_names(&directory, audio_name)?
                .into_iter()
                .find(|name| {
                    lyric_suffix(audio_name, name)
                        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(&self.suffix))
                })
                .ok_or(ReadChanged)?
        } else {
            self.path.rsplit('/').next().ok_or(ReadChanged)?.to_owned()
        };
        ensure!(owners(&directory, &name)? == [audio_name], ReadChanged);
        let (current, _) = read_entry(&directory, &name)?;
        ensure!(
            physical_identity(&directory, &name, &current)? == self.physical
                && if relocated {
                    current.same_content(&self.proof)
                } else {
                    current == self.proof
                },
            ReadChanged
        );
        Ok(())
    }
}

fn open(directory: &PinnedDirectory, name: &str) -> Result<File> {
    Ok(File::from(fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn stamp(file: &File) -> Result<(FileIdentity, (i64, i64))> {
    let identity = FileIdentity::from_file(file)?;
    let meta = file.metadata()?;
    Ok((identity, (meta.ctime(), meta.ctime_nsec())))
}

fn read(file: &File) -> Result<(Proof, Vec<u8>)> {
    let prior = stamp(file)?;
    ensure!(
        prior.0.size <= TEXT_LIMIT,
        "archive lyrics exceed the read limit"
    );
    let mut bytes = Vec::new();
    file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        stamp(file)? == prior && bytes.len() as u64 == prior.0.size,
        ReadChanged
    );
    Ok((
        Proof {
            identity: prior.0,
            changed: prior.1,
            digest: *blake3::hash(&bytes).as_bytes(),
        },
        bytes,
    ))
}

fn read_entry(directory: &PinnedDirectory, name: &str) -> Result<(Proof, Vec<u8>)> {
    let file = activity::guard_for_removal(open(directory, name)?)?;
    let result = read(file.file())?;
    ensure!(
        stamp(&open(directory, name)?)? == (result.0.identity.clone(), result.0.changed),
        ReadChanged
    );
    Ok(result)
}

fn physical_identity(directory: &PinnedDirectory, name: &str, proof: &Proof) -> Result<String> {
    let file = open(directory, name)?;
    ensure!(
        stamp(&file)? == (proof.identity.clone(), proof.changed),
        ReadChanged
    );
    discovery::physical_identity(&file, &proof.identity)
}

/// Only exact, exclusively owned lyrics can be sourced by archive assembly.
pub(crate) fn observe(root: &Path, path: &str) -> Result<(Vec<Input>, bool)> {
    let (directory, audio) = open_parent(root, path)?;
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let names = lyric_names(&directory, audio)?;
    let mut inputs = Vec::new();
    let mut protected = false;
    for name in &names {
        let Some(entry) = stat(&directory, name)? else {
            return Err(ReadChanged.into());
        };
        if FileIdentity::of(&entry).is_none()
            || entry.st_nlink != 1
            || entry.st_size as u64 > TEXT_LIMIT
            || owners(&directory, name)? != [audio]
        {
            protected = true;
            continue;
        }
        let (proof, bytes) = read_entry(&directory, name)?;
        let suffix = lyric_suffix(audio, name)
            .context("invalid archive lyric suffix")?
            .to_owned();
        inputs.push(Input {
            path: relative_path(parent, name),
            suffix,
            bytes,
            physical: physical_identity(&directory, name, &proof)?,
            proof,
        });
    }
    ensure!(
        open_parent(root, path)?.0.ancestors == directory.ancestors
            && lyric_names(&directory, audio)? == names,
        ReadChanged
    );
    Ok((inputs, protected))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WriteLyric {
    name: String,
    input: Input,
    state: State,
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
        replaced: Option<FileIdentity>,
    },
    Present(Proof),
}

impl WriteLyric {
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
        let name = existing_name(&directory, audio_name, &name)?;
        let state = match stat(&directory, &name)? {
            None => State::Planned(None),
            Some(entry) => {
                ensure!(
                    entry.st_nlink == 1,
                    "archive lyric destination has another hard link"
                );
                let (current, _) = read_entry(&directory, &name)?;
                if current.digest == selected.proof.digest {
                    State::Present(current)
                } else {
                    let old = replaced.context("archive lyric destination is occupied")?;
                    let authorized = if let Some(copy) = copied {
                        let entry = open(&directory, &name)?;
                        copy.copied_lyric(&name, &old.path).is_some_and(|output| {
                            output.identity == current.identity
                                && !output.identity.same_file(&old.proof.identity)
                                && current.digest == old.proof.digest
                                && discovery::physical_identity(&entry, &current.identity)
                                    .is_ok_and(|physical| physical == output.physical_identity)
                        })
                    } else {
                        current.same_content(&old.proof)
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
                    && existing_name(&directory, audio_name, &self.name)? == self.name,
                ReadChanged
            );
            Ok(())
        };
        current_output()?;
        match &self.state {
            State::Present(_) | State::Published { .. } => Ok(true),
            State::Planned(prior) => {
                ensure!(!published_only, "archive lyric has not been published");
                let name = format!(".musicdrawer-{}.tmp", Uuid::new_v4());
                let mut file = File::from(fs::openat(
                    &directory,
                    name.as_str(),
                    OFlags::WRONLY
                        | OFlags::NOFOLLOW
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::CLOEXEC,
                    Mode::from_raw_mode(0o644),
                )?);
                file.write_all(&self.input.bytes)?;
                file.sync_all()?;
                fs::fsync(&directory)?;
                let (staged, _) = read_entry(&directory, &name)?;
                ensure!(
                    staged.identity == FileIdentity::from_file(&file)?
                        && staged.digest == self.input.proof.digest,
                    ReadChanged
                );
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
                let publication = activity::publishing(&path);
                let before = stat(&directory, &self.name)?;
                let placed =
                    before.as_ref().and_then(FileIdentity::of).as_ref() == Some(&staged.identity);
                if !placed {
                    ensure!(!published_only, "archive lyric has not been published");
                    ensure!(read_entry(&directory, name)?.0 == *staged, ReadChanged);
                    match prior {
                        Some(prior) => {
                            ensure!(read_entry(&directory, &self.name)?.0 == *prior, ReadChanged)
                        }
                        None => ensure!(stat(&directory, &self.name)?.is_none(), ReadChanged),
                    }
                    before_publish()?;
                    current_output()?;
                    fs::renameat_with(
                        &directory,
                        name.as_str(),
                        &directory,
                        self.name.as_str(),
                        if prior.is_some() {
                            RenameFlags::EXCHANGE
                        } else {
                            RenameFlags::NOREPLACE
                        },
                    )?;
                }
                let (output, _) = read_entry(&directory, &self.name)?;
                ensure!(output.same_content(staged), ReadChanged);
                if let Some(entry) = stat(&directory, name)? {
                    let old = prior.as_ref().context("unrecognized archive lyric stage")?;
                    let displaced = read_entry(&directory, name);
                    if !displaced
                        .as_ref()
                        .is_ok_and(|(found, _)| old.same_content(found))
                    {
                        // Restore an exchanged foreign occupant and keep the proof for review.
                        if !placed
                            && stat(&directory, name)?
                                .as_ref()
                                .map(activity::EntryStamp::of)
                                == Some(activity::EntryStamp::of(&entry))
                            && read_entry(&directory, &self.name)?.0 == output
                        {
                            fs::renameat_with(
                                &directory,
                                name.as_str(),
                                &directory,
                                self.name.as_str(),
                                RenameFlags::EXCHANGE,
                            )?;
                            fs::fsync(&directory)?;
                        }
                        return Err(ReadChanged.into());
                    }
                    let (displaced, _) = displaced?;
                    ensure!(read_entry(&directory, name)?.0 == displaced, ReadChanged);
                    fs::unlinkat(&directory, name.as_str(), AtFlags::empty())?;
                }
                fs::fsync(&directory)?;
                current_output()?;
                if !placed
                    && let Ok(Some(after)) = stat(&directory, &self.name)
                    && FileIdentity::of(&after).as_ref() == Some(&output.identity)
                    && activity::EntryStamp::of(&after).change_time() == output.changed
                {
                    publication.confirm(
                        before.as_ref().map(activity::EntryStamp::of),
                        Some(activity::EntryStamp::of(&after)),
                    );
                }
                self.state = State::Published {
                    output,
                    replaced: prior.as_ref().map(|old| old.identity.clone()),
                };
                Ok(false)
            }
        }
    }

    pub(crate) fn receipt(&self) -> Result<Receipt> {
        let (proof, changed, replaced) = match &self.state {
            State::Published { output, replaced } => (output, true, replaced.clone()),
            State::Present(proof) => (proof, false, None),
            _ => anyhow::bail!("archive lyric has not been confirmed"),
        };
        Ok(Receipt {
            name: self.name.clone(),
            proof: proof.clone(),
            changed,
            replaced,
        })
    }
}

fn existing_name(directory: &PinnedDirectory, audio: &str, proposed: &str) -> Result<String> {
    let expected = stem_key(proposed);
    let mut matching = lyric_names(directory, audio)?
        .into_iter()
        .filter(|name| stem_key(name) == expected);
    let name = matching.next().unwrap_or_else(|| proposed.to_owned());
    ensure!(
        matching.next().is_none(),
        "multiple lyrics occupy the archive destination"
    );
    Ok(name)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Receipt {
    name: String,
    proof: Proof,
    pub changed: bool,
    replaced: Option<FileIdentity>,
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
                && existing_name(&directory, audio_name, &self.name)? == self.name
                && read_entry(&directory, &self.name)?.0 == self.proof,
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
