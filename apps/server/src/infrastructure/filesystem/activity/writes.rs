use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use rustix::io::Errno;

use super::{EntryStamp, FileIdentity, Scope, entry_stamp, observe_scope, open_parent, stat};
use rustix::fs::Stat;

pub(crate) struct OwnChange {
    pub path: PathBuf,
    pub before: Option<EntryStamp>,
    pub after: Option<EntryStamp>,
}

pub(crate) struct WriteEvidence {
    entries: Vec<(String, Option<EntryStamp>)>,
    created_directories: Vec<(String, EntryStamp)>,
    effect: WriteEffect,
}

enum WriteEffect {
    Moves(Vec<MoveEvidence>),
    Replacement(String, EntryStamp),
    Copies(Vec<(String, FileIdentity)>),
}

struct MoveEvidence {
    source: String,
    target: String,
    before: EntryStamp,
}

impl MoveEvidence {
    fn capture(root: &Path, source: String, target: String) -> Result<Self> {
        ensure!(
            entry_stamp(root, &target)?.is_none(),
            "occupied move target"
        );
        let before = entry_stamp(root, &source)?.ok_or(Errno::NOENT)?;
        Ok(Self {
            source,
            target,
            before,
        })
    }

    fn confirmed(self, root: &Path) -> Result<Option<[OwnChange; 2]>> {
        if entry_stamp(root, &self.source)?.is_some() {
            return Ok(None);
        }
        let observed = entry_stamp(root, &self.target)?;
        let Some(after) = observed.filter(|after| self.before.same_after_move(after)) else {
            return Ok(None);
        };
        Ok(Some([
            OwnChange {
                path: self.source.into(),
                before: Some(self.before),
                after: None,
            },
            OwnChange {
                path: self.target.into(),
                before: None,
                after: Some(after),
            },
        ]))
    }
}

impl WriteEvidence {
    pub(in crate::infrastructure::filesystem) fn track_move(
        root: &Path,
        paths: Vec<(String, String)>,
    ) -> Result<Self> {
        let mut entries = BTreeMap::new();
        let mut moves = Vec::with_capacity(paths.len());
        for (source, target) in paths {
            for path in [&source, &target] {
                let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                entries.insert(parent.to_owned(), entry_stamp(root, parent)?);
            }
            moves.push(MoveEvidence::capture(root, source, target)?);
        }
        Ok(Self {
            entries: entries.into_iter().collect(),
            created_directories: Vec::new(),
            effect: WriteEffect::Moves(moves),
        })
    }

    pub(crate) fn album_move(root: &Path, source: &str, target: &str) -> Result<Self> {
        let mut evidence = Self::track_move(root, vec![(source.to_owned(), target.to_owned())])?;
        let observed = observe_scope(root, Scope::Album(source), false)?;
        ensure!(!observed.changing, "album changed during move observation");
        let WriteEffect::Moves(moves) = &mut evidence.effect else {
            unreachable!()
        };
        for (path, before) in observed.entries {
            if path == Path::new(source) {
                ensure!(
                    before == moves[0].before,
                    "album replaced during move observation"
                );
                continue;
            }
            let relative = path.strip_prefix(source)?;
            moves.push(MoveEvidence {
                target: Path::new(target)
                    .join(relative)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-Unicode album activity path"))?,
                source: path
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-Unicode album activity path"))?,
                before,
            });
        }
        Ok(evidence)
    }

    pub(crate) fn replacement(root: &Path, path: &str) -> Result<Self> {
        let before = entry_stamp(root, path)?.ok_or(Errno::NOENT)?;
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        Ok(Self {
            entries: vec![(parent.to_owned(), entry_stamp(root, parent)?)],
            created_directories: Vec::new(),
            effect: WriteEffect::Replacement(path.to_owned(), before),
        })
    }

    pub(crate) fn copy(root: &Path, path: &str) -> Result<Self> {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        Ok(Self {
            entries: vec![(parent.to_owned(), entry_stamp(root, parent)?)],
            created_directories: Vec::new(),
            effect: WriteEffect::Copies(Vec::new()),
        })
    }

    pub(in crate::infrastructure::filesystem) fn copied_file(
        &mut self,
        path: &str,
        identity: &FileIdentity,
    ) {
        if let WriteEffect::Copies(files) = &mut self.effect {
            files.push((path.to_owned(), identity.clone()));
        }
    }

    pub(crate) fn has_copies(&self) -> bool {
        matches!(&self.effect, WriteEffect::Copies(files) if !files.is_empty())
    }

    pub(in crate::infrastructure::filesystem) fn created_directory(
        &mut self,
        path: String,
        parent: &str,
        before: &Stat,
        created: &Stat,
    ) {
        self.created_directories
            .push((path, EntryStamp::of(created)));
        if !self.entries.iter().any(|(path, _)| path == parent) {
            self.entries
                .push((parent.to_owned(), Some(EntryStamp::of(before))));
        }
    }

    /// The caller already confirmed its adapter succeeded. Reverify the exact
    /// moved inode or replacement before attributing any observed changes.
    pub(crate) fn confirmed(
        self,
        root: &Path,
        replacement: Option<&FileIdentity>,
    ) -> Result<Vec<OwnChange>> {
        let mut changes = Vec::new();
        match self.effect {
            WriteEffect::Moves(moves) => {
                for movement in moves {
                    let Some(pair) = movement.confirmed(root)? else {
                        return Ok(Vec::new());
                    };
                    changes.extend(pair);
                }
            }
            WriteEffect::Replacement(path, before) => {
                let (parent, name) = open_parent(root, &path)?;
                let Some(stat) = stat(&parent, name.as_ref())? else {
                    return Ok(Vec::new());
                };
                let Some(expected) = replacement else {
                    return Ok(Vec::new());
                };
                let after = EntryStamp::of(&stat);
                if FileIdentity::of(&stat).as_ref() != Some(expected) || before == after {
                    return Ok(Vec::new());
                }
                changes.push(OwnChange {
                    path: path.into(),
                    before: Some(before),
                    after: Some(after),
                });
            }
            WriteEffect::Copies(files) => {
                for (path, expected) in files {
                    let (parent, name) = open_parent(root, &path)?;
                    let Some(entry) = stat(&parent, name.as_ref())? else {
                        continue;
                    };
                    if FileIdentity::of(&entry) == Some(expected) {
                        changes.push(OwnChange {
                            path: path.into(),
                            before: None,
                            after: Some(EntryStamp::of(&entry)),
                        });
                    }
                }
            }
        }
        for (path, created) in self.created_directories {
            if let Some(after) = entry_stamp(root, &path)?
                && created.inode == after.inode
                && created.mode == after.mode
                && created.owner == after.owner
            {
                changes.push(OwnChange {
                    path: path.into(),
                    before: None,
                    after: Some(after),
                });
            }
        }
        for (path, before) in self.entries {
            let Some(before) = before else { continue };
            let Some(after) = entry_stamp(root, &path)? else {
                continue;
            };
            if before.inode == after.inode
                && before.mode == after.mode
                && before.owner == after.owner
                && before != after
            {
                changes.push(OwnChange {
                    path: path.into(),
                    before: Some(before),
                    after: Some(after),
                });
            }
        }
        Ok(changes)
    }
}
