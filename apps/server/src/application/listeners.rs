use anyhow::{Result, ensure};
use serde::Serialize;
use tokio::task::spawn_blocking;
use utoipa::ToSchema;

use super::{Application, diagnostics::error_message, root_key};
use crate::{
    domain::jobs::JobStatus,
    infrastructure::{
        filesystem,
        storage::listeners::{
            ListenerBatch, ListenerIncident, ListenerSummary, listener_configured, listener_enabled,
        },
    },
};

const RETAIN_FOR_MS: i64 = 300_000;

#[derive(Serialize, ToSchema)]
pub(crate) struct ListenerView {
    pub(crate) source_id: String,
    pub(crate) directory: String,
    pub(crate) enabled: bool,
    pub(crate) scan_enabled: bool,
    pub(crate) files_enabled: bool,
    #[schema(required = true)]
    pub(crate) incident: Option<ListenerIncident>,
    #[schema(required = true)]
    pub(crate) current: Option<ListenerBatch>,
    pub(crate) backlog: i64,
    #[schema(required = true)]
    pub(crate) latest: Option<ListenerBatch>,
    #[schema(required = true)]
    pub(crate) visible_until: Option<i64>,
}

impl ListenerView {
    fn from_summary(summary: ListenerSummary) -> Option<Self> {
        let has_listener = summary.config.as_ref().is_some_and(listener_configured);
        if !has_listener && summary.latest.is_none() {
            return None;
        }
        let directory = match summary.config.as_ref() {
            Some(config) => config.directory.clone(),
            None => summary.latest.as_ref()?.job.directory.clone(),
        };
        let enabled = summary.config.as_ref().is_some_and(listener_enabled);
        let scan_enabled = summary.config.as_ref().is_some_and(|config| {
            config.enabled
                && config
                    .plans
                    .iter()
                    .any(|plan| plan.scan_trigger().is_some())
        });
        let files_enabled = summary
            .config
            .as_ref()
            .is_some_and(|config| config.files_enabled());
        let visible_until = summary
            .latest
            .as_ref()
            .and_then(|batch| match batch.job.status {
                JobStatus::Completed | JobStatus::PartiallyCompleted | JobStatus::Cancelled => {
                    batch
                        .ended_at
                        .map(|time| time.saturating_add(RETAIN_FOR_MS))
                }
                _ => None,
            });
        Some(Self {
            source_id: summary.source_id,
            directory,
            enabled,
            scan_enabled,
            files_enabled,
            incident: summary.incident.filter(|_| enabled),
            current: summary.current,
            backlog: summary.backlog,
            latest: summary.latest,
            visible_until,
        })
    }
}

impl Application {
    pub(crate) async fn listeners(&self) -> Result<Vec<ListenerView>> {
        let root = self.inventory_root_key()?;
        let mut views: Vec<_> = self
            .store
            .listener_summaries(root)
            .await?
            .into_iter()
            .filter_map(ListenerView::from_summary)
            .collect();
        for view in &mut views {
            if let Some(batch) = &mut view.current {
                self.decorate_listener_batch(batch).await?;
            }
            if let Some(batch) = &mut view.latest {
                if let Some(current) = &view.current
                    && current.job.id == batch.job.id
                {
                    batch.job.clone_from(&current.job);
                    batch.ended_at = current.ended_at;
                } else {
                    self.decorate_listener_batch(batch).await?;
                }
            }
        }
        Ok(views)
    }

    pub(crate) async fn listener_batches(
        &self,
        source: &str,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ListenerBatch>> {
        let root = self.inventory_root_key()?;
        let mut batches = self
            .store
            .listener_batches(root, source, offset, limit)
            .await?;
        for batch in &mut batches {
            self.decorate_listener_batch(batch).await?;
        }
        Ok(batches)
    }

    async fn decorate_listener_batch(&self, batch: &mut ListenerBatch) -> Result<()> {
        if let Some((job, ended_at)) = self.public_job_and_end(&batch.job.id).await? {
            batch.job = job;
            batch.ended_at = ended_at;
        }
        Ok(())
    }

    #[cfg(test)]
    async fn refresh_listener_health(&self) -> Result<()> {
        self.check_listener_health(|_| None).await
    }

    pub(super) async fn check_listener_health(
        &self,
        native_error: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        // Use the configured root's startup identity so an unavailable root
        // can still be reported for its existing subscriptions.
        let inventory_root = self.inventory_root_key()?;
        let inspect = async {
            let mut sources = self.store.listener_health_sources(inventory_root).await?;
            sources.retain(|(source, incident)| {
                listener_enabled(&source.config) || incident.is_some()
            });
            if sources.is_empty() {
                return Ok(Vec::new());
            }
            let root = self.root.clone();
            let outcomes = spawn_blocking(move || {
                let current_root = root_key(&root).ok();
                sources
                    .into_iter()
                    .map(|(source, previous)| {
                        let failure = if listener_enabled(&source.config) {
                            filesystem::open_directory(&root, &source.config.directory)
                                .and_then(|_| {
                                    ensure!(
                                        current_root.as_deref() == Some(source.root_key.as_str()),
                                        "the configured music root points to a different directory"
                                    );
                                    Ok(())
                                })
                                .err()
                                .map(|error| error_message(&error))
                        } else {
                            None
                        };
                        (source, previous, failure)
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
            anyhow::Ok(outcomes)
        };
        let Some(outcomes) = self.while_automation_running(inspect).await else {
            return Ok(());
        };
        for (source, previous, failure) in outcomes? {
            let failure = failure.or_else(|| {
                source
                    .config
                    .files_enabled()
                    .then(|| native_error(&source.id))
                    .flatten()
            });
            if self.shutdown.requested() {
                return Ok(());
            }
            self.store
                .sync_listener_incident(&source, previous.as_ref(), failure.as_deref())
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;
    use crate::{
        application::queued,
        domain::{
            jobs::JobKind,
            sources::{Source, SourceConfig},
        },
        infrastructure::{providers::Providers, storage::Store},
    };

    #[test]
    fn listener_retention_uses_latest_trigger_and_persisted_completion_time() -> Result<()> {
        for (status, ended_at, visible_until) in [
            (JobStatus::Completed, Some(900), Some(300_900)),
            (JobStatus::PartiallyCompleted, Some(900), Some(300_900)),
            (JobStatus::Cancelled, Some(900), Some(300_900)),
            (JobStatus::PartiallyFailed, Some(900), None),
            (JobStatus::Failed, Some(900), None),
            (JobStatus::Interrupted, Some(900), None),
            (JobStatus::Queued, None, None),
            (JobStatus::Running, None, None),
        ] {
            let mut job = queued(JobKind::Workflow, "deleted-folder".into())?;
            job.status = status;
            let latest = ListenerBatch {
                job,
                scan_id: Some("latest-scan".into()),
                input_count: 15,
                ended_at,
            };
            let view = ListenerView::from_summary(ListenerSummary {
                source_id: "deleted-source".into(),
                config: None,
                incident: None,
                current: None,
                backlog: 0,
                latest: Some(latest),
            })
            .expect("the deleted source has a retained batch");
            assert!(!view.enabled);
            assert_eq!(view.directory, "deleted-folder");
            assert_eq!(view.visible_until, visible_until, "{status:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn listener_health_reuses_incident_until_recovery_or_pause() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let work = temp.path().canonicalize()?;
        let root = work.join("music");
        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox)?;
        let database = format!("sqlite://{}", work.join("listeners.db").display());
        let store = Store::connect(&database).await?;
        let app = Application::start(root.clone(), store.clone(), Providers::new()?);
        app.queue.wait_ready().await;
        let mut source = Source {
            id: "inbox".into(),
            config: serde_json::from_value(serde_json::json!({
                "directory": "inbox",
                "plans": [{
                    "id": "plan",
                    "name": "Plan",
                    "steps": [{"id": "scan", "mode": "whole_directory", "task": {"kind": "scan"}}],
                    "triggers": [{"id": "scan-added", "event": "scan_added"}]
                }]
            }))?,
            root_key: root_key(&root)?,
            revision: 1,
        };
        assert!(store.create_folder_automation(&source).await?);
        app.refresh_listener_health().await?;
        assert!(app.listeners().await?.remove(0).incident.is_none());

        let renamed = root.join("renamed");
        fs::rename(&inbox, &renamed)?;
        app.refresh_listener_health().await?;
        let first = app.listeners().await?.remove(0).incident.unwrap();
        assert!(!first.message.is_empty());

        // A symlink is still an unavailable listener directory. A freshly
        // opened store keeps the original incident even with a different error.
        symlink(&renamed, &inbox)?;
        let reopened = Application {
            store: Store::connect(&database).await?,
            ..app
        };
        reopened.refresh_listener_health().await?;
        assert_eq!(
            reopened.listeners().await?.remove(0).incident.unwrap(),
            first
        );

        fs::remove_file(&inbox)?;
        fs::rename(&renamed, &inbox)?;
        reopened.refresh_listener_health().await?;
        assert!(reopened.listeners().await?.remove(0).incident.is_none());
        fs::remove_dir(&inbox)?;
        reopened.refresh_listener_health().await?;
        let mut previous = reopened.listeners().await?.remove(0).incident.unwrap();
        assert_ne!(first.id, previous.id);

        let switches: [fn(&mut SourceConfig, bool); 3] = [
            |config, value| config.enabled = value,
            |config, value| config.plans[0].enabled = value,
            |config, value| config.plans[0].triggers[0].enabled = value,
        ];
        for pause in switches {
            let stale = source.clone();
            pause(&mut source.config, false);
            assert!(store.update_source(&source).await?.is_some());
            source.revision += 1;
            store
                .sync_listener_incident(&stale, None, Some("stale failure"))
                .await?;
            let view = reopened.listeners().await?.remove(0);
            assert!(!view.enabled);
            assert!(view.incident.is_none());
            assert!(
                store
                    .listener_health_sources(&source.root_key)
                    .await?
                    .remove(0)
                    .1
                    .is_none()
            );

            // Re-enable before an explicit health refresh sees the pause.
            pause(&mut source.config, true);
            assert!(store.update_source(&source).await?.is_some());
            source.revision += 1;
            reopened.refresh_listener_health().await?;
            let view = reopened.listeners().await?.remove(0);
            assert!(view.enabled);
            let next = view.incident.unwrap();
            assert_ne!(previous.id, next.id);
            previous = next;
        }
        Ok(())
    }
}
