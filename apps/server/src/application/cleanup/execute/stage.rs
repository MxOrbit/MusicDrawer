use std::{collections::BTreeMap, fs::File, os::fd::OwnedFd, path::Path};

use anyhow::{Result, ensure};
use rustix::{
    fs::{self, Access, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use super::{CleanupEvidenceConflict, Rejected, conflict, parent_path, read_entry};
use crate::application::cleanup::scan::{EntryIdentity, EntryVersion};
use crate::{
    application::queue::check_cancelled,
    domain::cleanup::{CleanupEntryKind, CleanupReason},
    infrastructure::{
        audio, discovery,
        filesystem::{
            DirectoryId, FileIdentity, PinnedDirectory,
            activity::{self, FileGuard, GuardResult, MoveBusy},
            cleanup::stamp,
            open_parent,
        },
    },
};

pub(super) const SLOT: &str = "entry";

#[derive(Default)]
pub(super) struct DirectorySyncs(BTreeMap<DirectoryId, OwnedFd>);

impl DirectorySyncs {
    fn add(&mut self, directory: &PinnedDirectory) -> Result<()> {
        let id = *directory
            .ancestors
            .last()
            .expect("pinned directory identity");
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(id) {
            entry.insert(rustix::io::fcntl_dupfd_cloexec(directory, 0)?);
        }
        Ok(())
    }

    pub(super) async fn flush(self) -> Result<()> {
        let mut writes = tokio::task::JoinSet::new();
        for directory in self.0.into_values() {
            writes.spawn_blocking(move || fs::fsync(directory));
        }
        let mut result = Ok(());
        while let Some(write) = writes.join_next().await {
            result = result.and(
                write
                    .map_err(anyhow::Error::from)
                    .and_then(|sync| sync.map_err(anyhow::Error::from)),
            );
        }
        result
    }
}

fn sync_directory(dir: &PinnedDirectory, batch: Option<&mut DirectorySyncs>) -> Result<()> {
    match batch {
        Some(batch) => batch.add(dir),
        None => Ok(fs::fsync(dir)?),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Effect {
    pub path: String,
    pub old: EntryIdentity,
    pub freed: Option<i64>,
    pub replacement: Option<Replacement>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Replacement {
    pub original: FileIdentity,
    pub original_inventory_identity: String,
    pub installed: FileIdentity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Stage {
    pub path: String,
    pub kind: CleanupEntryKind,
    workspace: String,
    workspace_id: EntryIdentity,
    parents: Vec<DirectoryId>,
    original: EntryVersion,
    original_birth: Option<(i64, i64)>,
    replacement: Option<Replacement>,
    edited: Option<EntryVersion>,
    moved: Option<Moved>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Moved {
    old: EntryVersion,
    freed: Option<i64>,
    unlink_authorized: bool,
}

pub(super) enum Step {
    Moved(Box<Stage>),
    Finished(Effect),
    Restored,
    Rejected(Rejected),
}

impl Stage {
    pub(super) fn workspace_path(&self) -> String {
        let parent = parent_path(&self.path);
        if parent.is_empty() {
            self.workspace_name()
        } else {
            format!("{parent}/{}", self.workspace_name())
        }
    }

    fn workspace_name(&self) -> String {
        format!(".musicdrawer-{}.tmp", self.workspace)
    }

    pub(super) fn prepare(
        root: &Path,
        path: &str,
        kind: CleanupEntryKind,
        stat: &Stat,
        edit: bool,
        expected_parents: &[DirectoryId],
    ) -> Result<Self> {
        Self::prepare_with_sync(root, path, kind, stat, edit, expected_parents, None)
    }

    pub(super) fn prepare_with_sync(
        root: &Path,
        path: &str,
        kind: CleanupEntryKind,
        stat: &Stat,
        edit: bool,
        expected_parents: &[DirectoryId],
        mut batch: Option<&mut DirectorySyncs>,
    ) -> Result<Self> {
        let (parent, name) = open_parent(root, path)?;
        ensure!(
            parent.ancestors == expected_parents,
            Rejected::new(CleanupReason::Changed, path)
        );
        lock_parent(&parent, path)?;
        let original = EntryVersion::of(stat);
        let source = file_guard(root, path, kind, &original.exact)?;
        check_named(root, path, &parent, name, &original.exact)?;
        let original_birth = discovery::birth(&parent, name, AtFlags::SYMLINK_NOFOLLOW, stat);
        check_cancelled()?;

        let workspace = uuid::Uuid::new_v4().to_string();
        let stage_name = format!(".musicdrawer-{workspace}.tmp");
        fs::mkdirat(&parent, &stage_name, Mode::RWXU)?;
        let workspace_fd = parent.open_child(stage_name.as_ref())?;
        let workspace_id = EntryIdentity::of(&fs::fstat(&workspace_fd)?);
        let staged = (|| {
            let Some(source) = source.filter(|_| edit) else {
                return Ok((None, None));
            };
            let mut staged = File::from(fs::openat(
                &workspace_fd,
                SLOT,
                OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )?);
            let edited = (|| {
                ensure!(
                    audio::strip_empty_embedded_lyrics(source.file(), &mut staged)?,
                    Rejected::new(CleanupReason::Changed, path)
                );
                audio::preserve_staged_audio_metadata(source.file(), &staged)?;
                staged.sync_all()?;
                ensure!(
                    source.recheck()?,
                    Rejected::new(CleanupReason::Changed, path)
                );
                let original = FileIdentity::from_file(source.file())?;
                let identity = Replacement {
                    original_inventory_identity: discovery::physical_identity(
                        source.file(),
                        &original,
                    )?,
                    original,
                    installed: FileIdentity::from_file(&staged)?,
                };
                Ok::<_, anyhow::Error>((
                    Some(identity),
                    Some(EntryVersion::of(&fs::fstat(&staged)?)),
                ))
            })();
            if edited.is_err() {
                let fp = EntryVersion::of(&fs::fstat(&staged)?);
                verify_slot(&workspace_fd, &fp)?;
                fs::unlinkat(&workspace_fd, SLOT, AtFlags::empty())?;
            }
            edited
        })();
        let (replacement, edited) = match staged {
            Ok(staged) => staged,
            Err(error) => {
                retire(&parent, &stage_name, &workspace_id)?;
                return Err(error);
            }
        };
        let stage = Self {
            path: path.to_owned(),
            kind,
            workspace,
            workspace_id,
            parents: parent.ancestors.clone(),
            original,
            original_birth,
            replacement,
            edited,
            moved: None,
        };
        if let Err(error) = sync_directory(&workspace_fd, batch.as_deref_mut())
            .and_then(|()| sync_directory(&parent, batch))
        {
            stage.discard_edit(&parent, &workspace_fd)?;
            return Err(error);
        }
        Ok(stage)
    }

    // After a container restart only the ancestors above the music root may
    // differ. This exception permits retiring an empty workspace, never
    // resuming a move or deleting the original directory.
    fn lock_restored_directory(
        &self,
        root: &Path,
        parent: &PinnedDirectory,
        name: &str,
    ) -> Result<Option<PinnedDirectory>> {
        if self.kind != CleanupEntryKind::Directory
            || self.moved.is_some()
            || self.edited.is_some()
            || self.replacement.is_some()
        {
            return Ok(None);
        }
        let root_index = root.components().count() - 1;
        if self.parents.get(root_index..) != Some(&parent.ancestors[root_index..]) {
            return Ok(None);
        }
        lock_parent(parent, &self.path)?;
        let Some(visible) = read_entry(parent, name)? else {
            return Ok(None);
        };
        if !self.original.matches(&visible, self.original.links)
            || self.is_replacement(parent, name, &visible)
        {
            return Ok(None);
        }
        let directory = lock_empty_dir(parent, name, &self.path)?;
        if EntryIdentity::of(&fs::fstat(&directory)?) != self.original.identity {
            return Ok(None);
        }
        Ok(Some(directory))
    }

    pub(super) fn retire_restored_directory(&self, root: &Path) -> Result<bool> {
        self.verify_workspace_name()?;
        let (parent, name) = open_parent(root, &self.path)?;
        let Some(_directory) = self.lock_restored_directory(root, &parent, name)? else {
            return Ok(false);
        };
        let workspace = self.workspace_name();
        if read_entry(&parent, &workspace)?.is_some() {
            retire(&parent, &workspace, &self.workspace_id)?;
        } else {
            // The workspace may already have been retired before the checkpoint was cleared.
            fs::fsync(&parent)?;
        }
        Ok(true)
    }

    pub(super) fn review(&self, root: &Path) -> Result<crate::domain::cleanup::CleanupReviewState> {
        use crate::domain::cleanup::CleanupReviewState::{DestinationOccupied, Ready, Unverified};
        self.verify_workspace_name()?;
        let (parent, name) = open_parent(root, &self.path)?;
        let restored = if parent.ancestors != self.parents {
            let Some(directory) = self.lock_restored_directory(root, &parent, name)? else {
                return Ok(Unverified);
            };
            Some(directory)
        } else {
            None
        };
        let visible = read_entry(&parent, name)?;
        let stage_name = self.workspace_name();
        let Some(stat) = read_entry(&parent, &stage_name)? else {
            self.after_slot_absent(&parent, name, &visible)?;
            return Ok(Ready);
        };
        ensure!(
            EntryIdentity::of(&stat) == self.workspace_id,
            conflict(&self.path)
        );
        let workspace = parent.open_child(stage_name.as_ref())?;
        ensure!(
            EntryIdentity::of(&fs::fstat(&workspace)?) == self.workspace_id,
            conflict(&self.path)
        );
        let slot = read_entry(&workspace, SLOT)?;
        if restored.is_some() && slot.is_some() {
            return Ok(Unverified);
        }
        workspace_contents(&workspace, slot.is_some())?;
        for directory in [&parent, &workspace] {
            fs::accessat(
                directory,
                ".",
                Access::WRITE_OK | Access::EXEC_OK,
                AtFlags::EACCESS,
            )?;
        }
        match (&self.moved, &self.edited, slot) {
            (Some(moved), None, Some(slot)) if moved.old.exact == stamp(&slot) => {
                Ok(if visible.is_none() {
                    Ready
                } else {
                    DestinationOccupied
                })
            }
            (None, None, Some(slot)) if self.original.matches_after_rename(&slot) => {
                Ok(if visible.is_none() {
                    Ready
                } else {
                    DestinationOccupied
                })
            }
            (Some(moved), Some(_), Some(slot)) if moved.old.exact == stamp(&slot) => {
                self.verify_result(&parent, name, &visible)?;
                Ok(Ready)
            }
            (None, Some(edited), Some(slot)) if edited.exact == stamp(&slot) => Ok(Ready),
            (None, None, None) => Ok(Ready),
            (_, _, None) => {
                self.after_slot_absent(&parent, name, &visible)?;
                Ok(Ready)
            }
            _ => Ok(Unverified),
        }
    }

    pub(super) fn step(
        &self,
        root: &Path,
        cancel_only: bool,
        verify: impl Fn(&PinnedDirectory, &Stat) -> Result<()>,
        verify_moved: impl Fn(&PinnedDirectory, &PinnedDirectory, &Stat) -> Result<()>,
    ) -> Result<Step> {
        self.step_with_sync(root, cancel_only, verify, verify_moved, None)
    }

    pub(super) fn step_with_sync(
        &self,
        root: &Path,
        cancel_only: bool,
        verify: impl Fn(&PinnedDirectory, &Stat) -> Result<()>,
        verify_moved: impl Fn(&PinnedDirectory, &PinnedDirectory, &Stat) -> Result<()>,
        mut batch: Option<&mut DirectorySyncs>,
    ) -> Result<Step> {
        self.verify_workspace_name()?;
        let (parent, name) =
            open_parent(root, &self.path).map_err(|error| match error.downcast_ref::<Errno>() {
                Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP) => conflict(&self.path),
                _ => error,
            })?;
        if parent.ancestors != self.parents {
            ensure!(
                cancel_only && self.retire_restored_directory(root)?,
                conflict(&self.path)
            );
            return Ok(Step::Restored);
        }
        lock_parent(&parent, &self.path)?;
        let visible = read_entry(&parent, name)?;
        let stage_name = self.workspace_name();
        let Some(workspace_stat) = read_entry(&parent, &stage_name)? else {
            let result = self.after_slot_absent(&parent, name, &visible)?;
            if matches!(result, Step::Finished(_)) {
                sync_directory(&parent, batch)?;
            }
            return Ok(result);
        };
        ensure!(
            EntryIdentity::of(&workspace_stat) == self.workspace_id,
            conflict(&self.path)
        );
        let workspace = parent.open_child(stage_name.as_ref())?;
        ensure!(
            EntryIdentity::of(&fs::fstat(&workspace)?) == self.workspace_id,
            conflict(&self.path)
        );
        let slot = read_entry(&workspace, SLOT)?;
        workspace_contents(&workspace, slot.is_some())?;

        if let Some(moved) = &self.moved {
            if slot.is_none() {
                let result = self.after_slot_absent(&parent, name, &visible)?;
                sync_directory(&workspace, batch.as_deref_mut())?;
                if batch.is_none() {
                    retire(&parent, &stage_name, &self.workspace_id)?;
                }
                return Ok(result);
            }
            let slot = slot.as_ref().expect("present");
            let expected = moved.old.exact == stamp(slot);
            if self.edited.is_none() {
                ensure!(expected, conflict(&self.path));
                ensure!(visible.is_none(), conflict(&self.path));
                if cancel_only {
                    self.restore(&parent, name, &workspace, slot)?;
                    return Ok(Step::Restored);
                }
                verify_moved(&parent, &workspace, slot)?;
            } else {
                self.verify_result(&parent, name, &visible)?;
                ensure!(expected, conflict(&self.path));
            }

            let slot_path = format!("{}/{SLOT}", self.workspace_path());
            let guard = file_guard(root, &slot_path, self.kind, &moved.old.exact)?;
            verify_slot(&workspace, &moved.old)?;
            let _directory = (self.kind == CleanupEntryKind::Directory)
                .then(|| lock_empty_dir(&workspace, SLOT, &self.path))
                .transpose()?;
            if !cancel_only {
                check_cancelled()?;
            }
            if !moved.unlink_authorized {
                let mut next = self.clone();
                next.moved.as_mut().expect("moved stage").unlink_authorized = true;
                return Ok(Step::Moved(Box::new(next)));
            }
            let flags = if self.kind == CleanupEntryKind::Directory {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            ensure!(
                open_parent(root, &self.path)?.0.ancestors == self.parents,
                conflict(&self.path)
            );
            if let Some(guard) = &guard {
                ensure!(guard.recheck()?, conflict(&self.path));
            }
            if !cancel_only {
                check_cancelled()?;
            }
            fs::unlinkat(&workspace, SLOT, flags)?;
            sync_directory(&workspace, batch.as_deref_mut())?;
            ensure!(
                read_entry(&workspace, SLOT)?.is_none(),
                conflict(&self.path)
            );
            self.verify_result(&parent, name, &read_entry(&parent, name)?)?;
            if batch.is_none() {
                retire(&parent, &stage_name, &self.workspace_id)?;
            }
            return Ok(Step::Finished(self.effect(moved)));
        }

        let original_here = visible
            .as_ref()
            .is_some_and(|stat| self.original.exact == stamp(stat));
        let replacement_here = self
            .edited
            .as_ref()
            .zip(visible.as_ref())
            .is_some_and(|(edited, stat)| edited.matches(stat, edited.links));
        if !original_here {
            if let Some(slot) = slot.as_ref()
                && self.original.matches_after_rename(slot)
                && (self.edited.is_none() && visible.is_none() || replacement_here)
            {
                if cancel_only && self.edited.is_none() {
                    self.restore(&parent, name, &workspace, slot)?;
                    return Ok(Step::Restored);
                }
                fs::fsync(&workspace)?;
                fs::fsync(&parent)?;
                return Ok(Step::Moved(Box::new(self.moved_to(slot, visible.as_ref()))));
            }
            if slot.is_none() {
                // A visible third-party occupant was never moved by this receipt.
                retire(&parent, &stage_name, &self.workspace_id)?;
                return if cancel_only
                    && visible
                        .as_ref()
                        .is_some_and(|stat| self.original.matches(stat, self.original.links))
                {
                    Ok(Step::Restored)
                } else {
                    Ok(Step::Rejected(Rejected::new(
                        if visible.is_some() {
                            CleanupReason::Changed
                        } else {
                            CleanupReason::Missing
                        },
                        &self.path,
                    )))
                };
            }
            if self
                .edited
                .as_ref()
                .zip(slot.as_ref())
                .is_some_and(|(edited, found)| edited.exact == stamp(found))
            {
                self.discard_edit(&parent, &workspace)?;
                return Ok(Step::Rejected(Rejected::new(
                    CleanupReason::Changed,
                    &self.path,
                )));
            }
            return Err(conflict(&self.path));
        }

        match (&self.edited, &slot) {
            (Some(expected), Some(slot)) => {
                ensure!(expected.exact == stamp(slot), conflict(&self.path))
            }
            (None, None) => {}
            _ => return Err(conflict(&self.path)),
        }
        if cancel_only {
            self.discard_edit(&parent, &workspace)?;
            return Ok(Step::Restored);
        }
        let source = visible.as_ref().expect("present");
        let guard = file_guard(root, &self.path, self.kind, &self.original.exact)?;
        verify(&parent, source)?;
        check_named(root, &self.path, &parent, name, &self.original.exact)?;
        if let Some(guard) = &guard {
            ensure!(
                guard.recheck()?,
                Rejected::new(CleanupReason::Changed, &self.path)
            );
        }
        let directory = (self.kind == CleanupEntryKind::Directory)
            .then(|| lock_empty_dir(&parent, name, &self.path))
            .transpose()?;
        check_cancelled()?;
        let flags = if self.edited.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        let publication = activity::publishing(&self.path);
        match fs::renameat_with(&parent, name, &workspace, SLOT, flags) {
            Err(Errno::BUSY | Errno::AGAIN) => return Err(MoveBusy::at(&self.path)),
            // A remote filesystem may report an error after performing the
            // rename. The saved stage must remain available for readback.
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        sync_directory(&workspace, batch.as_deref_mut())?;
        sync_directory(&parent, batch)?;
        let displaced = read_entry(&workspace, SLOT)?.ok_or_else(|| conflict(&self.path))?;
        let installed = read_entry(&parent, name)?;
        if !self.original.matches_after_rename(&displaced) {
            // NOREPLACE restores only into a vacant original name. Exchange
            // restores only while the visible name still holds our edit.
            self.restore(&parent, name, &workspace, &displaced)?;
            return Ok(Step::Rejected(Rejected::new(
                CleanupReason::Changed,
                &self.path,
            )));
        }
        self.verify_result(&parent, name, &installed)?;
        if let Some(directory) = directory
            && !is_empty_dir(&directory)?
        {
            self.restore(&parent, name, &workspace, &displaced)?;
            return Ok(Step::Rejected(Rejected::new(
                CleanupReason::NewContents,
                &self.path,
            )));
        }
        publication.confirm(
            Some(activity::EntryStamp::of(source)),
            installed.as_ref().map(activity::EntryStamp::of),
        );
        Ok(Step::Moved(Box::new(
            self.moved_to(&displaced, installed.as_ref()),
        )))
    }

    pub(super) fn retire_after_batch_unlink(
        &self,
        root: &Path,
        batch: &mut DirectorySyncs,
    ) -> Result<()> {
        let (parent, _) = open_parent(root, &self.path)?;
        ensure!(parent.ancestors == self.parents, conflict(&self.path));
        lock_parent(&parent, &self.path)?;
        if remove_workspace(&parent, &self.workspace_name(), &self.workspace_id)? {
            batch.add(&parent)?;
        }
        Ok(())
    }

    fn verify_workspace_name(&self) -> Result<()> {
        ensure!(
            uuid::Uuid::parse_str(&self.workspace).is_ok_and(
                |token| token.get_version_num() == 4 && token.to_string() == self.workspace
            ),
            conflict(&self.path)
        );
        Ok(())
    }

    fn moved_to(&self, displaced: &Stat, installed: Option<&Stat>) -> Self {
        let freed = allocated(displaced)
            .zip(installed.map_or(Some(0), allocated))
            .map(|(old, new)| old.saturating_sub(new).max(0));
        let mut next = self.clone();
        next.moved = Some(Moved {
            old: EntryVersion::of(displaced),
            freed,
            unlink_authorized: false,
        });
        next
    }

    fn effect(&self, moved: &Moved) -> Effect {
        Effect {
            path: self.path.clone(),
            old: self.original.identity.clone(),
            freed: moved.freed,
            replacement: self.replacement.clone(),
        }
    }

    fn is_replacement(&self, parent: &PinnedDirectory, name: &str, stat: &Stat) -> bool {
        if !self.original.identity.same_inode(&EntryIdentity::of(stat)) {
            return true;
        }
        // After unlink the filesystem can immediately recycle the inode. A
        // rename or later write to the restored original cannot change birth time.
        self.original_birth
            .zip(discovery::birth(
                parent,
                name,
                AtFlags::SYMLINK_NOFOLLOW,
                stat,
            ))
            .is_some_and(|(original, current)| original != current)
    }

    fn verify_result(
        &self,
        parent: &PinnedDirectory,
        name: &str,
        visible: &Option<Stat>,
    ) -> Result<()> {
        let correct = match &self.edited {
            Some(edited) => visible
                .as_ref()
                .is_some_and(|stat| edited.matches(stat, edited.links)),
            None => visible
                .as_ref()
                .is_none_or(|stat| self.is_replacement(parent, name, stat)),
        };
        ensure!(correct, conflict(&self.path));
        Ok(())
    }

    fn after_slot_absent(
        &self,
        parent: &PinnedDirectory,
        name: &str,
        visible: &Option<Stat>,
    ) -> Result<Step> {
        if visible.as_ref().is_some_and(|stat| {
            self.original.matches(stat, self.original.links)
                && !self.is_replacement(parent, name, stat)
        }) {
            return Ok(Step::Restored);
        }
        let moved = self
            .moved
            .as_ref()
            .filter(|moved| moved.unlink_authorized)
            .ok_or_else(|| conflict(&self.path))?;
        self.verify_result(parent, name, visible)?;
        Ok(Step::Finished(self.effect(moved)))
    }

    fn discard_edit(&self, parent: &PinnedDirectory, workspace: &PinnedDirectory) -> Result<()> {
        if let Some(edited) = &self.edited
            && let Some(stat) = read_entry(workspace, SLOT)?
        {
            ensure!(edited.matches(&stat, edited.links), conflict(&self.path));
            fs::unlinkat(workspace, SLOT, AtFlags::empty())?;
            fs::fsync(workspace)?;
        }
        retire(parent, &self.workspace_name(), &self.workspace_id)
    }

    fn restore(
        &self,
        parent: &PinnedDirectory,
        name: &str,
        workspace: &PinnedDirectory,
        slot: &Stat,
    ) -> Result<()> {
        let visible = read_entry(parent, name)?;
        let flags = if let Some(edited) = &self.edited {
            ensure!(
                visible
                    .as_ref()
                    .is_some_and(|stat| edited.matches(stat, edited.links)),
                conflict(&self.path)
            );
            RenameFlags::EXCHANGE
        } else {
            ensure!(visible.is_none(), conflict(&self.path));
            RenameFlags::NOREPLACE
        };
        let expected = EntryVersion::of(slot);
        verify_slot(workspace, &expected)?;
        let publication = activity::publishing(&self.path);
        match fs::renameat_with(workspace, SLOT, parent, name, flags) {
            Err(Errno::EXIST | Errno::NOENT) => return Err(conflict(&self.path)),
            other => other?,
        }
        fs::fsync(workspace)?;
        fs::fsync(parent)?;
        let restored = read_entry(parent, name)?;
        ensure!(
            restored
                .as_ref()
                .is_some_and(|stat| expected.matches_after_rename(stat)),
            conflict(&self.path)
        );
        if self.original.matches_after_rename(slot) {
            publication.confirm(
                visible.as_ref().map(activity::EntryStamp::of),
                restored.as_ref().map(activity::EntryStamp::of),
            );
        }
        self.discard_edit(parent, workspace)
    }
}

fn lock_parent(parent: &PinnedDirectory, path: &str) -> Result<()> {
    activity::lock_move_directory(parent).map_err(|error| {
        if error.is::<MoveBusy>() {
            MoveBusy::at(parent_path(path))
        } else {
            error
        }
    })
}

fn file_guard(
    root: &Path,
    path: &str,
    kind: CleanupEntryKind,
    expected: &str,
) -> Result<Option<FileGuard>> {
    if kind != CleanupEntryKind::File {
        return Ok(None);
    }
    match activity::try_guard(root, path, None)? {
        GuardResult::Ready(guard) if stamp(&fs::fstat(guard.file())?) == expected => {
            Ok(Some(guard))
        }
        GuardResult::Busy => Err(MoveBusy::at(path)),
        GuardResult::Ready(_) | GuardResult::Changed => {
            Err(Rejected::new(CleanupReason::Changed, path).into())
        }
    }
}

fn check_named(
    root: &Path,
    path: &str,
    parent: &PinnedDirectory,
    name: &str,
    expected: &str,
) -> Result<()> {
    ensure!(
        open_parent(root, path)?.0.ancestors == parent.ancestors,
        Rejected::new(CleanupReason::Changed, path)
    );
    ensure!(
        read_entry(parent, name)?.is_some_and(|stat| stamp(&stat) == expected),
        Rejected::new(CleanupReason::Changed, path)
    );
    Ok(())
}

fn verify_slot(workspace: &PinnedDirectory, expected: &EntryVersion) -> Result<()> {
    ensure!(
        read_entry(workspace, SLOT)?.is_some_and(|stat| stamp(&stat) == expected.exact),
        CleanupEvidenceConflict("staged entry changed".into())
    );
    Ok(())
}

fn retire(parent: &PinnedDirectory, name: &str, expected: &EntryIdentity) -> Result<()> {
    if remove_workspace(parent, name, expected)? {
        fs::fsync(parent)?;
    }
    Ok(())
}

fn remove_workspace(
    parent: &PinnedDirectory,
    name: &str,
    expected: &EntryIdentity,
) -> Result<bool> {
    if let Some(stat) = read_entry(parent, name)? {
        ensure!(EntryIdentity::of(&stat) == *expected, conflict(name));
        match fs::unlinkat(parent, name, AtFlags::REMOVEDIR) {
            Err(Errno::NOTEMPTY | Errno::EXIST) => return Err(conflict(name)),
            other => other?,
        }
        return Ok(true);
    }
    Ok(false)
}

fn workspace_contents(workspace: &PinnedDirectory, has_slot: bool) -> Result<()> {
    for entry in Dir::read_from(workspace)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        ensure!(
            matches!(name, b"." | b"..") || has_slot && name == SLOT.as_bytes(),
            CleanupEvidenceConflict(
                "private cleanup workspace contains an unexpected entry".into()
            )
        );
    }
    Ok(())
}

fn lock_empty_dir(parent: &PinnedDirectory, name: &str, path: &str) -> Result<PinnedDirectory> {
    let directory = parent.open_child(name.as_ref())?;
    activity::lock_move_directory(&directory).map_err(|error| {
        if error.is::<MoveBusy>() {
            MoveBusy::at(path)
        } else {
            error
        }
    })?;
    ensure!(
        is_empty_dir(&directory)?,
        Rejected::new(CleanupReason::NewContents, path)
    );
    Ok(directory)
}

fn is_empty_dir(directory: &PinnedDirectory) -> Result<bool> {
    for entry in Dir::read_from(directory)? {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::unnecessary_cast)] // Stat widths vary by platform.
fn allocated(stat: &Stat) -> Option<i64> {
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory || stat.st_nlink > 1 {
        return Some(0);
    }
    let blocks = stat.st_blocks as i64;
    (blocks >= 0).then_some(blocks)?.checked_mul(512)
}

#[cfg(test)]
mod tests;
