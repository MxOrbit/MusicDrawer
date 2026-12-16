use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{
    Journal, Mode, Outcome, PublishedPrimary, State, VerifiedUnit, aliases, check_cancelled,
    discovery, duplicate_delete, files, reconcile, retry, spawn_publication,
};
use crate::domain::{
    diagnostics::{ArchiveDeletionCounts, ArchiveDeletionPreview, FileError, FileErrorStage},
    inventory::{InventoryObservation, ObservationChange},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delete {
    intent: duplicate_delete::Intent,
    aliases: Vec<aliases::Alias>,
    completed: bool,
    #[serde(default)]
    prepared_managed_links: Option<usize>,
    #[serde(default)]
    removed_managed_links: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protection: Option<String>,
}

impl Delete {
    pub(super) fn stop(&mut self) {
        self.intent
            .stop_archive("the archive winner is no longer published");
    }

    pub(super) fn preview(&self, path: &str) -> Option<ArchiveDeletionPreview> {
        let (prepared_lyrics, removed_lyrics) = self.intent.archive_lyric_counts();
        Some(ArchiveDeletionPreview {
            path: path.to_owned(),
            prepared: ArchiveDeletionCounts {
                exclusive_lyrics: prepared_lyrics,
                managed_links: self.prepared_managed_links?,
            },
            removed: ArchiveDeletionCounts {
                exclusive_lyrics: removed_lyrics,
                managed_links: self.removed_managed_links,
            },
        })
    }

    async fn capture_aliases(&mut self, journal: &Journal<'_>, unit: &VerifiedUnit) -> Result<()> {
        self.aliases = aliases::capture(journal, unit, Some(&self.intent)).await?;
        self.prepared_managed_links = Some(
            self.aliases
                .iter()
                .filter(|alias| alias.verified_for_delete())
                .count(),
        );
        Ok(())
    }
}

pub(super) async fn prepare(
    journal: &Journal<'_>,
    unit: &VerifiedUnit,
    winner: &VerifiedUnit,
    publication: Option<&(String, PublishedPrimary)>,
) -> Result<State> {
    let root = journal.app.root.clone();
    let candidate = unit.clone();
    let winner = winner.clone();
    let publication = publication.cloned();
    let intent = spawn_publication(move || {
        let Some(keeper) = files::keeper(&root, &winner, publication.as_ref())? else {
            return Ok(None);
        };
        duplicate_delete::prepare_archive(
            &root,
            &candidate.evidence,
            &keeper,
            &candidate.shared_lyrics,
        )
    })
    .await?
    .map_err(retry)?;
    let Some(intent) = intent else {
        return Ok(State::Finished(Outcome::Kept));
    };
    if let Some(detail) = journal
        .app
        .protected_link_dependency(
            journal.job,
            unit.paths()
                .filter(|path| intent.plans_path(path))
                .collect(),
        )
        .await
        .map_err(retry)?
    {
        return Ok(State::Finished(Outcome::Protected(link_issue(detail))));
    }
    let mut removal = Delete {
        intent,
        aliases: Vec::new(),
        completed: false,
        prepared_managed_links: None,
        removed_managed_links: 0,
        protection: None,
    };
    removal.capture_aliases(journal, unit).await?;
    Ok(State::Delete(Box::new(removal)))
}

pub(super) async fn advance(
    journal: &Journal<'_>,
    unit: &VerifiedUnit,
    mut removal: Delete,
    mut mode: Mode,
) -> Result<(State, Option<InventoryObservation>)> {
    let app = journal.app;
    let root = app.root.clone();
    if removal.prepared_managed_links.is_none() {
        // An older intent can acquire a verified preview only before it starts.
        if mode == Mode::AfterPlacement
            && !removal.completed
            && removal.intent.staging_path().is_none()
            && removal.intent.deleted_audio().is_empty()
        {
            removal.capture_aliases(journal, unit).await?;
            return Ok((State::Delete(Box::new(removal)), None));
        }
        mode = Mode::Reconcile;
    }
    if !removal.completed {
        if mode == Mode::Reconcile
            && removal.intent.staging_path().is_none()
            && removal.intent.deleted_audio().is_empty()
        {
            return Ok((State::Waiting, None));
        }
        let mut intent = removal.intent.clone();
        if mode == Mode::Reconcile {
            intent.stop_archive("archive stopped before this removal was published");
        } else {
            if removal.protection.is_none() {
                removal.protection = app
                    .protected_link_dependency(
                        journal.job,
                        unit.paths()
                            .filter(|path| intent.plans_path(path) && !intent.removed_path(path))
                            .collect(),
                    )
                    .await
                    .map_err(retry)?;
            }
            if let Some(detail) = &removal.protection {
                intent.stop_archive(detail);
            }
        }
        let stage = intent.staging_path();
        let _lease = if let Some(stage) = &stage {
            Some(
                app.queue
                    .reserve(&journal.job.id, journal.input, &[stage])?,
            )
        } else {
            None
        };
        let unit_proof = unit.clone();
        let source_root = journal.job.directory.clone();
        let step = spawn_publication(app.activity.recording(move || {
            check_cancelled()?;
            if mode != Mode::Reconcile && !unit_proof.unreferenced(&root, &source_root)? {
                intent.stop_archive("cannot verify that the loser is clear of CUE references");
            }
            duplicate_delete::advance_archive(&root, &intent)
        }))
        .await?
        .map_err(|error| {
            if stage.is_some() {
                reconcile(&unit.path, error)
            } else {
                retry(error)
            }
        })?;
        match step {
            duplicate_delete::Step::Checkpoint(next) => removal.intent = *next,
            duplicate_delete::Step::Done => removal.completed = true,
            duplicate_delete::Step::Conflict(reason) => {
                tracing::debug!(path = %unit.path, ?reason, "archive loser deletion stopped");
                removal.completed = true;
            }
            duplicate_delete::Step::Pending(reason) => return Err(retry(anyhow::anyhow!(reason))),
        }
        return Ok((State::Delete(Box::new(removal)), None));
    }

    if let Some(alias) = removal.aliases.last_mut() {
        let was_removed = alias.removal_confirmed();
        let done = !removal.intent.removed_path(alias.source())
            || alias
                .advance(journal, None, mode)
                .await
                .map_err(|error| reconcile(&unit.path, error))?;
        if alias.removal_confirmed() && !was_removed {
            removal.removed_managed_links += 1;
        }
        if done {
            removal.aliases.pop();
        }
        return Ok((State::Delete(Box::new(removal)), None));
    }
    let deleted = removal.intent.deleted_audio().contains(&unit.path);
    let observation = if deleted {
        let key = app.inventory_root_key()?;
        let (prior, _) = app.store.inventory_read(key, &unit.path).await?;
        if let Some(prior) =
            prior.filter(|prior| prior.identity == unit.physical && prior.version == unit.version)
        {
            let saved = unit.clone();
            let old_entity_gone = spawn_publication(move || {
                let scan = discovery::ScanRoot::open(&root)?;
                Ok::<_, anyhow::Error>(match scan.exact(&saved.path)? {
                    discovery::ScanPath::Missing(_)
                    | discovery::ScanPath::Other
                    | discovery::ScanPath::Directory(_) => true,
                    discovery::ScanPath::Audio(stamp) => {
                        let physical = stamp.physical_identity();
                        !stamp.file_identity().same_file(&saved.identity)
                            || (!physical.ends_with(":-")
                                && !saved.physical.ends_with(":-")
                                && physical != saved.physical)
                    }
                    discovery::ScanPath::Excluded => false,
                })
            })
            .await?
            .unwrap_or(false);
            // The inventory CAS applies only to the saved loser row. If a new
            // entity already owns the path in inventory, leave its row alone.
            old_entity_gone.then_some(InventoryObservation {
                path: unit.path.clone(),
                expected: Some(prior),
                change: ObservationChange::Missing,
            })
        } else {
            None
        }
    } else {
        None
    };
    let outcome = if deleted {
        Outcome::Deleted
    } else if let Some(detail) = removal.protection {
        Outcome::Protected(link_issue(detail))
    } else {
        Outcome::Kept
    };
    Ok((State::Finished(outcome), observation))
}

fn link_issue(message: String) -> FileError {
    FileError {
        stage: FileErrorStage::Link,
        message,
    }
}
