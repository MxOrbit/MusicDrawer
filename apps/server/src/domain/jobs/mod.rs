use crate::domain::cleanup::CleanupOptions;
use crate::domain::diagnostics::{FileError, FileErrorStage, JobFileDetails};
use crate::domain::media::Media;
use crate::domain::organization::MusicArchiveOptions;
use crate::domain::refinement::Catalog;
use crate::domain::tagging::{MatchMode, TagField, TaggingOptions};
use serde::{Deserialize, Serialize};
use task_engine::Predecessor;
use utoipa::ToSchema;

mod status;
pub use status::{RunReminders, RunResult, RunRetry, RunState, RunStatus, RunWait, RunWaitReason};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Scan,
    CleanupScan,
    LibraryDelete,
    FindDuplicates,
    Tag,
    Refine,
    ArchiveMusic,
    Workflow,
}

#[derive(Default)]
pub(crate) struct PreferenceUpdate {
    pub sources: Option<bool>,
    pub album_directory_template: Option<bool>,
    pub album_filename_template: Option<bool>,
    pub track_directory_template: Option<bool>,
    pub track_filename_template: Option<bool>,
    pub remember_match_mode: Option<bool>,
}

#[derive(Default, Serialize, ToSchema)]
pub(crate) struct TaggingPreferences {
    /// Shared source order for manual tagging and online album archiving. Null uses the defaults.
    #[schema(required = true)]
    pub catalogs: Option<Vec<Catalog>>,
    /// Remembered manual tagging mode. Omitted when using the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_mode: Option<MatchMode>,
}

#[derive(Default, Serialize, ToSchema)]
pub(crate) struct ArchivePreferences {
    #[schema(required = true)]
    pub album_directory_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_filename_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_custom_directory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_fallback_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_custom_filename: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_skip_missing_filename: Option<bool>,
    #[schema(required = true)]
    pub track_directory_template: Option<String>,
    #[schema(required = true)]
    pub track_filename_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_custom_directory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_fallback_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_custom_filename: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_skip_missing_filename: Option<bool>,
    /// Remembered manual archive mode for a template that uses online album information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_mode: Option<MatchMode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TagSelection {
    Paths { paths: Vec<String> },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    #[default]
    Queued,
    Running,
    Completed,
    PartiallyCompleted,
    PartiallyFailed,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        Predecessor::from(self).is_terminal()
    }
}

impl From<JobStatus> for Predecessor {
    fn from(status: JobStatus) -> Self {
        match status {
            JobStatus::Queued | JobStatus::Running => Self::Active,
            JobStatus::Completed | JobStatus::PartiallyCompleted => Self::Succeeded,
            JobStatus::Failed | JobStatus::PartiallyFailed => Self::Failed,
            JobStatus::Cancelled => Self::Cancelled,
            JobStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Enumerating,
    ComputingScope,
    PlanningArchive,
    CheckingConflicts,
    Executing,
    Finalizing,
    Cancelling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StageState {
    Active,
    Waiting,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StageProgress {
    pub phase: JobPhase,
    pub state: StageState,
    #[schema(required = true)]
    pub completed: Option<i64>,
    #[schema(required = true)]
    pub total: Option<i64>,
    pub elapsed_ms: i64,
    #[schema(required = true)]
    pub units_per_second: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobRecovery {
    Resume,
    Restart,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct JobAttempt {
    pub number: i64,
    pub reason: String,
    pub started_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CancelScope {
    #[default]
    Run,
    Step,
}

#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelJob {
    #[serde(default)]
    pub scope: CancelScope,
    pub confirmation: Option<CancelPreview>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CancelPreview {
    pub scope: CancelScope,
    pub step_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<i64>,
    pub recovery: JobRecovery,
}

#[derive(Serialize, ToSchema)]
pub struct WorkflowStepSummary {
    pub ordinal: i64,
    pub key: String,
    pub cancelled_with_run: bool,
    pub job: Job,
    pub attempts: Vec<JobAttempt>,
}

#[derive(Serialize, ToSchema)]
pub struct WorkflowSummary {
    pub steps: Vec<WorkflowStepSummary>,
    pub involved_files: i64,
}

/// An already resolved step. The caller assigns a stable key for the plan step
/// and supplies its effective job options before the run enters the queue.
pub struct WorkflowStep {
    pub key: String,
    pub job: Job,
    /// Freeze explicit inventory IDs at submission. Directory inputs are
    /// collected by the step under the run's reservation.
    pub files: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobTrigger {
    #[default]
    Manual,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Updated,
    Unchanged,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub directory: String,
    #[serde(default)]
    pub tagging: TaggingOptions,
    #[serde(default)]
    pub duplicates: Option<crate::domain::duplicates::DuplicateOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_music: Option<MusicArchiveOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_scan: Option<CleanupOptions>,
    #[serde(default)]
    pub origin: Option<crate::domain::sources::JobOrigin>,
    pub trigger: JobTrigger,
    pub can_resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<JobRecovery>,
    pub stages: Vec<StageProgress>,
    #[serde(default)]
    pub selected_count: Option<i64>,
    /// Changes when persistent job results change, even when counts stay the same.
    pub revision: i64,
    // The stored input can contain thousands of paths. Progress messages only
    // carry the job snapshot; the worker loads selection from durable storage.
    #[serde(skip)]
    #[schema(ignore)]
    pub selection: Option<TagSelection>,
    /// Milliseconds since the Unix epoch (UTC).
    pub created_at: i64,
    #[serde(flatten)]
    pub run_status: RunStatus,
    #[serde(skip)]
    #[schema(ignore)]
    pub status: JobStatus,
    pub reason: Option<String>,
    /// Cause of a failed run, or the latest run-level error while it retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FileError>,
    pub updated: i64,
    pub unchanged: i64,
    pub skipped: i64,
    pub failed: i64,
    pub missing_tags: i64,
}

impl Job {
    pub(crate) fn reports_recovery(&self) -> bool {
        matches!(self.status, JobStatus::Cancelled | JobStatus::Interrupted)
            || (self.status == JobStatus::Failed
                && self.reason.as_deref() == Some("retry_exhausted"))
    }

    pub(crate) fn processed(&self) -> i64 {
        self.updated + self.unchanged + self.skipped + self.failed
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JobItem {
    /// File path relative to the configured music root at discovery.
    pub path: String,
    pub actual_path: String,
    pub status: ItemStatus,
    pub reason: Option<String>,
    pub missing: Vec<String>,
    #[serde(default)]
    pub updated_fields: Vec<TagField>,
    /// Root-relative paths of verified album links at the end of this operation.
    #[serde(default)]
    pub links: Vec<String>,
    pub media: Option<Media>,
    /// `None` preserves recorded details; an empty value clears them after reconciliation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<JobFileDetails>>,
}

impl JobItem {
    pub fn failed(path: String, reason: &str) -> Self {
        Self {
            actual_path: path.clone(),
            path,
            status: ItemStatus::Failed,
            reason: Some(reason.into()),
            missing: Vec::new(),
            updated_fields: Vec::new(),
            links: Vec::new(),
            media: None,
            details: None,
        }
    }

    pub fn with_file_error(mut self, stage: FileErrorStage, message: String) -> Self {
        self.details
            .get_or_insert_with(Box::default)
            .file_errors
            .push(FileError { stage, message });
        self
    }
}
