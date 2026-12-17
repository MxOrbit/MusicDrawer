use anyhow::Result;

use super::Application;
use crate::domain::jobs::{Job, JobKind, JobPhase, JobStatus, StageProgress, StageState};

fn confirmed_files(kind: JobKind, count: i64) -> Option<i64> {
    matches!(kind, JobKind::Tag | JobKind::Refine | JobKind::ArchiveMusic).then_some(count)
}

impl Application {
    pub(super) async fn stages(
        &self,
        id: &str,
        kind: JobKind,
        status: JobStatus,
        count: i64,
        selected: Option<i64>,
    ) -> Result<Vec<StageProgress>> {
        let confirmed = confirmed_files(kind, count);
        let live = self.telemetry.job_stages(id, confirmed);
        let mut stages = if live.is_empty() {
            self.store.saved_stages(id).await?
        } else {
            live
        };
        if let Some(completed) = confirmed.filter(|&count| count > 0) {
            // The committed result can outlive the worker that recorded it.
            if let Some(execution) = stages
                .iter_mut()
                .find(|stage| stage.phase == JobPhase::Executing)
            {
                if execution.completed != Some(completed) {
                    execution.completed = Some(completed);
                    execution.units_per_second = None;
                    execution.total = execution.total.filter(|&total| completed <= total);
                }
            } else {
                stages.push(StageProgress {
                    phase: JobPhase::Executing,
                    state: StageState::Finished,
                    completed: Some(completed),
                    total: selected.filter(|&total| completed <= total),
                    elapsed_ms: 0,
                    units_per_second: None,
                });
                stages.sort_unstable_by_key(|stage| stage.phase);
            }
        }
        if status.is_terminal() {
            for stage in &mut stages {
                stage.state = StageState::Finished;
            }
        }
        Ok(stages)
    }

    pub(super) async fn decorate_job_stages(&self, job: &mut Job) -> Result<()> {
        if job.kind != JobKind::Workflow {
            job.stages = self
                .stages(
                    &job.id,
                    job.kind,
                    job.status,
                    job.processed(),
                    job.selected_count,
                )
                .await?;
        }
        Ok(())
    }

    pub(super) async fn save_job_stages(&self, id: &str, waiting: bool) -> Result<()> {
        if let Some(job) = self.store.snapshot(id).await? {
            let mut stages = self
                .telemetry
                .job_stages(id, confirmed_files(job.kind, job.processed()));
            for stage in &mut stages {
                if !waiting {
                    stage.state = StageState::Finished;
                } else if stage.state == StageState::Active {
                    stage.state = StageState::Waiting;
                    stage.units_per_second = None;
                }
            }
            if !stages.is_empty() {
                self.store.save_stages(id, &stages).await?;
            }
        }
        Ok(())
    }
}
