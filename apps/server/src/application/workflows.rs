use anyhow::Result;
use futures_util::FutureExt;

use super::{Application, queue};
use crate::domain::jobs::{
    Job, JobKind, JobPhase, JobProgress, JobRecovery, JobStatus, WorkflowSummary,
};

#[cfg(test)]
mod tests;

impl Application {
    pub(crate) fn job_progress(&self, id: &str, status: JobStatus) -> Option<JobProgress> {
        (!status.is_terminal())
            .then(|| self.telemetry.job_progress(id))
            .flatten()
    }

    pub(crate) async fn decorate_job(&self, job: &mut Job) -> Result<()> {
        job.progress = self
            .job_progress(&job.id, job.status)
            .map(|progress| progress.with_item_count(job.kind, job.processed()));
        if matches!(job.status, JobStatus::Cancelled | JobStatus::Interrupted)
            || (job.status == JobStatus::Failed && job.reason.as_deref() == Some("retry_exhausted"))
        {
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
        queue::CANCEL
            .scope(signal, async {
                if self.store.cancel_requested(&job.id).await? {
                    stop.send_replace(true);
                } else {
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
            .await
    }
}
