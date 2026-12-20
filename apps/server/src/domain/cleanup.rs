use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupCategory {
    EmptyDirectory,
    InvalidSymlink,
    TemporaryArtifact,
    OrphanLyrics,
    OrphanAlbumAttachments,
    SystemClutter,
    EmptySidecarLyrics,
    EmptyEmbeddedLyrics,
}

impl CleanupCategory {
    pub(crate) const ALL: [Self; 8] = [
        Self::EmptyDirectory,
        Self::InvalidSymlink,
        Self::TemporaryArtifact,
        Self::OrphanLyrics,
        Self::OrphanAlbumAttachments,
        Self::SystemClutter,
        Self::EmptySidecarLyrics,
        Self::EmptyEmbeddedLyrics,
    ];
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CleanupOptions {
    /// Omit to scan all categories. Select at least one category.
    #[serde(default = "all_categories")]
    pub categories: Vec<CleanupCategory>,
    /// A category may be cleaned automatically only when it is also scanned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_clean: Vec<CleanupCategory>,
    /// Minimum age in hours since the last change for automatic cleanup. Defaults to 24. Zero disables the grace period.
    #[serde(default = "default_grace_hours")]
    #[schema(minimum = 0, maximum = 2_562_047_788_015_i64)]
    pub grace_hours: i64,
    /// Allow automatic removal of broken links whose parent target is missing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_invalid_symlinks: bool,
}

fn default_grace_hours() -> i64 {
    24
}

fn is_false(value: &bool) -> bool {
    !value
}

fn all_categories() -> Vec<CleanupCategory> {
    CleanupCategory::ALL.to_vec()
}

impl Default for CleanupOptions {
    fn default() -> Self {
        Self {
            categories: all_categories(),
            auto_clean: Vec::new(),
            grace_hours: default_grace_hours(),
            force_invalid_symlinks: false,
        }
    }
}

impl CleanupOptions {
    pub(crate) fn grace_ms(&self) -> i64 {
        self.grace_hours.saturating_mul(3_600_000)
    }

    pub(crate) fn normalize(&mut self) {
        self.categories = CleanupCategory::ALL
            .into_iter()
            .filter(|category| self.categories.contains(category))
            .collect();
        self.auto_clean = CleanupCategory::ALL
            .into_iter()
            .filter(|category| self.auto_clean.contains(category))
            .collect();
    }

    pub(crate) fn valid(&self) -> bool {
        !self.categories.is_empty()
            && (0..=i64::MAX / 3_600_000).contains(&self.grace_hours)
            && self
                .auto_clean
                .iter()
                .all(|kind| self.categories.contains(kind))
            && (!self.force_invalid_symlinks
                || self.auto_clean.contains(&CleanupCategory::InvalidSymlink))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Pending,
    NeedsConfirmation,
    ScanIssue,
    CleanedAutomatically,
    CleanedManually,
    Invalidated,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupEntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupPreviewKind {
    Lyrics,
    Cover,
    Symlink,
    EmbeddedLyrics,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct CleanupLink {
    pub raw_target: String,
    pub resolved_target: String,
    pub managed: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct CleanupEntry {
    /// ID scoped to this scan, or to the directory candidate for a member.
    pub id: String,
    /// Relative to the music root.
    pub path: String,
    pub kind: CleanupEntryKind,
    /// Whether this path itself can be selected. A protected root can still
    /// have individually selectable members.
    pub selectable: bool,
    pub bytes: Option<i64>,
    /// Last modification in UTC epoch milliseconds, when observable.
    pub modified_at: Option<i64>,
    pub preview: Option<CleanupPreviewKind>,
    pub link: Option<CleanupLink>,
    /// Latest execution result for this exact entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CleanupResult>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupTrigger {
    Automatic,
    Manual,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupOutcome {
    Cleaned,
    Deferred,
    Invalidated,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    GracePeriod,
    Missing,
    Changed,
    Associated,
    LinkRestored,
    LinkUnverifiable,
    LinkParentMissing,
    NewContents,
    Protected,
    DependencyBlocked,
    Busy,
    Io,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct CleanupResult {
    pub trigger: CleanupTrigger,
    pub outcome: CleanupOutcome,
    pub reason: Option<CleanupReason>,
    pub detail: Option<String>,
    pub at: i64,
    /// Bytes from verified removals and rewrites, even if the whole item failed.
    pub freed_bytes: Option<i64>,
    pub operation_id: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CleanupTarget {
    pub(crate) candidate_id: String,
    pub(crate) member_id: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CleanupRequest {
    pub(crate) request_id: String,
    pub(crate) items: Vec<CleanupTarget>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub(crate) struct CleanupOperation {
    pub(crate) id: String,
    pub(crate) status: super::jobs::JobStatus,
    pub(crate) cancel_requested: bool,
    pub(crate) total: i64,
    pub(crate) processed: i64,
    pub(crate) cleaned: i64,
    pub(crate) failed: i64,
    pub(crate) invalidated: i64,
    pub(crate) deferred: i64,
    pub(crate) freed_bytes: i64,
    pub(crate) created_at: i64,
    pub(crate) finished_at: Option<i64>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CleanupOperationPage {
    pub(crate) items: Vec<CleanupOperation>,
    pub(crate) total: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CleanupReviewState {
    Ready,
    DestinationOccupied,
    Unverified,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CleanupReviewItem {
    pub(crate) path: String,
    pub(crate) workspace: Option<String>,
    pub(crate) state: CleanupReviewState,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CleanupRecoverySource {
    Unknown,
    ManualCleanup {
        job_id: String,
        operation_id: String,
        state: CleanupRecoveryStatus,
    },
    AutomaticCleanup {
        job_id: String,
        operation_id: String,
        library_delete: bool,
        workflow_step: Option<CleanupRecoveryWorkflowStep>,
        state: CleanupRecoveryStatus,
    },
    DuplicateDeletion {
        job_id: String,
        operation_id: String,
        group_id: String,
        paths: Vec<String>,
        state: CleanupRecoveryStatus,
    },
    Task {
        job_id: String,
        workflow_step: Option<CleanupRecoveryWorkflowStep>,
        state: CleanupRecoveryStatus,
    },
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CleanupRecoveryWorkflowStep {
    pub(crate) run_id: String,
    pub(crate) ordinal: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CleanupRecoveryStatus {
    NeedsReview,
    Pending,
    Resolved,
    Unavailable,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CleanupOperationItem {
    pub(crate) target: CleanupTarget,
    pub(crate) path: String,
    pub(crate) result: Option<CleanupResult>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CleanupOperationItemPage {
    pub(crate) items: Vec<CleanupOperationItem>,
    pub(crate) total: i64,
}

#[derive(Clone)]
pub(crate) struct CleanupWork {
    pub(crate) ordinal: i64,
    pub(crate) target: CleanupTarget,
    pub(crate) entry: CleanupMember,
    pub(crate) candidate: CleanupCandidate,
    pub(crate) members: Vec<CleanupMember>,
    pub(crate) checkpoint: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupFindingKind {
    WeakAlbumEvidence,
    UnknownAlbumContents,
    ProtectedDirectory,
    IncompleteCoverage,
    TargetMissing,
    TargetParentMissing,
    LinkLoop,
    LinkUnverifiable,
    LyricUnreadable,
    Busy,
    ReadError,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct CleanupFinding {
    pub kind: CleanupFindingKind,
    /// The path that supplied the evidence or could not be examined.
    pub path: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct CleanupCandidate {
    #[serde(flatten)]
    pub entry: CleanupEntry,
    pub categories: Vec<CleanupCategory>,
    pub status: CleanupStatus,
    pub findings: Vec<CleanupFinding>,
    pub member_count: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct CleanupMember {
    pub(crate) entry: CleanupEntry,
    pub(crate) stamp: Option<String>,
}

#[derive(Debug)]
pub(crate) struct CleanupRecord {
    pub(crate) candidate: CleanupCandidate,
    pub(crate) stamp: Option<String>,
    pub(crate) members: Vec<CleanupMember>,
}

#[derive(Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CleanupFilter {
    pub(crate) search: Option<String>,
    pub(crate) category: Option<CleanupCategory>,
    pub(crate) status: Option<CleanupStatus>,
    pub(crate) reason: Option<CleanupReason>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CleanupPage {
    pub(crate) items: Vec<CleanupCandidate>,
    pub(crate) total: i64,
    pub(crate) summary: CleanupSummary,
}

#[derive(Default, Serialize, ToSchema)]
pub(crate) struct CleanupSummary {
    pub(crate) pending: i64,
    pub(crate) needs_confirmation: i64,
    pub(crate) scan_issues: i64,
    pub(crate) bytes: i64,
    pub(crate) unknown_bytes: i64,
    pub(crate) found: i64,
    pub(crate) cleaned_automatically: i64,
    pub(crate) cleaned_manually: i64,
    pub(crate) invalidated: i64,
    pub(crate) failed: i64,
    pub(crate) freed_bytes: i64,
    pub(crate) unknown_freed_bytes: i64,
    pub(crate) automatic: Option<CleanupOperation>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CleanupMemberPage {
    pub(crate) items: Vec<CleanupEntry>,
    pub(crate) total: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CleanupPreview {
    Lyrics {
        text: String,
    },
    Cover {
        mime: String,
        data: String,
    },
    Symlink {
        link: CleanupLink,
        finding: Option<CleanupFindingKind>,
    },
    EmbeddedLyrics,
}

pub(crate) fn entry_id(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}
