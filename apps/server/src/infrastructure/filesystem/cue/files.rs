use std::{
    collections::HashSet, ffi::OsStr, fs::File, os::unix::ffi::OsStrExt, path::Path,
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{self, AtFlags, Dir, FileType, Mode},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};

use super::super::{
    DirectoryId, PinnedDirectory,
    activity::{EntryStamp, entry_stamp, lock_move_directory, publishing},
    open_directory,
    publication::{FileProof, open_exact},
    relative_path, split_path, stat, sync_move_directory, valid_name,
};

pub(super) const OUTPUT: &str = "output";
pub(super) const ORIGINAL: &str = "original";
const STAGE_PREFIX: &str = ".musicdrawer-cue-";
const STAGE_SUFFIX: &str = ".tmp";
const STAGE_MODE: Mode = Mode::from_raw_mode(0o700);
fn cue_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
}

pub(super) fn valid_cue_path(root: &Path, path: &str) -> bool {
    split_path(path).is_some()
        && path
            .split('/')
            .all(|part| part.len() <= MAX_COMPONENT_BYTES)
        && cue_extension(path)
        && root.join(path).as_os_str().as_encoded_bytes().len() <= MAX_PATH_BYTES
}

pub(super) fn cue_names(dir: &PinnedDirectory) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        let is_cue = Path::new(name)
            .extension()
            .is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"cue"));
        if is_cue {
            let name = name.to_str().context("Non-Unicode CUE filename")?;
            if stat(dir, name)?
                .is_some_and(|e| FileType::from_raw_mode(e.st_mode) == FileType::RegularFile)
            {
                names.push(name.to_owned());
            }
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn folded(name: &str) -> String {
    name.nfkc().flat_map(char::to_lowercase).collect()
}

fn occupied_names(dir: &PinnedDirectory) -> Result<HashSet<String>> {
    Dir::read_from(dir)?
        .map(|entry| entry.map(|entry| folded(&entry.file_name().to_string_lossy())))
        .collect::<rustix::io::Result<_>>()
        .map_err(Into::into)
}

pub(super) fn occupied(dir: &PinnedDirectory, name: &str) -> Result<bool> {
    Ok(stat(dir, name)?.is_some() || occupied_names(dir)?.contains(&folded(name)))
}

pub(super) fn free_target(
    root: &Path,
    dir: &PinnedDirectory,
    parent: &str,
    name: &str,
) -> Result<String> {
    let existing = occupied_names(dir)?;
    let (stem, extension) = name.rsplit_once('.').context("Missing CUE extension")?;
    let probe = |name: &str| -> Result<Option<String>> {
        let path = relative_path(parent, name);
        Ok((valid_cue_path(root, &path)
            && !existing.contains(&folded(name))
            && stat(dir, name)?.is_none())
        .then_some(path))
    };
    if let Some(path) = probe(name)? {
        return Ok(path);
    }
    let limit = MAX_COMPONENT_BYTES.min(
        MAX_PATH_BYTES.saturating_sub(
            root.join(parent)
                .join("x")
                .as_os_str()
                .as_encoded_bytes()
                .len()
                - 1,
        ),
    );
    for ordinal in 2..=10_000 {
        let suffix = format!(" ({ordinal}).{extension}");
        let Some(max_stem) = limit.checked_sub(suffix.len()).filter(|length| *length > 0) else {
            break;
        };
        let stem = &stem[..stem.floor_char_boundary(max_stem)];
        if stem.is_empty() {
            break;
        }
        if let Some(path) = probe(&format!("{stem}{suffix}"))? {
            return Ok(path);
        }
    }
    bail!("No free CUE filename in {parent:?} for {name:?}")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct StageProof {
    pub(super) name: String,
    id: DirectoryId,
    birth: Option<SystemTime>,
}

fn directory_birth(dir: &PinnedDirectory) -> Result<Option<SystemTime>> {
    let duplicate = rustix::io::fcntl_dupfd_cloexec(dir, 0)?;
    Ok(File::from(duplicate).metadata()?.created().ok())
}

fn valid_stage_mode(dir: &PinnedDirectory) -> Result<bool> {
    let entry = fs::fstat(dir)?;
    Ok(entry.st_uid == rustix::process::geteuid().as_raw() && entry.st_mode & 0o7777 == 0o700)
}

impl StageProof {
    pub(super) fn create(parent: &PinnedDirectory) -> Result<(Self, PinnedDirectory)> {
        let name = format!("{STAGE_PREFIX}{}{STAGE_SUFFIX}", Uuid::new_v4().simple());
        fs::mkdirat(parent, name.as_str(), STAGE_MODE).context("Create private CUE stage")?;
        let mut stage = parent.duplicate()?;
        stage.descend(name.as_ref())?;
        ensure!(
            valid_stage_mode(&stage)?,
            "Unexpected CUE stage owner or mode"
        );
        let proof = StageProof {
            name,
            id: stage.id(),
            birth: directory_birth(&stage)?,
        };
        Ok((proof, stage))
    }

    pub(super) fn open(&self, parent: &PinnedDirectory) -> Result<Option<PinnedDirectory>> {
        ensure!(
            self.name
                .strip_prefix(STAGE_PREFIX)
                .and_then(|token| token.strip_suffix(STAGE_SUFFIX))
                .is_some_and(|suffix| {
                    suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                }),
            "Invalid CUE stage path"
        );
        let mut stage = parent.duplicate()?;
        if let Err(error) = stage.descend(self.name.as_ref()) {
            if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) {
                return Ok(None);
            }
            return Err(error).context("Reopen private CUE stage");
        }
        ensure!(
            stage.id() == self.id
                && self.birth == directory_birth(&stage)?
                && valid_stage_mode(&stage)?,
            "CUE stage identity, owner or mode changed"
        );
        Ok(Some(stage))
    }

    pub(super) fn still_attached(&self, parent: &PinnedDirectory) -> Result<bool> {
        Ok(self.open(parent)?.is_some())
    }

    pub(super) fn discard_unpublished(
        &self,
        parent: &PinnedDirectory,
        output: Option<&FileProof>,
    ) -> Result<()> {
        let Some(stage) = self.open(parent)? else {
            return Ok(());
        };
        if let Some(output) = output
            && let Some(opened) = open_exact(&stage, OUTPUT, output, false)?
            && opened.still_named(&stage, OUTPUT)?
        {
            fs::unlinkat(&stage, OUTPUT, AtFlags::empty())?;
        }
        if self.still_attached(parent)? {
            fs::unlinkat(parent, self.name.as_str(), AtFlags::REMOVEDIR)?;
        }
        Ok(())
    }
}

type DirectoryChange<'a> = dyn FnMut(&str, Option<EntryStamp>, Option<EntryStamp>) + 'a;

/// Create only the explicit root-relative suffix below an existing anchor.
/// Existing directories are addressed by their unique on-disk spelling.
pub(crate) fn resolve_parent(
    root: &Path,
    anchor: &str,
    relative: &str,
    record: &mut DirectoryChange<'_>,
) -> Result<String> {
    let (anchor, directory) = existing_parent(root, anchor)?;
    resolve_directories(root, directory, anchor, relative, Some(record)).map(|(path, _)| path)
}

pub(super) fn existing_parent(root: &Path, path: &str) -> Result<(String, PinnedDirectory)> {
    resolve_directories(root, open_directory(root, "")?, String::new(), path, None)
}

fn resolve_directories(
    root: &Path,
    mut dir: PinnedDirectory,
    mut path: String,
    relative: &str,
    mut record: Option<&mut DirectoryChange<'_>>,
) -> Result<(String, PinnedDirectory)> {
    ensure!(
        relative.is_empty() || split_path(relative).is_some(),
        "Invalid CUE subdirectory {relative:?}"
    );
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        let next = relative_path(&path, part);
        ensure!(
            valid_relative_directory(root, &next),
            "CUE subdirectory exceeds filesystem path limit {next:?}"
        );
        let found = similar_entry(&dir, part)?;
        let child = if let Some(name) = found {
            open_child(&dir, &name)?
        } else {
            let record = record
                .as_deref_mut()
                .with_context(|| format!("Missing CUE subdirectory {next:?}"))?;
            lock_move_directory(&dir)?;
            ensure!(
                open_directory(root, &path)?.ancestors == dir.ancestors,
                "CUE parent changed before mkdir {path:?}"
            );
            if let Some(name) = similar_entry(&dir, part)? {
                open_child(&dir, &name)?
            } else {
                let _publication = publishing(&next);
                let before = entry_stamp(root, &path)?;
                match fs::mkdirat(&dir, part, Mode::from_raw_mode(0o755)) {
                    Ok(()) => {
                        let name = similar_entry(&dir, part)?
                            .context("Created CUE subdirectory disappeared")?;
                        let (name, child) = open_child(&dir, &name)?;
                        sync_move_directory(&dir, &path)?;
                        let actual = relative_path(&path, &name);
                        ensure!(
                            open_directory(root, &actual)?.ancestors == child.ancestors,
                            "Created CUE subdirectory changed {actual:?}"
                        );
                        record(&actual, None, entry_stamp(root, &actual)?);
                        record(&path, before, entry_stamp(root, &path)?);
                        (name, child)
                    }
                    Err(Errno::EXIST) => {
                        let name = similar_entry(&dir, part)?
                            .context("CUE subdirectory changed after mkdir race")?;
                        open_child(&dir, &name)?
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("Create CUE subdirectory {next:?}"));
                    }
                }
            }
        };
        path = relative_path(&path, &child.0);
        ensure!(
            valid_relative_directory(root, &path),
            "Invalid on-disk CUE subdirectory {path:?}"
        );
        dir = child.1;
    }
    ensure!(
        open_directory(root, &path)?.ancestors == dir.ancestors,
        "CUE parent changed during resolution {path:?}"
    );
    Ok((path, dir))
}

fn valid_relative_directory(root: &Path, path: &str) -> bool {
    path.split('/')
        .all(|part| valid_name(part) && part.len() <= MAX_COMPONENT_BYTES)
        && root.join(path).as_os_str().as_encoded_bytes().len() <= MAX_PATH_BYTES
}

fn similar_entry(dir: &PinnedDirectory, component: &str) -> Result<Option<String>> {
    let key = folded(component);
    let mut name = None;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let Ok(found) = entry.file_name().to_str() else {
            continue;
        };
        if folded(found) == key {
            ensure!(
                name.is_none(),
                "Ambiguous CUE subdirectory spelling for {component:?}"
            );
            name = Some(found.to_owned());
        }
    }
    if name.is_none() {
        ensure!(
            stat(dir, component)?.is_none(),
            "Unverified CUE subdirectory spelling for {component:?}"
        );
    }
    Ok(name)
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn open_child(dir: &PinnedDirectory, name: &str) -> Result<(String, PinnedDirectory)> {
    ensure!(
        valid_name(name) && name.len() <= MAX_COMPONENT_BYTES,
        "Invalid CUE subdirectory name {name:?}"
    );
    let entry =
        stat(dir, name)?.with_context(|| format!("CUE subdirectory disappeared {name:?}"))?;
    ensure!(
        FileType::from_raw_mode(entry.st_mode) == FileType::Directory,
        "CUE subdirectory is occupied by a non-directory {name:?}"
    );
    let mut child = dir.duplicate()?;
    child.descend(name.as_ref())?;
    ensure!(
        child.id()
            == (DirectoryId {
                device: entry.st_dev as u64,
                inode: entry.st_ino as u64
            }),
        "CUE subdirectory changed while opening {name:?}"
    );
    Ok((name.into(), child))
}
