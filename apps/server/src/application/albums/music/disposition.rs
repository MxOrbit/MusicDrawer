mod aliases;
mod files;
mod move_unit;
mod recovery;
mod remove_unit;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::super::{
    Application, Deferred, PublishedPrimary, excluded_archive_issue, mapping_error,
};
use crate::{
    application::queue::{check_cancelled, spawn_publication},
    domain::{
        admission::normalized_path,
        diagnostics::{ArchiveDeletionPreview, FileError, FileErrorStage},
        inventory::InventoryObservation,
        jobs::{ItemStatus, Job, JobItem, JobKind},
        organization::{ArchiveOutput, LoserDisposition, UnitSelection, UnitStrategy},
    },
    infrastructure::{
        discovery,
        filesystem::{FileIdentity, duplicate_delete, merge_audio},
    },
};
pub(super) use files::VerifiedUnit;
pub(super) use recovery::acknowledge;

/// Only the frozen participants supplied by selection can acquire an intent.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::application::albums) struct Plan {
    policy: LoserDisposition,
    strategy: UnitStrategy,
    directory: Option<String>,
    winner: VerifiedUnit,
    losers: BTreeMap<String, VerifiedUnit>,
}

impl Plan {
    pub(super) fn new(
        output: ArchiveOutput,
        selection: &UnitSelection,
        winner: VerifiedUnit,
        losers: Vec<VerifiedUnit>,
    ) -> Option<Self> {
        let policy = selection.disposition;
        if output != ArchiveOutput::Move
            || selection.strategy == UnitStrategy::Independent
            || policy == LoserDisposition::Keep
            || (policy == LoserDisposition::MoveToDirectory && selection.move_directory().is_none())
        {
            return None;
        }
        let mut inodes = std::collections::BTreeSet::from([winner.identity.inode_key()]);
        let losers: BTreeMap<_, _> = losers
            .into_iter()
            .filter(|unit| inodes.insert(unit.identity.inode_key()))
            .map(|unit| (unit.path.clone(), unit))
            .collect();
        (!losers.is_empty()).then(|| Self {
            policy,
            strategy: selection.strategy,
            directory: selection.move_directory().map(str::to_owned),
            winner,
            losers,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Outcome {
    Pending,
    Kept,
    Protected(FileError),
    Moved(String),
    Deleted,
}

#[derive(Clone, Serialize, Deserialize)]
enum State {
    Waiting,
    Move(Box<move_unit::Move>),
    Delete(Box<remove_unit::Delete>),
    Finished(Outcome),
}

#[derive(Clone, Serialize, Deserialize)]
struct Work {
    plan: Plan,
    standard: String,
    publication: Option<(String, PublishedPrimary)>,
    #[serde(default)]
    assembly: Option<VerifiedUnit>,
    #[serde(default)]
    reported: BTreeSet<String>,
    states: BTreeMap<String, State>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deletion_previews: BTreeMap<String, ArchiveDeletionPreview>,
}

impl Work {
    fn recovering(&self) -> bool {
        self.states.iter().any(|(path, state)| match state {
            State::Move(_) | State::Delete(_) => true,
            State::Finished(Outcome::Moved(_) | Outcome::Deleted) => !self.reported.contains(path),
            _ => false,
        })
    }
}

struct Journal<'a> {
    app: &'a Application,
    job: &'a Job,
    input: &'a str,
    previous: Option<String>,
}

impl<'a> Journal<'a> {
    async fn load(
        app: &'a Application,
        job: &'a Job,
        input: &'a str,
    ) -> Result<(Self, Option<Work>)> {
        let previous = app
            .store
            .archive_disposition(&job.id, app.inventory_root_key()?, input)
            .await?;
        let work = previous.as_deref().map(serde_json::from_str).transpose()?;
        Ok((
            Self {
                app,
                job,
                input,
                previous,
            },
            work,
        ))
    }

    async fn save(
        &mut self,
        work: &Work,
        observation: Option<&InventoryObservation>,
        preview_changed: bool,
    ) -> Result<()> {
        let payload = serde_json::to_string(work)?;
        self.app
            .store
            .save_archive_disposition(
                &self.job.id,
                self.app.inventory_root_key()?,
                self.input,
                self.previous.as_deref(),
                &payload,
                work.recovering(),
                observation,
                preview_changed,
            )
            .await
            .map_err(|error| mapping_error(FileErrorStage::Verify, self.input, error))?;
        self.previous = Some(payload);
        Ok(())
    }
}

/// Reserve the actual occupants before normal collision numbering. The first
/// durable proposal remains authoritative after an interruption.
pub(in crate::application::albums) async fn before_placement(
    app: &Application,
    job: &Job,
    original: &str,
    source: &str,
    standard: &str,
    plan: Option<Plan>,
) -> Result<Option<FileError>> {
    if job.kind != JobKind::ArchiveMusic || job.status.is_terminal() {
        return Ok(None);
    }
    let _guard = app.mutation.lock().await;
    check_cancelled()?;
    let (mut journal, saved) = Journal::load(app, job, original).await?;
    let mut work = match (saved, plan) {
        (Some(work), _) => work,
        (None, Some(plan)) if plan.winner.path == source => {
            let states = plan
                .losers
                .keys()
                .filter(|path| {
                    plan.policy != LoserDisposition::StandardPath || occupies(path, standard)
                })
                .map(|path| (path.clone(), State::Waiting))
                .collect::<BTreeMap<_, _>>();
            if states.is_empty() {
                return Ok(None);
            }
            let work = Work {
                plan,
                standard: standard.to_owned(),
                publication: None,
                assembly: None,
                reported: BTreeSet::new(),
                states,
                deletion_previews: BTreeMap::new(),
            };
            journal.save(&work, None, false).await?;
            work
        }
        _ => return Ok(None),
    };
    if !matches!(
        work.plan.policy,
        LoserDisposition::StandardPath | LoserDisposition::MoveToDirectory
    ) || work.plan.winner.path != source
        || work.standard != standard
    {
        return Ok(None);
    }
    let paths: Vec<_> = work
        .states
        .iter()
        .filter(|(path, state)| occupies(path, standard) && !matches!(state, State::Finished(_)))
        .map(|(path, _)| path.clone())
        .collect();
    if !paths.is_empty() && source != standard {
        let ignored = job.output_ignore();
        if let Some(path) = work.plan.winner.paths().find(|path| ignored(path)) {
            return Ok(Some(excluded_archive_issue(path)));
        }
        if let Some(issue) = app
            .protected_audio_dependency(
                job,
                source,
                work.plan
                    .winner
                    .paths()
                    .filter(|path| {
                        *path != source && !work.plan.winner.shared_lyrics.contains(*path)
                    })
                    .collect(),
                Some((standard, None)),
            )
            .await?
        {
            return Ok(Some(issue));
        }
    }
    for path in paths {
        Box::pin(advance(
            &mut journal,
            &mut work,
            &path,
            Mode::BeforePlacement,
        ))
        .await?;
    }
    Ok(None)
}

fn occupies(source: &str, standard: &str) -> bool {
    let source = normalized_path(source);
    let standard = normalized_path(standard);
    source.parent() == standard.parent() && source.file_stem() == standard.file_stem()
}

pub(in crate::application::albums) async fn content_relocations(
    app: &Application,
    job: &Job,
    original: &str,
) -> Result<BTreeMap<String, String>> {
    let (_, Some(work)) = Journal::load(app, job, original).await? else {
        return Ok(BTreeMap::new());
    };
    let root = app.root.clone();
    Ok(spawn_publication(move || {
        work.states
            .iter()
            .filter_map(|(path, state)| {
                let target = match state {
                    State::Finished(Outcome::Moved(target)) => target.clone(),
                    State::Move(movement) if movement.published() => movement.target(),
                    _ => return None,
                };
                let unit = work.plan.losers.get(path)?;
                files::relocated(&root, unit, &target).then(|| (path.clone(), target))
            })
            .collect()
    })
    .await?)
}

impl Application {
    /// Album sidecars may outlive their source audio. The caller still
    /// checks the original donor path for a foreign replacement.
    pub(in crate::application) async fn archive_loser_disposed(
        &self,
        job: &Job,
        winner: &str,
        loser: &str,
        expected: &FileIdentity,
    ) -> Result<bool> {
        let (_, Some(work)) = Journal::load(self, job, winner).await? else {
            return Ok(false);
        };
        let Some(unit) = work
            .plan
            .losers
            .get(loser)
            .filter(|unit| &unit.identity == expected)
        else {
            return Ok(false);
        };
        match work.states.get(loser) {
            Some(State::Finished(Outcome::Deleted)) => Ok(true),
            Some(State::Finished(Outcome::Moved(target))) => {
                let root = self.root.clone();
                let target = target.clone();
                let unit = unit.clone();
                Ok(spawn_publication(move || files::relocated(&root, &unit, &target)).await?)
            }
            _ => Ok(false),
        }
    }
}

/// A moved input is no longer part of the edition's source read set. Its raw
/// path and original selection proof still identify the same loser result.
pub(super) async fn moved_inputs(
    app: &Application,
    job: &Job,
    winner: &str,
    members: &[(String, std::sync::Arc<super::Input>)],
) -> Result<BTreeSet<String>> {
    let (_, Some(work)) = Journal::load(app, job, winner).await? else {
        return Ok(BTreeSet::new());
    };
    let relocations = members
        .iter()
        .filter_map(|(original, input)| {
            let member = &input.member;
            let unit = work.plan.losers.get(&member.path)?;
            if member.identity != unit.identity
                || member.observed.identity != unit.physical
                || member.observed.version != unit.version
                || member.observed.changed != unit.changed
            {
                return None;
            }
            let target = match work.states.get(&member.path)? {
                State::Finished(Outcome::Moved(path)) => path.clone(),
                // A published pair with a lost acknowledgement still needs
                // the saved move proof to reconcile before winner planning.
                State::Move(movement) => movement.target(),
                _ => return None,
            };
            Some((original.clone(), target, unit.clone()))
        })
        .collect::<Vec<_>>();
    if relocations.is_empty() {
        return Ok(BTreeSet::new());
    }
    let root = app.root.clone();
    Ok(spawn_publication(move || {
        relocations
            .into_iter()
            .filter_map(|(original, target, unit)| {
                files::relocated(&root, &unit, &target).then_some(original)
            })
            .collect()
    })
    .await?)
}

pub(in crate::application::albums) async fn awaiting_publication(
    app: &Application,
    job: &Job,
    original: &str,
) -> Result<bool> {
    if job.kind != JobKind::ArchiveMusic {
        return Ok(false);
    }
    Ok(Journal::load(app, job, original).await?.1.is_some())
}

/// Called after verification of the complete physical winner, before the
/// file intent may be replaced by a managed-link or inventory checkpoint.
pub(in crate::application::albums) async fn record_winner(
    app: &Application,
    job: &Job,
    item: &JobItem,
    receipt: &PublishedPrimary,
    assembled_identity: Option<&FileIdentity>,
    content: Option<&super::content::Plan>,
) -> Result<()> {
    if job.kind != JobKind::ArchiveMusic
        || job.status.is_terminal()
        || !matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged)
    {
        return Ok(());
    }
    let (mut journal, Some(mut work)) = Journal::load(app, job, &item.path).await? else {
        return Ok(());
    };
    if work.publication.is_none() || (assembled_identity.is_some() && work.assembly.is_none()) {
        // The deletion journal may have been frozen before the winner's
        // field locks suppressed a contribution.
        if work.plan.policy == LoserDisposition::Delete
            && let Some(content) = content
        {
            for (path, state) in &mut work.states {
                // A lyric contribution names the sidecar, while deletion
                // retires the entire verified audio unit.
                if matches!(state, State::Waiting)
                    && work
                        .plan
                        .losers
                        .get(path)
                        .context("missing authorized archive loser")?
                        .paths()
                        .any(|file| content.protects(file))
                {
                    *state = State::Finished(Outcome::Kept);
                }
            }
        }
        if let Some(identity) = assembled_identity {
            let root = app.root.clone();
            let target = item.actual_path.clone();
            let identity = identity.clone();
            let expected = receipt.clone();
            work.assembly = spawn_publication(move || {
                files::record_assembly(&root, &target, &identity, &expected)
            })
            .await?
            .map_err(retry)?;
            ensure!(
                work.assembly.is_some(),
                "cannot verify the assembled archive winner"
            );
        }
        work.publication = Some((item.actual_path.clone(), receipt.clone()));
        journal.save(&work, None, false).await?;
    }
    Ok(())
}

/// The selection journal owns publication of loser job items. This lookup
/// advances the physical journal only once the winner's result is committed.
pub(super) async fn outcome(
    app: &Application,
    job: &Job,
    winner: &str,
    loser_source: &str,
) -> Result<Outcome> {
    let _guard = app.mutation.lock().await;
    let (mut journal, Some(mut work)) = Journal::load(app, job, winner).await? else {
        return Ok(Outcome::Kept);
    };
    match work.states.get(loser_source) {
        None => return Ok(Outcome::Kept),
        Some(State::Finished(outcome)) => return Ok(outcome.clone()),
        _ => {}
    }
    let Some((target, status, unfinished)) = app
        .store
        .archive_disposition_winner(&job.id, winner)
        .await?
    else {
        return Ok(Outcome::Pending);
    };
    if job.status.is_terminal() {
        return Ok(Outcome::Pending);
    }
    check_cancelled()?;
    let published = !unfinished
        && matches!(status.as_str(), "updated" | "unchanged")
        && work
            .publication
            .as_ref()
            .is_some_and(|(path, _)| *path == target);
    if !published && matches!(work.states.get(loser_source), Some(State::Waiting)) {
        work.states
            .insert(loser_source.to_owned(), State::Finished(Outcome::Kept));
        journal.save(&work, None, false).await?;
        return Ok(Outcome::Kept);
    }
    if !published && let Some(State::Delete(removal)) = work.states.get_mut(loser_source) {
        removal.stop();
        journal.save(&work, None, false).await?;
    }
    Box::pin(advance(
        &mut journal,
        &mut work,
        loser_source,
        Mode::AfterPlacement,
    ))
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    BeforePlacement,
    AfterPlacement,
    Reconcile,
}

async fn advance(
    journal: &mut Journal<'_>,
    work: &mut Work,
    path: &str,
    mode: Mode,
) -> Result<Outcome> {
    let before = mode == Mode::BeforePlacement;
    let unit = work
        .plan
        .losers
        .get(path)
        .context("missing authorized archive loser")?
        .clone();
    let app = journal.app;
    let job = journal.job;
    let moving = work.plan.policy != LoserDisposition::Delete;
    let destination = if work.plan.policy == LoserDisposition::MoveToDirectory {
        work.plan.directory.as_deref()
    } else {
        None
    };
    let mut scopes = unit.paths().collect::<Vec<_>>();
    scopes.extend([work.plan.winner.path.as_str(), work.standard.as_str()]);
    scopes.extend(destination);
    scopes.extend(work.publication.iter().map(|(path, _)| path.as_str()));
    let _lease = app.queue.reserve(&job.id, journal.input, &scopes)?;

    loop {
        check_cancelled()?;
        let state = work
            .states
            .remove(path)
            .context("missing archive disposition state")?;
        let (next, observation) = match state {
            State::Finished(outcome) => {
                work.states
                    .insert(path.to_owned(), State::Finished(outcome.clone()));
                return Ok(outcome);
            }
            State::Waiting => {
                if mode == Mode::Reconcile {
                    work.states.insert(path.to_owned(), State::Waiting);
                    return Ok(Outcome::Pending);
                }
                let winner = work.plan.winner.clone();
                let publication = work.publication.clone();
                let root = app.root.clone();
                let assembled = work.assembly.clone();
                let source = unit.clone();
                let authority = job.directory.clone();
                let standard = work.standard.clone();
                app.check_pending_retargets(&scopes).await?;
                app.check_commit_grace(job, path, false).await?;
                let ignored = job.output_ignore();
                let excluded = scopes.iter().find(|path| ignored(path));
                let protection = if let Some(excluded) = excluded {
                    Some(excluded_archive_issue(excluded))
                } else {
                    app.protected_cue_dependency(job, path, None)
                        .await
                        .map_err(retry)?
                };
                let valid = protection.is_none()
                    && app.source_path_owned(job, path).await?
                    && spawn_publication(move || -> Result<bool> {
                        if !source.current(&root)?
                            || !source.unreferenced(&root, &authority)?
                            || (before && !files::blocks(&root, &source.path, &standard))
                        {
                            return Ok(false);
                        }
                        if before {
                            winner.current(&root)
                        } else {
                            files::output_current(
                                &root,
                                assembled.as_ref().unwrap_or(&winner),
                                publication.as_ref(),
                            )
                        }
                    })
                    .await??;
                let next = if let Some(issue) = protection {
                    State::Finished(Outcome::Protected(issue))
                } else if !valid || (!before && work.plan.policy == LoserDisposition::StandardPath)
                {
                    State::Finished(Outcome::Kept)
                } else if moving {
                    move_unit::prepare(journal, &unit, destination).await?
                } else if work.plan.strategy == UnitStrategy::Merge
                    && work.assembly.is_none()
                    && unit
                        .evidence
                        .music_unit()
                        .compare(&work.plan.winner.evidence.music_unit())
                        != crate::domain::music_unit::UnitComparison::Identical
                {
                    // A physical move receipt cannot prove that a losing
                    // unit's distinct metadata or attachments were merged.
                    State::Finished(Outcome::Kept)
                } else {
                    let keeper = work.assembly.as_ref().unwrap_or(&work.plan.winner);
                    remove_unit::prepare(journal, &unit, keeper, work.publication.as_ref()).await?
                };
                (next, None)
            }
            State::Move(movement) => {
                move_unit::advance(journal, work, &unit, *movement, mode).await?
            }
            State::Delete(removal) => remove_unit::advance(journal, &unit, *removal, mode).await?,
        };
        let mut preview_changed = false;
        if let State::Delete(removal) = &next {
            let preview = removal.preview(path);
            if work.deletion_previews.get(path) != Some(&preview) {
                work.deletion_previews.insert(path.to_owned(), preview);
                preview_changed = true;
            }
        }
        work.states.insert(path.to_owned(), next);
        journal
            .save(work, observation.as_ref(), preview_changed)
            .await?;
    }
}

fn retry(error: anyhow::Error) -> anyhow::Error {
    if let Err(cancelled) = check_cancelled() {
        return cancelled;
    }
    if error.is::<Deferred>()
        || error.is::<crate::infrastructure::filesystem::PublicationUnverified>()
    {
        return error;
    }
    let path = crate::infrastructure::filesystem::activity::busy_path(&error);
    if let Some(path) = path {
        return Deferred::busy_path(path);
    }
    let detail = crate::application::diagnostics::error_message(&error);
    Deferred::reconciliation(FileErrorStage::Verify, detail).into()
}

fn reconcile(path: &str, error: anyhow::Error) -> anyhow::Error {
    check_cancelled()
        .err()
        .unwrap_or_else(|| mapping_error(FileErrorStage::Verify, path, error))
}
