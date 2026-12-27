use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::JobStatus;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    #[default]
    Queued,
    Running,
    Waiting,
    Recovering,
    Finished,
    Cancelled,
}

impl RunState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunResult {
    Succeeded,
    PartiallyFailed,
    Failed,
    PartiallyCompleted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunReminders {
    pub needs_review: i64,
    pub related_incomplete: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunRetry {
    /// Attempt number, including the initial execution.
    pub attempt: u8,
    /// Attempt limit for the current error class and the remaining shared budget.
    pub max_attempts: u8,
    /// Milliseconds since the Unix epoch (UTC).
    #[schema(required = true)]
    pub next_at: Option<i64>,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunWaitReason {
    Contention,
    Unavailable,
    RateLimited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunWait {
    pub reason: RunWaitReason,
    pub detail: String,
    /// Timer wake in UTC Unix milliseconds. Signal-based waits use null.
    #[schema(required = true)]
    pub next_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunStatus {
    pub state: RunState,
    /// Total groups published by a completed duplicate scan, independent of pagination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_group_count: Option<i64>,
    #[schema(required = true)]
    pub result: Option<RunResult>,
    pub reminders: RunReminders,
    #[schema(required = true)]
    pub retry: Option<RunRetry>,
    #[schema(required = true)]
    pub wait: Option<RunWait>,
}

impl From<JobStatus> for RunStatus {
    fn from(status: JobStatus) -> Self {
        use JobStatus as Internal;
        use RunResult as Result;
        use RunState as State;

        let (state, result) = match status {
            Internal::Queued => (State::Queued, None),
            Internal::Running => (State::Running, None),
            Internal::Cancelled => (State::Cancelled, None),
            Internal::Completed => (State::Finished, Some(Result::Succeeded)),
            Internal::PartiallyCompleted => (State::Finished, Some(Result::PartiallyCompleted)),
            Internal::PartiallyFailed => (State::Finished, Some(Result::PartiallyFailed)),
            Internal::Failed | Internal::Interrupted => (State::Finished, Some(Result::Failed)),
        };
        Self {
            state,
            result,
            ..Self::default()
        }
    }
}
