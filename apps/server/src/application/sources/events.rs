use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::{FutureExt, future::BoxFuture};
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
    application::{SourceChanged, diagnostics::error_message, queue::Stopping},
    domain::{
        jobs::{Job, JobKind, TagSelection},
        sources::{FileScope, Source, StepMode},
    },
    infrastructure::monitor::{self, Monitor, MonitorEvents, WatchEvent},
};

type WatchBatch = (MonitorEvents, Option<Vec<WatchEvent>>);

struct NativeWatch {
    monitor: Monitor,
    receive: BoxFuture<'static, WatchBatch>,
}

impl NativeWatch {
    fn new() -> Result<Self> {
        let (monitor, events) = Monitor::new()?;
        Ok(Self {
            monitor,
            receive: Self::next_batch(events),
        })
    }

    fn next_batch(mut events: MonitorEvents) -> BoxFuture<'static, WatchBatch> {
        async move {
            let batch = events.recv().await;
            (events, batch)
        }
        .boxed()
    }

    async fn recv(&mut self) -> Option<Vec<WatchEvent>> {
        let (events, batch) = self.receive.as_mut().await;
        self.receive = Self::next_batch(events);
        batch
    }

    async fn close(watch: Option<Self>) {
        if let Some(Self { monitor, receive }) = watch {
            // Keep the same receive future across select branches. Closing the
            // monitor wakes idle receives and lets an active native poll finish.
            drop(monitor);
            let _ = receive.await;
        }
    }
}

#[derive(Default)]
struct FileListeners {
    sources: Vec<Source>,
    configured_directories: HashMap<String, String>,
    windows: Windows,
    errors: HashMap<String, String>,
}

impl FileListeners {
    async fn refresh(&mut self, app: &Application, native: &mut Option<NativeWatch>) -> Result<()> {
        let Some(sources) = app
            .while_automation_running(async {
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
                anyhow::Ok((sources, configured_directories))
            })
            .await
        else {
            return Ok(());
        };
        let (sources, configured_directories) = sources?;
        if app.shutdown.requested() {
            return Ok(());
        }
        self.windows.reconcile(&self.sources, &sources);
        self.errors.retain(|id, _| {
            sources
                .iter()
                .any(|source| source.id == *id && source.config.files_enabled())
        });
        if sources.iter().any(|source| source.config.files_enabled()) {
            if native.is_none() {
                *native = Some(NativeWatch::new()?);
            }
            let monitor = &mut native.as_mut().unwrap().monitor;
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
                if app.shutdown.requested() {
                    return Ok(());
                }
                monitor.register(&source.id, &app.root, &source.config.directory)?;
            }
        } else {
            NativeWatch::close(native.take()).await;
        }
        self.sources = sources;
        self.configured_directories = configured_directories;
        let monitor = native.as_ref().map(|watch| &watch.monitor);
        let errors = &self.errors;
        app.check_listener_health(move |id| {
            monitor
                .and_then(|monitor| monitor.failure(id))
                .or_else(|| errors.get(id).cloned())
        })
        .await
    }

    fn failure(&mut self, source: String, error: anyhow::Error) {
        tracing::warn!(%source, %error, "could not process file notification");
        self.errors.insert(source, error_message(&error));
    }

    async fn dispatch_ready(&mut self, app: &Application) {
        // Native events carry the original notification time. Allow the
        // coalescer to deliver a last write just before the deadline.
        let now = Instant::now() - monitor::COALESCE;
        for batch in self.windows.ready(&self.sources, now) {
            match app.enqueue_file_batch(self, &batch).await {
                Ok(()) => {
                    self.errors.remove(&batch.source_id);
                }
                Err(error) if error.is::<Stopping>() => return,
                Err(error) if error.is::<SourceChanged>() => (),
                Err(error) => self.failure(batch.source_id, error),
            }
        }
    }
}

impl Application {
    pub(in crate::application) async fn monitor_file_events(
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
        let mut state = FileListeners::default();
        let mut native: Option<NativeWatch> = None;
        let mut health = interval(Duration::from_secs(5));
        let mut deadlines = interval(Duration::from_millis(100));
        health.set_missed_tick_behavior(MissedTickBehavior::Skip);
        deadlines.set_missed_tick_behavior(MissedTickBehavior::Skip);
        'listening: while !self.shutdown.requested() {
            let ack = tokio::select! {
                _ = self.shutdown.wait() => break,
                request = reload.recv() => {
                    let Some(sender) = request else { break };
                    Some(sender)
                }
                _ = health.tick() => None,
                Some(events) = async { native.as_mut().unwrap().recv().await }, if native.is_some() => {
                    for event in events {
                        match self.while_automation_running(self.own_event(&event)).await {
                            None => break 'listening,
                            Some(Ok(false)) => state.windows.observe(&state.sources, event),
                            Some(Ok(true)) => (),
                            Some(Err(error)) => state.failure(event.source_id, error),
                        }
                    }
                    continue;
                }
                _ = deadlines.tick(), if !state.windows.is_empty() => {
                    let dispatch = state.dispatch_ready(&self);
                    tokio::pin!(dispatch);
                    tokio::select! {
                        biased;
                        _ = self.shutdown.wait() => {
                            drop(reload);
                            // Preparation stops on shutdown. A submission
                            // underway is still awaited through commit.
                            tokio::join!(NativeWatch::close(native.take()), dispatch);
                            return;
                        }
                        () = &mut dispatch => {}
                    }
                    continue;
                }
            };
            if let Err(error) = state.refresh(&self, &mut native).await {
                tracing::warn!(%error, "could not refresh directory listeners");
            }
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
        drop(reload);
        NativeWatch::close(native).await;
    }

    async fn enqueue_file_batch(&self, state: &FileListeners, batch: &ReadyBatch) -> Result<()> {
        ensure!(!self.shutdown.requested(), Stopping);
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
        let (mut run, mut steps, versions) = self
            .while_automation_running(async {
                let (run, steps) = self
                    .resolve_plan(&state.sources, source, plan, trigger, None)
                    .await?;
                let versions = if batch.event.scope == FileScope::Unit {
                    self.event_versions(batch.paths.clone()).await?
                } else {
                    Vec::new()
                };
                anyhow::Ok((run, steps, versions))
            })
            .await
            .ok_or(Stopping)??;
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
        ensure!(!self.shutdown.requested(), Stopping);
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
