use std::path::Path;

use super::super::activity::{EntryStamp, publishing};
use anyhow::{Context, Result, ensure};
use rustix::fs::{self, Access, AtFlags, Mode, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    DirectoryId, Entry, LinkEvidence, PinnedDirectory, Receipt, SLOT, Workspace, birth, cleanup,
    current_parent, lock_parents, observe, owned_link, pin_link, private_stage, receipt_parts,
    relative_path, reopen_observed, split_path, stat, sync_staging, workspace,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    receipt: Box<Receipt>,
    token: String,
    stage: Option<Box<Stage>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stage {
    directory: DirectoryId,
    born: Option<(i64, i64)>,
    quarantined: Option<LinkEvidence>,
}

#[derive(Debug)]
pub enum RemovalStep {
    Checkpoint(Removal),
    Removed,
    Missing,
    Changed,
}

pub fn prepare_remove(receipt: &Receipt) -> Removal {
    Removal {
        receipt: Box::new(receipt.clone()),
        token: Uuid::new_v4().to_string(),
        stage: None,
    }
}

/// Detect external directory locks and permission failures before removing the target.
/// A missing or replaced alias is handled by the caller's confirmation check.
pub(crate) fn preflight_remove(root: &Path, receipt: &Receipt) -> Result<()> {
    let Ok(dir) = owned_link(root, receipt)? else {
        return Ok(());
    };
    let (parent, _) = receipt_parts(root, receipt)?;
    super::super::activity::lock_move_directory_at(&dir, parent)?;
    fs::accessat(
        &dir,
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .with_context(|| format!("Check write access to managed link parent {parent:?}"))
}

impl Removal {
    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }

    pub fn link_path(&self) -> &str {
        self.receipt.link_path()
    }

    pub fn target_path(&self) -> &str {
        self.receipt.target_path()
    }

    fn staging_name(&self) -> String {
        format!(".musicdrawer-link-{}", self.token)
    }

    pub fn staging_path(&self) -> String {
        let (parent, _) = split_path(self.link_path()).unwrap_or_default();
        relative_path(&relative_path(parent, &self.staging_name()), SLOT)
    }

    fn checkpoint(&self, stage: Stage) -> RemovalStep {
        RemovalStep::Checkpoint(Removal {
            stage: Some(Box::new(stage)),
            ..self.clone()
        })
    }
}

pub fn advance_remove(root: &Path, removal: &Removal) -> Result<RemovalStep> {
    run_remove(root, removal, false)
}

/// Acknowledge an already-unlinked alias or restore its verified private slot.
pub(crate) fn reconcile_remove(root: &Path, removal: &Removal) -> Result<RemovalStep> {
    run_remove(root, removal, true)
}

fn run_remove(root: &Path, removal: &Removal, published_only: bool) -> Result<RemovalStep> {
    if published_only && removal.stage.is_none() {
        return Ok(RemovalStep::Changed);
    }
    let receipt = removal.receipt();
    let (parent, name) = receipt_parts(root, receipt)?;
    let (target_parent, _) = split_path(receipt.target_path()).context("Invalid link target")?;
    Uuid::parse_str(&removal.token).context("Invalid link removal staging token")?;
    let directory = match reopen_observed(root, parent, &receipt.ancestors)? {
        Ok(directory) => directory,
        Err(error) if removal.stage.is_some() => return Err(error),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            return Ok(RemovalStep::Missing);
        }
        Err(_) => return Ok(RemovalStep::Changed),
    };
    let target = receipt.target.open(root)?;
    lock_parents(
        &directory,
        parent,
        target.as_ref(),
        target_parent,
        receipt.link_path(),
    )?;
    current_parent(root, parent, &directory)??;
    let run = RemovalRun {
        root,
        removal,
        parent,
        name,
        directory: &directory,
        temp: removal.staging_name(),
    };
    let step = if published_only {
        run.reconcile()
    } else {
        run.advance()
    };
    step.with_context(|| {
        format!(
            "Remove managed link {:?} using {:?}",
            removal.link_path(),
            removal.staging_path()
        )
    })
}

struct RemovalRun<'a> {
    root: &'a Path,
    removal: &'a Removal,
    parent: &'a str,
    name: &'a str,
    directory: &'a PinnedDirectory,
    temp: String,
}

impl RemovalRun<'_> {
    fn reconcile(&self) -> Result<RemovalStep> {
        let proof = self.removal.stage.as_deref().expect("saved removal stage");
        let visible = observe(self.directory, self.name)?;
        let result = if visible == Entry::Absent && proof.quarantined.is_some() {
            RemovalStep::Removed
        } else {
            RemovalStep::Changed
        };
        let Some(stage) = self.open_stage(proof)? else {
            return Ok(result);
        };
        let slot = observe(&stage, SLOT)?;
        if slot == Entry::Absent {
            return self.finish(&stage, proof, result);
        }
        ensure!(
            visible == Entry::Absent
                && slot.moved(&self.removal.receipt.link)
                && proof
                    .quarantined
                    .as_ref()
                    .is_none_or(|expected| slot.exact(expected)),
            "Cannot restore the managed link using its saved identity"
        );
        self.restore(&stage, proof)
    }

    fn target_absent(&self) -> Result<bool> {
        let target = &self.removal.receipt.target;
        let Some(parent) = target.open(self.root)? else {
            return Ok(false);
        };
        let (_, name) = split_path(&target.path).context("Invalid link target")?;
        Ok(stat(&parent, name)?.is_none())
    }

    fn check_alias(&self) -> Result<Option<RemovalStep>> {
        let alias = observe(self.directory, self.name)?;
        if let Entry::Unverified(errno) = alias {
            return Err(errno).context("Managed link changed while checking removal ownership");
        }
        if alias == Entry::Absent {
            return Ok(Some(RemovalStep::Missing));
        }
        if !alias.exact(&self.removal.receipt.link) || !self.target_absent()? {
            return Ok(Some(RemovalStep::Changed));
        }
        Ok(None)
    }

    fn reserve(&self) -> Result<RemovalStep> {
        if let Some(result) = self.check_alias()? {
            return Ok(result);
        }
        let mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
        match fs::mkdirat(self.directory, self.temp.as_str(), mode) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                return Ok(RemovalStep::Checkpoint(prepare_remove(
                    self.removal.receipt(),
                )));
            }
            Err(error) => return Err(error).context("Create private link removal directory"),
        }
        let mut stage = self.directory.duplicate()?;
        stage.descend(self.temp.as_ref())?;
        ensure!(
            private_stage(&stage)?,
            "Link removal directory is not private"
        );
        let born = birth(self.directory, &self.temp, &fs::fstat(&stage)?);
        sync_staging(&stage, self.directory, &self.temp, self.parent)?;
        Ok(self.removal.checkpoint(Stage {
            directory: stage.id(),
            born,
            quarantined: None,
        }))
    }

    fn open_stage(&self, proof: &Stage) -> Result<Option<PinnedDirectory>> {
        current_parent(self.root, self.parent, self.directory)??;
        match workspace(self.directory, &self.temp, proof.directory)? {
            Workspace::Owned(stage) => {
                ensure!(
                    birth(self.directory, &self.temp, &fs::fstat(&stage)?) == proof.born,
                    "Link removal directory was replaced"
                );
                Ok(Some(stage))
            }
            Workspace::Changed(error) => Err(error),
            Workspace::Missing => Ok(None),
        }
    }

    fn check_stage(&self, proof: &Stage) -> Result<()> {
        self.open_stage(proof)?
            .context("Missing link removal directory")?;
        Ok(())
    }

    fn finish(
        &self,
        stage: &PinnedDirectory,
        proof: &Stage,
        result: RemovalStep,
    ) -> Result<RemovalStep> {
        self.check_stage(proof)?;
        ensure!(
            stat(stage, SLOT)?.is_none(),
            "Link removal slot is occupied"
        );
        sync_staging(stage, self.directory, &self.temp, self.parent)?;
        cleanup(
            self.directory,
            &self.temp,
            Some(stage),
            None,
            &self.removal.staging_path(),
        )??;
        Ok(result)
    }

    fn restore(&self, stage: &PinnedDirectory, proof: &Stage) -> Result<RemovalStep> {
        self.check_stage(proof)?;
        fs::renameat_with(
            stage,
            SLOT,
            self.directory,
            self.name,
            RenameFlags::NOREPLACE,
        )
        .context("Restore displaced entry without replacing the current link")?;
        self.finish(stage, proof, RemovalStep::Changed)
    }

    fn quarantine(&self, stage: &PinnedDirectory, proof: &Stage) -> Result<RemovalStep> {
        let expected = &self.removal.receipt.link;
        let mut slot = observe(stage, SLOT)?;
        let publication = publishing(self.removal.link_path());
        let pin = if slot == Entry::Absent {
            if let Some(result) = self.check_alias()? {
                return self.finish(stage, proof, result);
            }
            let pin = pin_link(self.directory, self.name, expected)??;
            self.check_stage(proof)?;
            if let Some(result) = self.check_alias()? {
                return self.finish(stage, proof, result);
            }
            fs::renameat_with(
                self.directory,
                self.name,
                stage,
                SLOT,
                RenameFlags::NOREPLACE,
            )
            .context("Quarantine managed link")?;
            slot = observe(stage, SLOT)?;
            Some(pin)
        } else {
            ensure!(
                !slot.moved(expected) || slot.exact(expected) || expected.inode.born.is_some(),
                "Cannot verify an unacknowledged link removal without a birth time"
            );
            None
        };
        if !slot.moved(expected) || !self.target_absent()? {
            return self.restore(stage, proof);
        }
        let Entry::Link(link) = slot else {
            unreachable!("matched a symlink")
        };
        self.check_stage(proof)?;
        if let Some(pin) = pin.as_ref()
            && let Ok(entry) = fs::fstat(pin)
        {
            publication.confirm(Some(EntryStamp::of(&entry)), None);
        }
        sync_staging(stage, self.directory, &self.temp, self.parent)?;
        Ok(self.removal.checkpoint(Stage {
            quarantined: Some(link),
            ..proof.clone()
        }))
    }

    fn retire(
        &self,
        stage: &PinnedDirectory,
        proof: &Stage,
        expected: &LinkEvidence,
    ) -> Result<RemovalStep> {
        let slot = observe(stage, SLOT)?;
        if slot != Entry::Absent {
            ensure!(
                slot.exact(expected) && slot.moved(&self.removal.receipt.link),
                "Quarantined link no longer matches the saved identity"
            );
            let _pin = pin_link(stage, SLOT, expected)??;
            self.check_stage(proof)?;
            if !self.target_absent()? {
                return self.restore(stage, proof);
            }
            ensure!(
                observe(stage, SLOT)?.exact(expected),
                "Quarantined link changed before unlink"
            );
            fs::unlinkat(stage, SLOT, fs::AtFlags::empty())
                .context("Remove verified managed link")?;
        }
        self.finish(stage, proof, RemovalStep::Removed)
    }

    fn advance(&self) -> Result<RemovalStep> {
        let Some(proof) = self.removal.stage.as_deref() else {
            return self.reserve();
        };
        let Some(stage) = self.open_stage(proof)? else {
            if stat(self.directory, self.name)?.is_some() {
                return Ok(RemovalStep::Changed);
            }
            return Ok(if proof.quarantined.is_some() {
                RemovalStep::Removed
            } else {
                RemovalStep::Missing
            });
        };
        match &proof.quarantined {
            Some(expected) => self.retire(&stage, proof, expected),
            None => self.quarantine(&stage, proof),
        }
    }
}
