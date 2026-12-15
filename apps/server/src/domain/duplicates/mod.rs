pub mod matching;

use super::{diagnostics::FileError, media::Media, quality::AudioQualityReason};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DuplicateOptions {
    #[serde(default)]
    #[schema(default = false)]
    pub include_weak: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DuplicateFile {
    pub path: String,
    pub file_id: Option<String>,
    #[serde(default)]
    pub media: Media,
    /// Bytes of lyrics that matched this track at comparison time, zero if
    /// none qualified. Missing on scans predating per-track lyric evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_lyrics_bytes: Option<u64>,
    pub codec: Option<String>,
    pub lossless: Option<bool>,
    pub duration_ms: Option<u64>,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u16>,
    pub channels: Option<u16>,
    pub size: u64,
    pub modified_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateEvidence {
    IdenticalFile,
    IdenticalPcm,
    SimilarAudio,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DuplicatePair {
    pub left: String,
    pub right: String,
    pub evidence: DuplicateEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateState {
    Open,
    Kept,
    Deleting,
    Resolved,
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DuplicateGroup {
    pub id: String,
    pub files: Vec<DuplicateFile>,
    /// Only pairs with direct audio evidence are listed.
    pub pairs: Vec<DuplicatePair>,
    pub recommended: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation_reason: Option<AudioQualityReason>,
    pub state: DuplicateState,
    /// A confirmed removal expired before any selected file was moved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deletion_timed_out: bool,
    /// Original paths of audio copies confirmed removed by this action.
    pub deleted: Vec<String>,
    /// The latest observed problem with permanent deletion, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<FileError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct DuplicatePreview {
    pub audio: Vec<String>,
    pub lyrics: Vec<String>,
    /// Verified managed symlinks scheduled for removal with their audio or lyrics target.
    pub affected_links: Vec<String>,
    pub token: String,
}
