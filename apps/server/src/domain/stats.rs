use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::diagnostics::FileError;

/// External HTTP service, including artwork and lyric services that support a
/// metadata lookup. These identifiers are independent of the chosen catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Musicbrainz,
    CoverArt,
    Lrclib,
    Discogs,
    Qqmusic,
    Netease,
    Kugou,
    Migu,
    Kuwo,
    Acoustid,
}

impl Provider {
    pub(crate) const COUNT: usize = Self::Acoustid as usize + 1;

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Musicbrainz => "musicbrainz",
            Self::CoverArt => "cover_art",
            Self::Lrclib => "lrclib",
            Self::Discogs => "discogs",
            Self::Qqmusic => "qqmusic",
            Self::Netease => "netease",
            Self::Kugou => "kugou",
            Self::Migu => "migu",
            Self::Kuwo => "kuwo",
            Self::Acoustid => "acoustid",
        }
    }
}

/// Times ending in `_at` are Unix milliseconds. Durations are milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JobStatistics {
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub queued_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub average_file_ms: Option<f64>,
    pub timed_files: i64,
    /// File results recorded so far, including skips and failures.
    pub processed_files: i64,
    /// Completed source folders for album archive, distinct verified physical
    /// album folders for grouping. Other actions have no album work unit.
    pub processed_albums: Option<i64>,
    /// False when album or source usage wasn't recorded for the entire run.
    pub usage_complete: bool,
    /// A live provider attempt or wait can still update this job's statistics.
    pub stats_pending: bool,
    /// Wire attempts across services. One shared attempt belongs to its sender.
    pub network_requests: i64,
    pub cache_hits: i64,
    pub shared_requests: i64,
    pub associations: i64,
    pub totals: ResultTotals,
    pub partial_tag_files: i64,
    pub updated_fields: BTreeMap<String, i64>,
    pub remaining_fields: BTreeMap<String, i64>,
    pub stages: StageTimings,
    pub providers: Vec<ProviderStatistics>,
    pub provider_waiting: Vec<ProviderWaiting>,
    pub file_waiting: FileWaiting,
    pub work_waiting: Vec<WorkWaiting>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResultTotals {
    pub updated: i64,
    pub unchanged: i64,
    pub skipped: i64,
    pub failed: i64,
    pub missing_tags: i64,
}

/// Cumulative across files. Several files may be in a stage simultaneously.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StageTimings {
    pub read_ms: i64,
    pub file_wait_ms: i64,
    pub write_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ProviderStatistics {
    pub provider: Provider,
    /// Network attempts started, including in-flight requests, redirects and retries.
    pub requests: i64,
    /// Successful resource reads from the persistent source cache.
    pub cache_hits: i64,
    /// Consumers joining a request already in flight.
    pub shared_requests: i64,
    /// Known source IDs used for lookups, including revalidation.
    pub associations: i64,
    /// Ordinary HTTP and transport failures. Mandated cooldowns are counted separately.
    pub failures: i64,
    pub consecutive_failures: i64,
    pub rate_limited: i64,
    pub request_ms: i64,
    pub rate_wait_ms: i64,
    pub average_request_ms: Option<f64>,
    pub last_failure: Option<ProviderFailure>,
    pub failure_path_count: i64,
    /// First 20 paths with an ordinary failure in this task.
    pub failure_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProviderFailure {
    pub reason: String,
    pub at: i64,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProviderWaiting {
    pub provider: Provider,
    pub resume_at: i64,
    pub count: i64,
    /// First 20 currently waiting paths.
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileWaiting {
    pub count: i64,
    /// First 20 currently waiting paths.
    pub paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkWaitReason {
    WaitingForTags,
    WriteGrace,
    WaitingForTask,
    Reconciling,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WorkWaiting {
    pub reason: WorkWaitReason,
    /// Number of deferred paths for this reason, including unsampled paths.
    pub count: i64,
    /// First 20 currently deferred paths, including album folders when applicable.
    pub paths: Vec<WorkWaitingPath>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WorkWaitingPath {
    pub path: String,
    /// Required tag fields at the most recent check, if waiting for tags.
    pub missing_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<FileError>,
}

pub(crate) const PATH_SAMPLE_LIMIT: usize = 20;
