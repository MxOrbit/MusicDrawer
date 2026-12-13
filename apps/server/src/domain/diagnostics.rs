use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{refinement::Catalog, tagging::TagField};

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
    }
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
    pub outcome: LookupOutcome,
    pub fields: Vec<TagField>,
    pub reason: Option<String>,
    pub errors: Vec<LookupError>,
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
