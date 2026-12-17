use std::collections::HashMap;

use anyhow::Result;
use task_engine::{Failure, FailureKind, RetryClass};

use super::{
    Application, Deferred, Job, JobKind, Operation, TagBusy, check_cancelled,
    dispatch::failure_kind, file_recovery_issue,
};
use crate::{
    application::diagnostics::error_message,
    domain::{diagnostics::FileErrorStage, jobs::JobItem},
    infrastructure::{discovery::ScanReadBusy, filesystem::PublicationUnverified},
};

impl Application {
    pub(in crate::application) async fn file_retry(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
        error: &anyhow::Error,
    ) -> Result<Option<i64>> {
        self.retry_read(job, stage, path, error, None).await
    }

    pub(in crate::application) async fn file_read_busy(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
    ) -> Result<Option<i64>> {
        check_cancelled()?;
        self.store
            .wait_for_file_read(&job.id, stage, path, self.queue.file_busy_timeout, None)
            .await
    }

    pub(in crate::application) async fn file_retry_for_input(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
        error: &anyhow::Error,
        input_version: &str,
    ) -> Result<Option<i64>> {
        self.retry_read(job, stage, path, error, Some(input_version))
            .await
    }

    async fn retry_read(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
        error: &anyhow::Error,
        input_version: Option<&str>,
    ) -> Result<Option<i64>> {
        check_cancelled()?;
        if error.is::<ScanReadBusy>() {
            return self
                .store
                .wait_for_file_read(
                    &job.id,
                    stage,
                    path,
                    self.queue.file_busy_timeout,
                    input_version,
                )
                .await;
        }
        self.store
            .retry_file_with_input(
                &job.id,
                stage,
                path,
                &describe_failure(error),
                input_version,
            )
            .await
    }

    pub(in crate::application) async fn file_retry_input(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
    ) -> Result<Option<String>> {
        self.store.file_retry_input(&job.id, stage, path).await
    }

    pub(in crate::application) async fn file_waits(
        &self,
        job: &Job,
        stage: &str,
    ) -> Result<HashMap<String, i64>> {
        self.store.file_waits(&job.id, stage).await
    }

    pub(in crate::application) async fn file_retry_failure(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
    ) -> Result<Option<Failure>> {
        self.store.file_retry_failure(&job.id, stage, path).await
    }

    pub(in crate::application) async fn clear_file_retry(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
    ) -> Result<()> {
        self.store.clear_file_retry(&job.id, stage, path).await
    }

    pub(in crate::application) async fn file_retry_available(
        &self,
        job: &Job,
        stage: &str,
        path: &str,
        error: &anyhow::Error,
    ) -> Result<bool> {
        let FailureKind::Retry(class) = failure_kind(error) else {
            return Ok(false);
        };
        self.store
            .file_retry_available(&job.id, stage, path, class)
            .await
    }

    pub(in crate::application) async fn handle_file_error(
        &self,
        job: &Job,
        path: &str,
        error: anyhow::Error,
    ) -> Result<()> {
        check_cancelled()?;
        if error.is::<PublicationUnverified>() {
            let item = file_recovery_issue(path.to_owned(), error_message(&error));
            self.put_input_item(&job.id, path, item).await?;
            return self.telemetry.track(&job.id, path).finish().await;
        }
        if error.is::<Deferred>()
            || error.downcast_ref::<TagBusy>() == Some(&TagBusy::Locked)
            || (job.kind == JobKind::ArchiveMusic && error.is::<TagBusy>())
        {
            return self.defer_error(job, path, &error).await;
        }
        if job.kind == JobKind::ArchiveMusic {
            return Err(error);
        }

        // A committed file receipt settles even if its acknowledgement was
        // lost. A saved plan with possible effects must be replayed through
        // its own verifier before the worker can classify the file failure.
        if self.store.has_input_item(&job.id, path).await? {
            return Ok(());
        }
        if let Some(payload) = self.store.file_intent(&job.id, path).await? {
            let plan = Operation::restore(job.kind, &payload)?;
            if error.downcast_ref::<TagBusy>() == Some(&TagBusy::Changed)
                && matches!(plan, Operation::Tag(intent) if intent.is_unstarted())
            {
                self.store.clear_intent(&job.id, path).await?;
            } else {
                return Err(error);
            }
        }
        let failure = describe_failure(&error);
        tracing::warn!(job=%job.id, %path, kind=?failure.kind, detail=%failure.detail, "file attempt failed");
        if matches!(failure.kind, FailureKind::Retry(_))
            && self
                .store
                .retry_file(&job.id, "execute", path, &failure)
                .await?
                .is_some()
        {
            self.telemetry.track(&job.id, path).end_file_wait().await?;
            return Ok(());
        }
        self.record_file_failure(job, path, failure).await
    }

    pub(super) async fn record_file_failure(
        &self,
        job: &Job,
        path: &str,
        failure: Failure,
    ) -> Result<()> {
        let (reason, stage) = match failure.kind {
            FailureKind::Retry(RetryClass::FileChanged) if job.kind == JobKind::Refine => {
                ("refinement_changed", FileErrorStage::Verify)
            }
            FailureKind::Retry(RetryClass::FileChanged) => {
                ("source_file_changed", FileErrorStage::Verify)
            }
            FailureKind::Retry(_) => ("retry_exhausted", FileErrorStage::Read),
            _ => ("tag_failed", FileErrorStage::Run),
        };
        let mut item = JobItem::failed(path.to_owned(), reason);
        if job.kind == JobKind::Refine {
            self.annotate_refinement_timeout(job, path, &mut item)
                .await?;
        }
        self.put_input_item(&job.id, path, item.with_file_error(stage, failure.detail))
            .await?;
        self.telemetry.track(&job.id, path).finish().await
    }
}

fn describe_failure(error: &anyhow::Error) -> Failure {
    Failure {
        kind: failure_kind(error),
        detail: error_message(error),
    }
}

pub(in crate::application) fn is_retryable_file_read(error: &anyhow::Error) -> bool {
    matches!(
        failure_kind(error),
        FailureKind::Retry(RetryClass::FileIo | RetryClass::FileChanged) | FailureKind::Panic
    )
}
