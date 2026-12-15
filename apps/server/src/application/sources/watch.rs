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
        storage::Store,
    },
};
use anyhow::{Result, ensure};
use tokio::{
    task::{JoinHandle, spawn_blocking},
    time::{Instant, sleep_until},
};

struct Collecting {
    last: Instant,
    batches: BTreeMap<String, Duration>,
    entries: BTreeMap<String, ObservedEntry>,
}

#[derive(Clone)]
struct ObservedEntry {
    stamp: Option<EntryStamp>,
    candidates: Vec<(String, bool)>,
}

impl Collecting {
    fn deadline(&self) -> Option<Instant> {
        self.batches.values().min().map(|quiet| self.last + *quiet)
    }

    fn observe(&mut self, id: String, quiet: u32, last: Instant) {
        self.last = if self.batches.is_empty() {
            last
        } else {
            self.last.max(last)
        };
        self.batches
            .insert(id, Duration::from_secs(u64::from(quiet)));
    }

    fn ready(&self, now: Instant) -> Vec<String> {
        self.batches
            .iter()
            .filter(|(_, quiet)| self.last + **quiet <= now)
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn restore(store: &Store, root: &Path, source: &Source) -> Result<Self> {
        let mut collecting = Self {
            batches: BTreeMap::new(),
            last: Instant::now(),
            entries: BTreeMap::new(),
        };
        let mut paths = Vec::new();
        for (id, quiet) in store.waiting_watch_batches(source).await? {
            paths.extend(store.watch_batch_paths(&id).await?);
            collecting.observe(id, quiet, Instant::now());
        }
        if !paths.is_empty() {
            let root = root.to_owned();
            collecting.entries = spawn_blocking(move || {
                paths
                    .into_iter()
                    .filter_map(|path| {
                        let stamp = entry_stamp(&root, &path).ok()?;
                        let audio = is_music(Path::new(&path));
                        let candidates = vec![(path.clone(), audio)];
                        Some((path, ObservedEntry { stamp, candidates }))
                    })
                    .collect()
            })
            .await?;
        }
        Ok(collecting)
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
                let mut batch = Collecting::restore(&app.store, &app.root, &source).await?;
                let mut retry_at = None;
                if reconcile {
                    app.submit_watch_events(&source, vec![WatchEvent {
                        source_id: source.id.clone(),
                        path: None,
                        candidates: Vec::new(),
                        window: EventWindow::now(),
                    }], &mut batch).await?;
                }
                loop {
                    let poll_at = retry_at.or_else(|| batch.deadline());
                    tokio::select! {
                        biased;
                        hints = events.recv() => {
                            let Some(hints) = hints else { anyhow::bail!("watch channel closed"); };
                            app.check_attachment(&source, &ancestors).await?;
                            app.submit_watch_events(&source, hints, &mut batch).await?;
                            retry_at = None;
                        }
                        _ = sleep_until(poll_at.unwrap_or_else(Instant::now)), if poll_at.is_some() => {
                            // The native queue may have received a write during its flush window.
                            if events.has_buffered_events() {
                                retry_at = Some(Instant::now() + Duration::from_millis(50));
                                continue;
                            }
                            retry_at = None;
                            let pending = app.store.waiting_watch_batches(&source).await?;
                            batch.batches = pending.into_iter()
                                .map(|(id, quiet)| (id, Duration::from_secs(u64::from(quiet))))
                                .collect();
                            if batch.batches.is_empty() {
                                batch.entries.clear();
                                continue;
                            }
                            app.check_attachment(&source, &ancestors).await?;
                            let late_writes = app.check_quiet_entries(&source, &batch).await?;
                            app.submit_watch_events(&source, late_writes, &mut batch).await?;
                            if events.has_buffered_events() {
                                retry_at = Some(Instant::now() + Duration::from_millis(50));
                                continue;
                            }
                            let Some(current) = app.store.source(&source.id).await?
                                .filter(|source| source.config.watch_enabled()) else { return Ok(()); };
                            for id in batch.ready(Instant::now()) {
                                if !app.store.seal_watch_batch(&current, &id).await? {
                                    retry_at = Some(Instant::now() + Duration::from_millis(50));
                                    break;
                                }
                                batch.batches.remove(&id);
                                app.wake.notify_one();
                            }
                            if batch.batches.is_empty() {
                                batch.entries.clear();
                            }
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
            app.wake.notify_one();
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
                    (current != previous.stamp).then(|| WatchEvent {
                        source_id: id.clone(),
                        candidates: previous.candidates,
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
        active: &mut Collecting,
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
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
                for (candidate, counted) in &event.candidates {
                    if owned(candidate) {
                        *paths.entry(candidate.clone()).or_insert(false) |= *counted;
                    }
                }
                if let Some(stamp) = stamp {
                    entries.insert(
                        path.clone(),
                        ObservedEntry {
                            stamp,
                            candidates: event.candidates,
                        },
                    );
                }
            } else {
                paths.insert(directory.clone(), false);
            }
            window.get_or_insert(event.window).merge(event.window);
        }
        let Some(window) = window else {
            return Ok(());
        };
        let paths: Vec<_> = paths.into_iter().collect();

        while let Some(source) = self
            .store
            .source(&registration.id)
            .await?
            .filter(|source| source.config.watch_enabled())
        {
            let mut job = source_job(&source, &SourceAction::Scan {}, Trigger::Watch)?;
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
                active.observe(id, source.config.watch_quiet_seconds, window.last);
                active.entries.extend(entries);
                self.wake.notify_one();
                return Ok(());
            }
        }
        Ok(())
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
    use crate::{
        application::queued,
        domain::{
            jobs::{Job, JobKind},
            sources::SourceConfig,
        },
    };

    fn waiting_job(source: &Source, at: i64) -> Result<Job> {
        let mut job = source_job(source, &SourceAction::Scan {}, Trigger::Watch)?;
        job.status = JobStatus::WaitingForWrites;
        job.origin.as_mut().unwrap().batch_id = Some(job.id.clone());
        job.watch_batch = Some(WatchBatch {
            first_event_at: at,
            last_event_at: at,
            file_count: 0,
        });
        Ok(job)
    }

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
            last: window.last,
            batches: BTreeMap::from([("scan".into(), quiet)]),
            entries: BTreeMap::new(),
        };
        assert_eq!(batch.deadline(), Some(start + Duration::from_secs(22)));
        assert_eq!((window.first_at, window.last_at), (1_000, 2_000));
    }

    #[tokio::test]
    async fn split_batches_keep_their_inputs_and_wait_for_scope_wide_quiet() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let temp = tempfile::tempdir()?;
        let mut source = Source {
            id: "source".into(),
            root_key: "music".into(),
            revision: 1,
            config: SourceConfig {
                watch: true,
                ..Default::default()
            },
        };
        assert!(store.create_folder_automation(&source).await?);
        let mut batch = Collecting::restore(&store, temp.path(), &source).await?;
        let start = Instant::now();
        let first = waiting_job(&source, 0)?;
        let first_id = store
            .collect_watch_batch(
                &source,
                &first,
                &[("gone.wav".into(), true), ("album".into(), false)],
                0,
                0,
            )
            .await?
            .unwrap();
        batch.observe(first_id.clone(), 10, start);
        let writer = queued(JobKind::Tag, "album".into())?;
        store.create_scoped(&writer, &source.root_key).await?;
        let second = waiting_job(&source, 7_000)?;
        let second_id = store
            .collect_watch_batch(
                &source,
                &second,
                &[("new.wav".into(), true), ("new.wav".into(), false)],
                7_000,
                7_000,
            )
            .await?
            .unwrap();
        assert_eq!(second_id, second.id);
        assert_eq!(first_id, first.id);
        batch.observe(second_id.clone(), 10, start + Duration::from_secs(7));
        assert!(store.request_cancel(&writer.id).await?);
        assert!(batch.ready(start + Duration::from_secs(16)).is_empty());
        assert_eq!(batch.ready(start + Duration::from_secs(17)).len(), 2);
        assert_eq!(
            store.watch_batch_paths(&first_id).await?,
            ["album", "gone.wav"]
        );
        assert_eq!(store.watch_batch_paths(&second_id).await?, ["new.wav"]);
        let queue = store.admission_queue().await?;
        assert_eq!(queue.len(), 2);
        for (entry, at) in queue.iter().zip([0, 7_000]) {
            assert_eq!(entry.job.status, JobStatus::WaitingForWrites);
            assert_eq!(entry.job.trigger_count, 1);
            assert_eq!(
                entry.job.watch_batch,
                Some(WatchBatch {
                    first_event_at: at,
                    last_event_at: 7_000,
                    file_count: 1
                })
            );
        }

        source.config.watch_quiet_seconds = 3;
        assert!(store.update_source(&source).await?);
        source.revision += 1;
        let revised = waiting_job(&source, 8_000)?;
        let revised_id = store
            .collect_watch_batch(
                &source,
                &revised,
                &[("third.wav".into(), true)],
                8_000,
                8_000,
            )
            .await?
            .unwrap();
        assert_eq!(revised_id, revised.id);
        batch.observe(revised_id.clone(), 3, start + Duration::from_secs(8));
        assert_eq!(batch.ready(start + Duration::from_secs(11)), [revised_id]);
        assert_eq!(batch.ready(start + Duration::from_secs(18)).len(), 3);
        assert_eq!(store.waiting_watch_batches(&source).await?.len(), 3);
        Ok(())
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
        let first = waiting_job(&source, 1_000)?;
        let other = waiting_job(&source, 5_000)?;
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
        let restored = store.snapshot(&first.id).await?.unwrap();
        assert_eq!(restored.status, JobStatus::WaitingForWrites);
        assert_eq!(restored.trigger_count, 2);
        assert!(!restored.can_resume);
        assert_eq!(
            restored.watch_batch,
            Some(WatchBatch {
                first_event_at: 1_000,
                last_event_at: 9_000,
                file_count: 1,
            })
        );
        assert!(store.pending_ids().await?.is_empty());
        let now = Instant::now();
        let restored = Collecting::restore(&store, temp.path(), &source).await?;
        assert!(restored.ready(now + Duration::from_secs(9)).is_empty());
        assert_eq!(
            restored.ready(restored.deadline().unwrap()),
            std::slice::from_ref(&first.id)
        );
        assert!(store.seal_watch_batch(&source, &first.id).await?);
        let position = store.admission_queue().await?[0].position;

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
            Some(first.id.clone()),
        );
        assert!(!store.claim_dispatch(&first.id, position).await?);
        assert!(store.seal_watch_batch(&source, &first.id).await?);
        assert_eq!(store.pending_ids().await?, std::slice::from_ref(&first.id));
        assert_eq!(
            store.watch_batch_paths(&first.id).await?,
            ["a.wav", "album", "new.wav"]
        );
        assert!(store.claim_dispatch(&first.id, position).await?);
        assert_eq!(
            store
                .collect_watch_batch(
                    &source,
                    &other,
                    &[("later.wav".into(), true)],
                    112_000,
                    112_000
                )
                .await?,
            Some(other.id.clone())
        );
        assert_eq!(store.watch_batch_paths(&other.id).await?, ["later.wav"]);
        assert_eq!(store.snapshot(&first.id).await?.unwrap().trigger_count, 3);
        Ok(())
    }
}
