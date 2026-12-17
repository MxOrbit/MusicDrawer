use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    Journal, Mode, Outcome, State, VerifiedUnit, Work, aliases, check_cancelled, discovery,
    excluded_archive_issue, files, merge_audio, normalized_path, occupies, retry,
    spawn_publication,
};
use crate::{
    domain::{
        inventory::{InventoryObservation, ObservationChange},
        jobs::{ItemStatus, JobItem},
        media::Media,
    },
    infrastructure::filesystem::{PublicationUnverified, activity::MoveBusy},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Move {
    intent: merge_audio::Intent,
    aliases: Vec<aliases::Alias>,
    published: bool,
}

impl Move {
    pub(super) fn target(&self) -> String {
        self.intent.target_path()
    }

    pub(super) fn published(&self) -> bool {
        self.published
    }
}

pub(super) async fn prepare(
    journal: &Journal<'_>,
    unit: &VerifiedUnit,
    destination: Option<&str>,
) -> Result<State> {
    let root = journal.app.root.clone();
    let source = unit.clone();
    let directory = destination.map(str::to_owned);
    let intent = spawn_publication(move || {
        if !source.current(&root)? {
            return Ok(None);
        }
        if let Some(directory) = directory {
            let parent = normalized_path(&directory);
            let name = Path::new(&source.path)
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid archive loser path")?;
            let target = format!("{directory}/{name}");
            if occupies(&source.path, &target) {
                return Ok(None);
            }
            return Ok(propose(&root, &source, "", &target)?.filter(|intent| {
                normalized_path(&intent.target_path()).parent() == Some(parent.as_path())
            }));
        }
        Ok(
            match merge_audio::prepare_displacement(
                &root,
                &source.path,
                &Media::default(),
                &source.identity,
            )? {
                merge_audio::Plan::Ready(intent) => Some(intent),
                merge_audio::Plan::Done(_) => None,
            },
        )
    })
    .await?
    .map_err(retry)?;
    let Some(intent) = intent else {
        return Ok(State::Finished(Outcome::Kept));
    };
    if let Some(path) = intent
        .affected_paths()
        .iter()
        .find(|path| journal.job.output_ignored(path))
    {
        return Ok(State::Finished(Outcome::Protected(excluded_archive_issue(
            path,
        ))));
    }
    let aliases = aliases::capture(journal, unit, None).await?;
    Ok(State::Move(Box::new(Move {
        intent: *intent,
        aliases,
        published: false,
    })))
}

fn propose(
    root: &Path,
    unit: &VerifiedUnit,
    anchor: &str,
    target: &str,
) -> Result<Option<Box<merge_audio::Intent>>> {
    match merge_audio::prepare(
        root,
        &unit.path,
        &Media::default(),
        anchor,
        target,
        &unit.identity,
    )? {
        merge_audio::Plan::Ready(intent) => Ok(Some(intent)),
        merge_audio::Plan::Done(_) => Ok(None),
    }
}

pub(super) async fn advance(
    journal: &mut Journal<'_>,
    work: &Work,
    unit: &VerifiedUnit,
    mut movement: Move,
    mode: Mode,
) -> Result<(State, Option<InventoryObservation>)> {
    let app = journal.app;
    let target = movement.intent.target_path();
    let paths = movement.intent.affected_paths();
    let scope = paths.iter().map(String::as_str).collect::<Vec<_>>();
    let _lease = app.queue.reserve(&journal.job.id, journal.input, &scope)?;
    let root = app.root.clone();
    if !movement.published {
        if mode == Mode::Reconcile {
            let intent = movement.intent.clone();
            let published = spawn_publication(move || {
                if intent.unpublished(&root)? {
                    intent.retire_stage(&root)?;
                    return Ok(false);
                }
                let item = merge_audio::reconcile(&root, &intent, None)?;
                Ok(item.status == ItemStatus::Updated && item.actual_path == intent.target_path())
            })
            .await?
            .map_err(|error| super::reconcile(&unit.path, error))?;
            if !published {
                return Ok((State::Waiting, None));
            }
            movement.published = true;
            return Ok((State::Move(Box::new(movement)), None));
        }
        if let Some(issue) = app
            .protected_move_dependency(journal.job, &movement.intent, None)
            .await
            .map_err(retry)?
        {
            let intent = movement.intent;
            return spawn_publication(move || {
                if !intent.unpublished(&root)? {
                    return Err(super::Deferred::reconciliation(issue.stage, issue.message).into());
                }
                intent.retire_stage(&root)?;
                Ok(State::Finished(Outcome::Protected(issue)))
            })
            .await?
            .map_err(retry)
            .map(|state| (state, None));
        }
        let source = unit.clone();
        let winner = work.plan.winner.clone();
        let assembled = work.assembly.clone();
        let publication = work.publication.clone();
        let job_dir = journal.job.directory.clone();
        let pending_aliases = app.pending_retargets(app.inventory_root_key()?).await?;
        if pending_aliases.values().any(|(from, to)| {
            paths
                .iter()
                .any(|path| path == &from.target_path || path == to)
        }) {
            return Err(retry(MoveBusy::at(&unit.path)));
        }
        let (result, latest) = apply_move(journal, work, movement.clone(), unit, move |root| {
            let winner_current = if mode == Mode::BeforePlacement {
                winner.current(root)?
            } else {
                files::output_current(
                    root,
                    assembled.as_ref().unwrap_or(&winner),
                    publication.as_ref(),
                )?
            };
            Ok(winner_current && source.current(root)? && source.unreferenced(root, &job_dir)?)
        })
        .await?;
        movement.intent = latest;
        let Some(item) = result else {
            return Ok((State::Finished(Outcome::Kept), None));
        };
        if item.status != ItemStatus::Updated || item.actual_path != target {
            return Ok((State::Finished(Outcome::Kept), None));
        }
        movement.published = true;
        return Ok((State::Move(Box::new(movement)), None));
    }

    if let Some(alias) = movement.aliases.last_mut() {
        let target = if alias.source() == unit.path {
            Some((target.clone(), unit.identity.clone()))
        } else {
            movement
                .intent
                .lyric_moves()
                .into_iter()
                .find(|(source, _, _)| source == alias.source())
                .map(|(_, target, identity)| (target, identity))
        };
        if target.is_none()
            || alias
                .advance(journal, target, mode)
                .await
                .map_err(|error| super::reconcile(&unit.path, error))?
        {
            movement.aliases.pop();
        }
        return Ok((State::Move(Box::new(movement)), None));
    }
    let key = app.inventory_root_key()?;
    let (prior, cached) = app.store.inventory_read(key, &unit.path).await?;
    let (expected, _) = app.store.inventory_read(key, &target).await?;
    let destination = target.clone();
    let identity = unit.identity.clone();
    let read = spawn_publication(move || {
        discovery::read_cached(&root, &destination, &identity, cached.as_ref())
    })
    .await?;
    let observation = match read {
        Ok((media, observed)) if observed.identity == unit.physical => {
            let change = match prior
                .filter(|prior| prior.identity == unit.physical && prior.version == unit.version)
            {
                Some(prior) => ObservationChange::Move {
                    source: unit.path.clone(),
                    prior,
                    identity: observed.identity,
                    version: observed.version,
                    media,
                },
                None => ObservationChange::Read {
                    identity: observed.identity,
                    version: observed.version,
                    media,
                },
            };
            Some(InventoryObservation {
                path: target.clone(),
                expected,
                change,
            })
        }
        Ok(_) => {
            return Err(retry(anyhow::anyhow!(
                "The disposition destination {target:?} changed"
            )));
        }
        Err(error) => return Err(retry(error)),
    };
    Ok((State::Finished(Outcome::Moved(target)), observation))
}

async fn apply_move(
    journal: &mut Journal<'_>,
    work: &Work,
    movement: Move,
    unit: &VerifiedUnit,
    validate: impl FnOnce(&Path) -> Result<bool> + Send + 'static,
) -> Result<(Option<JobItem>, merge_audio::Intent)> {
    let app = journal.app;
    let root = app.root.clone();
    let root_key = app.inventory_root_key()?.to_owned();
    let mut previous = journal.previous.clone();
    let store = app.store.clone();
    let job_id = journal.job.id.clone();
    let winner = journal.input.to_owned();
    let unit = unit.clone();
    let mut checkpoint = work.clone();
    let activity = app.activity.clone();
    let (result, intent, previous) = spawn_publication(app.activity.recording(move || {
        let mut latest = movement.intent.clone();
        let mut intent = latest.clone();
        let unpublished = intent.unpublished(&root)?;
        if unpublished && !validate(&root)? {
            intent.retire_stage(&root)?;
            return Ok((None, latest, previous));
        }
        let mut evidence = intent.activity(&root).ok().map(|(evidence, _)| evidence);
        if !unpublished {
            // Finish only a proved publication. A changed source alone must
            // never turn a nominally unpublished plan into a recovery write.
            let target = intent.target_path();
            let owned = discovery::observe_file(&root, &target, &unit.identity)
                .is_ok_and(|observed| observed.identity == unit.physical);
            if !owned {
                return Ok((None, latest, previous));
            }
            match merge_audio::reconcile(&root, &intent, evidence.as_mut()) {
                Ok(item) => return Ok((Some(item), latest, previous)),
                Err(error) if error.is::<PublicationUnverified>() => return Err(error),
                Err(error) if error.is::<merge_audio::Incomplete>() => {}
                Err(error) => return Err(error),
            }
        }
        intent.require_source_stamp(unit.changed);
        check_cancelled()?;
        let item = merge_audio::apply(&root, &intent, evidence.as_mut(), &mut |next| {
            let mut staged = movement.clone();
            staged.intent = next.clone();
            checkpoint
                .states
                .insert(unit.path.clone(), State::Move(Box::new(staged)));
            let payload = serde_json::to_string(&checkpoint)?;
            tokio::runtime::Handle::current().block_on(store.save_archive_disposition(
                &job_id,
                &root_key,
                &winner,
                previous.as_deref(),
                &payload,
                true,
                None,
                false,
            ))?;
            previous = Some(payload);
            latest = next.clone();
            Ok(())
        })?;
        if item.status == ItemStatus::Updated
            && let Some(evidence) = evidence
        {
            activity.record_own(&root, evidence);
        }
        Ok((Some(item), latest, previous))
    }))
    .await?
    .map_err(|error| {
        if check_cancelled().is_err() {
            error
        } else {
            retry(error)
        }
    })?;
    journal.previous = previous;
    Ok((result, intent))
}
