use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use rustix::fs::{self, AtFlags, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::{
    FileIdentity, FileMove, PinnedDirectory, activity, item, lock_move_path, relative_path, reopen,
    split_path, stat, sync_move_directory,
};
use super::{CheckpointError, Intent};
use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem};
use crate::infrastructure::discovery::physical_identity;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SharedLyrics {
    pub(super) name: String,
    pub(super) destination: String,
    pub(super) identity: FileIdentity,
    pub(super) stage: String,
    pub(super) changed: Option<(i64, i64)>,
}

pub(super) fn stage_name() -> String {
    format!(".musicdrawer-merge-{}.tmp", Uuid::new_v4())
}

impl SharedLyrics {
    pub(super) fn new(entry: FileMove) -> Self {
        Self {
            name: entry.source,
            destination: entry.destination,
            identity: entry.identity,
            changed: entry.changed,
            stage: stage_name(),
        }
    }

    pub(super) fn unchanged(&self, guard: &activity::FileGuard) -> Result<bool> {
        let current = fs::fstat(guard.file())?;
        Ok(self.changed == Some(ctime(&current)))
    }

    pub(super) fn valid_stage_name(&self) -> bool {
        self.stage
            .strip_prefix(".musicdrawer-merge-")
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(|token| Uuid::parse_str(token).is_ok())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StageProof {
    pub(super) identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
    digest: String,
}

impl StageProof {
    fn read(file: &File, digest: String) -> Result<Self> {
        let observed = fs::fstat(file)?;
        let identity = FileIdentity::of(&observed).context("staged lyric is not a regular file")?;
        let physical = physical_identity(file, &identity)?;
        Ok(Self {
            identity,
            physical,
            changed: ctime(&observed),
            digest,
        })
    }

    pub(super) fn matches(
        &self,
        dir: &PinnedDirectory,
        name: &str,
        published: bool,
    ) -> Result<bool> {
        let Some(observed) = stat(dir, name)? else {
            return Ok(false);
        };
        if observed.st_nlink != 1
            || FileIdentity::of(&observed).as_ref() != Some(&self.identity)
            || (!published && ctime(&observed) != self.changed)
        {
            return Ok(false);
        }
        let file = File::from(
            fs::openat(
                dir,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("Open checkpointed lyric {name:?}"))?,
        );
        let before = fs::fstat(&file)?;
        if FileIdentity::of(&before).as_ref() != Some(&self.identity)
            || ctime(&before) != ctime(&observed)
            || before.st_nlink != 1
            || physical_identity(&file, &self.identity)? != self.physical
        {
            return Ok(false);
        }
        let mut digest = blake3::Hasher::new();
        io::copy(&mut &file, &mut digest)?;
        let after = fs::fstat(&file)?;
        Ok(digest.finalize().to_hex().as_str() == self.digest
            && observed_same(&before, &after)
            && stat(dir, name)?.is_some_and(|entry| observed_same(&before, &entry)))
    }
}

fn observed_same(a: &Stat, b: &Stat) -> bool {
    a.st_nlink == b.st_nlink && ctime(a) == ctime(b) && FileIdentity::of(a) == FileIdentity::of(b)
}

#[allow(clippy::unnecessary_cast)]
pub(in crate::infrastructure::filesystem) fn ctime(stat: &Stat) -> (i64, i64) {
    (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
}

pub(super) fn stage(
    root: &Path,
    intent: &mut Intent,
    save: &mut dyn FnMut(&Intent) -> Result<()>,
) -> Result<Option<JobItem>> {
    let movement = &intent.0.movement;
    let settings = intent.settings();
    settings.validate(movement)?;
    let (source_parent, audio) =
        split_path(intent.source_path()).context("invalid merge source")?;
    super::super::validate_move(movement, source_parent == intent.0.parent)?;
    let failure = |actual, error: anyhow::Error| {
        Some(
            item(
                intent.source_path(),
                actual,
                ItemStatus::Failed,
                Some("archive_conflict"),
                &movement.media,
            )
            .with_file_error(FileErrorStage::Verify, error_message(&error)),
        )
    };
    let Some(directory) = reopen(root, source_parent, &movement.ancestors)? else {
        return Ok(failure(
            "",
            anyhow!("Merge source directory {source_parent:?} changed"),
        ));
    };
    lock_move_path(&directory, source_parent)?;
    if !movement.audio.identity.matches(&directory, audio)? {
        return Ok(failure(
            "",
            anyhow!(
                "Merge audio {:?} changed before staging a lyric",
                intent.source_path()
            ),
        ));
    }
    super::super::lyrics::select(root, intent.source_path(), &directory, &|_| false)?;
    let names = super::Names::read(&directory)?.lyrics(audio);
    let mut expected = settings
        .shared
        .iter()
        .map(|shared| &shared.name)
        .collect::<Vec<_>>();
    expected.extend(settings.retained_alias_names(movement));
    expected.sort_unstable();
    if !names.iter().eq(expected) {
        return Ok(failure(
            intent.source_path(),
            anyhow!(
                "Shared lyric relation changed for {:?}",
                intent.source_path()
            ),
        ));
    }
    let guards = match settings.guard_shared(root, source_parent)? {
        Ok(guards) => guards,
        Err(error) => return Ok(failure(intent.source_path(), error)),
    };
    let aliases = settings.guard_aliases(root, &intent.0.parent, movement, &[], false)?;
    let mut staged = Vec::with_capacity(guards.len());
    for (shared, guard) in settings.shared.iter().zip(&guards) {
        match copy(&directory, source_parent, shared, guard) {
            Ok(entry) => staged.push(entry),
            Err(error) => {
                for (name, _, file) in &staged {
                    remove_open_file(&directory, name, file)?;
                }
                return Ok(Some(
                    item(
                        intent.source_path(),
                        intent.source_path(),
                        ItemStatus::Failed,
                        Some("archive_failed"),
                        &movement.media,
                    )
                    .with_file_error(FileErrorStage::Move, error_message(&error)),
                ));
            }
        }
    }
    for guard in aliases {
        if !guard.recheck()? {
            for (name, _, file) in &staged {
                remove_open_file(&directory, name, file)?;
            }
            return Err(crate::infrastructure::discovery::ReadChanged.into());
        }
    }
    let movement = &mut intent.0.movement;
    let settings = &mut movement.merge;
    for (shared, (name, proof, _)) in settings.shared.iter_mut().zip(staged) {
        shared.stage.clone_from(&name);
        movement.lyrics.push(FileMove {
            source: name,
            destination: shared.destination.clone(),
            identity: proof.identity.clone(),
            changed: Some(proof.changed),
        });
        settings.proof.push(proof);
    }
    save(intent).map_err(CheckpointError)?;
    crate::application::queue::check_cancelled()?;
    Ok(None)
}

fn copy(
    directory: &PinnedDirectory,
    source_parent: &str,
    shared: &SharedLyrics,
    guard: &activity::FileGuard,
) -> Result<(String, StageProof, File)> {
    let source_path = relative_path(source_parent, &shared.name);
    let mut name = shared.stage.clone();
    let file = loop {
        match fs::openat(
            directory,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(file) => break File::from(file),
            // A crash before the checkpoint can leave an opaque entry. The
            // saved plan is insufficient proof to touch it; use a fresh name.
            Err(Errno::EXIST) => name = stage_name(),
            Err(errno) => {
                return Err(anyhow::Error::from(errno).context(format!(
                    "Create private copy for shared lyric {source_path:?}"
                )));
            }
        }
    };
    let write = || -> Result<StageProof> {
        let mut digest = blake3::Hasher::new();
        let mut buffer = [0; 16 * 1024];
        let mut source = guard.file();
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
            (&file).write_all(&buffer[..read])?;
        }
        ensure!(
            guard.recheck()?,
            "shared lyric {source_path:?} changed during copy"
        );
        file.sync_all()?;
        sync_move_directory(directory, source_parent)?;
        let proof = StageProof::read(&file, digest.finalize().to_hex().to_string())?;
        ensure!(
            proof.identity.size == shared.identity.size
                && proof.matches(directory, &name, false)?,
            "staged lyric {name:?} changed while copying {source_path:?}"
        );
        Ok(proof)
    };
    let proof = match write() {
        Ok(proof) => proof,
        Err(error) => {
            remove_open_file(directory, &name, &file)?;
            return Err(error.context(format!("Stage shared lyric {source_path:?}")));
        }
    };
    Ok((name, proof, file))
}

fn remove_open_file(dir: &PinnedDirectory, name: &str, file: &File) -> Result<()> {
    if stat(dir, name)?
        .is_some_and(|entry| fs::fstat(file).is_ok_and(|fd| observed_same(&entry, &fd)))
    {
        fs::unlinkat(dir, name, AtFlags::empty())?;
        fs::fsync(dir)?;
    }
    Ok(())
}

pub(super) fn discard(root: &Path, intent: &Intent) -> Result<()> {
    let settings = intent.settings();
    if settings.proof.is_empty() {
        return Ok(());
    }
    let (parent, _) = split_path(intent.source_path()).context("invalid merge source")?;
    let movement = &intent.0.movement;
    settings.validate(movement)?;
    let Some(directory) = reopen(root, parent, &movement.ancestors)? else {
        return Ok(());
    };
    lock_move_path(&directory, parent)?;
    for (shared, proof) in settings.shared.iter().zip(&settings.proof) {
        if !movement
            .audio
            .identity
            .matches(&directory, &movement.audio.source)?
            || !proof.matches(&directory, &shared.stage, false)?
        {
            continue;
        }
        // Retire our own unpublished temporary name under the parent lock.
        // Waiting for a read lock here would defeat the timeout on this very
        // stage. The original lyric and every public target stay untouched.
        fs::unlinkat(&directory, &shared.stage, AtFlags::empty())?;
        sync_move_directory(&directory, parent)?;
    }
    Ok(())
}
