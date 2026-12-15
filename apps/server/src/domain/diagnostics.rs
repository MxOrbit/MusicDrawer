use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{refinement::Catalog, stats::Provider, tagging::TagField};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobFileDetails {
    pub file_errors: Vec<FileError>,
    pub sources: Vec<SourceLookup>,
    /// Verified independent audio files placed in other release directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_plan: Option<AlbumPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_album_plans: Vec<AlbumPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentResult>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collision_kept: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_album: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merged: bool,
}

impl JobFileDetails {
    pub(crate) fn album_reasons(&self) -> impl Iterator<Item = &'static str> {
        [
            (AlbumAction::Join, "album_joined"),
            (AlbumAction::Disambiguate, "album_disambiguated"),
        ]
        .into_iter()
        .filter_map(|(action, reason)| {
            self.album_plan
                .iter()
                .chain(&self.other_album_plans)
                .any(|plan| plan.action == action)
                .then_some(reason)
        })
        .chain(self.merged.then_some("album_merged"))
        .chain(self.collision_kept.then_some("album_collision_kept"))
        .chain(self.partial_album.then_some("album_partial"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AttachmentResult {
    pub source: String,
    pub target: String,
    pub action: AttachmentAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentAction {
    Moved,
    Linked,
    Skipped,
    Renamed,
    KeptTarget,
    ReplacedTarget,
    Deduplicated,
    Updated,
    Retained,
    Failed,
}

/// Paths are album directories at planning time, independent of later file moves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AlbumPlan {
    pub source: String,
    pub proposed: String,
    pub target: String,
    pub action: AlbumAction,
    pub cause: AlbumCause,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlbumAction {
    Join,
    Disambiguate,
    Merge,
    Cycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlbumCause {
    SameRelease,
    DifferentRelease,
    Occupied,
    ExistingFolder,
    RetainedEntries,
    DependencyCycle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileError {
    pub stage: FileErrorStage,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileErrorStage {
    Discover,
    Read,
    Plan,
    Move,
    Link,
    Copy,
    Write,
    Verify,
    Fingerprint,
    Delete,
    Run,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SourceLookup {
    pub catalog: Catalog,
    /// How this specific candidate was identified, independently of the allowed mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<super::source_cache::Confidence>,
    pub outcome: LookupOutcome,
    pub fields: Vec<TagField>,
    /// Contributed fields supplied by an auxiliary service rather than the catalog.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub field_providers: BTreeMap<String, Provider>,
    pub reason: Option<String>,
    pub errors: Vec<LookupError>,
    #[serde(default, skip_serializing_if = "SourceUsage::is_empty")]
    pub usage: SourceUsage,
}

/// Activity attributed to a lookup, including attempts that fail. Using a
/// known ID can lead to a hit, a joined request, or an independent refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SourceUsage {
    pub network_requests: u32,
    pub cache_hits: u32,
    pub shared_requests: u32,
    pub associations: u32,
}

impl SourceUsage {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LookupOutcome {
    Found,
    NoData,
    NoMatch,
    Failed,
    NotQueried,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LookupError {
    pub field: Option<TagField>,
    pub message: String,
}
