use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::super::{Application, now_millis};
use crate::domain::sources::{Source, Trigger};

struct ActiveSource {
    source: Source,
    next: Option<i64>,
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

fn next_run(source: &Source, now: i64) -> Result<Option<i64>> {
    source
        .config
        .schedule
        .as_ref()
        .filter(|schedule| schedule.enabled)
        .map(|schedule| schedule.next_after(now))
        .transpose()
}

impl Application {
    async fn submit_due_schedule(&self, entry: &mut ActiveSource, now: i64) -> Result<()> {
        if entry.next.is_some_and(|due| due <= now) {
            let next = next_run(&entry.source, now)?;
            self.start_source_sweep(&entry.source, Trigger::Schedule)
                .await?;
            entry.next = next;
        }
        Ok(())
    }

    pub(in crate::application) async fn monitor_sources(
        self,
        mut reload: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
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
                if entry.source.config.watch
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
                    tracing::warn!(source=%entry.source.id,%error,"could not submit scheduled scan");
                }
            }
            if let Some(ack) = ack.take() {
                let _ = ack.send(());
            }
            let next = active.values().filter_map(|source| source.next).min();
            let delay = next
                .map(|due| Duration::from_millis(due.saturating_sub(now).max(1000) as u64))
                .unwrap_or(Duration::from_secs(60));
            let maintenance =
                if needs_refresh || active.values().any(|entry| entry.source.config.watch) {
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
        let sources = self.store.sources().await?;
        let now = now_millis()?;
        let mut previous = std::mem::take(active);
        for source in sources {
            if let Some(mut entry) = previous.remove(&source.id) {
                if entry.source.config.schedule != source.config.schedule {
                    entry.next = next_run(&source, now)?;
                }
                if entry.source.config.watch && !source.config.watch {
                    if let Some(watcher) = entry.watcher.take() {
                        watcher.abort();
                    }
                    entry.watch_attempted = false;
                }
                // Source directories are immutable. Keep the native registration
                // and its pending imports through schedule and action edits.
                entry.source = source;
                active.insert(entry.source.id.clone(), entry);
                continue;
            }
            let next = next_run(&source, now)?;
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::root_key,
        domain::{
            jobs::{JobKind, RenameOptions},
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
                directory: String::new(),
                watch: false,
                schedule: Some(DailySchedule {
                    time,
                    timezone: "UTC".into(),
                    enabled: true,
                }),
                action: SourceAction::Rename {
                    options: options.clone(),
                },
            },
        };
        store.create_source(&source).await?;
        let due = next_run(&source, now.as_millisecond())?.unwrap();
        let mut entry = ActiveSource {
            source,
            next: Some(due),
            watcher: None,
            watch_attempted: false,
        };
        app.submit_due_schedule(&mut entry, due - 1).await?;
        assert!(store.list().await?.is_empty());
        app.submit_due_schedule(&mut entry, due).await?;
        app.submit_due_schedule(&mut entry, due + 1).await?;
        let jobs = store.list().await?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, JobKind::Rename);
        assert_eq!(jobs[0].options, options);
        assert_eq!(
            jobs[0].origin,
            Some(JobOrigin {
                source_id: entry.source.id.clone(),
                trigger: Trigger::Schedule
            })
        );
        assert_eq!(entry.next, Some(due + 86_400_000));
        Ok(())
    }
}
