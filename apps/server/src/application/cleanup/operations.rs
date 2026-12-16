use std::{collections::VecDeque, path::PathBuf};

use anyhow::{Context, Result, ensure};
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::sync::watch;

use super::{Application, execute::CleanupEvidenceConflict, queue};
use crate::domain::{
    admission::normalized_path,
    cleanup::{
        CleanupEntryKind, CleanupOperation, CleanupOutcome, CleanupReason, CleanupRequest,
        CleanupResult, CleanupTrigger, CleanupWork,
    },
    diagnostics::{FileError, FileErrorStage},
    jobs::{Job, JobKind, JobPhase, JobStatus},
};

const PENDING_TARGETS: usize = 24;

struct TargetScope {
    path: PathBuf,
    directory: bool,
    group: Option<String>,
}

impl TargetScope {
    fn new(target: &CleanupWork) -> Self {
        Self {
            path: normalized_path(&target.entry.entry.path),
            directory: target.entry.entry.kind == CleanupEntryKind::Directory,
            group: (target.candidate.entry.kind == CleanupEntryKind::Directory)
                .then(|| target.candidate.entry.id.clone()),
        }
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.path == other.path
            || self.directory && other.path.starts_with(&self.path)
            || other.directory && self.path.starts_with(&other.path)
            || self.path.parent() == other.path.parent()
            || self.group.is_some() && self.group == other.group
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
        let mut conflict = state.error;
        let mut run_error = None;
        let mut pending = VecDeque::new();
        let mut active = Vec::<(i64, TargetScope)>::new();
        let mut workers = FuturesUnordered::new();
        let mut after = None;
        let mut exhausted = false;
        let library_delete = job.kind == JobKind::LibraryDelete;
        let buffer_limit = if library_delete { 1 } else { PENDING_TARGETS };
        let active_limit = if library_delete {
            1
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
                let checkpoint_only = cancel_only || conflict.is_some();
                while !exhausted && pending.len() < buffer_limit {
                    match self
                        .store
                        .next_cleanup_target(operation, after, checkpoint_only)
                        .await
                    {
                        Ok(Some(target)) => {
                            after = Some(target.ordinal);
                            pending.push_back((TargetScope::new(&target), target));
                        }
                        Ok(None) => exhausted = true,
                        Err(error) => {
                            run_error = Some(error);
                            break;
                        }
                    }
                }
                while run_error.is_none() && active.len() < active_limit {
                    // A candidate cannot execute while a prior path in its own
                    // directory or subtree is waiting to finish verification.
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
                    let refresh_members =
                        !library_delete && scope.group.is_some() && !target.members.is_empty();
                    active.push((ordinal, scope));
                    workers.push(async move {
                        let result = async {
                            // Other confirmed members of this directory can
                            // have been removed since the target was queued.
                            let target = if refresh_members {
                                let current = self
                                    .store
                                    .next_cleanup_target(
                                        operation,
                                        Some(ordinal - 1),
                                        checkpoint_only,
                                    )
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
                            self.execute_cleanup_target(
                                job,
                                operation,
                                trigger,
                                target,
                                checkpoint_only,
                            )
                            .boxed()
                            .await
                        }
                        .await;
                        (ordinal, result)
                    });
                }
            }
            let Some((ordinal, result)) = workers.next().await else {
                break;
            };
            active.retain(|(index, _)| *index != ordinal);
            let result = match result {
                Ok(result) => result,
                Err(error) if error.is::<CleanupEvidenceConflict>() => {
                    let detail = crate::application::diagnostics::error_message(&error);
                    if conflict.is_none() {
                        pending.clear();
                        after = None;
                        exhausted = false;
                        conflict = Some(detail.clone());
                    }
                    CleanupResult {
                        trigger,
                        outcome: CleanupOutcome::Failed,
                        reason: Some(CleanupReason::Interrupted),
                        detail: Some(detail),
                        at: jiff::Timestamp::now().as_millisecond(),
                        freed_bytes: None,
                        operation_id: operation.into(),
                    }
                }
                Err(error) => {
                    run_error.get_or_insert(error);
                    continue;
                }
            };
            if let Err(error) = self
                .store
                .record_cleanup_result(&job.id, operation, ordinal, &result)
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
            .await
    }
}
