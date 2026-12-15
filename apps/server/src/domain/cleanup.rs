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
}

fn all_categories() -> Vec<CleanupCategory> {
    CleanupCategory::ALL.to_vec()
}

impl Default for CleanupOptions {
    fn default() -> Self {
        Self {
            categories: all_categories(),
        }
    }
}

impl CleanupOptions {
    pub(crate) fn normalize(&mut self) {
        self.categories = CleanupCategory::ALL
            .into_iter()
            .filter(|category| self.categories.contains(category))
            .collect();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Pending,
    NeedsConfirmation,
    ScanIssue,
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
