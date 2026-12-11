use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::super::{Application, now_millis, root_key};
use super::{rule_mode, source_job};
use crate::domain::{
    jobs::JobKind,
    sources::{Source, SourceRule, Trigger},
};

struct ActiveSource {
    source: Source,
    next: Vec<(JobKind, i64)>,
    watcher: Option<JoinHandle<()>>,
    watch_attempted: bool,
}

impl Drop for ActiveSource {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
    }
}

fn next_run(rule: &SourceRule, now: i64) -> Result<Option<i64>> {
    if !rule.enabled {
        return Ok(None);
    }
    rule.schedules
        .iter()
        .map(|schedule| schedule.next_after(now))
        .try_fold(None, |earliest: Option<i64>, due| {
            let due = due?;
            Ok(Some(earliest.map_or(due, |early| early.min(due))))
        })
}

fn next_runs(
    source: &Source,
    now: i64,
    previous: Option<&ActiveSource>,
) -> Result<Vec<(JobKind, i64)>> {
    let mut runs = Vec::new();
    for rule in &source.config.actions {
        let kind = rule.action.kind();
        let preserved = previous.and_then(|previous| {
            let old_rule = previous.source.config.rule(kind)?;
            if old_rule.enabled != rule.enabled || old_rule.schedules != rule.schedules {
                return None;
            }
            previous
                .next
                .iter()
                .find(|(existing, _)| *existing == kind)
                .map(|(_, due)| *due)
        });
        let due = match preserved {
            Some(due) => Some(due),
            None => next_run(rule, now)?,
        };
        if let Some(due) = due {
            runs.push((kind, due));
        }
    }
    Ok(runs)
}

impl Application {
    async fn submit_due_schedule(&self, entry: &mut ActiveSource, now: i64) -> Result<()> {
        for (kind, due) in &mut entry.next {
            if *due > now {
                continue;
            }
            let Some(rule) = entry.source.config.rule(*kind) else {
                continue;
            };
            let job = source_job(&entry.source, &rule.action, Trigger::Schedule)?;
            let settings = serde_json::to_string(&(&rule.action, rule.scope))?;
            if self
                .store
                .schedule_automation(&entry.source, &job, rule_mode(rule), &settings, *due)
                .await?
            {
                self.wake.notify_one();
            }
            *due = next_run(rule, now)?.unwrap_or(i64::MAX);
        }
        Ok(())
    }

    pub(in crate::application) async fn monitor_sources(
        self,
        mut reload: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        self.queue.wait_ready().await;
        let mut active = HashMap::new();
        let mut needs_refresh = true;
        let mut ack: Option<oneshot::Sender<()>> = None;
        loop {
            if needs_refresh {
                match self.refresh_sources(&mut active).await {
                    Ok(()) => needs_refresh = false,
                    Err(error) => tracing::warn!(%error, "could not refresh source folders"),
                }
            }
            let now = now_millis().unwrap_or_default();
            for entry in active.values_mut() {
                if entry.source.config.watch_enabled()
                    && entry.watcher.as_ref().is_none_or(|task| task.is_finished())
                {
                    // On reattachment verify what was missed while the old
                    // directory was unavailable. First activation is event-only.
                    let retry = entry.watch_attempted;
                    entry.watch_attempted = true;
                    match self.start_watching(entry.source.clone(), retry).await {
                        Ok(task) => entry.watcher = Some(task),
                        Err(error) => {
                            tracing::warn!(source=%entry.source.id,%error,"source watch unavailable; will retry")
                        }
                    }
                }
                if let Err(error) = self.submit_due_schedule(entry, now).await {
                    tracing::warn!(source=%entry.source.id,%error,"could not submit scheduled action");
                }
            }
            if let Some(ack) = ack.take() {
                let _ = ack.send(());
            }
            let next = active
                .values()
                .flat_map(|source| source.next.iter().map(|(_, due)| *due))
                .min();
            let delay = next
                .map(|due| Duration::from_millis(due.saturating_sub(now).max(1000) as u64))
                .unwrap_or(Duration::from_secs(60));
            let maintenance = if needs_refresh
                || active
                    .values()
                    .any(|entry| entry.source.config.watch_enabled())
            {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(60)
            };
            tokio::select! {
                requested = reload.recv() => {
                    let Some(requested) = requested else { return; };
                    needs_refresh = true;
                    ack = Some(requested);
                },
                _ = tokio::time::sleep(delay.min(maintenance)) => {}
            }
        }
    }

    async fn refresh_sources(&self, active: &mut HashMap<String, ActiveSource>) -> Result<()> {
        let sources = self.store.sources_for_root(&root_key(&self.root)?).await?;
        let now = now_millis()?;
        let mut previous = std::mem::take(active);
        for source in sources {
            if let Some(mut entry) = previous.remove(&source.id) {
                entry.next = next_runs(&source, now, Some(&entry))?;
                if entry.source.config.watch_enabled() && !source.config.watch_enabled() {
                    if let Some(watcher) = entry.watcher.take() {
                        watcher.abort();
                        let _ = watcher.await;
                    }
                    self.store.interrupt_watch_batch(&entry.source.id).await?;
                    entry.watch_attempted = false;
                }
                // Source directories are immutable. Keep the native registration
                // and its pending imports through schedule and action edits.
                entry.source = source;
                active.insert(entry.source.id.clone(), entry);
                continue;
            }
            let next = next_runs(&source, now, None)?;
            active.insert(
                source.id.clone(),
                ActiveSource {
                    source,
                    next,
                    watcher: None,
                    watch_attempted: false,
                },
            );
        }
        for mut removed in previous.into_values() {
            if let Some(watcher) = removed.watcher.take() {
                watcher.abort();
                let _ = watcher.await;
            }
            self.store.interrupt_watch_batch(&removed.source.id).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            jobs::RenameOptions,
            sources::{DailySchedule, JobOrigin, SourceAction, SourceConfig},
        },
        infrastructure::{providers::Providers, storage::Store},
    };

    #[tokio::test]
    async fn daily_trigger_submits_the_saved_action_once_when_due() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let store = Store::connect("sqlite::memory:").await?;
        let app = Application::start(root.clone(), store.clone(), Providers::new()?);
        let now = jiff::Timestamp::now();
        let time = now
            .checked_add(std::time::Duration::from_secs(12 * 3600))?
            .strftime("%H:%M")
            .to_string();
        let options = RenameOptions {
            loose_template: "{title}".into(),
            ..Default::default()
        };
        let source = Source {
            id: "daily".into(),
            root_key: root_key(&root)?,
            revision: 1,
            config: SourceConfig {
                disabled_unconfigured_actions: vec![JobKind::Scan],
                actions: vec![
                    SourceRule {
                        schedules: vec![DailySchedule {
                            time: time.clone(),
                            timezone: "UTC".into(),
                        }],
                        action: SourceAction::Rename {
                            options: options.clone(),
                        },
                        ..Default::default()
                    },
                    SourceRule {
                        enabled: false,
                        schedules: vec![DailySchedule {
                            time,
                            timezone: "UTC".into(),
                        }],
                        action: SourceAction::Tag {
                            tagging: Default::default(),
                        },
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        };
        assert!(store.create_folder_automation(&source).await?);
        let next = next_runs(&source, now.as_millisecond(), None)?;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].0, JobKind::Rename);
        let due = next[0].1;
        let mut entry = ActiveSource {
            source,
            next,
            watcher: None,
            watch_attempted: false,
        };
        app.submit_due_schedule(&mut entry, due - 1).await?;
        assert!(store.list_job_page(0, 2).await?.is_empty());
        app.submit_due_schedule(&mut entry, due).await?;
        app.submit_due_schedule(&mut entry, due + 1).await?;
        let jobs = store.list_job_page(0, 2).await?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, JobKind::Rename);
        assert_eq!(jobs[0].options, options);
        assert_eq!(
            jobs[0].origin,
            Some(JobOrigin {
                source_id: entry.source.id.clone(),
                trigger: Trigger::Schedule,
                batch_id: None,
            })
        );
        assert_eq!(entry.next, vec![(JobKind::Rename, due + 86_400_000)]);
        Ok(())
    }
    #[tokio::test]
    async fn overlapping_tag_ticks_coalesce_and_use_a_durable_incremental_baseline() -> Result<()> {
        use super::super::SourceRunMode;
        use crate::domain::jobs::{JobItem, JobStatus};

        let store = Store::connect("sqlite::memory:").await?;
        let action = SourceAction::Tag {
            tagging: Default::default(),
        };
        let source = Source {
            id: "incoming".into(),
            root_key: "library".into(),
            revision: 1,
            config: SourceConfig {
                actions: vec![SourceRule {
                    enabled: true,
                    action: action.clone(),
                    scope: crate::domain::sources::SourceScope::WholeDirectory,
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        assert!(store.create_folder_automation(&source).await?);
        let first = source_job(&source, &action, Trigger::Schedule)?;
        let followup = source_job(&source, &action, Trigger::Schedule)?;
        let suppressed = source_job(&source, &action, Trigger::Schedule)?;
        assert!(
            store
                .schedule_automation(&source, &first, SourceRunMode::WholeDirectory, "same", 1)
                .await?
        );
        assert!(
            store
                .schedule_automation(&source, &followup, SourceRunMode::WholeDirectory, "same", 2)
                .await?
        );
        assert!(
            !store
                .schedule_automation(
                    &source,
                    &suppressed,
                    SourceRunMode::WholeDirectory,
                    "same",
                    3
                )
                .await?
        );
        assert!(!store.automation_ready(&followup.id).await?);

        let original = vec![("a.wav".into(), "A".into()), ("b.wav".into(), "B".into())];
        assert_eq!(
            store
                .claim_source_page(&first, "library", &original)
                .await?,
            ["a.wav", "b.wav"]
        );
        store.seal_automation(&first.id).await?;
        assert!(
            store
                .source_tag_pending("library", &source.id, "a.wav", "A")
                .await?
        );
        let item = JobItem::failed("a.wav".into(), "fixture_terminal");
        store
            .complete_intent_observed(&first.id, &item, Some("AppWrite"))
            .await?;
        assert!(
            store
                .source_transition_matches("library", "a.wav", "A", "AppWrite")
                .await?
        );
        assert!(
            !store
                .source_transition_matches("library", "a.wav", "A", "ForeignWrite")
                .await?
        );
        store
            .set_status(&first.id, JobStatus::Completed, None)
            .await?;
        assert!(store.automation_ready(&followup.id).await?);
        let changed = vec![
            ("a.wav".into(), "AppWrite".into()),
            ("b.wav".into(), "B2".into()),
            ("c.wav".into(), "C".into()),
        ];
        assert_eq!(
            store
                .claim_source_page(&followup, "library", &changed)
                .await?,
            ["b.wav", "c.wav"]
        );
        store
            .set_status(&followup.id, JobStatus::Completed, None)
            .await?;
        assert!(
            !store
                .schedule_automation(
                    &source,
                    &suppressed,
                    SourceRunMode::WholeDirectory,
                    "same",
                    3
                )
                .await?
        );

        // The next regular tick returns to whole-folder mode. Using a changed
        // action configuration does not reset the incremental baseline.
        assert!(
            store
                .schedule_automation(
                    &source,
                    &suppressed,
                    SourceRunMode::WholeDirectory,
                    "same",
                    4
                )
                .await?
        );
        assert_eq!(
            store
                .claim_source_page(&suppressed, "library", &changed)
                .await?,
            ["a.wav", "b.wav", "c.wav"]
        );
        let edited = source_job(&source, &action, Trigger::Schedule)?;
        assert!(
            store
                .schedule_automation(&source, &edited, SourceRunMode::Incremental, "edited", 5)
                .await?
        );
        assert!(
            store
                .claim_source_page(&edited, "library", &changed)
                .await?
                .is_empty()
        );
        Ok(())
    }
}
