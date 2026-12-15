use std::{collections::BTreeMap, path::Path};

use anyhow::{Result, ensure};
use rustix::fs::{self, FileType};
use serde::{Deserialize, Serialize};

use super::{
    super::{
        DirectoryId, FileIdentity, PinnedDirectory, cleanup::stamp, open_directory, relative_path,
        release_archive::directory_names, split_path, stat,
    },
    Stage, ctime, valid_name,
};

/// Exact names and no-follow identities captured from the private copy stage
/// before publication. Retrying a copy builds a fresh stage.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CopyStageReceipt {
    directory: String,
    ancestors: Vec<DirectoryId>,
    stamp: String,
    slots: BTreeMap<String, String>,
}

impl Stage<'_> {
    pub(super) fn receipt(&self, parent: &str) -> Result<CopyStageReceipt> {
        let current = fs::fstat(&self.directory)?;
        ensure!(
            self.attached() && private(&current),
            "Copy stage changed before checkpointing"
        );
        let mut slots = BTreeMap::new();
        for file in &self.files {
            let metadata = fs::fstat(&file.file)?;
            let saved = stamp(&metadata);
            ensure!(
                metadata.st_nlink == 1
                    && file.ready.as_ref().is_some_and(|(identity, changed)| {
                        FileIdentity::of(&metadata).as_ref() == Some(identity)
                            && ctime(&metadata) == *changed
                    })
                    && stat(&self.directory, &file.slot)?
                        .is_some_and(|entry| stamp(&entry) == saved),
                "Copy stage file changed while capturing its checkpoint"
            );
            slots.insert(file.slot.clone(), saved);
        }
        ensure!(
            stamp(&current) == stamp(&fs::fstat(&self.directory)?),
            "Copy stage changed while capturing its checkpoint"
        );
        Ok(CopyStageReceipt {
            directory: relative_path(parent, &self.name),
            ancestors: self.directory.ancestors.clone(),
            stamp: stamp(&current),
            slots,
        })
    }
}

impl CopyStageReceipt {
    pub(crate) fn directory(&self) -> &str {
        &self.directory
    }

    pub(crate) fn slot_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.slots
            .keys()
            .map(|name| relative_path(&self.directory, name))
    }

    pub(crate) fn attached(&self, root: &Path) -> bool {
        self.open(root).is_ok_and(|directory| directory.is_some())
    }

    fn open(&self, root: &Path) -> Result<Option<PinnedDirectory>> {
        let current = open_directory(root, &self.directory)?;
        let metadata = fs::fstat(&current)?;
        Ok((current.ancestors == self.ancestors
            && private(&metadata)
            && self.stamp == stamp(&metadata))
        .then_some(current))
    }

    pub(crate) fn matches(&self, root: &Path, path: &str) -> Result<bool> {
        let Some(directory) = self.open(root)? else {
            return Ok(false);
        };
        if path != self.directory {
            let Some((parent, name)) = split_path(path) else {
                return Ok(false);
            };
            return Ok(parent == self.directory
                && self.slot_matches(&directory, name)?
                && self.attached(root));
        }

        let names = directory_names(&directory)?;
        if names.len() != self.slots.len() {
            return Ok(false);
        }
        for name in names {
            let Some(name) = name.to_str() else {
                return Ok(false);
            };
            if !self.slot_matches(&directory, name)? {
                return Ok(false);
            }
        }
        Ok(self.attached(root))
    }

    fn slot_matches(&self, directory: &PinnedDirectory, name: &str) -> Result<bool> {
        let Some(expected) = self.slots.get(name).filter(|_| valid_name(name)) else {
            return Ok(false);
        };
        Ok(stat(directory, name)?.is_some_and(|actual| {
            FileType::from_raw_mode(actual.st_mode) == FileType::RegularFile
                && actual.st_nlink == 1
                && expected == &stamp(&actual)
        }))
    }
}

fn private(stat: &fs::Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == rustix::process::geteuid().as_raw()
        && stat.st_mode & 0o777 == 0o700
}
