use anyhow::Result;
use task_engine::{
    Failure, FailureKind, ResourceReason, ResourceWait, RetryClass, Status, Terminal, Wait, Wake,
    Work,
};

use super::Application;
use crate::{
    domain::jobs::{
        Job, JobPhase, JobRecovery, JobStatus, RunResult, RunRetry, RunState, RunStatus, RunWait,
        RunWaitReason, StageProgress, StageState,
    },
    infrastructure::storage::RunStatusFacts,
};

impl Application {
    pub(crate) async fn public_job_snapshot(&self, id: &str) -> Result<Option<Job>> {
        Ok(self.public_job_and_end(id).await?.map(|(job, _)| job))
    }

    pub(super) async fn public_job_and_end(&self, id: &str) -> Result<Option<(Job, Option<i64>)>> {
        let Some(snapshot) = self.store.job_status_snapshot(id).await? else {
            return Ok(None);
        };
        let mut job = snapshot.job;
        if let Some(step) = &snapshot.step {
            job.stages = self
                .stages(
                    &step.id,
                    step.kind,
                    step.status,
                    step.processed,
                    step.selected_count,
                )
                .await?;
        } else {
            self.decorate_job_stages(&mut job).await?;
        }
        job.run_status = project(snapshot.facts, &job.stages);
        Ok(Some((job, snapshot.ended_at)))
    }

    pub(crate) async fn decorate_job(&self, job: &mut Job) -> Result<()> {
        if let Some(snapshot) = self.public_job_snapshot(&job.id).await? {
            *job = snapshot;
        } else if job.reports_recovery() {
            // A history page can hold a terminal row while retention removes it.
            job.can_resume = false;
            job.recovery = Some(JobRecovery::Unavailable);
        }
        Ok(())
    }

    pub(super) async fn projected_run_status(
        &self,
        id: &str,
        current_step: Option<&str>,
        stages: &[StageProgress],
    ) -> Result<Option<RunStatus>> {
        Ok(self
            .store
            .run_status_facts(id, current_step)
            .await?
            .map(|facts| project(facts, stages)))
    }
}

fn project(facts: RunStatusFacts, stages: &[StageProgress]) -> RunStatus {
    let mut projection = RunStatus::from(facts.status);
    projection.reminders = facts.reminders;
    projection.duplicate_group_count = facts.duplicate_group_count;
    if projection.state == RunState::Cancelled {
        projection.result = if facts.has_failure {
            Some(RunResult::PartiallyFailed)
        } else if facts.has_confirmed_work || facts.has_completed_part {
            Some(RunResult::PartiallyCompleted)
        } else {
            None
        };
        return projection;
    }
    if projection.state == RunState::Finished {
        if facts.has_failure
            || facts.reminders.needs_review > 0
            || facts.reminders.related_incomplete > 0
            || matches!(facts.status, JobStatus::Failed | JobStatus::Interrupted)
        {
            projection.result = Some(if facts.has_confirmed_work {
                RunResult::PartiallyFailed
            } else {
                RunResult::Failed
            });
        }
        projection.retry = facts.work.as_ref().and_then(|work| match work.status() {
            Status::Finished(Terminal::RetryExhausted(failure)) => retry(work, failure, None),
            _ => None,
        });
        return projection;
    }

    let cancelling = facts.cancelling
        || matches!(
            facts.work.as_ref().map(Work::status),
            Some(Status::Running {
                cancel_requested: true,
                ..
            })
        )
        || stages
            .iter()
            .any(|s| s.phase == JobPhase::Cancelling && s.state == StageState::Active);
    if cancelling {
        projection.state = RunState::Running;
        return projection;
    }

    if let Some(work) = facts.work.as_ref() {
        match work.status() {
            Status::Waiting(wait) => {
                projection.state = RunState::Waiting;
                match wait {
                    Wait::Retry { not_before } => {
                        projection.retry = work
                            .last_retry()
                            .and_then(|last| retry(work, &last.failure, Some(*not_before)));
                    }
                    Wait::Resource(wait) => projection.wait = Some(resource_wait(wait)),
                }
                return projection;
            }
            Status::Running { .. } | Status::Pending => {
                projection.retry = work
                    .last_retry()
                    .and_then(|last| retry(work, &last.failure, None));
            }
            Status::Finished(_) | Status::Cancelled => {}
        }
    }

    if projection.retry.is_none() {
        projection.retry = facts.file_retry.as_ref().and_then(|work| {
            let Status::Waiting(Wait::Retry { not_before }) = work.status() else {
                return None;
            };
            retry(work, &work.last_retry()?.failure, Some(*not_before))
        });
    }

    if stages.iter().any(|s| s.state == StageState::Active) {
        projection.state = RunState::Running;
    } else if stages.iter().any(|s| s.state == StageState::Waiting) {
        projection.state = RunState::Waiting;
    } else if facts.recovering
        || facts
            .work
            .as_ref()
            .is_some_and(|work| matches!(work.status(), Status::Pending) && work.generation() > 0)
    {
        projection.state = RunState::Recovering;
    } else {
        projection.state = match facts.step_status {
            Some(JobStatus::Queued) => RunState::Queued,
            Some(JobStatus::Running) => RunState::Running,
            _ => projection.state,
        };
    }
    projection
}

fn retry(work: &Work, failure: &Failure, next_at: Option<i64>) -> Option<RunRetry> {
    let FailureKind::Retry(class) = failure.kind else {
        return None;
    };
    let reason = match class {
        RetryClass::FileIo => "file_io",
        RetryClass::DatabaseConnection => "database_connection",
        RetryClass::DatabaseDeadlock => "database_deadlock",
        RetryClass::Network => "network",
        RetryClass::Upstream => "upstream",
        RetryClass::Unknown => "unknown",
        RetryClass::FileChanged => "file_changed",
    };
    Some(RunRetry {
        attempt: work.retry_budget().total() + 1,
        max_attempts: work.retry_budget().limit_for(class) + 1,
        next_at,
        reason: reason.into(),
    })
}

fn resource_wait(wait: &ResourceWait) -> RunWait {
    let (reason, detail) = match &wait.reason {
        ResourceReason::Contention(detail) => (RunWaitReason::Contention, detail),
        ResourceReason::Unavailable(detail) => (RunWaitReason::Unavailable, detail),
        ResourceReason::RateLimited(detail) => (RunWaitReason::RateLimited, detail),
    };
    let next_at = match wait.wake {
        Wake::At(at) => Some(at),
        Wake::Signal { .. } => None,
    };
    RunWait {
        reason,
        detail: detail.clone(),
        next_at,
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroUsize, time::Duration};

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use futures_util::StreamExt;
    use serde_json::Value;
    use task_engine::{Dispatch, Report};
    use tower::ServiceExt;

    use super::*;
    use crate::{
        application::queued,
        domain::jobs::{JobKind, RunReminders},
        infrastructure::{providers::Providers, storage::Store},
    };

    #[tokio::test]
    async fn run_status_refreshes_a_stale_job_with_matching_terminal_counts_and_recovery()
    -> Result<()> {
        use crate::domain::jobs::{ItemStatus, JobItem};

        let root = tempfile::tempdir()?;
        let mut app = Application::start(
            root.path().into(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        app.queue.wait_ready().await;
        app.store = Store::connect("sqlite::memory:").await?;
        let mut job = queued(JobKind::Scan, String::new())?;
        app.store.create_scoped(&job, "music").await?;
        app.store
            .set_status(&job.id, JobStatus::Running, None)
            .await?;
        job = app.store.snapshot(&job.id).await?.unwrap();
        assert_eq!((job.status, job.unchanged), (JobStatus::Running, 0));
        let mut item = JobItem::failed("a.wav".into(), "");
        item.status = ItemStatus::Unchanged;
        item.reason = None;
        app.store.put_item(&job.id, &item).await?;
        app.store
            .set_status(&job.id, JobStatus::Cancelled, Some("user_cancelled"))
            .await?;

        app.decorate_job(&mut job).await?;
        assert_eq!(job.run_status.state, RunState::Cancelled);
        assert_eq!(job.run_status.result, Some(RunResult::PartiallyCompleted));
        assert_eq!(job.reason.as_deref(), Some("user_cancelled"));
        assert_eq!(job.recovery, Some(JobRecovery::Restart));
        assert!(job.can_resume);
        assert_eq!(job.unchanged, 1);
        Ok(())
    }

    #[tokio::test]
    async fn run_status_reads_the_same_retry_after_reopening_and_reports_exhaustion() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let url = format!("sqlite://{}", root.path().join("queue.db").display());
        let store = Store::connect(&url).await?;
        let job = queued(JobKind::Scan, String::new())?;
        store.create_scoped(&job, "music").await?;
        let position = store.admission_queue().await?[0].position;
        let slots = NonZeroUsize::MIN;
        let Dispatch::Claimed(claim) = store
            .claim_task(&job.id, position, "music", 1_000, slots)
            .await?
        else {
            anyhow::bail!("the initial task was not claimed");
        };
        let failure = Failure {
            kind: FailureKind::Retry(RetryClass::Unknown),
            detail: "unexpected read failure".into(),
        };
        let file_at = store
            .retry_file(
                &job.id,
                "execute",
                "a.wav",
                &Failure {
                    kind: FailureKind::Retry(RetryClass::Upstream),
                    detail: "HTTP 502".into(),
                },
            )
            .await?
            .unwrap();
        let file_retry = project(store.run_status_facts(&job.id, None).await?.unwrap(), &[]);
        assert_eq!(file_retry.retry.unwrap().next_at, Some(file_at));
        let report = Report::verified_failure(claim, failure.clone());
        assert!(store.complete_task(&report, 1_000, 0).await?);
        let project_job = |facts: Option<RunStatusFacts>| project(facts.unwrap(), &[]);
        let waiting = project_job(store.run_status_facts(&job.id, None).await?);
        assert_eq!(waiting.state, RunState::Waiting);
        assert_eq!(
            waiting.retry,
            Some(RunRetry {
                attempt: 2,
                max_attempts: 2,
                next_at: Some(3_000),
                reason: "unknown".into(),
            })
        );
        drop(store);

        let store = Store::connect(&url).await?;
        store.recover_queue("music", 2_000).await?;
        assert_eq!(
            project_job(store.run_status_facts(&job.id, None).await?),
            waiting
        );
        let Dispatch::Claimed(claim) = store
            .claim_task(&job.id, position, "music", 3_000, slots)
            .await?
        else {
            anyhow::bail!("the scheduled retry was not claimed");
        };
        let retrying = project_job(store.run_status_facts(&job.id, None).await?);
        assert_eq!(
            retrying.retry,
            Some(RunRetry {
                attempt: 2,
                max_attempts: 2,
                next_at: None,
                reason: "unknown".into(),
            })
        );
        let report = Report::verified_failure(claim, failure);
        assert!(store.complete_task(&report, 3_000, 0).await?);
        let finished = project_job(store.run_status_facts(&job.id, None).await?);
        assert_eq!(
            (finished.state, finished.result),
            (RunState::Finished, Some(RunResult::Failed))
        );
        assert_eq!(
            finished.retry.as_ref().map(|retry| retry.next_at),
            Some(None)
        );
        assert!(store.resume(&job.id, "music").await?);
        let continued = project_job(store.run_status_facts(&job.id, None).await?);
        assert_eq!(continued.state, RunState::Recovering);
        assert!(continued.retry.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn run_status_uses_the_workflow_head_in_the_job_and_queue() -> Result<()> {
        use crate::domain::jobs::WorkflowStep;

        let root = tempfile::tempdir()?;
        let mut app = Application::start(
            root.path().into(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        app.queue.wait_ready().await;
        app.store = Store::connect("sqlite::memory:").await?;
        let step = queued(JobKind::Tag, String::new())?;
        let run = queued(JobKind::Workflow, String::new())?;
        app.store
            .create_workflow(
                &run,
                "music",
                &[WorkflowStep {
                    key: "tag".into(),
                    job: step.clone(),
                    files: None,
                }],
            )
            .await?;
        let position = app.store.admission_queue().await?[0].position;
        let Dispatch::Claimed(claim) = app
            .store
            .claim_task(&run.id, position, "music", 10, NonZeroUsize::MIN)
            .await?
        else {
            anyhow::bail!("the workflow child was not claimed");
        };
        let mut job = app.store.snapshot(&run.id).await?.unwrap();
        app.decorate_job(&mut job).await?;
        assert_eq!(job.run_status.state, RunState::Running);
        let report = Report::resource_wait(
            claim,
            ResourceWait {
                reason: ResourceReason::Unavailable("disk pressure".into()),
                wake: Wake::At(50),
            },
        );
        assert!(app.store.complete_task(&report, 11, 0).await?);
        app.decorate_job(&mut job).await?;
        let rows = app.queue_snapshot().await?;
        assert_eq!(rows[0].run_status, job.run_status);
        let steps = app.workflow_summary(&run.id).await?.steps;
        assert_eq!(steps[0].job.run_status, job.run_status);
        assert_eq!(job.run_status.state, RunState::Waiting);
        assert!(job.run_status.retry.is_none());
        assert_eq!(
            job.run_status.wait,
            Some(RunWait {
                reason: RunWaitReason::Unavailable,
                detail: "disk pressure".into(),
                next_at: Some(50),
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn run_status_serves_a_file_retry_on_job_workflow_queue_and_sse() -> Result<()> {
        use crate::domain::jobs::{ItemStatus, JobItem, WorkflowStep};

        let root = tempfile::tempdir()?;
        let mut app = Application::start(
            root.path().into(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        app.queue.wait_ready().await;
        app.store = Store::connect("sqlite::memory:").await?;
        let run = queued(JobKind::Workflow, "Inbox".into())?;
        let step = queued(JobKind::Tag, "Inbox".into())?;
        app.store
            .create_workflow(
                &run,
                "music",
                &[WorkflowStep {
                    key: "tag".into(),
                    job: step.clone(),
                    files: None,
                }],
            )
            .await?;
        let position = app.store.admission_queue().await?[0].position;
        assert!(matches!(
            app.store
                .claim_task(&run.id, position, "music", 10, NonZeroUsize::MIN)
                .await?,
            Dispatch::Claimed(_)
        ));
        let waiting = StageProgress {
            phase: JobPhase::Executing,
            state: StageState::Waiting,
            completed: Some(0),
            total: Some(1),
            elapsed_ms: 22,
            units_per_second: None,
        };
        app.store
            .save_stages(&step.id, std::slice::from_ref(&waiting))
            .await?;
        let path = "Inbox/song.wav";
        let at = app
            .store
            .retry_file(
                &step.id,
                "execute",
                path,
                &Failure {
                    kind: FailureKind::Retry(RetryClass::Upstream),
                    detail: "MusicBrainz returned HTTP 502 Bad Gateway".into(),
                },
            )
            .await?
            .unwrap();

        let router = crate::http::router(app.clone(), root.path().into());
        let get_json = |uri: String| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(Request::get(uri).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 64 * 1024).await?;
                Ok::<Value, anyhow::Error>(serde_json::from_slice(&body)?)
            }
        };
        let expected = RunStatus {
            state: RunState::Waiting,
            retry: Some(RunRetry {
                attempt: 2,
                max_attempts: 4,
                next_at: Some(at),
                reason: "upstream".into(),
            }),
            ..RunStatus::default()
        };
        let url = format!("/api/jobs/{}", run.id);
        let job = get_json(url.clone()).await?;
        let workflow = get_json(format!("{url}/workflow")).await?;
        let queue = get_json("/api/queue".into()).await?;
        let response = router
            .clone()
            .oneshot(Request::get(format!("{url}/events")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut events = response.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await?
            .unwrap()?;
        let sse_job = |event: &[u8]| -> Result<Value> {
            let data = std::str::from_utf8(event)?
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            Ok(serde_json::from_str(data)?)
        };
        for snapshot in [
            job,
            workflow["steps"][0]["job"].clone(),
            queue[0].clone(),
            sse_job(&first)?,
        ] {
            assert_eq!(serde_json::from_value::<RunStatus>(snapshot)?, expected);
        }

        let mut active = waiting.clone();
        active.phase = JobPhase::ComputingScope;
        active.state = StageState::Active;
        app.store.save_stages(&step.id, &[waiting, active]).await?;
        let mixed = serde_json::from_value::<RunStatus>(get_json(url.clone()).await?)?;
        assert_eq!(mixed.state, RunState::Running);
        assert_eq!(mixed.retry, expected.retry);

        let mut item = JobItem::failed(path.into(), "");
        item.status = ItemStatus::Unchanged;
        item.reason = None;
        app.put_input_item(&step.id, path, item).await?;
        let next = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await?
            .unwrap()?;
        let updated = serde_json::from_value::<RunStatus>(sse_job(&next)?)?;
        assert_eq!(updated.state, RunState::Running);
        assert!(updated.retry.is_none());
        assert!(get_json(url).await?["retry"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn run_status_keeps_confirmed_business_results_when_the_user_cancels() -> Result<()> {
        use crate::domain::jobs::{ItemStatus, JobItem};

        let store = Store::connect("sqlite::memory:").await?;
        for (status, reason, expected) in [
            (None, None, None),
            (
                Some(ItemStatus::Updated),
                None,
                Some(RunResult::PartiallyCompleted),
            ),
            (
                Some(ItemStatus::Skipped),
                Some("no_match"),
                Some(RunResult::PartiallyCompleted),
            ),
            (
                Some(ItemStatus::Skipped),
                Some("archive_dependency_failed"),
                None,
            ),
            (
                Some(ItemStatus::Failed),
                Some("read_failed"),
                Some(RunResult::PartiallyFailed),
            ),
        ] {
            let job = queued(JobKind::Tag, String::new())?;
            store.create_scoped(&job, "music").await?;
            if let Some(status) = status {
                let mut item = JobItem::failed("a.wav".into(), "");
                item.status = status;
                item.reason = reason.map(str::to_owned);
                store.put_item(&job.id, &item).await?;
            }
            store
                .set_status(&job.id, JobStatus::Cancelled, None)
                .await?;
            let status = project(store.run_status_facts(&job.id, None).await?.unwrap(), &[]);
            assert_eq!(status.state, RunState::Cancelled);
            assert_eq!(status.result, expected);
        }
        Ok(())
    }

    #[test]
    fn run_status_distinguishes_unknown_progress_and_cancellation_from_stage_waits() {
        let facts = || RunStatusFacts {
            status: JobStatus::Running,
            duplicate_group_count: None,
            step_status: None,
            work: None,
            file_retry: None,
            cancelling: false,
            recovering: false,
            has_failure: false,
            has_confirmed_work: false,
            has_completed_part: false,
            reminders: RunReminders::default(),
        };
        let stage = |phase, state| StageProgress {
            phase,
            state,
            completed: None,
            total: None,
            elapsed_ms: 0,
            units_per_second: None,
        };
        let waiting = stage(JobPhase::Executing, StageState::Waiting);
        assert_eq!(
            project(facts(), std::slice::from_ref(&waiting)).state,
            RunState::Waiting
        );
        assert_eq!(
            project(
                facts(),
                &[
                    waiting.clone(),
                    stage(JobPhase::ComputingScope, StageState::Active)
                ]
            )
            .state,
            RunState::Running
        );
        assert_eq!(
            project(
                RunStatusFacts {
                    cancelling: true,
                    ..facts()
                },
                &[waiting]
            )
            .state,
            RunState::Running
        );
        assert_eq!(project(facts(), &[]).state, RunState::Running);
    }
}
