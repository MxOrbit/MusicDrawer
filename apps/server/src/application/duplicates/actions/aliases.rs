use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use crate::application::queue::{check_shutdown, spawn_publication};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    Application, DuplicateError, DuplicatePreview, ManagedLink, Removal, Selection, activity,
    deletion_diagnostic, deletion_error, disk, links,
};
use crate::infrastructure::filesystem::identity;

#[derive(Serialize, Deserialize)]
pub(super) struct AliasWork {
    row: ManagedLink,
    authorized: bool,
    checkpoint: Option<links::Removal>,
}

impl AliasWork {
    pub(super) fn verified(&self) -> Option<&ManagedLink> {
        self.authorized.then_some(&self.row)
    }

    pub(super) fn path(&self) -> &str {
        &self.row.link_path
    }

    pub(super) fn staging_path(&self) -> Option<String> {
        self.checkpoint.as_ref().map(links::Removal::staging_path)
    }
}

pub(super) fn removal_proofs(aliases: &[AliasWork]) -> Result<Vec<links::Receipt>> {
    aliases
        .iter()
        .filter_map(AliasWork::verified)
        .map(|row| {
            row.proven_receipt()
                .context("invalid saved managed-link receipt")
        })
        .collect()
}

pub(super) fn preflight(root: &Path, proofs: &[links::Receipt]) -> Result<()> {
    let mut busy = BTreeSet::new();
    for proof in proofs {
        match links::preflight_remove(root, proof) {
            Ok(()) => {}
            Err(error) if error.is::<activity::MoveBusy>() => {
                let path = activity::busy_path(&error).unwrap_or(proof.link_path());
                busy.insert(PathBuf::from(path));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Preflight managed link {:?}", proof.link_path()));
            }
        }
    }
    if busy.is_empty() {
        Ok(())
    } else {
        Err(anyhow::Error::new(activity::MoveBusy).context(disk::LockedOperands(busy)))
    }
}

impl Application {
    pub(super) async fn deletion_aliases(
        &self,
        key: &str,
        selection: &Selection,
        preview: &DuplicatePreview,
    ) -> Result<Vec<AliasWork>> {
        // The registry still points to the previous name until a retarget
        // commits. Neither the preview nor the final recheck may silently
        // authorize removing that entity while its aliases remain unresolved.
        let pending = self.pending_retargets(key).await?;
        if pending.values().any(|(_, destination)| {
            preview.audio.contains(destination) || preview.lyrics.contains(destination)
        }) {
            return Err(DuplicateError::Conflict.into());
        }
        let mut candidates = BTreeMap::new();
        for target in preview.audio.iter().chain(&preview.lyrics) {
            let expected = selection
                .selected
                .iter()
                .find_map(|entry| entry.identity_at(target))
                .context("missing file identity for duplicate deletion target")?;
            for row in self.store.managed_links(key, target).await? {
                candidates.insert(row.link_path.clone(), (row, expected.clone()));
            }
        }
        let root = self.root.clone();
        spawn_blocking(move || {
            let mut aliases = Vec::new();
            for (row, expected) in candidates.into_values() {
                let Some(proof) = row.proven_receipt() else {
                    continue;
                };
                let verify_context = || format!("Verify managed link {:?}", row.link_path);
                let authorized = links::owns_alias(&root, &proof).with_context(verify_context)?;
                if authorized {
                    if !proof.target_identity().same_file(&expected)
                        || !links::owns_target(&root, &proof).with_context(verify_context)?
                    {
                        continue;
                    }
                    ensure!(
                        identity(&root, &row.target_path).with_context(verify_context)? == expected,
                        DuplicateError::Conflict
                    );
                }
                aliases.push(AliasWork {
                    row,
                    authorized,
                    checkpoint: None,
                });
            }
            Ok(aliases)
        })
        .await?
    }

    pub(super) async fn preflight_reserved_aliases(
        &self,
        key: &str,
        paths: &[String],
    ) -> Result<()> {
        let mut proofs = Vec::new();
        for path in paths {
            if let Some(row) = self.store.managed_link(key, path).await?
                && let Some(proof) = row.proven_receipt()
            {
                proofs.push(proof);
            }
        }
        let root = self.root.clone();
        spawn_blocking(move || preflight(&root, &proofs)).await?
    }

    pub(super) async fn apply_duplicate_aliases(
        &self,
        root_key: &str,
        operation: &str,
        job: &str,
        group: &str,
        removal: &mut Removal,
    ) -> Result<()> {
        while let Some(work) = removal.aliases.last_mut() {
            check_shutdown()?;
            let root = self.root.clone();
            let path = work.path().to_owned();
            let end = if let Some(checkpoint) = &work.checkpoint {
                let checkpoint = checkpoint.clone();
                match spawn_publication(self.activity.recording(move || {
                    check_shutdown()?;
                    links::advance_remove(&root, &checkpoint)
                }))
                .await?
                .map_err(|error| deletion_error(Some(&path), error))?
                {
                    links::RemovalStep::Checkpoint(next) => {
                        work.checkpoint = Some(next);
                        None
                    }
                    links::RemovalStep::Removed | links::RemovalStep::Missing => {
                        Some((true, false))
                    }
                    links::RemovalStep::Changed => Some((true, true)),
                }
            } else if !removal.intent.removed_path(&work.row.target_path)
                || self
                    .store
                    .managed_link(root_key, work.path())
                    .await?
                    .as_ref()
                    != Some(&work.row)
            {
                Some((false, false))
            } else {
                let proof = work
                    .row
                    .proven_receipt()
                    .context("invalid saved managed-link receipt")?;
                if work.authorized {
                    work.checkpoint = Some(links::prepare_remove(&proof));
                    None
                } else {
                    let still_owned =
                        spawn_blocking(move || links::owns_alias(&root, &proof)).await??;
                    Some((!still_owned, false))
                }
            };
            if let Some((forget, changed)) = end {
                if forget {
                    self.store
                        .forget_managed_link(root_key, &work.row)
                        .await
                        .map_err(|error| deletion_error(Some(&path), error))?;
                }
                if changed {
                    let completion = removal
                        .completion
                        .as_mut()
                        .expect("physical removal completed");
                    if completion.diagnostic.is_none() {
                        completion.diagnostic = Some(deletion_diagnostic(
                            Some(work.path()),
                            anyhow::anyhow!(
                                "the managed link or its target changed during deletion; any current entry was preserved"
                            ),
                        ));
                    }
                }
                removal.aliases.pop();
            }
            self.store
                .save_duplicate_action(
                    operation,
                    job,
                    group,
                    &serde_json::to_string(removal)?,
                    None,
                    &[],
                )
                .await
                .map_err(|error| deletion_error(Some(&path), error))?;
        }
        Ok(())
    }
}
