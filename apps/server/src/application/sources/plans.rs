use anyhow::{Result, ensure};

use super::{Application, root_key};
use crate::{
    application::{SourceChanged, queued},
    domain::{
        jobs::{Job, JobKind, JobTrigger, WorkflowStep},
        organization::{ArchiveMode, MusicArchiveOptions, valid_music_archive_options},
        rules::RuleConfig,
        sources::{
            AutomationPlan, JobOrigin, PlanStep, PlanTrigger, Source, StepMode, StepTask, Trigger,
            contains_path,
        },
    },
};

impl Application {
    pub(crate) async fn submit_plan(
        &self,
        source: &Source,
        plan: &AutomationPlan,
        trigger: &PlanTrigger,
        tick: Option<i64>,
    ) -> Result<Job> {
        ensure!(
            source.config.enabled && plan.enabled && trigger.enabled,
            SourceChanged
        );
        ensure!(root_key(&self.root)? == source.root_key, SourceChanged);
        let directory = &source.config.directory;
        let mut excluded_directories: Vec<_> = self
            .store
            .sources_for_root(&source.root_key)
            .await?
            .into_iter()
            .filter(|other| {
                other.id != source.id && !contains_path(&other.config.directory, directory)
            })
            .map(|other| other.config.directory)
            .collect();
        self.normalize_directory_paths(&mut excluded_directories)
            .await?;
        let origin = JobOrigin {
            source_id: source.id.clone(),
            plan_id: plan.id.clone(),
            plan_name: plan.name.clone(),
            trigger_id: trigger.id.clone(),
            trigger: if tick.is_some() {
                Trigger::Schedule
            } else {
                Trigger::Manual
            },
            schedule: Some(trigger.schedule.clone()),
            tick,
            ignore: source.config.ignore.clone(),
            excluded_directories,
            grace_seconds: source.config.grace_seconds,
            ..Default::default()
        };
        let reason = if tick.is_some() {
            JobTrigger::Automatic
        } else {
            JobTrigger::Manual
        };
        let mut steps = Vec::with_capacity(plan.steps.len());
        for step in &plan.steps {
            let mut job = queued(step.task.kind(), directory.clone())?;
            job.trigger = reason;
            let mut resolved = origin.clone();
            resolved.step_id = Some(step.id.clone());
            resolved.mode = trigger.mode(step);
            ensure!(resolved.mode.applicable(job.kind), SourceChanged);
            let config = match &step.task {
                StepTask::Scan {} => None,
                StepTask::Inline { config } => Some(config.clone()),
                StepTask::Rule { rule_id, task_kind } => {
                    let rule = self.store.task_rule(rule_id).await?.ok_or(SourceChanged)?;
                    ensure!(rule.config.kind() == *task_kind, SourceChanged);
                    resolved.rule_id = Some(rule.id);
                    resolved.rule_version = Some(rule.version);
                    resolved.rule_name = Some(rule.name);
                    Some(rule.config)
                }
            };
            if let Some(config) = config {
                self.apply_plan_options(&mut job, step, resolved.mode, config)
                    .await?;
            }
            job.origin = Some(resolved);
            steps.push(WorkflowStep {
                key: step.id.clone(),
                job,
                files: None,
            });
        }
        let run = match steps.as_slice() {
            [] => return Err(SourceChanged.into()),
            [step] => step.job.clone(),
            _ => {
                let mut run = queued(JobKind::Workflow, directory.clone())?;
                run.trigger = reason;
                run.origin = Some(origin);
                run
            }
        };
        ensure!(
            self.store.enqueue_plan(source, &run, &steps, tick).await?,
            SourceChanged
        );
        self.wake.notify_one();
        Ok(run)
    }

    async fn apply_plan_options(
        &self,
        job: &mut Job,
        step: &PlanStep,
        mode: StepMode,
        config: RuleConfig,
    ) -> Result<()> {
        match config {
            RuleConfig::Tag { tagging } => job.tagging = tagging,
            RuleConfig::CleanupScan { cleanup_scan } => job.cleanup_scan = Some(cleanup_scan),
            RuleConfig::ArchiveMusic { archive_music } => {
                let mut options = MusicArchiveOptions::from(*archive_music);
                self.normalize_archive_paths(None, Some(&mut options))
                    .await?;
                options.mode = match mode {
                    StepMode::Full => ArchiveMode::Full,
                    StepMode::Database => ArchiveMode::Database,
                    StepMode::Scan => ArchiveMode::Scan,
                    _ => return Err(SourceChanged.into()),
                };
                options.include_target_extras =
                    mode == StepMode::Scan && step.include_target_extras;
                options.normalize_scope(&job.directory, false);
                ensure!(
                    valid_music_archive_options(&options)
                        && options.keeps_disposition_outside(&job.directory),
                    crate::infrastructure::storage::RuleDirectoryConflict
                );
                job.archive_music = Some(options);
            }
        }
        Ok(())
    }
}
