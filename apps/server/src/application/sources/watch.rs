use std::{collections::BTreeMap, path::Path, time::Duration};

use super::source_job;
use crate::{
    application::{Application, root_key},
    domain::{
        jobs::{JobStatus, WatchBatch},
        sources::{Source, SourceAction, Trigger, contains_path},
    },
    infrastructure::{
        audio::is_music,
        filesystem::{
            DirectoryId,
            activity::{EntryStamp, entry_stamp},
            links, open_directory,
        },
        monitor::{self, EventWindow, Monitor, WatchEvent},
    },
};
use anyhow::{Result, ensure};
use tokio::{
    task::{JoinHandle, spawn_blocking},
    time::{Instant, sleep_until},
};

struct Collecting {
    id: String,
    last: Instant,
    quiet: Duration,
    entries: BTreeMap<String, Option<EntryStamp>>,
}

impl Collecting {
    fn deadline(&self) -> Instant {
        self.last + self.quiet
    }
}

impl Application {
    pub(super) async fn start_watching(
        &self,
        source: Source,
        reconcile: bool,
    ) -> Result<JoinHandle<()>> {
        let root = self.root.clone();
        let directory = source.config.directory.clone();
        let id = source.id.clone();
        let expected_root = source.root_key.clone();
        let (registration, mut events, ancestors) = spawn_blocking(move || {
            ensure!(root_key(&root)? == expected_root, "music root changed");
            let before = open_directory(&root, &directory)?.ancestors;
            let (mut monitor, events) = Monitor::new()?;
            monitor.register(&id, &root, &directory)?;
            ensure!(
                open_directory(&root, &directory)?.ancestors == before,
                "source folder changed"
            );
            anyhow::Ok((monitor, events, before))
        })
        .await??;
        let app = self.clone();
        Ok(tokio::spawn(async move {
            let _registration = registration;
            let result: Result<()> = async {
                let mut batch = None::<Collecting>;
                let mut retry_at = None;
                if reconcile {
                    batch = app.submit_watch_events(&source, vec![WatchEvent {
                        source_id: source.id.clone(),
                        path: None,
                        candidates: Vec::new(),
                        window: EventWindow::now(),
                    }], None).await?;
                }
                loop {
                    let deadline = batch.as_ref().map(Collecting::deadline);
                    let poll_at = retry_at.or(deadline);
                    tokio::select! {
                        biased;
                        hints = events.recv() => {
                            let Some(hints) = hints else { anyhow::bail!("watch channel closed"); };
                            app.check_attachment(&source, &ancestors).await?;
                            batch = app.submit_watch_events(&source, hints, batch).await?;
                            retry_at = None;
                        }
                        _ = sleep_until(poll_at.unwrap_or_else(Instant::now)), if poll_at.is_some() => {
                            // The native queue may have received a write during its flush window.
                            if events.has_buffered_events() {
                                retry_at = Some(Instant::now() + Duration::from_millis(50));
                                continue;
                            }
                            let current_batch = batch.take().expect("timer requires a batch");
                            if !app.store.snapshot(&current_batch.id).await?
                                .is_some_and(|job| job.status == JobStatus::WaitingForWrites)
                            {
                                retry_at = None;
                                continue;
                            }
                            app.check_attachment(&source, &ancestors).await?;
                            let late_writes = app.check_quiet_entries(&source, &current_batch).await?;
                            batch = app.submit_watch_events(&source, late_writes, Some(current_batch)).await?;
                            if batch.as_ref().is_some_and(|pending| pending.deadline() > Instant::now()) {
                                retry_at = None;
                                continue;
                            }
                            let Some(id) = batch.as_ref().map(|batch| &batch.id) else {
                                return Ok(());
                            };
                            let Some(current) = app.store.source(&source.id).await?
                                .filter(|source| source.config.watch_enabled()) else { return Ok(()); };
                            if app.store.seal_watch_batch(&current, id).await? {
                                app.wake.notify_one();
                            } else if app.store.snapshot(id).await?
                                .is_some_and(|job| job.status == JobStatus::WaitingForWrites)
                            {
                                // A settings edit raced sealing. The time already observed is still valid.
                                retry_at = Some(Instant::now() + Duration::from_millis(50));
                                continue;
                            }
                            batch = None;
                            retry_at = None;
                        }
                    }
                }
            }.await;
            if let Err(error) = result {
                tracing::warn!(source=%source.id,%error,"source watch interrupted; will reattach");
            }
            if let Err(error) = app.store.interrupt_watch_batch(&source.id).await {
                tracing::warn!(source=%source.id,%error,"could not interrupt pending watch batch");
            }
        }))
    }

    /// Native notifications can collapse writes made through a still-open
    /// descriptor. Inspect the last observed objects before deciding that the
    /// source was continuously quiet.
    async fn check_quiet_entries(
        &self,
        source: &Source,
        batch: &Collecting,
    ) -> Result<Vec<WatchEvent>> {
        if batch.entries.is_empty() {
            return Ok(Vec::new());
        }
        let _writer = self.mutation.lock().await;
        let root = self.root.clone();
        let id = source.id.clone();
        let entries = batch.entries.clone();
        Ok(spawn_blocking(move || {
            let window = EventWindow::now();
            entries
                .into_iter()
                .filter_map(|(path, previous)| {
                    let current = entry_stamp(&root, &path).ok()?;
                    (current != previous).then(|| WatchEvent {
                        source_id: id.clone(),
                        candidates: Vec::new(),
                        path: Some(path),
                        window,
                    })
                })
                .collect()
        })
        .await?)
    }

    async fn check_attachment(&self, source: &Source, expected: &[DirectoryId]) -> Result<()> {
        let root = self.root.clone();
        let directory = source.config.directory.clone();
        let current = spawn_blocking(move || open_directory(&root, &directory)).await??;
        ensure!(current.ancestors == expected, "source folder replaced");
        Ok(())
    }

    async fn submit_watch_events(
        &self,
        registration: &Source,
        events: Vec<WatchEvent>,
        active: Option<Collecting>,
    ) -> Result<Option<Collecting>> {
        if events.is_empty() {
            return Ok(active);
        }
        let directory = &registration.config.directory;
        let exclusions: Vec<_> = self
            .store
            .sources_for_root(&registration.root_key)
            .await?
            .into_iter()
            .filter(|source| {
                source.id != registration.id && contains_path(directory, &source.config.directory)
            })
            .map(|source| source.config.directory)
            .collect();
        let owned = |path: &str| {
            contains_path(directory, path) && !exclusions.iter().any(|dir| contains_path(dir, path))
        };

        // An event caused by an in-flight application write is matched after
        // the write has recorded its exact output or recovery evidence.
        let _writer = self.mutation.lock().await;
        let mut window = None::<EventWindow>;
        let mut paths = BTreeMap::new();
        let mut entries = BTreeMap::new();
        for event in events {
            if event.source_id != registration.id {
                continue;
            }
            if let Some(path) = &event.path {
                if !owned(path) {
                    continue;
                }
                let (own, stamp) = self.inspect_watch_event(registration, &event).await?;
                if own {
                    continue;
                }
                tracing::trace!(source = %registration.id, %path, "collecting watch change");
                if let Some(stamp) = stamp {
                    entries.insert(path.clone(), stamp);
                }
                paths.extend(event.candidates.into_iter().filter(|(path, _)| owned(path)));
            } else {
                paths.insert(directory.clone(), false);
            }
            window.get_or_insert(event.window).merge(event.window);
        }
        let Some(window) = window else {
            return Ok(active);
        };
        let paths: Vec<_> = paths.into_iter().collect();

        while let Some(source) = self
            .store
            .source(&registration.id)
            .await?
            .filter(|source| source.config.watch_enabled())
        {
            let mut job = source_job(&source, &SourceAction::Scan, Trigger::Watch)?;
            job.status = JobStatus::WaitingForWrites;
            job.watch_batch = Some(WatchBatch {
                first_event_at: window.first_at,
                last_event_at: window.last_at,
                file_count: 0,
            });
            job.origin.as_mut().expect("watch origin").batch_id = Some(job.id.clone());
            if let Some(id) = self
                .store
                .collect_watch_batch(&source, &job, &paths, window.first_at, window.last_at)
                .await?
            {
                let mut batch =
                    active
                        .filter(|batch| batch.id == id)
                        .unwrap_or_else(|| Collecting {
                            quiet: Duration::from_secs(u64::from(
                                source.config.watch_quiet_seconds,
                            )),
                            last: window.last,
                            entries: BTreeMap::new(),
                            id,
                        });
                batch.last = batch.last.max(window.last);
                batch.entries.extend(entries);
                return Ok(Some(batch));
            }
        }
        Ok(None)
    }

    async fn inspect_watch_event(
        &self,
        source: &Source,
        event: &WatchEvent,
    ) -> Result<(bool, Option<Option<EntryStamp>>)> {
        let path = event.path.clone().expect("raw watch event path");
        let root = self.root.clone();
        let activity = self.activity.clone();
        let observed_at = event.window.last;
        let paths = event.candidates.clone();
        let (known, stamp, versions) = spawn_blocking(move || {
            let stamp = entry_stamp(&root, &path).ok();
            if stamp.as_ref().is_some_and(|stamp| {
                activity.is_own_watch_change(&path, stamp, observed_at.into_std())
            }) {
                return (true, stamp, Vec::new());
            }
            let mut versions = Vec::new();
            for (candidate, is_file) in paths {
                if !is_file {
                    return (false, stamp, Vec::new());
                }
                let Ok(version) = monitor::version(&root, &candidate) else {
                    return (false, stamp, Vec::new());
                };
                versions.push((candidate, version));
            }
            (false, stamp, versions)
        })
        .await?;
        if matches!(stamp, Some(None)) {
            let own = self
                .store
                .is_own_watch_removal(
                    &source.root_key,
                    event.path.as_deref().expect("raw watch path"),
                    known,
                )
                .await?;
            return Ok((own, stamp));
        }
        if known {
            return Ok((true, stamp));
        }
        if versions.is_empty() {
            let path = event.path.as_deref().expect("raw watch path");
            let own = if is_music(Path::new(path)) {
                self.is_own_watch_alias(source, path).await?
            } else {
                false
            };
            return Ok((own, stamp));
        }
        for (path, version) in versions {
            if !self
                .store
                .is_own_output(&source.root_key, &path, &version)
                .await?
            {
                return Ok((false, stamp));
            }
        }
        Ok((true, stamp))
    }

    async fn is_own_watch_alias(&self, source: &Source, path: &str) -> Result<bool> {
        let Some(row) = self.store.managed_link(&source.root_key, path).await? else {
            return Ok(false);
        };
        let Ok(receipt) = serde_json::from_str::<links::Receipt>(&row.receipt) else {
            return Ok(false);
        };
        if receipt.link_path() != path {
            return Ok(false);
        }
        let root = self.root.clone();
        Ok(spawn_blocking(move || {
            links::verify(&root, &receipt, &row.target_path, receipt.target_identity())
                .unwrap_or(false)
        })
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::sources::SourceConfig, infrastructure::storage::Store};

    #[test]
    fn continuous_writes_extend_the_same_monotonic_interval() {
        let start = Instant::now();
        let mut window = EventWindow::at(start, 1_000);
        let quiet = Duration::from_secs(10);
        for (elapsed, wall_ms) in [(4, 5_000), (8, 9_000), (12, 2_000)] {
            window.merge(EventWindow::at(
                start + Duration::from_secs(elapsed),
                wall_ms,
            ));
        }
        let batch = Collecting {
            id: "scan".into(),
            last: window.last,
            quiet,
            entries: BTreeMap::new(),
        };
        assert_eq!(batch.deadline(), start + Duration::from_secs(22));
        assert_eq!((window.first_at, window.last_at), (1_000, 2_000));
    }

    #[tokio::test]
    async fn waiting_batch_is_durable_and_downtime_does_not_seal_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = format!("sqlite://{}", temp.path().join("watch.db").display());
        let store = Store::connect(&url).await?;
        let source = Source {
            id: "inbox".into(),
            root_key: "fixture".into(),
            revision: 1,
            config: SourceConfig {
                watch: true,
                ..Default::default()
            },
        };
        assert!(store.create_folder_automation(&source).await?);
        let waiting_job = |at| -> Result<_> {
            let mut job = source_job(&source, &SourceAction::Scan, Trigger::Watch)?;
            job.status = JobStatus::WaitingForWrites;
            job.origin.as_mut().unwrap().batch_id = Some(job.id.clone());
            job.watch_batch = Some(WatchBatch {
                first_event_at: at,
                last_event_at: at,
                file_count: 0,
            });
            Ok(job)
        };
        let first = waiting_job(1_000)?;
        let other = waiting_job(5_000)?;
        assert_eq!(
            store
                .collect_watch_batch(&source, &first, &[("a.wav".into(), true)], 1_000, 1_000)
                .await?,
            Some(first.id.clone()),
        );
        assert_eq!(
            store
                .collect_watch_batch(
                    &source,
                    &other,
                    &[("a.wav".into(), true), ("album".into(), false)],
                    5_000,
                    9_000
                )
                .await?,
            Some(first.id.clone()),
        );
        assert!(store.pending_ids().await?.is_empty());
        assert_eq!(
            store.watch_batch_paths(&first.id).await?,
            ["a.wav", "album"]
        );
        drop(store);

        let store = Store::connect(&url).await?;
        store.recover_queue(&source.root_key, 100_000).await?;
        let interrupted = store.snapshot(&first.id).await?.unwrap();
        assert_eq!(interrupted.status, JobStatus::Interrupted);
        assert!(!interrupted.can_resume);
        assert_eq!(
            interrupted.watch_batch,
            Some(WatchBatch {
                first_event_at: 1_000,
                last_event_at: 9_000,
                file_count: 1,
            })
        );
        assert!(store.pending_ids().await?.is_empty());
        assert!(!store.seal_watch_batch(&source, &first.id).await?);

        assert_eq!(
            store
                .collect_watch_batch(
                    &source,
                    &other,
                    &[("new.wav".into(), true)],
                    101_000,
                    101_000
                )
                .await?,
            Some(other.id.clone()),
        );
        assert!(store.seal_watch_batch(&source, &other.id).await?);
        assert_eq!(store.pending_ids().await?, std::slice::from_ref(&other.id));
        assert_eq!(store.watch_batch_paths(&other.id).await?, ["new.wav"]);
        Ok(())
    }
}
