use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;

use super::{Application, queue, queued, root_key};
use crate::domain::{
    diagnostics::{FileError, FileErrorStage},
    jobs::{
        Job, JobKind, JobPhase, JobProgress, JobRecovery, JobStatus, JobTrigger, WorkflowStep,
        WorkflowSummary,
    },
};

impl Application {
    /// Submit resolved directory steps as one run. Existing task adapters own
    /// their per-step discovery, results and recovery evidence.
    pub async fn submit_workflow(
        &self,
        directory: String,
        trigger: JobTrigger,
        mut steps: Vec<WorkflowStep>,
    ) -> Result<Job> {
        ensure!(
            steps.len() >= 2,
            "a composite workflow needs at least two steps"
        );
        let root = self.inventory_root_key()?;
        let mut run = queued(JobKind::Workflow, directory)?;
        run.trigger = trigger;
        for step in &mut steps {
            ensure!(
                !step.key.trim().is_empty(),
                "workflow step requires a stable key"
            );
            ensure!(
                matches!(
                    step.job.kind,
                    JobKind::Scan | JobKind::Tag | JobKind::ArchiveMusic | JobKind::CleanupScan
                ),
                "unsupported workflow step"
            );
            ensure!(
                step.job.status == JobStatus::Queued
                    && step.job.origin.is_none()
                    && step.job.selection.is_none(),
                "workflow requires a new step with resolved options"
            );
            ensure!(
                step.files.is_none()
                    || matches!(step.job.kind, JobKind::Tag | JobKind::ArchiveMusic),
                "this workflow step only supports directory inputs"
            );
            step.job.trigger = trigger;
        }
        self.store.create_workflow(&run, root, &steps).await?;
        self.wake.notify_one();
        Ok(run)
    }

    pub(super) async fn run_workflow(&self, run: &Job) -> Result<()> {
        let current_root = root_key(&self.root)?;
        if self.store.root_key(&run.id).await?.as_deref() != Some(&current_root) {
            return self.store.interrupt_job(&run.id, "music_root_changed", &FileError {
                stage: FileErrorStage::Verify,
                message: "The music root identifies a different directory than when the run was accepted.".into(),
            }).await;
        }
        self.store.start_job_attempt(&run.id).await?;
        loop {
            let Some(step) = self.store.claim_workflow_step(&run.id).await? else {
                let status = self.store.workflow_status(&run.id).await?;
                return self.store.set_status(&run.id, status, None).await;
            };
            let status = if step.status == JobStatus::Interrupted {
                step
            } else {
                self.execute_step(&step, true).boxed().await?;
                self.store
                    .snapshot(&step.id)
                    .await?
                    .context("workflow step disappeared")?
            };
            self.wake.notify_one();
            if status.status == JobStatus::Interrupted {
                let failure = status.failure.unwrap_or_else(|| FileError {
                    stage: FileErrorStage::Verify,
                    message:
                        "The interrupted step has no evidence that permits a safe continuation."
                            .into(),
                });
                return self
                    .store
                    .interrupt_job(&run.id, "workflow_step_interrupted", &failure)
                    .await;
            }
            // Operational errors retry the same step. Only a durable result can
            // release its range and let the following step start.
            ensure!(
                status.status.is_terminal(),
                "workflow step did not reach a durable result"
            );
        }
    }

    pub(crate) fn job_progress(&self, id: &str, status: JobStatus) -> Option<JobProgress> {
        (!status.is_terminal())
            .then(|| self.telemetry.job_progress(id))
            .flatten()
    }

    pub(crate) async fn decorate_job(&self, job: &mut Job) -> Result<()> {
        job.progress = self
            .job_progress(&job.id, job.status)
            .map(|progress| progress.with_item_count(job.kind, job.processed()));
        if matches!(job.status, JobStatus::Cancelled | JobStatus::Interrupted) {
            let capability = if job.kind == JobKind::Workflow {
                self.store.workflow_recovery(&job.id).await?
            } else {
                self.store.recovery_capability(&job.id).await?
            };
            job.can_resume = capability != JobRecovery::Unavailable;
            job.recovery = Some(capability);
        }
        Ok(())
    }

    pub(crate) async fn workflow_summary(&self, id: &str) -> Result<WorkflowSummary> {
        let mut summary = self.store.workflow_summary(id).await?;
        for step in &mut summary.steps {
            self.decorate_job(&mut step.job).await?;
        }
        Ok(summary)
    }

    pub(super) async fn execute_step(&self, job: &Job, workflow: bool) -> Result<()> {
        let (stop, signal) = tokio::sync::watch::channel(false);
        self.queue
            .cancellations
            .lock()
            .unwrap()
            .insert(job.id.clone(), stop.clone());
        let result = queue::CANCEL
            .scope(signal, async {
                if self.store.cancel_requested(&job.id).await? {
                    stop.send_replace(true);
                } else {
                    self.store.start_job_attempt(&job.id).await?;
                    self.telemetry.set_progress(
                        &job.id,
                        JobPhase::Executing,
                        None,
                        job.selected_count,
                    );
                }
                match self.run(job).boxed().await {
                    Err(error) if queue::is_cancellation(&error) => {
                        self.telemetry
                            .set_progress(&job.id, JobPhase::Cancelling, None, None);
                        self.finish_cancelled(job, workflow).boxed().await
                    }
                    result => result,
                }
            })
            .await;
        self.queue.cancellations.lock().unwrap().remove(&job.id);
        self.activity.forget_job(&job.id);
        self.telemetry.clear_progress(&job.id);
        result
    }
}
