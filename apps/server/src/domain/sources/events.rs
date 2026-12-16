use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{enabled, validate_ignore};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuietMode {
    #[default]
    Source,
    Folder,
    Scope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct QuietSettings {
    pub seconds: u32,
    pub mode: QuietMode,
    pub include_ignored: bool,
}

impl Default for QuietSettings {
    fn default() -> Self {
        Self {
            seconds: 10,
            mode: QuietMode::Source,
            include_ignored: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileScope {
    #[default]
    Unit,
    Folder,
    Tree,
    Source,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileEventKind {
    Created,
    Modified,
    Moved,
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    Music,
    TrackAttachment,
    AlbumImage,
    AlbumAttachment,
    Directory,
    AllFiles,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileCondition {
    pub events: Vec<FileEventKind>,
    #[serde(default)]
    pub categories: Vec<FileCategory>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileTrigger {
    pub groups: Vec<FileCondition>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub scope: FileScope,
    #[serde(default = "enabled")]
    pub include_unmatched: bool,
}

impl FileTrigger {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.groups.is_empty(), "missing file conditions");
        validate_ignore(&self.exclude)?;
        for group in &self.groups {
            ensure!(!group.events.is_empty(), "missing file event types");
            ensure!(
                !group.categories.is_empty() || !group.include.is_empty(),
                "missing file types or patterns"
            );
            validate_ignore(&group.include)?;
            validate_ignore(&group.paths)?;
        }
        Ok(())
    }
}

/// A representative match and the effective settings at submission time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileEventRecord {
    pub kind: FileEventKind,
    pub path: String,
    pub from: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
    pub count: u64,
    pub scope: FileScope,
    pub filter: FileTrigger,
    pub quiet: QuietSettings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventIdentity {
    Missing,
    Unverified,
    Audio {
        physical: String,
        version: Option<String>,
    },
}
