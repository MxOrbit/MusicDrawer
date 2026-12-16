use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{
    Journal, Mode, VerifiedUnit, check_cancelled, duplicate_delete, retry, spawn_publication,
};
use crate::infrastructure::{
    filesystem::{FileIdentity, identity, links},
    storage::ManagedLink,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Alias {
    row: ManagedLink,
    checkpoint: Option<Checkpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_for_delete: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
enum Checkpoint {
    Retarget(Box<links::Intent>),
    Remove(links::Removal),
    ConfirmedRemoved,
}

pub(super) async fn capture(
    journal: &Journal<'_>,
    unit: &VerifiedUnit,
    deletion: Option<&duplicate_delete::Intent>,
) -> Result<Vec<Alias>> {
    let app = journal.app;
    let root_key = app.inventory_root_key()?;
    let mut candidates = Vec::new();
    for path in unit.paths() {
        if deletion.is_some_and(|intent| !intent.plans_path(path)) {
            continue;
        }
        let Some(expected) = unit.evidence.identity_at(path) else {
            continue;
        };
        for row in app.store.managed_links(root_key, path).await? {
            if !journal.job.output_ignored(&row.link_path) {
                candidates.push((row, expected.clone()));
            }
        }
    }
    let deleting = deletion.is_some();
    let root = app.root.clone();
    spawn_publication(move || {
        let mut aliases = Vec::new();
        for (row, expected) in candidates {
            let Some(receipt) = row.proven_receipt() else {
                continue;
            };
            if !receipt.target_identity().same_file(&expected)
                || !links::owns_target(&root, &receipt)?
                || !identity(&root, &row.target_path).is_ok_and(|actual| actual == expected)
            {
                continue;
            }
            let owns_alias = links::owns_alias(&root, &receipt)?;
            if !owns_alias && !deleting {
                continue;
            }
            if deleting && owns_alias {
                links::preflight_remove(&root, &receipt)?;
            }
            aliases.push(Alias {
                row,
                checkpoint: None,
                verified_for_delete: deleting.then_some(owns_alias),
            });
        }
        Ok(aliases)
    })
    .await?
    .map_err(retry)
}

impl Alias {
    pub(super) fn source(&self) -> &str {
        &self.row.target_path
    }

    pub(super) fn verified_for_delete(&self) -> bool {
        self.verified_for_delete == Some(true)
    }

    pub(super) fn removal_confirmed(&self) -> bool {
        matches!(self.checkpoint, Some(Checkpoint::ConfirmedRemoved))
    }

    /// Revalidate the saved alias before writing. The caller saves each
    /// checkpoint before it can write or unlink a public path.
    pub(super) async fn advance(
        &mut self,
        journal: &Journal<'_>,
        target: Option<(String, FileIdentity)>,
        mode: Mode,
    ) -> Result<bool> {
        if journal.job.output_ignored(&self.row.link_path)
            || target
                .as_ref()
                .is_some_and(|(path, _)| journal.job.output_ignored(path))
        {
            return Ok(true);
        }
        let app = journal.app;
        let root_key = app.inventory_root_key()?;
        let _lease = app
            .queue
            .reserve(&journal.job.id, journal.input, &[&self.row.link_path])?;
        check_cancelled()?;
        let root = app.root.clone();
        let previous = app
            .store
            .managed_link(root_key, &self.row.link_path)
            .await?;
        if previous.as_ref() != Some(&self.row) {
            // A successful registry update may have committed before the
            // disposition checkpoint. Either way this receipt has no claim.
            return Ok(true);
        }
        let Some(receipt) = self.row.proven_receipt() else {
            return Ok(true);
        };
        match &self.checkpoint {
            None => {
                let proof = receipt.clone();
                let alias_root = root.clone();
                if !spawn_publication(move || links::owns_alias(&alias_root, &proof)).await?? {
                    self.forget(journal).await?;
                    return Ok(true);
                }
                if (mode == Mode::Reconcile && target.is_none())
                    || self.verified_for_delete == Some(false)
                {
                    return Ok(true);
                }
                let checkpoint = if let Some((path, expected)) = target {
                    let proof = receipt.clone();
                    let prepare = spawn_publication(move || {
                        if !links::owns_relocated_target(&root, &proof, &path, &expected)? {
                            return Ok(links::Preparation::Conflict(anyhow::anyhow!(
                                "the relocated managed-link target changed"
                            )));
                        }
                        links::prepare_retarget(&root, &proof, &path, &expected)
                    })
                    .await??;
                    match prepare {
                        links::Preparation::Ready(intent) => Checkpoint::Retarget(Box::new(intent)),
                        links::Preparation::Unchanged(_) => return Ok(true),
                        links::Preparation::Conflict(error) => {
                            return self.conflict(journal, receipt, error).await;
                        }
                    }
                } else {
                    Checkpoint::Remove(links::prepare_remove(&receipt))
                };
                self.checkpoint = Some(checkpoint);
                Ok(false)
            }
            Some(Checkpoint::Retarget(intent)) => {
                let intent = intent.clone();
                // The loser move was proved before this checkpoint could
                // start. Its existing aliases still need that destination.
                let step = spawn_publication(app.activity.recording(move || {
                    check_cancelled()?;
                    links::advance(&root, &intent)
                }))
                .await?
                .map_err(retry)?;
                match step {
                    links::Step::Checkpoint(intent) => {
                        self.checkpoint = Some(Checkpoint::Retarget(Box::new(intent)));
                        Ok(false)
                    }
                    links::Step::Done(receipt) => {
                        let next = ManagedLink {
                            link_path: receipt.link_path().to_owned(),
                            target_path: receipt.target_path().to_owned(),
                            receipt: serde_json::to_string(&receipt)?,
                        };
                        app.store
                            .save_managed_link(root_key, &next, Some(&self.row))
                            .await
                            .map_err(retry)?;
                        Ok(true)
                    }
                    links::Step::Conflict(error) => self.conflict(journal, receipt, error).await,
                    links::Step::Unsupported(error) => Err(retry(error)),
                    links::Step::Pending(error) => Err(retry(error)),
                }
            }
            Some(Checkpoint::Remove(intent)) => {
                let intent = intent.clone();
                match spawn_publication(app.activity.recording(move || {
                    check_cancelled()?;
                    if mode == Mode::Reconcile {
                        links::reconcile_remove(&root, &intent)
                    } else {
                        links::advance_remove(&root, &intent)
                    }
                }))
                .await?
                .map_err(retry)?
                {
                    links::RemovalStep::Checkpoint(intent) => {
                        self.checkpoint = Some(Checkpoint::Remove(intent));
                        Ok(false)
                    }
                    links::RemovalStep::Removed => {
                        // Save proof and the confirmed count before the registry forgets this alias.
                        self.checkpoint = Some(Checkpoint::ConfirmedRemoved);
                        Ok(false)
                    }
                    links::RemovalStep::Missing => {
                        self.forget(journal).await?;
                        Ok(true)
                    }
                    links::RemovalStep::Changed => {
                        let root = app.root.clone();
                        let still_owned = spawn_publication(move || {
                            Ok::<_, anyhow::Error>(
                                links::owns_alias(&root, &receipt)?
                                    && links::owns_target(&root, &receipt)?,
                            )
                        })
                        .await??;
                        if !still_owned {
                            self.forget(journal).await?;
                        }
                        Ok(true)
                    }
                }
            }
            Some(Checkpoint::ConfirmedRemoved) => {
                self.forget(journal).await?;
                Ok(true)
            }
        }
    }

    async fn conflict(
        &self,
        journal: &Journal<'_>,
        receipt: links::Receipt,
        error: anyhow::Error,
    ) -> Result<bool> {
        let app = journal.app;
        let root = app.root.clone();
        if spawn_publication(move || links::owns_alias(&root, &receipt)).await?? {
            return Err(retry(error));
        }
        self.forget(journal).await?;
        Ok(true)
    }

    async fn forget(&self, journal: &Journal<'_>) -> Result<()> {
        let app = journal.app;
        app.store
            .forget_managed_link(app.inventory_root_key()?, &self.row)
            .await
            .map_err(retry)?;
        Ok(())
    }
}
