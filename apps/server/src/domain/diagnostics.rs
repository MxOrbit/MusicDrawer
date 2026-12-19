use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    duplicates::DuplicateEvidence, inventory::JobFile, quality::AudioQualityReason,
    refinement::Catalog, stats::Provider, tagging::TagField,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JobDiagnostic {
    pub file: JobFile,
    pub details: JobFileDetails,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobFileDetails {
    pub file_errors: Vec<FileError>,
    /// Operations that protected this path when the scan ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_sources: Vec<String>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub units_combined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_selection: Option<ArchiveSelectionReport>,
    /// Physical sidecar paths with conflicting contents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_conflicting_paths: Vec<String>,
    /// Original inputs whose failed evidence prevents this archive decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_blocked_by: Vec<String>,
    /// Archive dependency paths and their result rows in this job, when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_root_causes: Vec<ArchiveRootCause>,
    /// Verified deletion checkpoints for this losing copy or for the copies this file won against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_deletion_previews: Vec<ArchiveDeletionPreview>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveRootCause {
    pub path: String,
    /// Job result row ID for the details endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<String>,
    /// Inventory ID for selecting the file or retrieving its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveDeletionPreview {
    /// Physical path of the losing audio at preparation.
    pub path: String,
    /// Exact associated paths verified before this deletion could start.
    pub prepared: ArchiveDeletionCounts,
    /// Associated entries whose removal has been confirmed by the saved work.
    pub removed: ArchiveDeletionCounts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveDeletionCounts {
    pub exclusive_lyrics: usize,
    /// Managed audio and lyric symlinks.
    pub managed_links: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveSelectionReport {
    pub winner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<AudioQualityReason>,
    pub candidates: Vec<ArchiveSelectionPeer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fingerprint_unavailable: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contributions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<ArchiveSelectionRejection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unapplied: Vec<ArchiveSelectionDifference>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveSelectionPeer {
    pub path: String,
    pub evidence: DuplicateEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveSelectionRejection {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveSelectionDifference {
    pub path: String,
    pub difference: String,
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
        .chain(self.units_combined.then_some("archive_units_combined"))
        .chain(self.collision_kept.then_some("album_collision_kept"))
        .chain(self.partial_album.then_some("album_partial"))
        .chain(
            self.archive_selection
                .as_ref()
                .is_some_and(|selection| selection.fingerprint_unavailable)
                .then_some("archive_fingerprint_unavailable"),
        )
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
