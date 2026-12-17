mod events;
mod ignore;
mod schedule;
mod scope;

use std::{collections::HashSet, path::Path};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    jobs::{Job, JobKind, RunStatus, StageProgress, WorkflowStep},
    rules::RuleConfig,
};
pub use events::*;
pub(crate) use ignore::Patterns;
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
    pub quiet: QuietSettings,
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
            quiet: QuietSettings::default(),
            plans: Vec::new(),
        }
    }
}

impl SourceConfig {
    pub fn files_enabled(&self) -> bool {
        self.enabled
            && self.plans.iter().any(|plan| {
                plan.enabled
                    && plan
                        .triggers
                        .iter()
                        .any(|trigger| trigger.enabled && trigger.files.is_some())
            })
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

impl AutomationPlan {
    /// A shared rule runs at its first position in a listener batch. Inline
    /// steps have independent identities even when their parameters coincide.
    pub fn listener_steps(&self) -> impl Iterator<Item = &PlanStep> {
        let mut rules = HashSet::new();
        self.steps.iter().filter(move |step| match &step.task {
            StepTask::Rule { rule_id, .. } => rules.insert(rule_id),
            _ => true,
        })
    }

    pub fn scan_trigger(&self) -> Option<&PlanTrigger> {
        self.triggers
            .iter()
            .find(|trigger| self.enabled && trigger.enabled && trigger.is_scan_event())
    }
}

/// Prepared outside the scan transaction. Storage rechecks the directory
/// set and rule versions before assigning the newly imported identities.
#[derive(Default)]
pub struct ScanPublication {
    pub sources: Vec<Source>,
    pub batches: Vec<(Job, Vec<WorkflowStep>)>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<ScanEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<FileTrigger>,
    #[serde(default)]
    pub overrides: Vec<ModeOverride>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScanEvent {
    ScanAdded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModeOverride {
    pub step_id: String,
    pub mode: StepMode,
}

impl PlanTrigger {
    pub fn is_scan_event(&self) -> bool {
        self.event == Some(ScanEvent::ScanAdded) && self.schedule.is_none() && self.files.is_none()
    }

    pub fn is_listener(&self) -> bool {
        self.is_scan_event() || self.files.is_some()
    }

    pub fn mode(&self, step: &PlanStep) -> StepMode {
        if self.is_scan_event() {
            return match step.task.kind() {
                JobKind::ArchiveMusic => StepMode::Database,
                JobKind::Tag => StepMode::Imported,
                _ => step.mode,
            };
        }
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
    ScanAdded,
    Filesystem,
}

impl Trigger {
    pub fn is_listener(self) -> bool {
        matches!(self, Self::ScanAdded | Self::Filesystem)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobOrigin {
    pub source_id: String,
    pub plan_id: String,
    pub plan_name: String,
    pub trigger_id: String,
    pub trigger: Trigger,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_event: Option<FileEventRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(ignore)]
    pub event_identities: Vec<EventIdentity>,
    /// Admission-time view only. Storage compares the serialized origin with
    /// the queued snapshot when claiming work for an automation step.
    #[serde(skip)]
    #[schema(ignore)]
    pub verified_event_paths: Option<Vec<String>>,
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
    #[serde(flatten)]
    pub run_status: RunStatus,
    pub stages: Vec<StageProgress>,
}
