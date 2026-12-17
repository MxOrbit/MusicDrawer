use anyhow::Result;
use futures_util::FutureExt;

use super::{Application, queue};
use crate::domain::jobs::{Job, JobPhase, WorkflowSummary};

#[cfg(test)]
mod tests;

impl Application {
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
                self.telemetry.begin_progress(&job.id, job.processed());
                if self.store.cancel_requested(&job.id).await? {
                    stop.send_replace(true);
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
