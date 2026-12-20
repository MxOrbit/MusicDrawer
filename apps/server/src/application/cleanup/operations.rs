use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use task_engine::{Clock, SystemClock};
use tokio::{sync::watch, task::JoinSet};

use super::{
    Application,
    execute::{
        CleanupEvidenceConflict, CleanupTargetWait, empty_directory_batch_candidate, recovery_paths,
    },
    queue,
    scan::ScanProof,
};
use crate::domain::{
    admission::{Scope, normalized_path},
    cleanup::{
        CleanupCandidate, CleanupEntry, CleanupEntryKind, CleanupOperation, CleanupOutcome,
        CleanupReason, CleanupRequest, CleanupResult, CleanupStatus, CleanupTrigger, CleanupWork,
    },
    diagnostics::{FileError, FileErrorStage},
    jobs::{Job, JobKind, JobPhase, JobStatus},
};

const PENDING_TARGETS: usize = 24;
const LIBRARY_DELETE_PARALLELISM: usize = 4;
const EMPTY_DIRECTORY_BATCH: usize = 16;

#[cfg(test)]
tokio::task_local! {
    pub(super) static PAUSE_TARGET: (i64, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[derive(Clone)]
struct TargetScope {
    path: PathBuf,
    group: String,
    operands: Scope,
    shared_inodes: BTreeSet<(u64, u64)>,
}

impl TargetScope {
    fn new(target: &CleanupWork, root: &Path, library_delete: bool) -> Self {
        let mut operands = Scope::cleanup_targets();
        let mut shared_inodes = BTreeSet::new();
        let group = target.target.member_id.as_ref().map(|_| &target.candidate);
        add_cleanup_target_scope(
            &mut operands,
            &target.entry.entry,
            target.entry.stamp.as_deref(),
            group,
            target.checkpoint.as_deref(),
        );
        for member in std::iter::once(&target.entry).chain(&target.members) {
            if let Some(link) = member.entry.link.as_ref().filter(|link| link.managed)
                && let Ok(path) = Path::new(&link.resolved_target).strip_prefix(root)
            {
                operands.add_cleanup_path(&path.to_string_lossy(), false);
            }
            if library_delete {
                add_library_delete_operands(
                    &mut operands,
                    &mut shared_inodes,
                    member.stamp.as_deref(),
                );
            }
        }
        operands.compact();
        Self {
            path: normalized_path(&target.entry.entry.path),
            group: target.target.candidate_id.clone(),
            operands,
            shared_inodes,
        }
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.path.parent() == other.path.parent() || self.waiting_conflicts(other)
    }

    fn waiting_conflicts(&self, other: &Self) -> bool {
        self.group == other.group
            || !self.shared_inodes.is_disjoint(&other.shared_inodes)
            || self.operands.conflict(&other.operands).is_some()
    }
}

fn add_library_delete_operands(
    scope: &mut Scope,
    shared_inodes: &mut BTreeSet<(u64, u64)>,
    stamp: Option<&str>,
) {
    if let Some(proof) = stamp.and_then(ScanProof::decode) {
        // A rename or unlink also changes ctime and nlink through a hard
        // link in an otherwise independent directory.
        shared_inodes.insert(proof.version.identity.inode_key());
        // The frozen receipt names the target even when the alias can no
        // longer be resolved from its original location after a restart.
        if let Some(alias) = proof.library_alias {
            scope.add_cleanup_path(&alias.target_path, false);
        }
        for dependency in proof.dependencies {
            scope.add_cleanup_path(&dependency.path, false);
        }
    }
}

pub(crate) fn add_cleanup_target_scope(
    scope: &mut Scope,
    entry: &CleanupEntry,
    stamp: Option<&str>,
    group: Option<&CleanupCandidate>,
    checkpoint: Option<&str>,
) {
    scope.add_cleanup_path(&entry.path, entry.kind == CleanupEntryKind::Directory);
    // Confirmed members are revalidated against the saved group listing.
    if let Some(group) = group.filter(|group| {
        group.entry.kind == CleanupEntryKind::Directory && group.status != CleanupStatus::ScanIssue
    }) {
        scope.add_cleanup_path(&group.entry.path, true);
    }
    if let Some(proof) = stamp.and_then(ScanProof::decode) {
        for dependency in proof.dependencies {
            scope.add_cleanup_path(&dependency.path, false);
        }
    }
    if let Some(paths) = checkpoint.and_then(|payload| recovery_paths(payload).ok()) {
        for path in paths {
            scope.add_cleanup_path(&path, false);
        }
    }
}

pub(crate) fn add_cleanup_recovery_scope(scope: &mut Scope, path: &str, checkpoint: &str) {
    match recovery_paths(checkpoint) {
        Ok(paths) if !paths.is_empty() => {
            for path in paths {
                scope.add_cleanup_path(&path, true);
            }
        }
        _ => scope.add_cleanup_path(path, true),
    }
}

impl Application {
    pub(crate) async fn submit_cleanup_operation(
        &self,
        job: &Job,
        request: &CleanupRequest,
    ) -> Result<Option<CleanupOperation>> {
        let root = self.inventory_root_key()?;
        if super::root_key(&self.root)? != root {
            return Ok(None);
        }
        let operation = self.store.enqueue_cleanup(&job.id, root, request).await?;
        if operation.is_some() {
            self.wake.notify_one();
        }
        Ok(operation)
    }

    pub(crate) async fn cancel_cleanup_operation(&self, operation: &str) -> Result<bool> {
        let accepted = self.store.request_cleanup_cancel(operation).await?;
        if accepted {
            self.signal_cancellation(operation);
        }
        Ok(accepted)
    }

    pub(crate) async fn cleanup_recovery_source(
        &self,
        scan: &str,
        source: &str,
        path: &str,
    ) -> Result<crate::domain::cleanup::CleanupRecoverySource> {
        use crate::domain::cleanup::CleanupRecoverySource as Source;
        let root = self.verified_inventory_root().await?;
        if self.store.root_key(scan).await?.as_deref() != Some(root) {
            return Ok(Source::Unknown);
        }
        let legacy_step = if self.store.root_key(source).await?.as_deref() == Some(root)
            && self
                .store
                .get(source)
                .await?
                .is_some_and(|job| job.kind == JobKind::Workflow)
        {
            self.legacy_workflow_recovery_step(root, source, path)
                .await?
        } else {
            None
        };
        let source = legacy_step.as_deref().unwrap_or(source);
        if let Some((job_id, manual, library_delete, state)) = self
            .store
            .cleanup_recovery_operation(root, source, path)
            .await?
        {
            let operation_id = source.to_owned();
            return Ok(if manual {
                Source::ManualCleanup {
                    job_id,
                    operation_id,
                    state,
                }
            } else {
                Source::AutomaticCleanup {
                    library_delete,
                    workflow_step: self.store.cleanup_recovery_workflow_step(&job_id).await?,
                    job_id,
                    operation_id,
                    state,
                }
            });
        }
        if let Some(operation) = self.store.cleanup_recovery_duplicate(root, source).await? {
            return Ok(operation);
        }
        Ok(
            if let Some(state) = self
                .store
                .cleanup_recovery_task_status(root, source)
                .await?
            {
                Source::Task {
                    job_id: source.to_owned(),
                    workflow_step: self.store.cleanup_recovery_workflow_step(source).await?,
                    state,
                }
            } else {
                Source::Unknown
            },
        )
    }

    pub(crate) async fn inspect_cleanup_operation(
        &self,
        job_id: &str,
        operation: &str,
    ) -> Result<Vec<crate::domain::cleanup::CleanupReviewItem>> {
        let root = self.verified_inventory_root().await?;
        if self.store.root_key(job_id).await?.as_deref() != Some(root) {
            return Ok(Vec::new());
        }
        let checkpoints = self
            .store
            .cleanup_review_checkpoints(job_id, operation)
            .await?;
        let root = self.root.clone();
        Ok(tokio::task::spawn_blocking(move || {
            checkpoints
                .into_iter()
                .map(|(path, checkpoint)| {
                    super::execute::review_checkpoint(&root, path, &checkpoint)
                })
                .collect()
        })
        .await?)
    }

    pub(crate) async fn review_cleanup_operation(
        &self,
        job_id: &str,
        operation: &str,
    ) -> Result<bool> {
        let checks = self.inspect_cleanup_operation(job_id, operation).await?;
        if checks.is_empty()
            || checks
                .iter()
                .any(|check| check.state != crate::domain::cleanup::CleanupReviewState::Ready)
        {
            return Ok(false);
        }
        let root = self.verified_inventory_root().await?;
        let accepted = self
            .store
            .request_cleanup_review(job_id, operation, root)
            .await?;
        if accepted {
            self.wake.notify_one();
        }
        Ok(accepted)
    }

    pub(in crate::application) async fn run_manual_cleanup(
        &self,
        parent: &str,
        operation: &str,
    ) -> Result<()> {
        let Some(job) = self.store.get(parent).await? else {
            return Ok(());
        };
        let Some(state) = self.store.cleanup_operation(parent, operation).await? else {
            return Ok(());
        };
        if state.status.is_terminal() {
            return Ok(());
        }
        if state.cancel_requested {
            return self
                .reconcile_cancelled_cleanup(&job, operation, CleanupTrigger::Manual)
                .await;
        }
        match self
            .process_cleanup(&job, operation, CleanupTrigger::Manual, false)
            .await
        {
            Err(error) if queue::is_cancellation(&error) => {
                self.reconcile_cancelled_cleanup(&job, operation, CleanupTrigger::Manual)
                    .await
            }
            result => result,
        }
    }

    pub(super) async fn run_automatic_cleanup(&self, job: &Job) -> Result<()> {
        self.process_cleanup(job, &job.id, CleanupTrigger::Automatic, false)
            .await?;
        self.finish_primary_cleanup(job).await
    }

    pub(crate) async fn run_library_delete(&self, job: &Job) -> Result<()> {
        self.process_cleanup(job, &job.id, CleanupTrigger::Manual, false)
            .await?;
        self.finish_primary_cleanup(job).await
    }

    pub(crate) async fn cancel_library_delete(&self, job: &Job) -> Result<()> {
        self.reconcile_cancelled_cleanup(job, &job.id, CleanupTrigger::Manual)
            .await
    }

    async fn finish_primary_cleanup(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Finalizing, None, None);
        let Some(operation) = self.store.cleanup_operation(&job.id, &job.id).await? else {
            ensure!(
                job.kind != JobKind::LibraryDelete,
                "library deletion lacks a confirmed cleanup operation"
            );
            return self
                .store
                .set_status(&job.id, JobStatus::Completed, None)
                .await;
        };
        ensure!(
            operation.status.is_terminal(),
            "primary cleanup operation is still active"
        );
        let status = match operation.status {
            JobStatus::Interrupted => {
                let failure = FileError {
                    stage: FileErrorStage::Verify,
                    message: operation.error.unwrap_or_else(|| {
                        "The saved cleanup targets and results do not prove what can be replayed"
                            .into()
                    }),
                };
                return self
                    .store
                    .interrupt_job(&job.id, "cleanup_conflict", &failure)
                    .await;
            }
            JobStatus::Failed if operation.cleaned > 0 || operation.freed_bytes > 0 => {
                JobStatus::PartiallyFailed
            }
            status => status,
        };
        self.store.set_status(&job.id, status, None).await
    }

    pub(in crate::application) async fn cancel_automatic_cleanup(&self, job: &Job) -> Result<()> {
        if self
            .store
            .cleanup_operation(&job.id, &job.id)
            .await?
            .is_some_and(|operation| !operation.status.is_terminal())
        {
            self.reconcile_cancelled_cleanup(job, &job.id, CleanupTrigger::Automatic)
                .await?;
        }
        Ok(())
    }

    async fn reconcile_cancelled_cleanup(
        &self,
        job: &Job,
        operation: &str,
        trigger: CleanupTrigger,
    ) -> Result<()> {
        let (_sender, signal) = watch::channel(false);
        queue::CANCEL
            .scope(
                signal,
                self.process_cleanup(job, operation, trigger, true).boxed(),
            )
            .await
    }

    async fn process_cleanup(
        &self,
        job: &Job,
        operation: &str,
        trigger: CleanupTrigger,
        cancel_only: bool,
    ) -> Result<()> {
        let Some(state) = self.store.cleanup_operation(&job.id, operation).await? else {
            return Ok(());
        };
        if state.status.is_terminal() {
            return Ok(());
        }
        let (phase, processed, total) = if cancel_only {
            (JobPhase::Cancelling, None, None)
        } else if state.error.is_some() {
            (JobPhase::Finalizing, None, None)
        } else {
            (
                JobPhase::Executing,
                Some(state.processed),
                Some(state.total),
            )
        };
        self.telemetry
            .set_progress(operation, phase, processed, total);
        let library_delete = job.kind == JobKind::LibraryDelete;
        let mut conflict = state.error;
        let mut retained = self
            .store
            .retained_cleanup_targets(operation)
            .await?
            .into_iter()
            .map(|target| {
                let mut operands = Scope::cleanup_targets();
                operands.add_cleanup_path(&target.path, true);
                let mut shared_inodes = BTreeSet::new();
                if library_delete {
                    add_cleanup_recovery_scope(&mut operands, &target.path, &target.checkpoint);
                    add_library_delete_operands(
                        &mut operands,
                        &mut shared_inodes,
                        target.stamp.as_deref(),
                    );
                    operands.compact();
                }
                TargetScope {
                    path: normalized_path(&target.path),
                    group: target.candidate_id,
                    operands,
                    shared_inodes,
                }
            })
            .collect::<Vec<_>>();
        let waits = self.store.cleanup_target_waits(&job.id, operation).await?;
        let mut earliest = None::<i64>;
        let mut waiting = Vec::<(i64, TargetScope)>::new();
        let mut run_error = None;
        let mut pending = VecDeque::new();
        let mut active = Vec::<(i64, TargetScope)>::new();
        // A target can hold the only SQLite connection across an await.
        // Keep polling those targets while the caller saves another result.
        let mut workers = JoinSet::new();
        let worker_job = Arc::new(job.clone());
        let worker_operation: Arc<str> = operation.into();
        let cancel = queue::CANCEL.try_with(Clone::clone).ok();
        let abort = queue::DISPATCH_ABORT.try_with(Clone::clone).ok();
        let shutdown = queue::SHUTDOWN.try_with(Clone::clone).ok();
        let mut after = None;
        let mut exhausted = false;
        let mut retry_individually_through = 0;
        let blocked_by_wait = |target: &TargetScope, earlier: &TargetScope| {
            if library_delete {
                // A confirmed lyric can only become unowned after its
                // confirmed audio in the same parent has been removed.
                target.conflicts(earlier)
            } else {
                target.waiting_conflicts(earlier)
            }
        };
        // Album members share a sealed directory manifest. Read a short
        // page there because each target carries the full manifest.
        let buffer_limit = if library_delete && !job.directory.is_empty() {
            LIBRARY_DELETE_PARALLELISM
        } else {
            PENDING_TARGETS
        };
        let active_limit = if library_delete {
            LIBRARY_DELETE_PARALLELISM
        } else {
            queue::ACTIVE_FILES
        };
        loop {
            if run_error.is_none()
                && let Err(error) = queue::check_cancelled()
            {
                run_error = Some(error);
            }
            if run_error.is_none() {
                // A waiting target keeps its dependencies reserved even
                // though it no longer holds either execution slot.
                pending.retain(|(scope, target): &(TargetScope, CleanupWork)| {
                    if waiting.iter().any(|(prior, other)| {
                        *prior < target.ordinal && blocked_by_wait(scope, other)
                    }) {
                        waiting.push((target.ordinal, scope.clone()));
                        false
                    } else {
                        true
                    }
                });
                while !exhausted && pending.len() < buffer_limit {
                    if let Err(error) = queue::check_cancelled() {
                        run_error = Some(error);
                        break;
                    }
                    match self
                        .store
                        .next_cleanup_targets(
                            operation,
                            after,
                            cancel_only,
                            (buffer_limit - pending.len()) as i64,
                        )
                        .await
                    {
                        Ok(targets) if targets.is_empty() => exhausted = true,
                        Ok(targets) => {
                            for target in targets {
                                after = Some(target.ordinal);
                                let scope = TargetScope::new(&target, &self.root, library_delete);
                                let wake = waits
                                    .get(&target.ordinal)
                                    .copied()
                                    .filter(|at| *at > SystemClock.now());
                                if let Some(at) = wake {
                                    earliest = Some(earliest.map_or(at, |other| other.min(at)));
                                }
                                if wake.is_some()
                                    || waiting
                                        .iter()
                                        .any(|(_, other)| blocked_by_wait(&scope, other))
                                {
                                    waiting.push((target.ordinal, scope));
                                } else {
                                    pending.push_back((scope, target));
                                }
                            }
                        }
                        Err(error) => {
                            run_error = Some(error);
                            break;
                        }
                    }
                }
                if run_error.is_none()
                    && !cancel_only
                    && operation == job.id
                    && trigger == CleanupTrigger::Automatic
                    && job.directory.is_empty()
                    && active.is_empty()
                    && retained.is_empty()
                {
                    let now = SystemClock.now();
                    let grace_ms = job
                        .cleanup_scan
                        .as_ref()
                        .context("cleanup scan lacks options")?
                        .grace_ms();
                    let batch: Vec<_> = pending
                        .iter()
                        .take(EMPTY_DIRECTORY_BATCH)
                        .take_while(|(_, target)| {
                            target.ordinal > retry_individually_through
                                && empty_directory_batch_candidate(target, now, grace_ms)
                        })
                        .map(|(_, target)| target.clone())
                        .collect();
                    if batch.len() > 1 {
                        let count = batch.len();
                        let last = batch.last().expect("nonempty batch").ordinal;
                        match self.execute_empty_directory_batch(job, batch).await {
                            Ok(true) => {
                                pending.drain(..count);
                                self.telemetry.advance_progress(operation, count as i64);
                                continue;
                            }
                            Ok(false) => {
                                // Some targets can already have a saved stage.
                                // Resume from that durable state in target order.
                                retry_individually_through = last;
                                for (scope, target) in pending.iter_mut().take(count) {
                                    queue::check_cancelled()?;
                                    let ordinal = target.ordinal;
                                    let fresh = self
                                        .store
                                        .next_cleanup_target(operation, Some(ordinal - 1), false)
                                        .await?
                                        .filter(|item| item.ordinal == ordinal)
                                        .context("automatic cleanup target no longer pending")?;
                                    *scope = TargetScope::new(&fresh, &self.root, false);
                                    *target = fresh;
                                }
                            }
                            Err(error) => run_error = Some(error),
                        }
                    }
                }
                while run_error.is_none() && active.len() < active_limit {
                    if let Err(error) = queue::check_cancelled() {
                        run_error = Some(error);
                        break;
                    }
                    // Serialize writers in a parent while a target is active.
                    // Parked targets were checked above for operand conflicts.
                    let Some(index) = pending.iter().enumerate().position(|(index, (scope, _))| {
                        !active.iter().any(|(_, other)| scope.conflicts(other))
                            && !pending
                                .iter()
                                .take(index)
                                .any(|(other, _)| scope.conflicts(other))
                    }) else {
                        break;
                    };
                    let (scope, target) = pending.remove(index).expect("target in the queue");
                    let ordinal = target.ordinal;
                    let refresh_members = !target.members.is_empty();
                    let blocked_by = retained
                        .iter()
                        .find(|other| scope.conflicts(other))
                        .map(|other| other.path.to_string_lossy().into_owned());
                    let delete_paths = library_delete.then(|| {
                        scope
                            .operands
                            .file_paths()
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    });
                    active.push((ordinal, scope));
                    let app = self.clone();
                    let job = worker_job.clone();
                    let operation = worker_operation.clone();
                    let cancel = cancel.clone();
                    let abort = abort.clone();
                    let shutdown = shutdown.clone();
                    #[cfg(test)]
                    let pause = PAUSE_TARGET.try_with(Clone::clone).ok();
                    workers.spawn(async move {
                        let run = async move {
                            #[cfg(test)]
                            if let Some((target, entered, release)) = pause
                                && target == ordinal
                            {
                                entered.notify_one();
                                release.notified().await;
                            }
                            queue::check_cancelled()?;
                            // Hold all operands through disk changes and inventory publication.
                            let _lease = if let Some(paths) = delete_paths {
                                Some(
                                    app.queue
                                        .wait_library_delete(
                                            &operation,
                                            &target.entry.entry.path,
                                            &paths,
                                        )
                                        .await?,
                                )
                            } else {
                                None
                            };
                            // Other confirmed members of this directory can
                            // have been removed since the target was queued.
                            let target = if refresh_members {
                                let current = app
                                    .store
                                    .next_cleanup_target(&operation, Some(ordinal - 1), cancel_only)
                                    .await?
                                    .context("cleanup directory target is no longer pending")?;
                                ensure!(
                                    current.ordinal == ordinal,
                                    "cleanup directory target changed"
                                );
                                current
                            } else {
                                target
                            };
                            if target.checkpoint.is_none()
                                && let Some(path) = &blocked_by
                            {
                                return Ok(CleanupResult {
                                    trigger,
                                    outcome: CleanupOutcome::Invalidated,
                                    reason: Some(CleanupReason::Protected),
                                    detail: Some(format!(
                                        "Unresolved cleanup checkpoint at {path}"
                                    )),
                                    at: SystemClock.now(),
                                    freed_bytes: None,
                                    operation_id: operation.to_string(),
                                });
                            }
                            app.execute_cleanup_target(
                                &job,
                                &operation,
                                trigger,
                                target,
                                cancel_only || blocked_by.is_some(),
                            )
                            .boxed()
                            .await
                        };
                        let run = async {
                            match cancel {
                                Some(signal) => queue::CANCEL.scope(signal, run).await,
                                None => run.await,
                            }
                        };
                        let run = async {
                            match abort {
                                Some(signal) => queue::DISPATCH_ABORT.scope(signal, run).await,
                                None => run.await,
                            }
                        };
                        let result = match shutdown {
                            Some(signal) => queue::SHUTDOWN.scope(signal, run).await,
                            None => run.await,
                        };
                        (ordinal, result)
                    });
                }
            }
            let Some(worker) = workers.join_next().await else {
                break;
            };
            let (ordinal, result) = match worker {
                Ok(result) => result,
                Err(error) => {
                    run_error.get_or_insert(error.into());
                    continue;
                }
            };
            let index = active
                .iter()
                .position(|(index, _)| *index == ordinal)
                .expect("running cleanup target");
            let (_, scope) = active.swap_remove(index);
            let (result, retain_checkpoint) = match result {
                Ok(result) => (result, false),
                Err(error) if error.is::<CleanupTargetWait>() => {
                    let at = error
                        .downcast_ref::<CleanupTargetWait>()
                        .expect("target wait")
                        .0;
                    earliest = Some(earliest.map_or(at, |other| other.min(at)));
                    waiting.push((ordinal, scope));
                    continue;
                }
                Err(error) if error.is::<CleanupEvidenceConflict>() => {
                    let detail = crate::application::diagnostics::error_message(&error);
                    conflict.get_or_insert_with(|| detail.clone());
                    retained.push(scope);
                    (
                        CleanupResult {
                            trigger,
                            outcome: CleanupOutcome::Failed,
                            reason: Some(CleanupReason::Interrupted),
                            detail: Some(detail),
                            at: jiff::Timestamp::now().as_millisecond(),
                            freed_bytes: None,
                            operation_id: operation.into(),
                        },
                        true,
                    )
                }
                Err(error) => {
                    run_error.get_or_insert(error);
                    continue;
                }
            };
            if let Err(error) = self
                .store
                .record_cleanup_result(&job.id, operation, ordinal, &result, retain_checkpoint)
                .await
            {
                run_error.get_or_insert(error);
            } else {
                self.telemetry.advance_progress(operation, 1);
            }
        }
        if let Some(error) = run_error {
            return Err(error);
        }
        queue::check_cancelled()?;
        if let Some(at) = earliest {
            let delay = Duration::from_millis(at.saturating_sub(SystemClock.now()).max(0) as u64);
            let mut deferred = if cancel_only {
                queue::Deferred::reconciliation(
                    FileErrorStage::Verify,
                    "Cleanup cancellation is reconciling a filesystem checkpoint".into(),
                )
            } else {
                queue::Deferred::new("cleanup_target_wait", delay)
            };
            deferred.delay = delay;
            return Err(deferred.into());
        }
        if !cancel_only {
            self.telemetry
                .set_progress(operation, JobPhase::Finalizing, None, None);
        }
        let status = if conflict.is_some() {
            JobStatus::Interrupted
        } else if cancel_only {
            JobStatus::Cancelled
        } else {
            let row = self
                .store
                .cleanup_operation(&job.id, operation)
                .await?
                .context("cleanup operation disappeared while running")?;
            if row.failed > 0 || library_delete && row.cleaned < row.processed {
                JobStatus::Failed
            } else {
                JobStatus::Completed
            }
        };
        self.store
            .finish_cleanup_operation(operation, status, conflict.as_deref())
            .await?;
        self.activity.forget_job(operation);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::storage::ManagedLink;

    #[test]
    fn library_delete_conflicts_follow_shared_inodes_and_frozen_alias_targets() -> Result<()> {
        let shared = tempfile::tempfile()?;
        let independent = tempfile::tempfile()?;
        let shared = ScanProof::capture(&rustix::fs::fstat(&shared)?, &[]);
        let independent = ScanProof::capture(&rustix::fs::fstat(&independent)?, &[]);
        let scope = |path: &str, proof: &ScanProof| {
            let mut operands = Scope::cleanup_targets();
            let mut shared_inodes = BTreeSet::new();
            operands.add_cleanup_path(path, false);
            add_library_delete_operands(&mut operands, &mut shared_inodes, Some(&proof.encode()));
            operands.compact();
            TargetScope {
                path: normalized_path(path),
                group: path.into(),
                operands,
                shared_inodes,
            }
        };
        let audio = scope("Music/Track.wav", &shared);
        let hard_link = scope("Other/Copy.wav", &shared);
        let unrelated = scope("Elsewhere/Other.wav", &independent);
        assert!(audio.conflicts(&hard_link));
        assert!(!audio.conflicts(&unrelated));

        let mut alias = independent;
        alias.library_alias = Some(ManagedLink {
            link_path: "Playlist/Track.wav".into(),
            target_path: "Music/Track.wav".into(),
            receipt: "frozen receipt".into(),
        });
        assert!(audio.conflicts(&scope("Playlist/Track.wav", &alias)));
        Ok(())
    }
}
