use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    cleanup::CleanupOptions,
    jobs::JobKind,
    organization::{AlbumRule, ArchiveMode, MusicArchiveOptions, TrackRule},
    tagging::TaggingOptions,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TaskRule {
    pub id: String,
    pub version: i64,
    pub name: String,
    pub config: RuleConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleConfig {
    Tag {
        tagging: TaggingOptions,
    },
    ArchiveMusic {
        archive_music: Box<ArchiveRuleOptions>,
    },
    CleanupScan {
        cleanup_scan: CleanupOptions,
    },
}

impl RuleConfig {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Tag { .. } => JobKind::Tag,
            Self::ArchiveMusic { .. } => JobKind::ArchiveMusic,
            Self::CleanupScan { .. } => JobKind::CleanupScan,
        }
    }
}

/// The caller chooses the input scope and mode for each run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRuleOptions {
    pub albums: Option<AlbumRule>,
    pub tracks: Option<TrackRule>,
    #[serde(default = "super::organization::update_cue_by_default")]
    pub update_cue: bool,
}

impl From<ArchiveRuleOptions> for MusicArchiveOptions {
    fn from(rule: ArchiveRuleOptions) -> Self {
        Self {
            mode: ArchiveMode::default(),
            include_target_extras: false,
            albums: rule.albums,
            tracks: rule.tracks,
            update_cue: rule.update_cue,
        }
    }
}

impl From<MusicArchiveOptions> for ArchiveRuleOptions {
    fn from(options: MusicArchiveOptions) -> Self {
        Self {
            albums: options.albums,
            tracks: options.tracks,
            update_cue: options.update_cue,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RuleReference {
    pub directory: String,
    pub plan_id: String,
    pub step_id: String,
}
