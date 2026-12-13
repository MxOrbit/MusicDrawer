use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};
use crate::infrastructure::{audio::is_music, discovery};

use super::activity::{FileGuard, GuardResult, MoveBusy, WriteEvidence, try_guard};
use super::lyrics::{has_other_audio, lyric_names};
use super::{
    FileIdentity, PinnedDirectory, archive, denied_path, lock_move_path, open_directory,
    relative_path, reopen_observed, split_path, stat,
};

#[derive(Debug)]
pub(crate) enum Outcome {
    Verified {
        identity: FileIdentity,
        changed: bool,
    },
    Incomplete {
        identity: FileIdentity,
        error: anyhow::Error,
    },
    Unpublished,
    Conflict(anyhow::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CopyFileProof {
    pub identity: FileIdentity,
    pub physical_identity: String,
}

impl CopyFileProof {
    fn from_file(file: &File, identity: FileIdentity) -> Result<Self> {
        let physical_identity = discovery::physical_identity(file, &identity)?;
        Ok(Self {
            identity,
            physical_identity,
        })
    }

    fn matches(&self, file: &CheckedFile) -> Result<bool> {
        Ok(self.identity == file.identity
            && self.physical_identity
                == discovery::physical_identity(file.guard.file(), &file.identity)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CopyProof {
    pub audio: CopyFileProof,
    pub lyrics: Option<CopyFileProof>,
}

pub(crate) struct ProofContext<'a> {
    pub previous: Option<&'a CopyProof>,
    /// Trusted inventory identity for the exact destination of a normal rerun.
    pub preexisting_audio: Option<&'a str>,
    /// Durably save the complete receipt before returning.
    pub save: &'a mut dyn FnMut(&CopyProof) -> Result<()>,
}

#[derive(Debug)]
struct CopyConflict(anyhow::Error);

impl std::fmt::Display for CopyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for CopyConflict {}

/// Copy audio and its exclusive lyric sidecar after saving the verified
/// staged identities. Existing outputs must match the saved proof or the
/// caller's trusted inventory identity.
pub(crate) fn ensure_recorded(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    anchor: &str,
    destination: &str,
    evidence: Option<&mut WriteEvidence>,
    receipt: ProofContext<'_>,
) -> Result<Outcome> {
    ensure_with(
        root,
        source,
        expected,
        anchor,
        destination,
        (evidence, receipt),
        |stage, slot, target, name| {
            fs::renameat_with(stage, slot, target, name, RenameFlags::NOREPLACE)
        },
    )
}

/// Verify a visible copy for terminal job recovery without creating folders,
/// copying audio, or filling a missing sidecar.
pub(crate) fn reconcile(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    anchor: &str,
    destination: &str,
    proof: &CopyProof,
) -> Result<Outcome> {
    copy_outcome((|| {
        validate_paths(root, source, destination)?;
        let (parent, name) = split_path(destination).context("invalid copy target")?;
        let _ = archive::suffix(anchor, parent).map_err(CopyConflict)?;
        let target = match open_directory(root, parent) {
            Ok(dir) => dir,
            Err(error) if denied_path(&error) => return Ok(Outcome::Unpublished),
            Err(error) => return Err(error),
        };
        if stat(&target, name)?.is_none() {
            return Ok(Outcome::Unpublished);
        }
        lock_move_path(&target, parent)?;
        let audio = CheckedFile::open(root, destination, Some(&proof.audio.identity))?;
        ensure!(
            !audio.identity.same_file(expected) && proof.audio.matches(&audio)?,
            CopyConflict(anyhow!(
                "Album copy {destination:?} does not match the saved publication proof"
            ))
        );

        let names = lyric_names(&target, name)?;
        let lyric = match (&proof.lyrics, names.as_slice()) {
            (None, []) => Ok(None),
            (Some(expected), [lyric_name]) => (|| {
                let path = relative_path(parent, lyric_name);
                let file = CheckedFile::open(root, &path, Some(&expected.identity))?;
                ensure!(
                    expected.matches(&file)? && !has_other_audio(&target, name)?,
                    CopyConflict(anyhow!(
                        "Lyric copy {path:?} does not match the saved publication proof"
                    ))
                );
                Ok(Some(file))
            })(),
            (Some(_), []) => Err(CopyConflict(anyhow!(
                "Lyric copy for {destination:?} was not published"
            ))
            .into()),
            _ => Err(CopyConflict(anyhow!(
                "Unexpected lyric sidecars at the destination of {destination:?}: {names:?}"
            ))
            .into()),
        };
        fs::fsync(&target).with_context(|| format!("Sync album copy directory {parent:?}"))?;
        reopen_observed(root, parent, &target.ancestors)?.map_err(CopyConflict)?;
        audio.recheck()?;
        ensure!(
            lyric_names(&target, name)? == names,
            CopyConflict(anyhow!(
                "Lyric entries for {destination:?} changed during recovery"
            ))
        );
        match lyric {
            Ok(file) => {
                if let Some(file) = file {
                    file.recheck()?;
                }
                Ok(Outcome::Verified {
                    identity: audio.identity,
                    changed: false,
                })
            }
            Err(error) if error.is::<CopyConflict>() => Ok(Outcome::Incomplete {
                identity: audio.identity,
                error,
            }),
            Err(error) => Err(error),
        }
    })())
}

fn ensure_with(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    anchor: &str,
    destination: &str,
    (mut evidence, receipt): (Option<&mut WriteEvidence>, ProofContext<'_>),
    publish: impl Fn(&PinnedDirectory, &str, &PinnedDirectory, &str) -> rustix::io::Result<()>,
) -> Result<Outcome> {
    let result = (|| {
        validate_paths(root, source, destination)?;
        let (source_parent, source_name) = split_path(source).context("invalid copy source")?;
        let (target_parent, target_name) =
            split_path(destination).context("invalid copy target")?;
        let parts = archive::suffix(anchor, target_parent).map_err(CopyConflict)?;
        let source_dir = open_directory(root, source_parent).map_err(path_error)?;
        lock_move_path(&source_dir, source_parent)?;
        let audio = CheckedFile::open(root, source, Some(expected))?;
        let sidecar = SourceLyrics::inspect(&source_dir, source_name)?;
        let source_lyric = match sidecar.exclusive() {
            Some(name) => Some(CheckedFile::open(
                root,
                &relative_path(source_parent, name),
                None,
            )?),
            None => None,
        };
        let lyric_name = Path::new(target_name).with_extension("lrc");
        let lyric_name = lyric_name.to_str().context("invalid copy lyric name")?;
        ensure!(
            source_lyric.is_none() || path_fits(root, &relative_path(target_parent, lyric_name)),
            CopyConflict(anyhow!(
                "Lyric destination for {destination:?} exceeds path limits"
            ))
        );
        let target_dir = open_target(root, anchor, parts, &source_dir, evidence.as_deref_mut())?;
        if target_dir.id() != source_dir.id() {
            lock_move_path(&target_dir, target_parent)?;
        }
        let mut audio_copy = CopyEntry::inspect(
            root,
            &target_dir,
            target_parent,
            target_name,
            audio,
            "audio",
        )?;
        if let Some(output) = &audio_copy.output {
            let authenticated = match receipt.previous {
                Some(previous) => previous.audio.matches(output)?,
                None => receipt.preexisting_audio.is_some_and(|known| {
                    discovery::physical_identity(output.guard.file(), &output.identity)
                        .is_ok_and(|observed| observed == known)
                }),
            };
            ensure!(
                authenticated,
                CopyConflict(anyhow!(
                    "Existing audio at {destination:?} has no matching copy proof or trusted inventory identity"
                ))
            );
        }
        let target_lyrics = lyric_names(&target_dir, target_name)?;
        let mut lyric_copy = match (source_lyric, target_lyrics.as_slice()) {
            (None, []) => None,
            (Some(lyric), []) => Some(CopyEntry::inspect(
                root,
                &target_dir,
                target_parent,
                lyric_name,
                lyric,
                "lyrics",
            )?),
            (Some(lyric), [existing]) => Some(CopyEntry::inspect(
                root,
                &target_dir,
                target_parent,
                existing,
                lyric,
                "lyrics",
            )?),
            _ => return Err(CopyConflict(anyhow!(
                "Unexpected lyric sidecars at the destination of {destination:?}: {target_lyrics:?}"
            ))
            .into()),
        };
        if let Some(output) = lyric_copy.as_ref().and_then(|copy| copy.output.as_ref()) {
            let authenticated = match receipt.previous {
                Some(previous) => match &previous.lyrics {
                    Some(lyric) => lyric.matches(output)?,
                    None => false,
                },
                // A normal rerun verified the registered audio above. Its
                // exclusive lyric was opened and compared against the source.
                None => audio_copy.output.is_some(),
            };
            ensure!(
                authenticated,
                CopyConflict(anyhow!(
                    "Existing lyrics at {:?} have no matching copy proof",
                    output.path
                ))
            );
        }

        let check = |audio: &CopyEntry, lyric: Option<&CopyEntry>| -> Result<()> {
            reopen_observed(root, source_parent, &source_dir.ancestors)?.map_err(CopyConflict)?;
            reopen_observed(root, target_parent, &target_dir.ancestors)?.map_err(CopyConflict)?;
            audio.recheck()?;
            if let Some(lyric) = lyric {
                lyric.recheck()?;
            }
            let expected_lyric = lyric
                .filter(|copy| copy.output.is_some())
                .map(|copy| copy.name);
            ensure!(
                SourceLyrics::inspect(&source_dir, source_name)? == sidecar,
                CopyConflict(anyhow!("Lyric ownership changed at {source:?}"))
            );
            ensure!(
                !has_other_audio(&target_dir, target_name)?
                    && lyric_names(&target_dir, target_name)?
                        .iter()
                        .map(String::as_str)
                        .eq(expected_lyric),
                CopyConflict(anyhow!(
                    "Audio or lyric stem already in use at {destination:?}"
                ))
            );
            Ok(())
        };
        check(&audio_copy, lyric_copy.as_ref())?;
        let changed = audio_copy.output.is_none()
            || lyric_copy
                .as_ref()
                .is_some_and(|lyric| lyric.output.is_none());
        if changed {
            let mut stage = Stage::create(&target_dir)?;
            let audio_stage = stage.write(&audio_copy)?;
            let lyric_stage = lyric_copy
                .as_ref()
                .map(|lyric| stage.write(lyric))
                .transpose()?
                .flatten();
            fs::fsync(&stage.directory).context("Sync album copy staging directory")?;
            check(&audio_copy, lyric_copy.as_ref())?;
            let proof = CopyProof {
                audio: audio_copy.ready_proof(&stage, audio_stage)?,
                lyrics: lyric_copy
                    .as_ref()
                    .map(|lyric| lyric.ready_proof(&stage, lyric_stage))
                    .transpose()?,
            };
            (receipt.save)(&proof).context("Save staged album copy publication proof")?;
            check(&audio_copy, lyric_copy.as_ref())?;
            if let Some(index) = audio_stage {
                audio_copy.promote(
                    root,
                    &stage,
                    index,
                    &proof.audio,
                    &publish,
                    evidence.as_deref_mut(),
                )?;
            }
            if let Some((lyric, index)) = lyric_copy.as_mut().zip(lyric_stage) {
                check(&audio_copy, Some(lyric))?;
                let proof = proof
                    .lyrics
                    .as_ref()
                    .context("missing staged lyric proof")?;
                lyric.promote(root, &stage, index, proof, &publish, evidence)?;
            }
        } else if receipt.previous.is_none() {
            let proof = CopyProof {
                audio: audio_copy.output_proof()?,
                lyrics: lyric_copy
                    .as_ref()
                    .map(CopyEntry::output_proof)
                    .transpose()?,
            };
            (receipt.save)(&proof).context("Save verified existing album copy proof")?;
        }
        fs::fsync(&target_dir)
            .with_context(|| format!("Sync album copy directory {target_parent:?}"))?;
        check(&audio_copy, lyric_copy.as_ref())?;
        let identity = audio_copy
            .output
            .context("copy audio was not published")?
            .identity;
        Ok(Outcome::Verified { identity, changed })
    })();
    copy_outcome(result)
}

fn copy_outcome(result: Result<Outcome>) -> Result<Outcome> {
    match result {
        Err(error) => match error.downcast::<CopyConflict>() {
            Ok(conflict) => Ok(Outcome::Conflict(conflict.0)),
            Err(error) => Err(error),
        },
        ok => ok,
    }
}

fn validate_paths(root: &Path, source: &str, destination: &str) -> Result<()> {
    ensure!(
        valid_path(root, source)
            && valid_path(root, destination)
            && source != destination
            && Path::new(source)
                .extension()
                .zip(Path::new(destination).extension())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)),
        CopyConflict(anyhow!(
            "Invalid audio copy from {source:?} to {destination:?}"
        ))
    );
    Ok(())
}

fn path_fits(root: &Path, path: &str) -> bool {
    path.split('/')
        .all(|part| part.len() <= MAX_COMPONENT_BYTES)
        && root.join(path).as_os_str().len() <= MAX_PATH_BYTES
}

fn valid_path(root: &Path, path: &str) -> bool {
    split_path(path).is_some() && is_music(Path::new(path)) && path_fits(root, path)
}

fn path_error(error: anyhow::Error) -> anyhow::Error {
    if denied_path(&error) {
        CopyConflict(error).into()
    } else {
        error
    }
}

fn open_target<'a>(
    root: &Path,
    anchor: &str,
    parts: impl Iterator<Item = &'a str>,
    source: &PinnedDirectory,
    mut evidence: Option<&mut WriteEvidence>,
) -> Result<PinnedDirectory> {
    let mut dir = open_directory(root, anchor).map_err(path_error)?;
    let root_depth = root.iter().count();
    ensure!(
        dir.ancestors[..root_depth] == source.ancestors[..root_depth],
        CopyConflict(anyhow!("Music root changed while resolving album copy"))
    );
    let mut parent = anchor.to_owned();
    for part in parts {
        let next = relative_path(&parent, part);
        let created = if stat(&dir, part)?.is_none() {
            if dir.id() != source.id() {
                lock_move_path(&dir, &parent)?;
            }
            reopen_observed(root, &parent, &dir.ancestors)?.map_err(CopyConflict)?;
            let before = evidence.as_ref().and_then(|_| fs::fstat(&dir).ok());
            match fs::mkdirat(&dir, part, Mode::from_raw_mode(0o777)) {
                Ok(()) => before.and_then(|before| {
                    stat(&dir, part).ok().flatten().map(|entry| (before, entry))
                }),
                Err(Errno::EXIST) => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Create album copy directory {next:?}"));
                }
            }
        } else {
            None
        };
        // A prior attempt may have created this component just before interruption.
        fs::fsync(&dir).with_context(|| format!("Sync parent of album copy directory {next:?}"))?;
        dir.descend(OsStr::new(part)).map_err(path_error)?;
        if let Some((before, entry)) = created
            && let Some(evidence) = &mut evidence
            && fs::fstat(&dir)
                .is_ok_and(|opened| opened.st_dev == entry.st_dev && opened.st_ino == entry.st_ino)
        {
            evidence.created_directory(next.clone(), &parent, &before, &entry);
        }
        parent = next;
    }
    Ok(dir)
}

#[derive(PartialEq, Eq)]
struct SourceLyrics {
    names: Vec<String>,
    shared: bool,
}

impl SourceLyrics {
    fn inspect(dir: &PinnedDirectory, audio: &str) -> Result<Self> {
        let names = lyric_names(dir, audio)?;
        ensure!(
            names.len() <= 1,
            CopyConflict(anyhow!(
                "Multiple lyric sidecars match {audio:?}: {names:?}"
            ))
        );
        let shared = !names.is_empty() && has_other_audio(dir, audio)?;
        Ok(Self { names, shared })
    }

    fn exclusive(&self) -> Option<&str> {
        self.names
            .first()
            .filter(|_| !self.shared)
            .map(String::as_str)
    }
}

struct CheckedFile {
    path: String,
    guard: FileGuard,
    identity: FileIdentity,
}

impl CheckedFile {
    fn open(root: &Path, path: &str, expected: Option<&FileIdentity>) -> Result<Self> {
        let guard = match try_guard(root, path, expected)? {
            GuardResult::Ready(guard) => guard,
            GuardResult::Changed => {
                return Err(
                    CopyConflict(anyhow!("File {path:?} is missing, unsafe, or changed")).into(),
                );
            }
            GuardResult::Busy => {
                return Err(anyhow!(MoveBusy).context(format!("Read album copy file {path:?}")));
            }
        };
        let entry = fs::fstat(guard.file())?;
        ensure!(
            entry.st_nlink == 1,
            CopyConflict(anyhow!("File {path:?} is hard linked"))
        );
        let identity = FileIdentity::of(&entry).context("copy input is not regular")?;
        let checked = Self {
            path: path.into(),
            guard,
            identity,
        };
        checked.recheck()?;
        Ok(checked)
    }

    fn recheck(&self) -> Result<()> {
        ensure!(
            self.guard.recheck()?,
            CopyConflict(anyhow!("File {:?} changed during album copy", self.path))
        );
        Ok(())
    }
}

struct CopyEntry<'a> {
    name: &'a str,
    slot: &'static str,
    path: String,
    input: CheckedFile,
    output: Option<CheckedFile>,
}

impl<'a> CopyEntry<'a> {
    fn inspect(
        root: &Path,
        directory: &PinnedDirectory,
        parent: &str,
        name: &'a str,
        input: CheckedFile,
        slot: &'static str,
    ) -> Result<Self> {
        let path = relative_path(parent, name);
        let output = match stat(directory, name)? {
            None => None,
            Some(entry) => {
                let expected = FileIdentity::of(&entry).ok_or_else(|| {
                    CopyConflict(anyhow!(
                        "Existing copy destination {path:?} is not a regular file"
                    ))
                })?;
                let file = CheckedFile::open(root, &path, Some(&expected))?;
                ensure!(
                    !input.identity.same_file(&file.identity) && same_bytes(&input, &file)?,
                    CopyConflict(anyhow!(
                        "Existing copy destination {path:?} conflicts with {:?}",
                        input.path
                    ))
                );
                Some(file)
            }
        };
        Ok(Self {
            name,
            slot,
            path,
            input,
            output,
        })
    }

    fn recheck(&self) -> Result<()> {
        self.input.recheck()?;
        if let Some(output) = &self.output {
            output.recheck()?;
        }
        Ok(())
    }

    fn output_proof(&self) -> Result<CopyFileProof> {
        let output = self
            .output
            .as_ref()
            .context("missing verified album copy")?;
        CopyFileProof::from_file(output.guard.file(), output.identity.clone())
    }

    fn ready_proof(&self, stage: &Stage<'_>, index: Option<usize>) -> Result<CopyFileProof> {
        match index {
            Some(index) => stage.proof(index, &self.path),
            None => self.output_proof(),
        }
    }

    fn promote(
        &mut self,
        root: &Path,
        stage: &Stage,
        index: usize,
        proof: &CopyFileProof,
        publish: impl Fn(&PinnedDirectory, &str, &PinnedDirectory, &str) -> rustix::io::Result<()>,
        evidence: Option<&mut WriteEvidence>,
    ) -> Result<()> {
        let staged = &stage.files[index];
        ensure!(
            stage.proof(index, &self.path)? == *proof,
            CopyConflict(anyhow!(
                "Album copy staging identity changed for {:?}",
                self.path
            ))
        );
        match publish(&stage.directory, staged.slot, stage.parent, self.name) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                return Err(CopyConflict(anyhow!(Errno::EXIST).context(format!(
                    "Copy destination {:?} appeared before publication",
                    self.path
                )))
                .into());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Publish album copy {:?}", self.path));
            }
        }
        let output = CheckedFile::open(root, &self.path, Some(&proof.identity))?;
        ensure!(
            proof.matches(&output)?,
            CopyConflict(anyhow!(
                "Published album copy {:?} does not match the saved proof",
                self.path
            ))
        );
        if let Some(evidence) = evidence {
            evidence.copied_file(&self.path, &output.identity);
        }
        self.output = Some(output);
        fs::fsync(stage.parent)
            .with_context(|| format!("Sync directory after copying {:?}", self.path))?;
        Ok(())
    }
}

fn same_bytes(source: &CheckedFile, target: &CheckedFile) -> Result<bool> {
    if source.identity.size != target.identity.size {
        return Ok(false);
    }
    let mut source_file = source.guard.file();
    let mut target_file = target.guard.file();
    let mut a = [0; 16 * 1024];
    let mut b = [0; 16 * 1024];
    let mut remaining = source.identity.size;
    while remaining > 0 {
        let count = remaining.min(a.len() as u64) as usize;
        source_file
            .read_exact(&mut a[..count])
            .with_context(|| format!("Read copy source {:?}", source.path))?;
        target_file
            .read_exact(&mut b[..count])
            .with_context(|| format!("Read existing copy {:?}", target.path))?;
        if a[..count] != b[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    Ok(true)
}

struct Stage<'a> {
    parent: &'a PinnedDirectory,
    directory: PinnedDirectory,
    name: String,
    files: Vec<StagedFile>,
}

struct StagedFile {
    slot: &'static str,
    file: File,
    ready: Option<(FileIdentity, (i64, i64))>,
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn ctime(stat: &fs::Stat) -> (i64, i64) {
    (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
}

impl<'a> Stage<'a> {
    fn create(parent: &'a PinnedDirectory) -> Result<Self> {
        let name = format!(".musicdrawer-copy-{}", Uuid::new_v4().simple());
        fs::mkdirat(parent, name.as_str(), Mode::from_raw_mode(0o700))
            .context("Create private album copy stage")?;
        let mut directory = parent.duplicate()?;
        directory.descend(OsStr::new(&name)).map_err(path_error)?;
        let entry = fs::fstat(&directory)?;
        ensure!(
            entry.st_uid == rustix::process::geteuid().as_raw() && entry.st_mode & 0o777 == 0o700,
            CopyConflict(anyhow!(
                "Album copy staging directory has unexpected owner or mode"
            ))
        );
        Ok(Self {
            parent,
            directory,
            name,
            files: Vec::new(),
        })
    }

    fn write(&mut self, entry: &CopyEntry) -> Result<Option<usize>> {
        if entry.output.is_some() {
            return Ok(None);
        }
        let mode = fs::fstat(entry.input.guard.file())?.st_mode;
        let fd = fs::openat(
            &self.directory,
            entry.slot,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode & 0o666) | Mode::RUSR,
        )
        .with_context(|| format!("Create stage for album copy {:?}", entry.path))?;
        let index = self.files.len();
        self.files.push(StagedFile {
            slot: entry.slot,
            file: fd.into(),
            ready: None,
        });
        let staged = &mut self.files[index];
        let count = io::copy(
            &mut entry.input.guard.file().take(entry.input.identity.size),
            &mut &staged.file,
        )
        .with_context(|| format!("Stage album copy {:?}", entry.path))?;
        ensure!(
            count == entry.input.identity.size,
            CopyConflict(anyhow!("Copy source {:?} shrank", entry.input.path))
        );
        staged
            .file
            .sync_all()
            .with_context(|| format!("Sync staged album copy {:?}", entry.path))?;
        let stat = fs::fstat(&staged.file)?;
        staged.ready = FileIdentity::of(&stat).map(|id| (id, ctime(&stat)));
        Ok(Some(index))
    }

    fn attached(&self) -> bool {
        let mut current = match self.parent.duplicate() {
            Ok(dir) => dir,
            Err(_) => return false,
        };
        current.descend(OsStr::new(&self.name)).is_ok() && current.id() == self.directory.id()
    }

    fn proof(&self, index: usize, path: &str) -> Result<CopyFileProof> {
        let staged = &self.files[index];
        let current = fs::fstat(&staged.file)?;
        let identity = FileIdentity::of(&current).context("staged copy is not regular")?;
        ensure!(
            self.attached()
                && self.owns(staged)
                && staged.ready.as_ref().is_some_and(|(expected, changed)| {
                    expected == &identity && *changed == ctime(&current)
                }),
            CopyConflict(anyhow!("Album copy staging identity changed for {path:?}"))
        );
        CopyFileProof::from_file(&staged.file, identity)
    }

    fn owns(&self, staged: &StagedFile) -> bool {
        match (fs::fstat(&staged.file), stat(&self.directory, staged.slot)) {
            (Ok(opened), Ok(Some(entry))) => {
                opened.st_nlink == 1
                    && entry.st_nlink == 1
                    && FileIdentity::of(&opened) == FileIdentity::of(&entry)
            }
            _ => false,
        }
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.attached() {
            return;
        }
        for staged in &self.files {
            if self.owns(staged) {
                let _ = fs::unlinkat(&self.directory, staged.slot, AtFlags::empty());
            }
        }
        // rmdir only; an interrupted or tampered stage can contain foreign entries.
        if self.attached()
            && fs::unlinkat(self.parent, self.name.as_str(), AtFlags::REMOVEDIR).is_ok()
        {
            let _ = fs::fsync(self.parent);
        }
    }
}

#[cfg(test)]
mod tests;
