use crate::domain::media::Media;
use crate::domain::organization::{ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions};
use crate::domain::tagging::{TagField, TaggingOptions};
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
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TagSelection {
    Paths { paths: Vec<String> },
    MissingTags { job_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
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
}

impl Default for RenameOptions {
    fn default() -> Self {
        Self {
            album_template: "{track} - {title}".into(),
            loose_template: "{artist} - {title}".into(),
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
    #[serde(default)]
    pub group_albums: Option<GroupAlbumsOptions>,
    #[serde(default)]
    pub origin: Option<crate::domain::sources::JobOrigin>,
    // The stored input can contain thousands of paths. Progress messages only
    // carry the job snapshot; the worker loads selection from durable storage.
    #[serde(skip)]
    #[schema(ignore)]
    pub selection: Option<TagSelection>,
    /// Milliseconds since the Unix epoch (UTC).
    pub created_at: i64,
    pub status: JobStatus,
    pub reason: Option<String>,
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
        }
    }
}
