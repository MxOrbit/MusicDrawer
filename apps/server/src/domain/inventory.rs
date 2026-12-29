use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{jobs::ItemStatus, media::Media, tagging::TagField};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileAvailability {
    Available,
    Unreadable,
    Removed,
    Replaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InventoryChange {
    Discovered,
    Updated,
    Moved,
    Removed,
    Replaced,
    Unchanged,
    Unreadable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    Discovered,
    Updated,
    Moved,
    Removed,
    Replaced,
    Unchanged,
    Unreadable,
    Skipped,
    Failed,
    /// An archive decision withheld because other inputs failed.
    Blocked,
    /// The stored failure needs manual review. It still contributes once to the job's failures.
    NeedsReview,
    NoData,
    MissingTags,
}

impl JobOutcome {
    pub const ALL: [Self; 13] = [
        Self::Discovered,
        Self::Updated,
        Self::Moved,
        Self::Removed,
        Self::Replaced,
        Self::Unchanged,
        Self::Unreadable,
        Self::Skipped,
        Self::Failed,
        Self::Blocked,
        Self::NeedsReview,
        Self::NoData,
        Self::MissingTags,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Updated => "updated",
            Self::Moved => "moved",
            Self::Removed => "removed",
            Self::Replaced => "replaced",
            Self::Unchanged => "unchanged",
            Self::Unreadable => "unreadable",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::NeedsReview => "needs_review",
            Self::NoData => "no_data",
            Self::MissingTags => "missing_tags",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobOutcomeCount {
    pub outcome: JobOutcome,
    pub count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FileRecord {
    pub id: String,
    pub path: String,
    pub revision: i64,
    pub availability: FileAvailability,
    pub media: Option<Media>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FileScanResult {
    pub change: InventoryChange,
    /// The current file, if the scan could verify a record at the requested path.
    #[schema(required = true)]
    pub file: Option<FileRecord>,
    pub replaced_file_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JobFile {
    pub id: String,
    pub file_id: Option<String>,
    pub current: Option<FileRecord>,
    pub result: FileResult,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FileResult {
    pub path: String,
    pub actual_path: String,
    pub status: ItemStatus,
    pub outcome: JobOutcome,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_reasons: Vec<String>,
    pub missing: Vec<String>,
    pub updated_fields: Vec<TagField>,
    pub links: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<String>,
    pub replaced_file_id: Option<String>,
    pub observation: Option<InventoryChange>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TagFilter {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub disc: Option<u32>,
    pub track: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MissingTag {
    Title,
    Artist,
    Album,
    Artwork,
    Lyrics,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct MissingTagCounts {
    /// Highest file revision in the counted scope, or zero for an empty scope.
    pub max_revision: i64,
    /// All matching inventory files, including unreadable files.
    pub total: i64,
    pub title: i64,
    pub artist: i64,
    pub album: i64,
    pub artwork: i64,
    pub lyrics: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FileFilter {
    pub directory: Option<String>,
    pub q: Option<String>,
    pub tags: TagFilter,
    pub missing: Option<MissingTag>,
    pub reason: Option<String>,
    pub status: Option<ItemStatus>,
    pub observation: Option<InventoryChange>,
    pub outcomes: Option<Vec<JobOutcome>>,
    pub include_normal: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SelectionReview {
    pub total: i64,
    pub hidden: i64,
    pub unavailable: i64,
    pub matching: i64,
    /// Selected files outside the filter, supplied when all matches are selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_ids: Vec<String>,
    pub unavailable_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RetrySelectionError {
    JobNotFound,
    SelectionChanged,
}

impl std::fmt::Display for RetrySelectionError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::JobNotFound => "retry source job not found in this music root",
            Self::SelectionChanged => "selected files are no longer eligible to retry together",
        })
    }
}

impl std::error::Error for RetrySelectionError {}

/// A CAS guard captured before beginning an observation or a mutation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersion {
    pub id: String,
    pub revision: i64,
    /// Physical identity independent of mutable content attributes.
    pub identity: String,
    /// Adapter-defined exact physical version of the last successful read.
    pub version: String,
}

/// Only reusable after checking the observed audio and lyrics on disk.
#[derive(Clone, Debug)]
pub(crate) struct CachedMedia {
    pub identity: String,
    pub version: String,
    pub media: Media,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryInput {
    pub path: String,
    pub file: FileVersion,
}

#[derive(Clone, Debug)]
pub struct InventoryObservation {
    pub path: String,
    /// The active row at this path before observation, or absence of one.
    pub expected: Option<FileVersion>,
    pub change: ObservationChange,
}

#[derive(Clone, Debug)]
pub enum ObservationChange {
    Read {
        identity: String,
        version: String,
        media: Media,
    },
    Unreadable {
        identity: Option<String>,
    },
    Missing,
    /// A verified application-owned write can change the physical inode.
    Write {
        identity: String,
        version: String,
        media: Media,
    },
    /// The observer verified an unambiguous move from a different path.
    Move {
        source: String,
        prior: FileVersion,
        identity: String,
        version: String,
        media: Media,
    },
    /// A verified move followed by an application-owned inode replacement.
    MoveAndWrite {
        source: String,
        prior: FileVersion,
        identity: String,
        version: String,
        media: Media,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Publish {
    Stale,
    Applied {
        file_id: Option<String>,
        change: InventoryChange,
        replaced_file_id: Option<String>,
    },
}
