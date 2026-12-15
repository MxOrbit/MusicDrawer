use crate::domain::diagnostics::{FileError, FileErrorStage, JobFileDetails};
use crate::domain::media::Media;
use crate::domain::organization::{
    ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions, MusicArchiveOptions,
};
use crate::domain::refinement::Catalog;
use crate::domain::tagging::{MatchMode, TagField, TaggingOptions};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Scan,
    FindDuplicates,
    Rename,
    Tag,
    Refine,
    ArchiveTracks,
    ArchiveAlbums,
    GroupAlbums,
    ArchiveMusic,
}

#[derive(Default)]
pub(crate) struct PreferenceUpdate {
    pub sources: Option<bool>,
    pub directory_template: Option<bool>,
    pub filename_template: Option<bool>,
    pub album_directory_template: Option<bool>,
    pub album_filename_template: Option<bool>,
    pub track_directory_template: Option<bool>,
    pub track_filename_template: Option<bool>,
    pub remember_match_mode: bool,
}

#[derive(Default, Serialize, ToSchema)]
pub(crate) struct TaggingPreferences {
    /// Shared source order for manual tagging and online album archiving. Null uses the defaults.
    #[schema(required = true)]
    pub catalogs: Option<Vec<Catalog>>,
    /// Last accepted manual tagging mode. Omitted until a job has set it.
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
    /// Last accepted manual archive mode for a template that uses online album information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_mode: Option<MatchMode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TagSelection {
    Paths { paths: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    WaitingForWrites,
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobTrigger {
    #[default]
    Manual,
    Automatic,
    Watch,
}

fn one_trigger() -> i64 {
    1
}

fn is_single_trigger(count: &i64) -> bool {
    *count == 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WatchBatch {
    /// Wall-clock time of the first observed change, in UTC epoch milliseconds.
    pub first_event_at: i64,
    /// Wall-clock time of the latest observed change, in UTC epoch milliseconds.
    pub last_event_at: i64,
    pub file_count: i64,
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
#[serde(deny_unknown_fields)]
pub struct RenameOptions {
    pub album_template: String,
    pub loose_template: String,
    /// Keep CUE file references in sync with final names. Defaults to true.
    #[serde(default = "crate::domain::organization::update_cue_by_default")]
    pub update_cue: bool,
}

impl Default for RenameOptions {
    fn default() -> Self {
        Self {
            album_template: "{track} - {title}".into(),
            loose_template: "{artist} - {title}".into(),
            update_cue: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub directory: String,
    pub options: RenameOptions,
    #[serde(default)]
    pub tagging: TaggingOptions,
    #[serde(default)]
    pub duplicates: Option<crate::domain::duplicates::DuplicateOptions>,
    #[serde(default)]
    pub archive: Option<ArchiveOptions>,
    #[serde(default)]
    pub archive_albums: Option<ArchiveAlbumsOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_music: Option<MusicArchiveOptions>,
    #[serde(default)]
    pub group_albums: Option<GroupAlbumsOptions>,
    #[serde(default)]
    pub origin: Option<crate::domain::sources::JobOrigin>,
    pub trigger: JobTrigger,
    /// Number of automatic triggers represented by this run. Omitted for a single trigger.
    #[serde(default = "one_trigger", skip_serializing_if = "is_single_trigger")]
    pub trigger_count: i64,
    pub watch_batch: Option<WatchBatch>,
    pub can_resume: bool,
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
