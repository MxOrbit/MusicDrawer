//! Physical evidence for staged replacements under pinned, locked parents.
use std::{
    fs::File,
    io::{Read, Write},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use serde::{Deserialize, Serialize};

use super::{
    FileIdentity, PinnedDirectory,
    activity::{EntryStamp, FileReader, guard_for_removal},
    stat, valid_name,
};
use crate::infrastructure::discovery::{ReadChanged, physical_identity};

pub(super) const MAX_BYTES: usize = 1024 * 1024;
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOCTTY);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct FileProof {
    pub(super) identity: FileIdentity,
    pub(super) physical: String,
    pub(crate) changed: (i64, i64),
    mode: u32,
    owner: (u32, u32),
    pub(super) digest: Content,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum Content {
    Text([u8; 32]),
    VerifiedAudio,
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn mode(entry: &Stat) -> u32 {
    entry.st_mode as u32
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn owner(entry: &Stat) -> (u32, u32) {
    (entry.st_uid as u32, entry.st_gid as u32)
}

impl FileProof {
    // Tag writers verify the media and its metadata before the checkpoint.
    // Capture the physical version without loading the entire audio again.
    pub(crate) fn from_file(file: &File) -> Result<Self> {
        let entry = fs::fstat(file)?;
        let identity = FileIdentity::of(&entry).context("Expected a regular file")?;
        ensure!(entry.st_nlink == 1, "File has multiple hard links");
        let proof = Self {
            physical: physical_identity(file, &identity)?,
            identity,
            changed: EntryStamp::of(&entry).change_time(),
            mode: mode(&entry),
            owner: owner(&entry),
            digest: Content::VerifiedAudio,
        };
        ensure!(proof.matches_stat(&fs::fstat(file)?, false), ReadChanged);
        Ok(proof)
    }

    pub(crate) fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    pub(super) fn has_birth_time(&self) -> bool {
        !self.physical.ends_with(":-")
    }

    pub(super) fn matches_content(&self, bytes: &[u8]) -> bool {
        self.digest == Content::Text(*blake3::hash(bytes).as_bytes())
    }

    pub(super) fn matches_stat(&self, entry: &Stat, renamed: bool) -> bool {
        entry.st_nlink == 1
            && FileIdentity::of(entry).as_ref() == Some(&self.identity)
            && self.mode == mode(entry)
            && self.owner == owner(entry)
            && (renamed || self.changed == EntryStamp::of(entry).change_time())
    }

    pub(super) fn matches(&self, observed: &Self, renamed: bool) -> bool {
        self.identity == observed.identity
            && self.physical == observed.physical
            && self.mode == observed.mode
            && self.owner == observed.owner
            && self.digest == observed.digest
            && (renamed || self.changed == observed.changed)
    }
}

pub(crate) struct Opened {
    guard: FileReader,
    pub(crate) proof: FileProof,
}

impl Opened {
    pub(crate) fn still_named(&self, dir: &PinnedDirectory, name: &str) -> Result<bool> {
        Ok(self.guard.writer_absent()?
            && self
                .proof
                .matches_stat(&fs::fstat(self.guard.file())?, false)
            && stat(dir, name)?.is_some_and(|entry| self.proof.matches_stat(&entry, false)))
    }
}

fn guarded(dir: &PinnedDirectory, name: &str) -> Result<Opened> {
    let file = File::from(fs::openat(dir, name, READ, Mode::empty())?);
    let guard = guard_for_removal(file)?;
    let proof = FileProof::from_file(guard.file())?;
    let opened = Opened { guard, proof };
    ensure!(opened.still_named(dir, name)?, ReadChanged);
    Ok(opened)
}

pub(super) fn read_text(dir: &PinnedDirectory, name: &str) -> Result<(Opened, Vec<u8>)> {
    let entry = stat(dir, name)?.with_context(|| format!("Missing text file {name:?}"))?;
    ensure!(
        FileType::from_raw_mode(entry.st_mode) == FileType::RegularFile && entry.st_nlink == 1,
        "Expected an independently owned regular text file {name:?}"
    );
    let mut opened = guarded(dir, name)?;
    let size = opened.proof.identity.size;
    ensure!(
        size <= MAX_BYTES as u64,
        "Text file exceeds size limit {name:?}"
    );
    let mut bytes = Vec::with_capacity(size as usize);
    opened
        .guard
        .file()
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == size && opened.still_named(dir, name)?,
        ReadChanged
    );
    opened.proof.digest = Content::Text(*blake3::hash(&bytes).as_bytes());
    Ok((opened, bytes))
}

pub(crate) fn open_exact(
    dir: &PinnedDirectory,
    name: &str,
    expected: &FileProof,
    renamed: bool,
) -> Result<Option<Opened>> {
    ensure!(valid_name(name), "Invalid file proof name");
    if !stat(dir, name)?.is_some_and(|entry| expected.matches_stat(&entry, renamed)) {
        return Ok(None);
    }
    let opened = match expected.digest {
        Content::Text(_) => read_text(dir, name)?.0,
        Content::VerifiedAudio => guarded(dir, name)?,
    };
    Ok(expected.matches(&opened.proof, renamed).then_some(opened))
}

pub(super) fn write_stage(
    stage: &PinnedDirectory,
    name: &str,
    bytes: &[u8],
    original: Option<&FileProof>,
) -> Result<FileProof> {
    ensure!(
        valid_name(name) && bytes.len() <= MAX_BYTES,
        "Invalid text stage"
    );
    let mut file = File::from(fs::openat(
        stage,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        if original.is_some() {
            Mode::RUSR | Mode::WUSR
        } else {
            Mode::from_raw_mode(0o644)
        },
    )?);
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(original) = original {
            #[allow(clippy::unnecessary_cast)] // Mode uses different widths across platforms.
            fs::fchmod(&file, Mode::from_raw_mode((original.mode & 0o777) as _))?;
        }
        file.sync_all()?;
        fs::fsync(stage)?;
        let (verified, readback) = read_text(stage, name)?;
        ensure!(
            readback == bytes && verified.proof.matches_stat(&fs::fstat(&file)?, false),
            ReadChanged
        );
        Ok(verified.proof)
    })();
    if result.is_err()
        && let Ok(opened) = fs::fstat(&file)
        && let Ok(Some(named)) = stat(stage, name)
        && opened.st_nlink == 1
        && named.st_nlink == 1
        && FileIdentity::of(&opened) == FileIdentity::of(&named)
    {
        let _ = fs::unlinkat(stage, name, AtFlags::empty());
    }
    result
}

/// The caller holds the directory lock and owns the business authorization.
/// A CUE has a private stage directory. Other stages are siblings of the target.
pub(crate) struct Placement<'a> {
    pub directory: &'a PinnedDirectory,
    pub target: &'a str,
    pub stage: &'a PinnedDirectory,
    pub slot: &'a str,
}

pub(crate) enum Target<'a> {
    Vacant,
    // A durable checkpoint will precede cleanup of the displaced file.
    Replace(&'a FileProof),
    // The caller returns a final result in the same step, so a lost result
    // may already have removed the displaced file.
    ReplaceAndClean(&'a FileProof),
}

pub(crate) enum Outcome {
    Published {
        output: Opened,
        displaced: Option<Opened>,
    },
    Unpublished,
    SourceChanged,
    StageChanged,
    Restored(Opened),
    Unverified(&'static str),
    Pending(&'static str),
}

impl Placement<'_> {
    fn sync(&self) -> Result<()> {
        fs::fsync(self.directory).context("Sync publication directory")?;
        if self.directory.id() != self.stage.id() {
            fs::fsync(self.stage).context("Sync publication stage")?;
        }
        Ok(())
    }

    // Reverse only our own exchange while both names still describe the
    // observed pair. A replay cannot know who installed a foreign occupant.
    fn restore(
        &self,
        staged: &FileProof,
        output: &Opened,
        entry: &EntryStamp,
        validate: impl Fn() -> Result<()>,
    ) -> Result<Outcome> {
        validate()?;
        if !output.still_named(self.directory, self.target)?
            || stat(self.stage, self.slot)?
                .as_ref()
                .map(EntryStamp::of)
                .as_ref()
                != Some(entry)
        {
            return Ok(Outcome::Pending("Files changed before exchange rollback"));
        }
        fs::renameat_with(
            self.stage,
            self.slot,
            self.directory,
            self.target,
            RenameFlags::EXCHANGE,
        )
        .context("Restore entry displaced during publication")?;
        self.sync()?;
        validate()?;
        ensure!(
            stat(self.directory, self.target)?
                .is_some_and(|s| entry.same_after_move(&EntryStamp::of(&s))),
            ReadChanged
        );
        let restored =
            open_exact(self.stage, self.slot, staged, true)?.context("Restored stage changed")?;
        Ok(Outcome::Restored(restored))
    }

    pub(crate) fn publish(
        &self,
        staged: &FileProof,
        target: Target<'_>,
        published_only: bool,
        authorize: impl FnOnce() -> Result<()>,
        validate: impl Fn() -> Result<()>,
        publication: Option<super::activity::Publication>,
    ) -> Result<Outcome> {
        ensure!(
            valid_name(self.target) && valid_name(self.slot),
            "Invalid publication name"
        );
        let prior = match target {
            Target::Vacant => None,
            Target::Replace(old) | Target::ReplaceAndClean(old) => Some(old),
        };
        let mut before = None;
        let installed = open_exact(self.directory, self.target, staged, true)?;
        let replay = installed.is_some();
        // Keep the pre-exchange locks alive until both names have been verified.
        let replacement;
        let original;
        let output = if let Some(output) = installed {
            // An inode can be recycled across a crash. The rename invalidated
            // the old ctime, so require birth evidence on both sides instead.
            if !staged.has_birth_time() || prior.is_some_and(|old| !old.has_birth_time()) {
                return Ok(Outcome::Unverified(
                    "Unconfirmed publication lacks file birth times",
                ));
            }
            output
        } else {
            if published_only {
                return Ok(Outcome::Unpublished);
            }
            let Some(file) = open_exact(self.stage, self.slot, staged, false)? else {
                return Ok(Outcome::StageChanged);
            };
            replacement = file;
            original = match prior {
                Some(proof) => {
                    let Some(file) = open_exact(self.directory, self.target, proof, false)? else {
                        return Ok(Outcome::SourceChanged);
                    };
                    before = Some(EntryStamp::of(&fs::fstat(file.guard.file())?));
                    Some(file)
                }
                None => None,
            };
            authorize()?;
            validate()?;
            if !replacement.still_named(self.stage, self.slot)? {
                return Ok(Outcome::StageChanged);
            }
            let flags = if let Some(file) = &original {
                if !file.still_named(self.directory, self.target)? {
                    return Ok(Outcome::SourceChanged);
                }
                RenameFlags::EXCHANGE
            } else {
                RenameFlags::NOREPLACE
            };
            #[cfg(test)]
            tests::before_rename()?;
            fs::renameat_with(self.stage, self.slot, self.directory, self.target, flags)
                .with_context(|| format!("Publish staged file at {:?}", self.target))?;
            let Some(output) = open_exact(self.directory, self.target, staged, true)? else {
                return Ok(Outcome::Pending(
                    "Published file no longer matches the staged output",
                ));
            };
            output
        };
        let occupant = stat(self.stage, self.slot)?.as_ref().map(EntryStamp::of);
        let displaced = match prior {
            Some(_)
                if replay && occupant.is_none() && matches!(target, Target::ReplaceAndClean(_)) =>
            {
                None
            }
            Some(old) => {
                let Some(original) = open_exact(self.stage, self.slot, old, true)? else {
                    if !replay && let Some(entry) = occupant {
                        return self.restore(staged, &output, &entry, validate);
                    }
                    return Ok(Outcome::Pending(
                        "staging entry is not the displaced source",
                    ));
                };
                Some(original)
            }
            None if occupant.is_some() => {
                return Ok(Outcome::Pending("Unrecognized publication stage"));
            }
            None => None,
        };
        self.sync()?;
        validate()?;
        if !output.still_named(self.directory, self.target)?
            || match &displaced {
                Some(file) => !file.still_named(self.stage, self.slot)?,
                None => stat(self.stage, self.slot)?.is_some(),
            }
        {
            return Ok(Outcome::Pending(
                "File placement changed before confirmation",
            ));
        }
        if !replay && let Some(publication) = publication {
            let after = fs::fstat(output.guard.file())?;
            ensure!(output.proof.matches_stat(&after, false), ReadChanged);
            publication.confirm(before, Some(EntryStamp::of(&after)));
        }
        if matches!(target, Target::ReplaceAndClean(_))
            && let Some(file) = displaced.as_ref()
        {
            ensure!(self.cleanup(&output, &file.proof, validate)?, ReadChanged);
        }
        Ok(Outcome::Published { output, displaced })
    }

    /// A missing slot is fine after a durable cleanup checkpoint. A different
    /// occupant is never ours, even if its name or contents match.
    pub(crate) fn cleanup(
        &self,
        output: &Opened,
        expected: &FileProof,
        validate: impl Fn() -> Result<()>,
    ) -> Result<bool> {
        if let Some(original) = open_exact(self.stage, self.slot, expected, false)? {
            validate()?;
            if !output.still_named(self.directory, self.target)?
                || !original.still_named(self.stage, self.slot)?
            {
                return Ok(false);
            }
            fs::unlinkat(self.stage, self.slot, AtFlags::empty())
                .context("Remove verified displaced file")?;
        } else if stat(self.stage, self.slot)?.is_some() {
            return Ok(false);
        }
        fs::fsync(self.stage)?;
        validate()?;
        output.still_named(self.directory, self.target)
    }
}

#[cfg(test)]
pub(crate) mod tests;
