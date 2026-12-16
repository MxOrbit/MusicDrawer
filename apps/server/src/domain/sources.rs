mod ignore;
mod schedule;

use std::path::Path;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    jobs::{JobKind, JobStatus},
    rules::RuleConfig,
};
pub use ignore::validate_ignore;
pub use schedule::Schedule;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Source {
    pub id: String,
    pub config: SourceConfig,
    #[serde(skip)]
    #[schema(ignore)]
    pub root_key: String,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    pub directory: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default = "default_grace_seconds")]
    pub grace_seconds: u32,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub plans: Vec<AutomationPlan>,
}

const fn enabled() -> bool {
    true
}

const fn default_grace_seconds() -> u32 {
    300
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            directory: String::new(),
            enabled: true,
            grace_seconds: default_grace_seconds(),
            ignore: Vec::new(),
            plans: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationPlan {
    pub id: String,
    pub name: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub triggers: Vec<PlanTrigger>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: String,
    pub task: StepTask,
    pub mode: StepMode,
    #[serde(default)]
    pub include_target_extras: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepTask {
    Scan {},
    Inline { config: RuleConfig },
    Rule { rule_id: String, task_kind: JobKind },
}

impl StepTask {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Scan {} => JobKind::Scan,
            Self::Inline { config } => config.kind(),
            Self::Rule { task_kind, .. } => *task_kind,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepMode {
    Incremental,
    #[default]
    WholeDirectory,
    Imported,
    Full,
    Database,
    Scan,
}

impl StepMode {
    pub fn applicable(self, kind: JobKind) -> bool {
        match kind {
            JobKind::Scan | JobKind::CleanupScan => self == Self::WholeDirectory,
            JobKind::Tag => matches!(
                self,
                Self::Incremental | Self::WholeDirectory | Self::Imported
            ),
            JobKind::ArchiveMusic => matches!(self, Self::Full | Self::Database | Self::Scan),
            _ => false,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Incremental => "incremental",
            Self::WholeDirectory => "whole_directory",
            Self::Imported => "imported",
            Self::Full => "full",
            Self::Database => "database",
            Self::Scan => "scan",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanTrigger {
    pub id: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    pub schedule: Schedule,
    #[serde(default)]
    pub overrides: Vec<ModeOverride>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModeOverride {
    pub step_id: String,
    pub mode: StepMode,
}

impl PlanTrigger {
    pub fn mode(&self, step: &PlanStep) -> StepMode {
        self.overrides
            .iter()
            .find(|entry| entry.step_id == step.id)
            .map_or(step.mode, |entry| entry.mode)
    }
}

pub fn contains_path(directory: &str, path: &str) -> bool {
    Path::new(path).starts_with(directory)
}

pub fn closest_source<'a>(sources: &'a [Source], path: &str) -> Option<&'a Source> {
    sources
        .iter()
        .filter(|source| contains_path(&source.config.directory, path))
        .max_by_key(|source| source.config.directory.len())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Manual,
    Schedule,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobOrigin {
    pub source_id: String,
    pub plan_id: String,
    pub plan_name: String,
    pub trigger_id: String,
    pub trigger: Trigger,
    pub schedule: Option<Schedule>,
    pub tick: Option<i64>,
    pub step_id: Option<String>,
    pub rule_id: Option<String>,
    pub rule_version: Option<i64>,
    pub rule_name: Option<String>,
    pub mode: StepMode,
    pub ignore: Vec<String>,
    pub excluded_directories: Vec<String>,
    pub grace_seconds: u32,
}

#[derive(Serialize, ToSchema)]
pub struct PlanResult {
    pub plan_id: String,
    pub job_id: String,
    pub status: JobStatus,
}
