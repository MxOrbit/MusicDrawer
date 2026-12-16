use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::Path,
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};
use crate::infrastructure::discovery::physical_identity;

use super::super::{
    DirectoryId, FileIdentity, PinnedDirectory,
    activity::{
        EntryStamp, FileReader, entry_stamp, guard_for_removal, lock_move_directory, publishing,
    },
    open_directory, relative_path, split_path, stat, sync_move_directory, valid_name,
};

pub(super) const MAX_BYTES: usize = 1024 * 1024;
pub(super) const OUTPUT: &str = "output";
pub(super) const ORIGINAL: &str = "original";
const STAGE_PREFIX: &str = ".musicdrawer-cue-";
const STAGE_SUFFIX: &str = ".tmp";
const STAGE_MODE: Mode = Mode::from_raw_mode(0o700);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOCTTY);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct FileProof {
    identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
    mode: u32,
    owner: (u32, u32),
    digest: [u8; 32],
}

#[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
fn ctime(entry: &Stat) -> (i64, i64) {
    (entry.st_ctime as i64, entry.st_ctime_nsec as i64)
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
    pub(super) fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    pub(super) fn has_birth_time(&self) -> bool {
        !self.physical.ends_with(":-")
    }

    pub(super) fn matches_content(&self, bytes: &[u8]) -> bool {
        self.digest == *blake3::hash(bytes).as_bytes()
    }

    pub(super) fn matches_stat(&self, entry: &Stat, renamed: bool) -> bool {
        entry.st_nlink == 1
            && FileIdentity::of(entry).as_ref() == Some(&self.identity)
            && self.mode == mode(entry)
            && self.owner == owner(entry)
            && (renamed || self.changed == ctime(entry))
    }

    fn matches(&self, observed: &Self, renamed: bool) -> bool {
        self.identity == observed.identity
            && self.physical == observed.physical
            && self.mode == observed.mode
            && self.owner == observed.owner
            && self.digest == observed.digest
            && (renamed || self.changed == observed.changed)
    }
}

pub(super) struct Opened {
    _guard: FileReader,
    pub(super) proof: FileProof,
}

impl Opened {
    pub(super) fn still_named(&self, dir: &PinnedDirectory, name: &str) -> Result<bool> {
        Ok(self
            .proof
            .matches_stat(&fs::fstat(self._guard.file())?, false)
            && stat(dir, name)?.is_some_and(|entry| self.proof.matches_stat(&entry, false)))
    }
}

fn snapshot(file: &File) -> Result<(FileProof, Vec<u8>)> {
    let entry = fs::fstat(file)?;
    let identity = FileIdentity::of(&entry).context("Expected a regular CUE file")?;
    ensure!(entry.st_nlink == 1, "CUE file has multiple hard links");
    ensure!(identity.size <= MAX_BYTES as u64, "CUE exceeds size limit");
    let physical = physical_identity(file, &identity)?;
    let mut bytes = Vec::with_capacity(identity.size as usize);
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == identity.size,
        "CUE changed while reading"
    );
    let proof = FileProof {
        identity,
        physical,
        changed: ctime(&entry),
        mode: mode(&entry),
        owner: owner(&entry),
        digest: *blake3::hash(&bytes).as_bytes(),
    };
    ensure!(
        proof.matches_stat(&fs::fstat(file)?, false),
        "CUE changed while reading"
    );
    Ok((proof, bytes))
}

pub(super) fn read_cue(dir: &PinnedDirectory, name: &str) -> Result<(Opened, Vec<u8>)> {
    let entry = stat(dir, name)?.with_context(|| format!("Missing CUE {name:?}"))?;
    ensure!(
        FileType::from_raw_mode(entry.st_mode) == FileType::RegularFile && entry.st_nlink == 1,
        "CUE is no longer a regular, independently owned file {name:?}"
    );
    let file = File::from(fs::openat(dir, name, READ, Mode::empty())?);
    let guard = guard_for_removal(file)?;
    let (proof, bytes) = snapshot(guard.file())?;
    let opened = Opened {
        _guard: guard,
        proof,
    };
    ensure!(
        opened.still_named(dir, name)?,
        "CUE changed while opening {name:?}"
    );
    Ok((opened, bytes))
}

pub(super) fn open_exact(
    dir: &PinnedDirectory,
    name: &str,
    expected: &FileProof,
    renamed: bool,
) -> Result<Option<Opened>> {
    Ok(read_exact(dir, name, expected, renamed)?.map(|(opened, _)| opened))
}

pub(super) fn read_exact(
    dir: &PinnedDirectory,
    name: &str,
    expected: &FileProof,
    renamed: bool,
) -> Result<Option<(Opened, Vec<u8>)>> {
    if !stat(dir, name)?.is_some_and(|entry| expected.matches_stat(&entry, renamed)) {
        return Ok(None);
    }
    let (opened, bytes) =
        read_cue(dir, name).with_context(|| format!("Verify CUE entry {name:?}"))?;
    Ok(expected
        .matches(&opened.proof, renamed)
        .then_some((opened, bytes)))
}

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
    Ok(entry.st_uid == rustix::process::geteuid().as_raw() && mode(&entry) & 0o7777 == 0o700)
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

pub(super) fn write_stage(
    stage: &PinnedDirectory,
    bytes: &[u8],
    original: &FileProof,
) -> Result<FileProof> {
    let mut file = File::from(fs::openat(
        stage,
        OUTPUT,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| {
        file.write_all(bytes)?;
        #[allow(clippy::unnecessary_cast)] // Mode uses different widths across platforms.
        fs::fchmod(&file, Mode::from_raw_mode((original.mode & 0o777) as _))?;
        file.sync_all()?;
        let (verified, readback) = read_cue(stage, OUTPUT)?;
        ensure!(readback == bytes, "Staged CUE changed during verification");
        Ok(verified.proof)
    })();
    if result.is_err()
        && let Ok(opened) = fs::fstat(&file)
        && let Ok(Some(named)) = stat(stage, OUTPUT)
        && opened.st_nlink == 1
        && named.st_nlink == 1
        && FileIdentity::of(&opened) == FileIdentity::of(&named)
    {
        let _ = fs::unlinkat(stage, OUTPUT, AtFlags::empty());
    }
    result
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
