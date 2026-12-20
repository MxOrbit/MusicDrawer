mod empty_directories;
mod stage;
#[cfg(test)]
mod tests;
mod validate;

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, AtFlags, Stat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use task_engine::{Failure, FailureKind, RetryClass};

use super::{
    Application, queue,
    recovery::{self, RecoveryEvidence},
    root_key,
    scan::LibraryMount,
};
use crate::{
    application::{albums::RetargetState, diagnostics::error_message, telemetry::now_ms},
    domain::{
        admission::normalized_path,
        cleanup::{
            CleanupEntryKind, CleanupFindingKind, CleanupOutcome, CleanupReason, CleanupResult,
            CleanupReviewItem, CleanupReviewState, CleanupTrigger, CleanupWork,
        },
        inventory::{FileVersion, InventoryObservation, ObservationChange, Publish},
        jobs::{Job, JobKind},
        tagging::TagField,
    },
    infrastructure::{
        discovery,
        filesystem::{
            PinnedDirectory,
            activity::{self, MoveBusy},
            links, open_parent,
        },
        storage::ManagedLink,
    },
};
pub(super) use empty_directories::empty_directory_batch_candidate;
use stage::{Effect, Stage, Step};
use validate::{Member, Plan, Validation, path_error};

#[derive(Debug)]
pub(super) struct CleanupEvidenceConflict(pub(super) String);

impl fmt::Display for CleanupEvidenceConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Could not reconcile cleanup evidence at {}", self.0)
    }
}

impl std::error::Error for CleanupEvidenceConflict {}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Rejected {
    reason: CleanupReason,
    detail: String,
}

impl Rejected {
    fn new(reason: CleanupReason, path: &str) -> Self {
        Self {
            reason,
            detail: path.to_owned(),
        }
    }

    fn io(path: &str, error: impl fmt::Display) -> Self {
        Self {
            reason: CleanupReason::Io,
            detail: format!("{path}: {error}"),
        }
    }
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Rejected {}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Journal {
    planned: usize,
    effects: Vec<Effect>,
    active: Option<Box<Stage>>,
    active_alias: Option<ManagedLink>,
    unapplied_alias: Option<ManagedLink>,
    retarget: Option<RetargetState>,
    applied: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    library_inventory: Option<FileVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped: Option<Rejected>,
}

pub(super) fn review_checkpoint(root: &Path, path: String, payload: &str) -> CleanupReviewItem {
    let mut item = CleanupReviewItem {
        path,
        workspace: None,
        state: CleanupReviewState::Unverified,
    };
    let Ok(journal) = serde_json::from_str::<Journal>(payload) else {
        return item;
    };
    if journal.applied > journal.effects.len() || journal.effects.len() > journal.planned {
        return item;
    }
    if let Some(stage) = &journal.active {
        item.path.clone_from(&stage.path);
        item.workspace = Some(stage.workspace_path());
    }
    // Unacknowledged publications may still need inventory or alias repair.
    // This action can settle the active filesystem step and verified effects.
    if journal.applied == journal.effects.len() && journal.retarget.is_none() {
        item.state = journal
            .active
            .as_ref()
            .map_or(CleanupReviewState::Ready, |stage| {
                stage.review(root).unwrap_or(CleanupReviewState::Unverified)
            });
    }
    item
}

pub(super) fn recovery_paths(payload: &str) -> Result<Vec<String>> {
    let journal: Journal = serde_json::from_str(payload)?;
    let mut paths = Vec::new();
    if let Some(stage) = journal.active {
        paths.push(stage.workspace_path());
        paths.push(stage.path);
    }
    if let Some(alias) = journal.active_alias.or(journal.unapplied_alias) {
        paths.extend([alias.link_path, alias.target_path]);
    }
    if let Some(retarget) = journal.retarget {
        let (alias, target, stage) = retarget.recovery_paths();
        paths.extend([alias.to_owned(), target.to_owned(), stage]);
    }
    paths.extend(
        journal
            .effects
            .into_iter()
            .skip(journal.applied)
            .map(|effect| effect.path),
    );
    Ok(paths)
}

#[derive(Debug)]
pub(super) struct CleanupTargetWait(pub(super) i64);

impl fmt::Display for CleanupTargetWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Cleanup target waiting until {}", self.0)
    }
}

impl std::error::Error for CleanupTargetWait {}

#[derive(Debug)]
struct UnrecordedCheckpoint;

impl fmt::Display for UnrecordedCheckpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The prepared cleanup checkpoint was not committed")
    }
}

impl std::error::Error for UnrecordedCheckpoint {}

impl Application {
    pub(in crate::application) async fn retire_restored_automatic_cleanup_checkpoints(
        &self,
        root: &str,
    ) -> Result<()> {
        for (operation, ordinal, path, payload) in self
            .store
            .interrupted_automatic_cleanup_checkpoints(root)
            .await?
        {
            queue::check_shutdown()?;
            let journal: Journal = match serde_json::from_str(&payload) {
                Ok(journal) => journal,
                Err(_) => continue,
            };
            // An already-restored directory can be settled without publishing any effects.
            if journal.planned == 0
                || journal.applied != 0
                || !journal.effects.is_empty()
                || journal.active_alias.is_some()
                || journal.unapplied_alias.is_some()
                || journal.retarget.is_some()
                || journal.library_inventory.is_some()
            {
                continue;
            }
            let Some(stage) = journal.active else {
                continue;
            };
            let library = self.root.clone();
            let result =
                queue::spawn_publication(move || stage.retire_restored_directory(&library)).await?;
            match result {
                Ok(true) => {
                    self.store
                        .clear_interrupted_automatic_cleanup_checkpoint(
                            &operation, ordinal, &payload,
                        )
                        .await?;
                }
                Ok(false) => {}
                Err(error) => {
                    let detail = error_message(&error);
                    tracing::warn!(%operation, %path, %detail, "automatic cleanup checkpoint awaits reconciliation");
                }
            }
        }
        Ok(())
    }

    pub(super) async fn execute_cleanup_target(
        &self,
        job: &Job,
        operation: &str,
        trigger: CleanupTrigger,
        target: CleanupWork,
        cancel_only: bool,
    ) -> Result<CleanupResult> {
        queue::check_cancelled()?;
        let library_delete = job.kind == JobKind::LibraryDelete;
        let scope = if library_delete { "" } else { &job.directory };
        let path = target.entry.entry.path.clone();
        let ordinal = target.ordinal;
        let checkpointed = target.checkpoint.is_some();
        let mut journal: Journal = target
            .checkpoint
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| conflict(&path).context(error))?
            .unwrap_or_default();
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("cleanup scan lacks a root key")?;
        let expected = self.inventory_root_key()?;
        if expected != key || root_key(&self.root)? != key {
            if checkpointed {
                return Err(conflict(&path));
            }
            return Ok(result(
                operation,
                trigger,
                &journal,
                Some(Rejected::new(CleanupReason::Protected, &path)),
            ));
        }

        ensure!(
            library_delete || job.cleanup_scan.is_some(),
            "cleanup scan lacks options"
        );
        let mut stopped = journal.stopped.clone();
        if cancel_only && stopped.is_none() {
            stopped = Some(Rejected::new(CleanupReason::Interrupted, &path));
        }
        if stopped.is_none()
            && let Some(failure) = self
                .store
                .cleanup_target_retry_failure(&job.id, operation, ordinal)
                .await?
        {
            stopped = Some(Rejected::io(&path, failure.detail));
        }
        let plan = if stopped.is_some() {
            None
        } else {
            match Plan::build(
                scope,
                target,
                job,
                trigger,
                self.cleanup_grace_ms,
                library_delete,
            ) {
                Ok(plan) => {
                    if !checkpointed {
                        journal.planned = plan.paths.len();
                        if library_delete {
                            journal.library_inventory = plan.get(&path).proof.inventory.clone();
                        }
                    } else {
                        ensure!(
                            journal.planned == plan.paths.len()
                                && journal
                                    .effects
                                    .iter()
                                    .map(|effect| &effect.path)
                                    .eq(plan.paths.iter().take(journal.effects.len()))
                                && journal
                                    .active
                                    .as_ref()
                                    .is_none_or(|stage| plan.paths.get(journal.effects.len())
                                        == Some(&stage.path)),
                            conflict(&path)
                        );
                    }
                    Some(Arc::new(plan))
                }
                Err(error) if !checkpointed => {
                    return classify(operation, trigger, &journal, &path, error);
                }
                Err(error) => return Err(conflict(&path).context(error)),
            }
        };
        if let Some(plan) = &plan
            && !plan.dependencies.is_empty()
        {
            let paths = plan
                .dependencies
                .iter()
                .map(|dependency| dependency.path.clone())
                .collect::<Vec<_>>();
            let receipts = self
                .store
                .cleanup_dependency_receipts(&job.id, &paths)
                .await?;
            let receipts = receipts
                .iter()
                .map(|(path, stamp, in_grace)| {
                    ((path.as_str(), super::scan::exact_stamp(stamp)), *in_grace)
                })
                .collect::<HashMap<_, _>>();
            let unmet = plan.dependencies.iter().filter_map(|dependency| {
                let key = (dependency.path.as_str(), dependency.stamp.as_str());
                let in_grace = match receipts.get(&key) {
                    Some(false) => return None,
                    Some(true) => trigger == CleanupTrigger::Automatic,
                    None => false,
                };
                Some((dependency, in_grace))
            });
            // An unverified dependency takes precedence over a graceful deferral.
            if let Some((dependency, in_grace)) = unmet.min_by_key(|(_, in_grace)| *in_grace) {
                let stop = Rejected {
                    reason: if in_grace {
                        CleanupReason::GracePeriod
                    } else {
                        CleanupReason::DependencyBlocked
                    },
                    detail: format!("No verified cleanup result for {}", dependency.path),
                };
                if checkpointed {
                    return Err(conflict(&path).context(stop));
                }
                return Ok(result(operation, trigger, &journal, Some(stop)));
            }
        }

        // Cleanup has its own journal, outside file_intents. Share the lock
        // editor's path lease through exchange, including a resumed private edit.
        let _edit_lease = if trigger == CleanupTrigger::Automatic
            && plan.as_ref().is_some_and(|plan| plan.edit)
        {
            let lease = self.queue.wait_reserve(operation, &path, &[&path]).await?;
            if let Some(file) = self.store.inventory_path(&key, &path).await?
                && self
                    .store
                    .locked_fields(&key, &file.id)
                    .await?
                    .contains(&TagField::Lyrics)
            {
                // Settling discards an unpublished edit but still acknowledges
                // an exchange that succeeded before its checkpoint was saved.
                stopped = Some(Rejected::new(CleanupReason::Protected, &path));
            }
            Some(lease)
        } else {
            None
        };
        let mut preflight = !checkpointed;
        let ignores = super::cleanup_ignore(job, self.root.clone());

        loop {
            queue::check_cancelled()?;
            if let Err(error) = self
                .publish_cleanup_effects(&key, operation, ordinal, &mut journal, library_delete)
                .await
            {
                if error.is::<sqlx::Error>()
                    || error.is::<tokio::task::JoinError>()
                    || error.is::<CleanupEvidenceConflict>()
                    || queue::is_cancellation(&error)
                    || error.is::<queue::Stopping>()
                {
                    return Err(error);
                }
                if let Some(at) = self
                    .wait_cleanup_target(operation, ordinal, &path, &error)
                    .await?
                {
                    return Err(CleanupTargetWait(at).into());
                }
                return Err(conflict(&path).context(error));
            }
            let settling = stopped.is_some();
            let Some(next_path) = journal
                .active
                .as_ref()
                .map(|active| active.path.as_str())
                .or_else(|| {
                    (!settling)
                        .then(|| {
                            plan.as_ref()?
                                .paths
                                .get(journal.effects.len())
                                .map(String::as_str)
                        })
                        .flatten()
                })
            else {
                break;
            };
            let next_path = next_path.to_owned();
            let root = self.root.clone();
            let current_plan = plan.clone();
            let effects = journal.effects.clone();
            let protected = if settling {
                Vec::new()
            } else {
                self.store
                    .sources_for_root(&key)
                    .await?
                    .into_iter()
                    .map(|source| normalized_path(&source.config.directory))
                    .chain([PathBuf::new()])
                    .chain((!library_delete).then(|| normalized_path(scope)))
                    .collect::<Vec<_>>()
            };
            let root_binding = key.clone();
            let active = journal.active.clone();
            let evidence = if settling {
                RecoveryEvidence::default()
            } else if current_plan.as_ref().is_some_and(|plan| {
                plan.plain_root_empty_directory() || plan.standalone_library_file()
            }) {
                RecoveryEvidence::for_direct_targets(self, operation, library_delete).await?
            } else {
                RecoveryEvidence::load_for_execution(self, scope, operation, library_delete).await?
            };
            let alias = if !settling && (active.is_none() || library_delete) {
                self.store.managed_link(&key, &next_path).await?
            } else {
                None
            };
            let source_pending = library_delete
                && !settling
                && active.is_none()
                && self.store.inventory_path_pending(&key, &next_path).await?;
            let references = if !settling && current_plan.as_ref().is_some_and(|plan| !plan.edit) {
                self.store.managed_links(&key, &next_path).await?
            } else {
                Vec::new()
            };
            let observe_all_locks = preflight;
            let permit = queue::interruptible(self.queue.active_slot()).await??;
            let operand = next_path.clone();
            let ignores = ignores.clone();
            let worked = queue::spawn_publication(self.activity.recording(move || {
                let next_path = operand;
                ensure!(root_key(&root)? == root_binding, conflict(&next_path));
                ensure!(
                    !source_pending,
                    Rejected::new(CleanupReason::Protected, &next_path)
                );
                let validation = Validation {
                    root: &root,
                    evidence: &evidence,
                    protected_dirs: &protected,
                    ignores: &ignores,
                    effects: &effects,
                    workspace: None,
                    staged: None,
                    check_locks: false,
                    now: now_ms(),
                };
                if let Some(active) = active {
                    let mount = library_delete
                        .then(|| LibraryMount::open(&root))
                        .transpose()?;
                    if let Some(mount) = &mount {
                        let (parent, name) = open_parent(&root, &next_path)
                            .map_err(|error| conflict(&next_path).context(error))?;
                        ensure!(mount.contains(&parent, name, None)?, conflict(&next_path));
                    }
                    let workspace = active.workspace_path();
                    let step = active.step(
                        &root,
                        settling,
                        |_, _| {
                            let plan = current_plan.as_ref().expect("live selection");
                            plan.validate(Validation {
                                workspace: Some(&workspace),
                                ..validation
                            })?;
                            if library_delete {
                                verify_library_alias(
                                    &root,
                                    plan.get(&next_path),
                                    alias.as_ref(),
                                    false,
                                )?;
                            }
                            verify_references(&root, &references, &next_path)
                        },
                        |parent, private, stat| {
                            let plan = current_plan.as_ref().expect("live selection");
                            let member = plan.get(&next_path);
                            if let Some(mount) = &mount {
                                ensure!(
                                    mount.contains(private, stage::SLOT, Some(stat))?,
                                    Rejected::new(CleanupReason::Protected, &next_path)
                                );
                                verify_library_alias(&root, member, alias.as_ref(), true)?;
                                // Moving this audio can change another stem's ownership.
                                // Its own sidecar names still resolve in the original parent.
                                member.check_library_lyrics(parent)?;
                            }
                            plan.protect_scope(
                                &next_path,
                                member.snapshot.entry.kind == CleanupEntryKind::Directory,
                                &protected,
                                &evidence,
                            )?;
                            plan.validate(Validation {
                                workspace: Some(&workspace),
                                staged: Some(&next_path),
                                ..validation
                            })?;
                            plan.check_orphan(
                                &root,
                                &next_path,
                                Some(&next_path),
                                &evidence,
                                &ignores,
                            )?;
                            if member.snapshot.entry.kind == CleanupEntryKind::Symlink {
                                checked_link_at(
                                    &root,
                                    parent,
                                    Some((private, stat)),
                                    member,
                                    &evidence,
                                    plan.invalid_direct(),
                                    plan.force_link(),
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                    return Ok(Transition::Step(step));
                }

                let plan = current_plan.as_ref().expect("live selection");
                plan.validate(Validation {
                    check_locks: observe_all_locks,
                    ..validation
                })?;
                if observe_all_locks {
                    for path in &plan.paths {
                        let (parent, name) =
                            open_parent(&root, path).map_err(|error| path_error(error, path))?;
                        let _ = read_entry(&parent, name)?
                            .ok_or_else(|| Rejected::new(CleanupReason::Missing, path))?;
                    }
                }
                verify_references(&root, &references, &next_path)?;
                let member = plan.get(&next_path);
                let (parent, name) = open_parent(&root, &next_path)
                    .map_err(|error| path_error(error, &next_path))?;
                let stat = read_entry(&parent, name)?
                    .ok_or_else(|| Rejected::new(CleanupReason::Missing, &next_path))?;
                let selected_version = super::scan::EntryVersion::of(&stat);
                ensure!(
                    parent.ancestors == member.proof.parents
                        && selected_version.identity == member.proof.version.identity,
                    Rejected::new(CleanupReason::Changed, &next_path)
                );
                let alias = if library_delete {
                    verify_library_alias(&root, member, alias.as_ref(), false)?;
                    alias.filter(|_| member.snapshot.entry.kind == CleanupEntryKind::Symlink)
                } else {
                    match alias {
                        Some(row)
                            if member
                                .snapshot
                                .entry
                                .link
                                .as_ref()
                                .is_some_and(|link| link.managed) =>
                        {
                            let receipt = row
                                .proven_receipt()
                                .ok_or_else(|| Rejected::new(CleanupReason::Changed, &next_path))?;
                            ensure!(
                                links::owns_alias(&root, &receipt)?,
                                Rejected::new(CleanupReason::Changed, &next_path)
                            );
                            Some(row)
                        }
                        _ => None,
                    }
                };
                let stage = Stage::prepare(
                    &root,
                    &next_path,
                    member.snapshot.entry.kind,
                    &stat,
                    plan.edit,
                    &parent.ancestors,
                )?;
                Ok::<_, anyhow::Error>(Transition::Prepared(Box::new(stage), alias))
            }))
            .await?;
            drop(permit);

            match worked {
                Ok(Transition::Prepared(stage, alias)) => {
                    self.activity.reset_busy(operation, &path);
                    preflight = false;
                    journal.active = Some(stage);
                    journal.active_alias = alias;
                    if let Err(error) = self
                        .save_cleanup_checkpoint(operation, ordinal, &journal)
                        .await
                    {
                        if error.is::<UnrecordedCheckpoint>() {
                            let stage = journal.active.take().expect("newly prepared workspace");
                            let root = self.root.clone();
                            let _ = queue::spawn_publication(move || {
                                stage.step(
                                    &root,
                                    true,
                                    |_, _| unreachable!("discard only"),
                                    |_, _, _| unreachable!("discard only"),
                                )
                            })
                            .await;
                        }
                        return Err(error);
                    }
                }
                Ok(Transition::Step(Step::Moved(stage))) => {
                    self.activity.reset_busy(operation, &path);
                    journal.active = Some(stage);
                    self.save_cleanup_checkpoint(operation, ordinal, &journal)
                        .await?;
                }
                Ok(Transition::Step(Step::Finished(effect))) => {
                    self.activity.reset_busy(operation, &path);
                    journal.active = None;
                    journal.effects.push(effect);
                    journal.unapplied_alias = journal.active_alias.take();
                    self.save_cleanup_checkpoint(operation, ordinal, &journal)
                        .await?;
                }
                Ok(Transition::Step(Step::Restored)) => {
                    self.activity.reset_busy(operation, &path);
                    journal.active = None;
                    journal.active_alias = None;
                    if !settling {
                        stopped = Some(Rejected::new(CleanupReason::Changed, &next_path));
                    }
                    journal.stopped.clone_from(&stopped);
                    self.save_cleanup_checkpoint(operation, ordinal, &journal)
                        .await?;
                }
                Ok(Transition::Step(Step::Rejected(rejection))) => {
                    self.activity.reset_busy(operation, &path);
                    journal.active = None;
                    journal.active_alias = None;
                    if !settling {
                        stopped = Some(rejection);
                    }
                    journal.stopped.clone_from(&stopped);
                    self.save_cleanup_checkpoint(operation, ordinal, &journal)
                        .await?;
                }
                Err(error)
                    if queue::is_cancellation(&error)
                        || error.is::<queue::Stopping>()
                        || error.is::<CleanupEvidenceConflict>() =>
                {
                    return Err(error);
                }
                Err(error) => {
                    let busy = error.is::<MoveBusy>();
                    if let Some(at) = self
                        .wait_cleanup_target(operation, ordinal, &path, &error)
                        .await?
                    {
                        return Err(CleanupTargetWait(at).into());
                    }
                    if settling {
                        return Err(conflict(&next_path).context(error));
                    }
                    stopped = Some(if busy {
                        Rejected::new(CleanupReason::Busy, &next_path)
                    } else {
                        error
                            .downcast::<Rejected>()
                            .unwrap_or_else(|error| Rejected::io(&next_path, error_message(&error)))
                    });
                    if journal.active.is_some() {
                        journal.stopped.clone_from(&stopped);
                        self.save_cleanup_checkpoint(operation, ordinal, &journal)
                            .await?;
                    }
                }
            }
        }
        self.activity.reset_busy(operation, &path);
        Ok(result(operation, trigger, &journal, stopped))
    }

    async fn wait_cleanup_target(
        &self,
        operation: &str,
        ordinal: i64,
        path: &str,
        error: &anyhow::Error,
    ) -> Result<Option<i64>> {
        if error.is::<MoveBusy>()
            || error
                .downcast_ref::<queue::Deferred>()
                .is_some_and(|wait| wait.reason == "file_busy")
        {
            let blocker = activity::busy_path(error).unwrap_or(path);
            let wake = self
                .store
                .wait_for_cleanup_target(operation, ordinal, self.queue.file_busy_timeout)
                .await?;
            if wake.is_some() {
                self.activity.busy_for(
                    operation,
                    path,
                    &BTreeSet::from([blocker.into()]),
                    Instant::now(),
                );
            }
            return Ok(wake);
        }
        if error.is::<Rejected>() {
            return Ok(None);
        }
        let kind = queue::failure_kind(error);
        if !matches!(
            kind,
            FailureKind::Retry(RetryClass::FileIo | RetryClass::Unknown)
        ) {
            return Ok(None);
        }
        self.store
            .retry_cleanup_target(
                operation,
                ordinal,
                &Failure {
                    kind,
                    detail: error_message(error),
                },
            )
            .await
    }

    async fn save_cleanup_checkpoint(
        &self,
        operation: &str,
        ordinal: i64,
        journal: &Journal,
    ) -> Result<()> {
        let payload = serde_json::to_string(journal)?;
        match self
            .store
            .checkpoint_cleanup_target(operation, ordinal, &payload)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => match self
                .store
                .cleanup_target_checkpoint(operation, ordinal)
                .await
            {
                Ok(Some(saved)) if saved == payload => Ok(()),
                Ok(None) => Err(error.context(UnrecordedCheckpoint)),
                _ => Err(error),
            },
        }
    }

    async fn publish_cleanup_effects(
        &self,
        key: &str,
        operation: &str,
        ordinal: i64,
        journal: &mut Journal,
        library_delete: bool,
    ) -> Result<()> {
        while let Some(effect) = journal.effects.get(journal.applied) {
            if let Some(alias) = &journal.unapplied_alias {
                ensure!(alias.link_path == effect.path, conflict(&effect.path));
                self.store.forget_managed_link(key, alias).await?;
            }
            if let Some(replacement) = &effect.replacement {
                let next = self
                    .retarget_managed_links(
                        &effect.path,
                        &effect.path,
                        &replacement.original,
                        &replacement.installed,
                        true,
                        journal.retarget.as_ref(),
                    )
                    .await?;
                if let Some(next) = next {
                    journal.retarget = Some(next);
                    self.save_cleanup_checkpoint(operation, ordinal, journal)
                        .await?;
                    continue;
                }
                let root = self.root.clone();
                let path = effect.path.clone();
                let installed = replacement.installed.clone();
                let (media, observed) = queue::spawn_publication(move || {
                    discovery::read_cached(&root, &path, &installed, None)
                })
                .await??;
                let expected = self.store.inventory_path(key, &effect.path).await?;
                let change = if expected.as_ref().is_some_and(|prior| {
                    prior.identity == replacement.original_inventory_identity
                        || prior.identity == observed.identity
                }) {
                    ObservationChange::Write {
                        identity: observed.identity,
                        version: observed.version,
                        media,
                    }
                } else {
                    ObservationChange::Read {
                        identity: observed.identity,
                        version: observed.version,
                        media,
                    }
                };
                let saved = self
                    .store
                    .observe_file(
                        key,
                        &InventoryObservation {
                            path: effect.path.clone(),
                            expected,
                            change,
                        },
                    )
                    .await?;
                ensure!(
                    !matches!(saved, Publish::Stale),
                    "cleanup inventory changed before publication"
                );
            } else if library_delete {
                if let Some(confirmed) = &journal.library_inventory {
                    self.retire_library_audio(key, &effect.path, confirmed)
                        .await?;
                }
                self.forget_stale_library_links(key, &effect.path).await?;
            }
            journal.applied += 1;
            journal.unapplied_alias = None;
            journal.retarget = None;
            self.save_cleanup_checkpoint(operation, ordinal, journal)
                .await?;
        }
        Ok(())
    }

    async fn retire_library_audio(
        &self,
        key: &str,
        path: &str,
        confirmed: &FileVersion,
    ) -> Result<()> {
        // The effect proves removal of the confirmed object even if a new
        // object now occupies its name. A scan may have refreshed the old row.
        while let Some(current) = self.store.inventory_path(key, path).await? {
            if current.id != confirmed.id || current.identity != confirmed.identity {
                break;
            }
            let saved = self
                .store
                .observe_file(
                    key,
                    &InventoryObservation {
                        path: path.to_owned(),
                        expected: Some(current),
                        change: ObservationChange::Missing,
                    },
                )
                .await?;
            if saved != Publish::Stale {
                break;
            }
            queue::check_cancelled()?;
        }
        Ok(())
    }

    async fn forget_stale_library_links(&self, key: &str, path: &str) -> Result<()> {
        let references = self.store.managed_links(key, path).await?;
        if references.is_empty() {
            return Ok(());
        }
        let root = self.root.clone();
        let stale = queue::spawn_publication(move || {
            let mut stale = Vec::new();
            for row in references {
                queue::check_cancelled()?;
                if let Some(receipt) = row.proven_receipt()
                    && links::owns_alias(&root, &receipt)?
                    && links::owns_target(&root, &receipt)?
                {
                    continue;
                }
                stale.push(row);
            }
            Ok::<_, anyhow::Error>(stale)
        })
        .await??;
        for row in stale {
            self.store.forget_managed_link(key, &row).await?;
        }
        Ok(())
    }
}

enum Transition {
    Prepared(Box<Stage>, Option<ManagedLink>),
    Step(Step),
}

fn classify(
    operation: &str,
    trigger: CleanupTrigger,
    journal: &Journal,
    path: &str,
    error: anyhow::Error,
) -> Result<CleanupResult> {
    let stop = error
        .downcast::<Rejected>()
        .unwrap_or_else(|error| Rejected::io(path, error_message(&error)));
    Ok(result(operation, trigger, journal, Some(stop)))
}

fn result(
    operation: &str,
    trigger: CleanupTrigger,
    journal: &Journal,
    stopped: Option<Rejected>,
) -> CleanupResult {
    let (outcome, reason, detail) =
        if journal.planned > 0 && journal.effects.len() == journal.planned {
            (CleanupOutcome::Cleaned, None, None)
        } else if let Some(stopped) = stopped {
            let outcome = match stopped.reason {
                CleanupReason::GracePeriod
                | CleanupReason::LinkParentMissing
                | CleanupReason::Busy
                | CleanupReason::Interrupted
                    if journal.effects.is_empty() =>
                {
                    CleanupOutcome::Deferred
                }
                CleanupReason::Io | CleanupReason::Interrupted | CleanupReason::Busy => {
                    CleanupOutcome::Failed
                }
                _ => CleanupOutcome::Invalidated,
            };
            (outcome, Some(stopped.reason), Some(stopped.detail))
        } else {
            (
                CleanupOutcome::Deferred,
                Some(CleanupReason::Interrupted),
                None,
            )
        };
    CleanupResult {
        trigger,
        outcome,
        reason,
        detail,
        at: now_ms(),
        freed_bytes: journal
            .effects
            .iter()
            .try_fold(0i64, |total, effect| total.checked_add(effect.freed?)),
        operation_id: operation.to_owned(),
    }
}

fn conflict(path: &str) -> anyhow::Error {
    CleanupEvidenceConflict(path.to_owned()).into()
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn read_entry(parent: &PinnedDirectory, name: &str) -> Result<Option<Stat>> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn verify_references(root: &Path, references: &[ManagedLink], path: &str) -> Result<()> {
    for reference in references {
        queue::check_cancelled()?;
        if let Some(receipt) = reference.proven_receipt()
            && links::owns_alias(root, &receipt)?
            && links::owns_target(root, &receipt)?
        {
            return Err(Rejected {
                reason: CleanupReason::Protected,
                detail: format!("{path} has a managed reference at {}", reference.link_path),
            }
            .into());
        }
    }
    Ok(())
}

fn verify_library_alias(
    root: &Path,
    member: &Member,
    current: Option<&ManagedLink>,
    staged: bool,
) -> Result<()> {
    if member.snapshot.entry.kind != CleanupEntryKind::Symlink {
        return Ok(());
    }
    let path = member.path();
    let changed = || Rejected::new(CleanupReason::Changed, path);
    let frozen = member.proof.library_alias.as_ref().ok_or_else(changed)?;
    ensure!(current == Some(frozen), changed());
    let receipt = frozen.proven_receipt().ok_or_else(changed)?;
    // After rename Stage verifies the displaced inode and checked_link_at
    // rechecks its raw link contents using the original parent as the basis.
    ensure!(
        (staged || links::owns_alias(root, &receipt)?) && links::owns_target(root, &receipt)?,
        changed()
    );
    Ok(())
}

fn checked_link_at(
    root: &Path,
    parent: &PinnedDirectory,
    staged: Option<(&PinnedDirectory, &Stat)>,
    member: &Member,
    evidence: &RecoveryEvidence,
    invalid: bool,
    force: bool,
) -> Result<()> {
    use CleanupFindingKind::{LinkLoop, LinkUnverifiable, TargetMissing, TargetParentMissing};
    use CleanupReason::{Changed, LinkRestored};

    let path = member.path();
    let snapshot = member
        .snapshot
        .entry
        .link
        .as_ref()
        .ok_or_else(|| Rejected::new(CleanupReason::Protected, path))?;
    let (link, finding) = if let Some((private, _)) = staged {
        recovery::inspect_staged_link(root, path, parent, private, stage::SLOT, snapshot.managed)?
    } else {
        let managed = evidence.managed(root, path);
        let observed =
            recovery::observe_link(root, path, managed).map_err(|error| path_error(error, path))?;
        ensure!(
            observed.matches(parent, &member.proof.version.exact),
            Rejected::new(Changed, path)
        );
        (observed.link, observed.target.finding())
    };
    ensure!(
        link.raw_target == snapshot.raw_target && link.managed == snapshot.managed,
        Rejected::new(Changed, path)
    );
    let original = member.proof.link_finding;
    if original.is_some() && finding.is_none() {
        return Err(Rejected::new(LinkRestored, path).into());
    }
    if finding == Some(LinkUnverifiable) {
        return Err(Rejected::new(CleanupReason::LinkUnverifiable, path).into());
    }
    if invalid {
        match finding {
            Some(TargetMissing | LinkLoop) => {}
            Some(TargetParentMissing) if force => {}
            Some(TargetParentMissing) => {
                return Err(Rejected::new(CleanupReason::LinkParentMissing, path).into());
            }
            _ => return Err(Rejected::new(Changed, path).into()),
        }
    } else {
        ensure!(original == finding, Rejected::new(Changed, path));
    }
    ensure!(
        link.resolved_target == snapshot.resolved_target,
        Rejected::new(Changed, path)
    );
    Ok(())
}
