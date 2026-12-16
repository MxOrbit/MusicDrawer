use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
    time::{Instant, MissedTickBehavior, interval},
};

use super::discovery::{ScanPath, ScanRoot};
use super::{
    Application,
    windows::{ReadyBatch, Windows},
};
use crate::domain::sources::EventIdentity;
use crate::{
    application::{SourceChanged, diagnostics::error_message},
    domain::{
        jobs::{Job, JobKind, TagSelection},
        sources::{FileScope, Source, StepMode},
    },
    infrastructure::monitor::{self, Monitor, MonitorEvents},
};

#[derive(Default)]
struct FileListeners {
    sources: Vec<Source>,
    configured_directories: HashMap<String, String>,
    native: Option<(Monitor, MonitorEvents)>,
    windows: Windows,
    errors: HashMap<String, String>,
}

impl FileListeners {
    async fn refresh(&mut self, app: &Application) -> Result<()> {
        let mut sources = app
            .store
            .sources_for_root(app.inventory_root_key()?)
            .await?;
        let configured_directories = sources
            .iter()
            .map(|source| (source.id.clone(), source.config.directory.clone()))
            .collect();
        app.normalize_directory_paths(
            sources
                .iter_mut()
                .map(|source| &mut source.config.directory),
        )
        .await?;
        self.windows.reconcile(&self.sources, &sources);
        self.errors.retain(|id, _| {
            sources
                .iter()
                .any(|source| source.id == *id && source.config.files_enabled())
        });
        if sources.iter().any(|source| source.config.files_enabled()) {
            if self.native.is_none() {
                self.native = Some(Monitor::new()?);
            }
            let (monitor, _) = self.native.as_mut().unwrap();
            for old in &self.sources {
                if !sources
                    .iter()
                    .any(|source| source.id == old.id && source.config.files_enabled())
                {
                    monitor.unregister(&old.id);
                }
            }
            for source in sources
                .iter()
                .filter(|source| source.config.files_enabled())
            {
                monitor.register(&source.id, &app.root, &source.config.directory)?;
            }
        } else {
            self.native = None;
        }
        self.sources = sources;
        self.configured_directories = configured_directories;
        app.check_listener_health(|id| {
            self.native
                .as_ref()
                .and_then(|(monitor, _)| monitor.failure(id))
                .or_else(|| self.errors.get(id).cloned())
        })
        .await
    }

    fn failure(&mut self, source: String, error: anyhow::Error) {
        tracing::warn!(%source, %error, "could not process file notification");
        self.errors.insert(source, error_message(&error));
    }
}

impl Application {
    pub(in crate::application) async fn monitor_file_events(
        self,
        mut reload: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        self.queue.wait_ready().await;
        let mut state = FileListeners::default();
        let mut health = interval(Duration::from_secs(5));
        let mut deadlines = interval(Duration::from_millis(100));
        health.set_missed_tick_behavior(MissedTickBehavior::Skip);
        deadlines.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let ack = tokio::select! {
                request = reload.recv() => {
                    let Some(sender) = request else { return };
                    Some(sender)
                }
                _ = health.tick() => None,
                Some(events) = async { state.native.as_mut().unwrap().1.recv().await }, if state.native.is_some() => {
                    for event in events {
                        match self.own_event(&event).await {
                            Ok(false) => state.windows.observe(&state.sources, event),
                            Ok(true) => (),
                            Err(error) => state.failure(event.source_id, error),
                        }
                    }
                    continue;
                }
                _ = deadlines.tick(), if !state.windows.is_empty() => {
                    // Native events carry the original notification time. Allow the
                    // coalescer to deliver a last write just before the deadline.
                    let now = Instant::now() - monitor::COALESCE;
                    for batch in state.windows.ready(&state.sources, now) {
                        match self.enqueue_file_batch(&state, &batch).await {
                            Ok(()) => { state.errors.remove(&batch.source_id); }
                            Err(error) if error.is::<SourceChanged>() => (),
                            Err(error) => state.failure(batch.source_id, error),
                        }
                    }
                    continue;
                }
            };
            if let Err(error) = state.refresh(&self).await {
                tracing::warn!(%error, "could not refresh directory listeners");
            }
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
    }

    async fn enqueue_file_batch(&self, state: &FileListeners, batch: &ReadyBatch) -> Result<()> {
        let source = state
            .sources
            .iter()
            .find(|source| source.id == batch.source_id)
            .ok_or(SourceChanged)?;
        let configured = state
            .configured_directories
            .get(&source.id)
            .ok_or(SourceChanged)?;
        let plan = source
            .config
            .plans
            .iter()
            .find(|plan| plan.id == batch.plan_id)
            .ok_or(SourceChanged)?;
        let trigger = plan
            .triggers
            .iter()
            .find(|trigger| trigger.id == batch.trigger_id)
            .ok_or(SourceChanged)?;
        ensure!(
            trigger.files.as_ref() == Some(&batch.event.filter),
            SourceChanged
        );
        let (mut run, mut steps) = self
            .resolve_plan(&state.sources, source, plan, trigger, None)
            .await?;
        let versions = if batch.event.scope == FileScope::Unit {
            self.event_versions(batch.paths.clone()).await?
        } else {
            Vec::new()
        };
        let freeze = |job: &mut Job| {
            let origin = job.origin.as_mut().expect("resolved plan origin");
            origin.file_event = Some(batch.event.clone());
            origin.event_paths.clone_from(&batch.paths);
            origin.event_identities.clone_from(&versions);
        };
        freeze(&mut run);
        let mut scanned = false;
        for step in &mut steps {
            freeze(&mut step.job);
            if scanned
                && step.job.kind == JobKind::Tag
                && step
                    .job
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.mode == StepMode::Imported)
            {
                // The preceding scan appends its first imports transactionally.
                step.job.selection = Some(TagSelection::Paths { paths: Vec::new() });
                step.job.selected_count = Some(0);
            }
            scanned |= step.job.kind == JobKind::Scan;
        }
        ensure!(
            self.store
                .enqueue_plan_at(source, configured, &run, &steps, None)
                .await?,
            SourceChanged
        );
        self.wake.notify_one();
        Ok(())
    }

    async fn event_versions(&self, paths: Vec<String>) -> Result<Vec<EventIdentity>> {
        let root = self.root.clone();
        spawn_blocking(move || {
            let scan = ScanRoot::open(&root)?;
            paths
                .iter()
                .map(|path| {
                    let stamp = match scan.probe(path) {
                        Ok(ScanPath::Audio(stamp)) => stamp,
                        Ok(ScanPath::Missing(_)) => return Ok(EventIdentity::Missing),
                        Ok(_) => return Ok(EventIdentity::Unverified),
                        Err(error) => {
                            tracing::warn!(%path, %error, "could not verify file event input");
                            return Ok(EventIdentity::Unverified);
                        }
                    };
                    let mut physical = stamp.physical_identity();
                    if physical.ends_with(":-") {
                        physical.push_str(&serde_json::to_string(stamp.file_identity())?);
                    }
                    // A locked lyric must wait in the executor. Its version is only
                    // needed to follow a verified replacement by another step.
                    let version = monitor::fingerprint(&root, path)
                        .ok()
                        .filter(|(_, identity)| identity == stamp.file_identity())
                        .map(|(version, _)| version);
                    Ok(EventIdentity::Audio { physical, version })
                })
                .collect()
        })
        .await
        .context("observing file event inputs")?
    }

    /// An exact event may wait behind an earlier move. A replacement at its
    /// old name has no authority from the original event, even after restart.
    pub(in crate::application) async fn verify_event_inputs(&self, job: &mut Job) -> Result<()> {
        if job.event_scope() != Some(FileScope::Unit) {
            return Ok(());
        }
        let origin = job.origin.as_mut().context("missing file event origin")?;
        let current = self.event_versions(origin.event_paths.clone()).await?;
        ensure!(
            current.len() == origin.event_identities.len(),
            "incomplete file event evidence"
        );
        let mut paths = Vec::new();
        for ((path, before), after) in origin
            .event_paths
            .iter()
            .zip(&origin.event_identities)
            .zip(&current)
        {
            let verified = match (before, after) {
                (EventIdentity::Missing, EventIdentity::Missing) => true,
                (
                    EventIdentity::Audio {
                        physical: original, ..
                    },
                    EventIdentity::Audio {
                        physical: current, ..
                    },
                ) if original == current => true,
                (
                    EventIdentity::Audio {
                        version: Some(old), ..
                    },
                    EventIdentity::Audio {
                        version: Some(new), ..
                    },
                ) if old != new => {
                    self.store
                        .source_transition_matches(self.inventory_root_key()?, path, old, new)
                        .await?
                }
                _ => false,
            };
            if verified {
                paths.push(path.clone());
            }
        }
        origin.verified_event_paths = Some(paths);
        Ok(())
    }
}
