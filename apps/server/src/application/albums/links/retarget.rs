use std::path::Path;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::Progress;
use crate::{
    application::{Application, queue},
    infrastructure::{
        filesystem::{
            FileIdentity,
            links::{self, Intent, Preparation, Receipt},
        },
        storage::ManagedLink,
    },
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application) struct RetargetState {
    previous: ManagedLink,
    intent: Intent,
}

impl RetargetState {
    pub(in crate::application) fn recovery_paths(&self) -> (&str, &str, String) {
        (
            &self.previous.link_path,
            &self.previous.target_path,
            self.intent.staging_path(),
        )
    }
}

impl ManagedLink {
    pub(in crate::application) fn proven_receipt(&self) -> Option<Receipt> {
        let receipt: Receipt = serde_json::from_str(&self.receipt).ok()?;
        (receipt.link_path() == self.link_path && receipt.target_path() == self.target_path)
            .then_some(receipt)
    }

    pub(super) fn from_receipt(receipt: &Receipt) -> Result<Self> {
        Ok(Self {
            link_path: receipt.link_path().to_owned(),
            target_path: receipt.target_path().to_owned(),
            receipt: serde_json::to_string(receipt)?,
        })
    }
}

pub(super) fn owned_receipt(
    root: &Path,
    previous: &ManagedLink,
    original: &FileIdentity,
) -> Result<Option<Receipt>> {
    let Some(receipt) = previous.proven_receipt() else {
        return Ok(None);
    };
    if !receipt.target_identity().same_file(original) || !links::owns_alias(root, &receipt)? {
        return Ok(None);
    }
    Ok(Some(receipt))
}

impl Application {
    pub(in crate::application) async fn retarget_managed_links(
        &self,
        source: &str,
        target: &str,
        original: &FileIdentity,
        current: &FileIdentity,
        published_only: bool,
        checkpoint: Option<&RetargetState>,
    ) -> Result<Option<RetargetState>> {
        self.retarget_managed_links_in_scope(
            source,
            target,
            original,
            current,
            published_only,
            checkpoint,
            |_| false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::application) async fn retarget_managed_links_in_scope(
        &self,
        source: &str,
        target: &str,
        original: &FileIdentity,
        current: &FileIdentity,
        published_only: bool,
        checkpoint: Option<&RetargetState>,
        ignored: impl Fn(&str) -> bool,
    ) -> Result<Option<RetargetState>> {
        if ignored(source) || ignored(target) {
            return Ok(None);
        }
        if !published_only {
            queue::check_cancelled()?;
        }
        let key = self.inventory_root_key()?;
        if let Some(saved) = checkpoint {
            let previous = &saved.previous;
            ensure!(
                !ignored(&previous.link_path),
                "Cannot retarget managed link {:?} because it is excluded from this folder automation",
                previous.link_path
            );
            ensure!(
                previous.target_path == source,
                "managed link source changed"
            );
            let step = self
                .advance_link(
                    saved.intent.clone(),
                    &previous.link_path,
                    false,
                    published_only,
                    None,
                )
                .await?;
            match step {
                Progress::Advance(intent) => {
                    return Ok(Some(RetargetState {
                        previous: previous.clone(),
                        intent,
                    }));
                }
                Progress::Verified(receipt, _) => {
                    ensure!(
                        receipt.link_path() == previous.link_path
                            && receipt.target_path() == target
                            && receipt.target_identity() == current,
                        "managed link publication does not match its planned target"
                    );
                    self.store
                        .save_managed_link(
                            key,
                            &ManagedLink::from_receipt(&receipt)?,
                            Some(previous),
                        )
                        .await?;
                }
                Progress::Conflict(error) | Progress::Disowned(error) => {
                    let root = self.root.clone();
                    let row = previous.clone();
                    let identity = original.clone();
                    if spawn_blocking(move || owned_receipt(&root, &row, &identity))
                        .await??
                        .is_some()
                    {
                        return Err(error);
                    }
                    self.store.forget_managed_link(key, previous).await?;
                }
                Progress::Unsupported(error) | Progress::Pending(_, error) => return Err(error),
                Progress::SameTarget | Progress::Unpublished => {
                    anyhow::bail!("Existing alias has no valid retarget checkpoint")
                }
            }
        }
        for previous in self.store.managed_links(key, source).await? {
            let protected = ignored(&previous.link_path);
            let root = self.root.clone();
            let row = previous.clone();
            let original = original.clone();
            let current = current.clone();
            let target = target.to_owned();
            let next = spawn_blocking(move || {
                if row.target_path == target
                    && let Some(receipt) = row.proven_receipt()
                    && links::verify(&root, &receipt, &target, &current)?
                {
                    return Ok(Some(Preparation::Unchanged(receipt)));
                }
                let Some(receipt) = owned_receipt(&root, &row, &original)? else {
                    return Ok(None);
                };
                if original.same_file(&current) {
                    if row.target_path != target
                        && !links::owns_relocated_target(&root, &receipt, &target, &current)?
                    {
                        return Ok(None);
                    }
                } else if !cfg!(target_vendor = "apple") && receipt.target_identity() != &original {
                    // For an inode replacement the old descriptor is gone.
                    // Without birth time, inode reuse requires an exact pre-write stamp.
                    return Ok(None);
                }
                ensure!(
                    !protected || row.target_path == target,
                    "Cannot retarget managed link {:?} because it is excluded from this folder automation",
                    row.link_path
                );
                // A replacement at the same path only refreshes its receipt.
                links::prepare_retarget(&root, &receipt, &target, &current).map(Some)
            })
            .await??;
            match next {
                Some(Preparation::Ready(intent)) => {
                    return Ok(Some(RetargetState { previous, intent }));
                }
                Some(Preparation::Unchanged(receipt)) => {
                    let row = ManagedLink::from_receipt(&receipt)?;
                    if previous != row {
                        self.store
                            .save_managed_link(key, &row, Some(&previous))
                            .await?;
                    }
                }
                Some(Preparation::Conflict(error)) => return Err(error),
                None if !protected => {
                    self.store.forget_managed_link(key, &previous).await?;
                }
                None => {}
            }
        }
        Ok(None)
    }
}
