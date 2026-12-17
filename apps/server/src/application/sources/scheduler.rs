use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use tokio::sync::{mpsc, oneshot};

use crate::{
    application::{Application, SourceChanged, now_millis, queue::Stopping, root_key},
    domain::sources::{Schedule, Source},
};

#[derive(Hash, Eq, PartialEq)]
struct TimerKey {
    source: String,
    plan: String,
    trigger: String,
}

struct Timer {
    schedule: Schedule,
    due: i64,
}

type Timers = HashMap<TimerKey, Timer>;

impl Application {
    async fn dispatch_schedules(&self, timers: &mut Timers) -> Result<Option<i64>> {
        let Some(sources) = self
            .while_automation_running(async {
                let root = root_key(&self.root)?;
                self.store.sources_for_root(&root).await
            })
            .await
        else {
            return Ok(None);
        };
        let sources = sources?;
        let now = now_millis()?;
        let mut active = HashMap::new();
        for source in sources.iter().filter(|source| source.config.enabled) {
            self.dispatch_source(source, now, timers, &mut active)
                .await?;
        }
        *timers = active;
        Ok(timers.values().map(|timer| timer.due).min())
    }

    async fn dispatch_source(
        &self,
        source: &Source,
        now: i64,
        timers: &Timers,
        active: &mut Timers,
    ) -> Result<()> {
        for plan in source.config.plans.iter().filter(|plan| plan.enabled) {
            for trigger in plan.triggers.iter().filter(|trigger| trigger.enabled) {
                if self.shutdown.requested() {
                    return Ok(());
                }
                let Some(schedule) = &trigger.schedule else {
                    continue;
                };
                let key = TimerKey {
                    source: source.id.clone(),
                    plan: plan.id.clone(),
                    trigger: trigger.id.clone(),
                };
                let mut due = match timers.get(&key) {
                    Some(previous) if previous.schedule == *schedule => previous.due,
                    _ => schedule.next_after(now)?,
                };
                if due <= now {
                    match self.submit_plan(source, plan, trigger, Some(due)).await {
                        Err(error) if error.is::<Stopping>() => return Ok(()),
                        Ok(_) => due = schedule.next_after(now)?,
                        Err(error) if error.is::<SourceChanged>() => {
                            due = schedule.next_after(now)?;
                        }
                        Err(error) => {
                            tracing::warn!(source=%source.id, plan=%plan.id, trigger=%trigger.id, %error, "could not submit scheduled plan");
                        }
                    }
                }
                active.insert(
                    key,
                    Timer {
                        schedule: schedule.clone(),
                        due,
                    },
                );
            }
        }
        Ok(())
    }

    pub(in crate::application) async fn monitor_sources(
        self,
        mut reload: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        if self
            .while_automation_running(self.queue.wait_ready())
            .await
            .is_none()
        {
            return;
        }
        let mut timers = Timers::new();
        let mut ack: Option<oneshot::Sender<()>> = None;
        while !self.shutdown.requested() {
            let delay = match self.dispatch_schedules(&mut timers).await {
                Ok(Some(due)) => Duration::from_millis(
                    due.saturating_sub(now_millis().unwrap_or_default())
                        .clamp(250, 60_000) as u64,
                ),
                Ok(None) => Duration::from_secs(60),
                Err(error) => {
                    tracing::warn!(%error, "could not refresh automation plans");
                    Duration::from_secs(5)
                }
            };
            if let Some(sender) = ack.take() {
                let _ = sender.send(());
            }
            tokio::select! {
                biased;
                _ = self.shutdown.wait() => return,
                request = reload.recv() => {
                    let Some(sender) = request else { return };
                    ack = Some(sender);
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::sources::Trigger,
        infrastructure::{providers::Providers, storage::Store},
    };

    #[tokio::test]
    async fn coincident_timers_keep_separate_positions_and_skip_paused_ticks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let store = Store::connect("sqlite::memory:").await?;
        let mut source = Source {
            id: "folder".into(),
            config: serde_json::from_value(serde_json::json!({
                "directory":"",
                "plans":[{
                    "id":"library","name":"Library",
                    "steps":[{"id":"scan","mode":"whole_directory","task":{"kind":"scan"}}],
                    "triggers":[
                        {"id":"daily","schedule":{"kind":"daily","timezone":"UTC","time":"03:00"}},
                        {"id":"hourly","schedule":{"kind":"hourly","timezone":"UTC","minute":0}}
                    ]
                }]
            }))?,
            root_key: root_key(&root)?,
            revision: 1,
        };
        let app = Application::start(root, store.clone(), Providers::new()?);
        app.queue.wait_ready().await;
        assert!(store.create_folder_automation(&source).await?);
        let due = 3 * 3_600_000;
        let mut pending = Timers::new();
        app.dispatch_source(&source, due - 1, &Timers::new(), &mut pending)
            .await?;
        assert_eq!(pending.len(), 2);
        let plan = &source.config.plans[0];
        let manual = app
            .submit_plan(&source, plan, &plan.triggers[0], None)
            .await?;
        assert_eq!(manual.origin.unwrap().trigger, Trigger::Manual);
        let mut after = Timers::new();
        for _ in 0..2 {
            app.dispatch_source(&source, due, &pending, &mut after)
                .await?;
        }
        let jobs = store.list_job_page(0, 10).await?;
        assert_eq!(jobs.len(), 3);
        let mut timers = jobs
            .into_iter()
            .filter_map(|job| job.origin)
            .filter(|origin| origin.tick == Some(due))
            .map(|origin| origin.trigger_id)
            .collect::<Vec<_>>();
        timers.sort();
        assert_eq!(timers, ["daily", "hourly"]);
        source.config.plans[0].enabled = false;
        store.update_source(&source).await?.unwrap();
        source.revision += 1;
        let mut paused = Timers::new();
        app.dispatch_source(&source, due + 1, &after, &mut paused)
            .await?;
        assert!(paused.is_empty());
        source.config.plans[0].enabled = true;
        store.update_source(&source).await?.unwrap();
        source.revision += 1;
        let resumed = due + 3_600_000;
        let mut next = Timers::new();
        app.dispatch_source(&source, resumed, &paused, &mut next)
            .await?;
        assert!(next.values().all(|timer| timer.due > resumed));
        assert_eq!(store.list_job_page(0, 10).await?.len(), 3);

        app.shutdown().await;
        let next_due = next.values().map(|timer| timer.due).max().unwrap();
        let mut stopped = Timers::new();
        app.dispatch_source(&source, next_due, &next, &mut stopped)
            .await?;
        assert!(stopped.is_empty());
        assert_eq!(store.list_job_page(0, 10).await?.len(), 3);
        Ok(())
    }
}
