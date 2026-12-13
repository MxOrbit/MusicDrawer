mod actions;
mod scan;

use anyhow::Result;

use crate::{
    application::{Application, root_key},
    domain::{
        duplicates::DuplicateGroup,
        jobs::{Job, JobKind, JobStatus},
    },
};

#[derive(Debug)]
pub(crate) enum DuplicateError {
    Cancelled,
    BusyTimeout,
    InvalidSelection,
    Conflict,
    NotFound,
    WrongJob,
    WeakUnavailable,
}

impl std::fmt::Display for DuplicateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "duplicate deletion cancelled",
            Self::BusyTimeout => "files remained in use, deletion skipped",
            Self::InvalidSelection => "invalid duplicate selection",
            Self::Conflict => "duplicate results changed",
            Self::NotFound => "duplicate group not found",
            Self::WrongJob => "expected a duplicate scan",
            Self::WeakUnavailable => "audio fingerprinting unavailable",
        })
    }
}
impl std::error::Error for DuplicateError {}

impl Application {
    async fn check_duplicate_job(&self, job: &Job) -> Result<String> {
        if job.kind != JobKind::FindDuplicates {
            return Err(DuplicateError::WrongJob.into());
        }
        if job.status != JobStatus::Completed {
            return Err(DuplicateError::Conflict.into());
        }
        let key = root_key(&self.root)?;
        if self.store.root_key(&job.id).await?.as_deref() != Some(key.as_str()) {
            return Err(DuplicateError::Conflict.into());
        }
        Ok(key)
    }

    pub(crate) async fn duplicate_groups(
        &self,
        job: &Job,
        weak: Option<bool>,
        timed_out: bool,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<DuplicateGroup>> {
        self.check_duplicate_job(job).await?;
        self.store
            .filtered_duplicate_groups(&job.id, weak, timed_out, offset, limit)
            .await
    }
}
