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
