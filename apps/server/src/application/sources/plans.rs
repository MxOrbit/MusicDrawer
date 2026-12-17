use anyhow::{Result, ensure};

use super::{Application, root_key};
use crate::{
    application::{
        SourceChanged,
        queue::{Stopping, check_cancelled},
        queued,
    },
    domain::{
        jobs::{Job, JobKind, JobTrigger, WorkflowStep},
        organization::{ArchiveMode, MusicArchiveOptions, valid_music_archive_options},
        rules::RuleConfig,
        sources::{
            AutomationPlan, JobOrigin, PlanStep, PlanTrigger, ScanPublication, Source, StepMode,
            StepTask, Trigger, contains_path,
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
            trigger.schedule.is_some() && !trigger.is_listener(),
            SourceChanged
        );
        let prepare = async {
            let sources = self.store.sources_for_root(&source.root_key).await?;
            self.resolve_plan(&sources, source, plan, trigger, tick)
                .await
        };
        let (run, steps) = if tick.is_some() {
            let prepared = self
                .while_automation_running(prepare)
                .await
                .ok_or(Stopping)??;
            ensure!(!self.shutdown.requested(), Stopping);
            prepared
        } else {
            prepare.await?
        };
        // Keep polling the submission once admitted. Its tick and queue rows
        // are written in the same transaction.
        ensure!(
            self.store.enqueue_plan(source, &run, &steps, tick).await?,
            SourceChanged
        );
        self.wake.notify_one();
        Ok(run)
    }

    pub(in crate::application) async fn publish_scan(&self, job: &Job) -> Result<()> {
        let internal = job
            .origin
            .as_ref()
            .is_some_and(|origin| origin.trigger.is_listener());
        check_cancelled()?;
        let publication = if internal {
            ScanPublication::default()
        } else {
            self.while_automation_running(self.prepare_scan_publication())
                .await
                .ok_or(Stopping)??
        };
        // Completing a scan also publishes its first imports and listener
        // work. Stop before the transaction or let it settle as a unit.
        check_cancelled()?;
        ensure!(!self.shutdown.requested(), Stopping);
        ensure!(
            self.store.finish_scan(job, &publication).await?,
            SourceChanged
        );
        self.wake.notify_one();
        Ok(())
    }

    async fn prepare_scan_publication(&self) -> Result<ScanPublication> {
        let mut sources = self
            .store
            .sources_for_root(self.inventory_root_key()?)
            .await?;
        // Resolve actual spellings before matching nested owners. A folder
        // can be renamed by case alone on a case-insensitive volume.
        self.normalize_directory_paths(
            sources
                .iter_mut()
                .map(|source| &mut source.config.directory),
        )
        .await?;
        let mut batches = Vec::new();
        for source in sources.iter().filter(|source| source.config.enabled) {
            for plan in &source.config.plans {
                if let Some(trigger) = plan.scan_trigger() {
                    batches.push(
                        self.resolve_plan(&sources, source, plan, trigger, None)
                            .await?,
                    );
                }
            }
        }
        Ok(ScanPublication { sources, batches })
    }

    pub(super) async fn resolve_plan(
        &self,
        sources: &[Source],
        source: &Source,
        plan: &AutomationPlan,
        trigger: &PlanTrigger,
        tick: Option<i64>,
    ) -> Result<(Job, Vec<WorkflowStep>)> {
        ensure!(
            source.config.enabled && plan.enabled && trigger.enabled,
            SourceChanged
        );
        ensure!(
            root_key(&self.root)? == source.root_key,
            "music root changed during submission"
        );
        let directory = &source.config.directory;
        let mut excluded_directories: Vec<_> = sources
            .iter()
            .filter(|other| {
                other.id != source.id && !contains_path(&other.config.directory, directory)
            })
            .map(|other| other.config.directory.clone())
            .collect();
        self.normalize_directory_paths(&mut excluded_directories)
            .await?;
        let origin = JobOrigin {
            source_id: source.id.clone(),
            plan_id: plan.id.clone(),
            plan_name: plan.name.clone(),
            trigger_id: trigger.id.clone(),
            trigger: if trigger.files.is_some() {
                Trigger::Filesystem
            } else if trigger.is_scan_event() {
                Trigger::ScanAdded
            } else if tick.is_some() {
                Trigger::Schedule
            } else {
                Trigger::Manual
            },
            schedule: trigger.schedule.clone(),
            tick,
            ignore: source.config.ignore.clone(),
            excluded_directories,
            grace_seconds: source.config.grace_seconds,
            ..Default::default()
        };
        let reason = if tick.is_some() || trigger.is_listener() {
            JobTrigger::Automatic
        } else {
            JobTrigger::Manual
        };
        let mut steps = Vec::with_capacity(plan.steps.len());
        let configured: Vec<_> = if trigger.is_listener() {
            plan.listener_steps().collect()
        } else {
            plan.steps.iter().collect()
        };
        for step in configured {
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
        Ok((run, steps))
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
