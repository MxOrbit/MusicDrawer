use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{OwnedSemaphorePermit, watch},
    time::{Instant, sleep_until},
};

use super::{Application, Dependency, Job, Schedule, now_millis, queue};
use crate::{
    application::telemetry::{self, LookupWindow},
    domain::stats::Provider,
};

const RETRY_PAGE: u32 = 128;
const MAX_RESIDENT: usize = queue::ACTIVE_FILES * (Provider::COUNT + 1);

#[derive(Debug)]
pub(super) struct ColdLookup(pub(super) Provider);

impl fmt::Display for ColdLookup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Waiting for a lookup window on {:?}", self.0)
    }
}

impl std::error::Error for ColdLookup {}

enum Completion {
    Album(String, Result<bool>),
    Cycle(Vec<String>, Result<bool>),
}

struct Backlog<'a> {
    queues: BTreeMap<Provider, VecDeque<Arc<str>>>,
    waits: telemetry::PostponedAlbums<'a>,
}

impl<'a> Backlog<'a> {
    fn new(telemetry: &'a telemetry::Telemetry, job_id: &'a str) -> Self {
        Self {
            queues: BTreeMap::new(),
            waits: telemetry.postponed_albums(job_id),
        }
    }

    fn push(&mut self, provider: Provider, album: String) {
        let album = Arc::<str>::from(album);
        self.waits.insert(provider, album.clone());
        self.queues.entry(provider).or_default().push_back(album);
    }

    fn next(&mut self, window: &LookupWindow) -> Option<(String, OwnedSemaphorePermit)> {
        for (&provider, albums) in &mut self.queues {
            if !albums.is_empty()
                && let Some(reservation) = window.reserve(provider)
            {
                let album = albums.pop_front().unwrap();
                self.waits.remove(provider, &album);
                return Some((album.to_string(), reservation));
            }
        }
        None
    }
}

impl Application {
    pub(super) async fn schedule_albums(&self, job: &Job, mut schedule: Schedule) -> Result<()> {
        let mut running = FuturesUnordered::new();
        let (abort, signal) = watch::channel(false);
        let dispatch = async {
            let lanes = &self.queue.active_files;
            let mut cold = Backlog::new(&self.telemetry, &job.id);
            let mut poll_at = Instant::now();
            let mut retries = None;
            let mut cursor = None;
            let mut next = None;
            loop {
                queue::check_cancelled()?;
                if next.is_none() && running.len() < MAX_RESIDENT {
                    next = match cold.next(&schedule.window) {
                        Some((album, reservation)) => Some((album, Some(reservation))),
                        None => schedule.next().map(|album| (album, None)),
                    };
                }
                if next.is_none() && running.is_empty() && !schedule.has_retries() {
                    return Ok(());
                }
                if retries.is_none() && schedule.has_retries() {
                    let after = cursor.take();
                    retries = Some(
                        async move {
                            sleep_until(poll_at).await;
                            let page = self
                                .store
                                .next_deferred(&job.id, after.as_deref(), now_millis()?, RETRY_PAGE)
                                .await?;
                            let earliest = if page.is_empty() {
                                self.store.earliest_deferred(&job.id).await?
                            } else {
                                None
                            };
                            anyhow::Ok((page, earliest))
                        }
                        .boxed(),
                    );
                }
                tokio::select! {
                    cancelled = queue::interruptible(std::future::pending()) => return cancelled,
                    permit = lanes.clone().acquire_owned(), if next.is_some() => {
                        let (album, reservation) = next.take().unwrap();
                        let order = schedule.worker(reservation);
                        let cycle = schedule.take_cycle(&album);
                        running.push(telemetry::dispatch_slot(
                            lanes.clone(),
                            permit.expect("dispatch lanes stay open"),
                            async move {
                                if let Some(cycle) = cycle {
                                    let roots = cycle.iter().map(|(root, _)| root.clone()).collect();
                                    let result = self.work_album_cycle(job, &order, cycle).boxed().await;
                                    Completion::Cycle(roots, result)
                                } else {
                                    let result = self.work_album_group(job, &album, &order).boxed().await;
                                    Completion::Album(album, result)
                                }
                            },
                        ).boxed());
                    }
                    Some(result) = running.next(), if !running.is_empty() => {
                        match result {
                            Completion::Cycle(roots, confirmed) => {
                                let confirmed = confirmed?;
                                for root in roots {
                                    if confirmed {
                                        schedule.finish(&root);
                                    } else {
                                        schedule.defer(root);
                                    }
                                }
                            }
                            Completion::Album(album, Ok(true)) => schedule.finish(&album),
                            Completion::Album(album, Ok(false)) => schedule.defer(album),
                            Completion::Album(album, Err(error)) if error.is::<ColdLookup>() => {
                                cold.push(error.downcast::<ColdLookup>()?.0, album);
                            }
                            Completion::Album(album, Err(error)) => schedule.wait(album, error.downcast::<Dependency>()?),
                        }
                    }
                    result = async { retries.as_mut().unwrap().await }, if retries.is_some() => {
                        retries = None;
                        let (page, earliest) = result?;
                        let delay = earliest.unwrap_or_default().saturating_sub(now_millis()?).clamp(100, 1000);
                        poll_at = Instant::now() + Duration::from_millis(delay as u64);
                        cursor = if page.len() == RETRY_PAGE as usize {
                            page.last().cloned()
                        } else {
                            None
                        };
                        for album in page {
                            schedule.wake(album);
                        }
                    }
                }
            }
        };
        let result = queue::DISPATCH_ABORT.scope(signal.clone(), dispatch).await;
        if result.is_err() {
            abort.send_replace(true);
            queue::DISPATCH_ABORT
                .scope(signal, async { while running.next().await.is_some() {} })
                .await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::jobs::{JobKind, JobStatus},
        infrastructure::{providers::Providers, storage::Store},
    };
    use lofty::{
        config::WriteOptions,
        prelude::{Accessor, TagExt},
        tag::{Tag, TagType},
    };
    use rustix::fs::{FlockOperation, flock};
    use std::fs;
    use tokio::sync::Semaphore;

    fn write_album(path: &std::path::Path, album: &str) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(
            path,
            b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
                data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        )?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Song".into());
        tag.set_artist("Artist".into());
        tag.set_album(album.to_owned());
        tag.save_to_path(path, WriteOptions::default())?;
        Ok(())
    }

    fn archive_job() -> Result<Job> {
        let mut job = queued(JobKind::ArchiveAlbums, "Inbox".into())?;
        job.archive_albums = Some(serde_json::from_value(serde_json::json!({
            "destination": "Inbox", "directory_template": "{album}", "lookup_release_date": false,
        }))?);
        Ok(job)
    }

    #[tokio::test]
    async fn changed_blocked_album_invalidates_the_whole_cycle_before_any_result() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let first = root.join("Inbox/A/first.wav");
        let second = root.join("Inbox/B/second.wav");
        write_album(&first, "B")?;
        write_album(&second, "A")?;
        let locked = fs::File::open(&second)?;
        flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
        let local = "http://127.0.0.1:9";
        let mut app = Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(local, local, local)?,
        );
        app.queue.wait_ready().await;
        let store = Store::connect("sqlite::memory:").await?;
        app.store = store.clone();
        app.telemetry = telemetry::Telemetry::new(store.clone());
        let mut job = archive_job()?;
        store.create_scoped(&job, app.inventory_root_key()?).await?;
        job.status = JobStatus::Running;
        store.set_status(&job.id, job.status, None).await?;
        app.capture_album_inputs(&job).await??;
        let mut schedule = Schedule::new(store.archive_schedule(&job.id).await?);
        let earlier = schedule.next().unwrap();
        assert_eq!(earlier, "Inbox/A");
        let edge = app
            .work_album_group(&job, &earlier, &schedule.worker(None))
            .boxed()
            .await
            .unwrap_err()
            .downcast::<Dependency>()?;
        assert_eq!(edge.blocker, "Inbox/B");
        schedule.wait(earlier, edge);

        let before = fs::metadata(&first)?;
        let mut bytes = fs::read(&first)?;
        let frame = bytes.windows(4).position(|chunk| chunk == b"TALB").unwrap();
        *bytes[frame + 10..]
            .iter_mut()
            .find(|byte| **byte == b'B')
            .unwrap() = b'C';
        fs::write(&first, &bytes)?;
        fs::File::options()
            .write(true)
            .open(&first)?
            .set_modified(before.modified()?)?;
        assert_eq!(fs::metadata(&first)?.modified()?, before.modified()?);
        flock(locked, FlockOperation::Unlock)?;
        tokio::time::timeout(Duration::from_secs(10), app.schedule_albums(&job, schedule))
            .await??;
        let done = store.snapshot(&job.id).await?.unwrap();
        assert_eq!((done.updated, done.skipped, done.failed), (2, 0, 0));
        assert_eq!(fs::read(root.join("Inbox/C/first.wav"))?, bytes);
        assert!(root.join("Inbox/A/second.wav").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn retries_and_cycle_results_progress_with_one_sqlite_connection() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for index in 0..16 {
            let path = root.join(format!("Inbox/{index}/song.wav"));
            write_album(&path, &(index ^ 1).to_string())?;
        }
        let locked = fs::File::open(root.join("Inbox/0/song.wav"))?;
        flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
        let store = Store::connect("sqlite::memory:").await?;
        let local = "http://127.0.0.1:9";
        let app = Application::start(
            root,
            store.clone(),
            Providers::with_endpoints(local, local, local)?,
        );
        let job = archive_job()?;
        let id = job.id.clone();
        app.submit_manual(job, None, Default::default()).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !store.deferred_file(&id, "Inbox/0").await?
                || store
                    .items(&id, 0, 1, Some("album_dependency_cycle"))
                    .await?
                    .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            flock(locked, FlockOperation::Unlock)?;
            loop {
                let job = store.snapshot(&id).await?.unwrap();
                if job.status.is_terminal() {
                    assert_eq!(job.status, JobStatus::Completed);
                    assert_eq!(job.skipped, 16);
                    assert_eq!(
                        store
                            .items(&id, 0, 20, Some("album_dependency_cycle"))
                            .await?
                            .len(),
                        16
                    );
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    #[tokio::test]
    async fn overflow_keeps_names_and_never_restarts_an_admitted_chain() -> Result<()> {
        let mut schedule = Schedule::new(Vec::new());
        schedule.window = LookupWindow::new(1);
        let first = schedule.worker(None);
        let mut request = Box::pin(first.lookup(async {
            telemetry::admit_lookup(Provider::Musicbrainz).await;
            telemetry::admit_lookup(Provider::Musicbrainz).await;
            std::future::pending::<()>().await;
        }));
        assert!(request.as_mut().now_or_never().is_none());
        let telemetry = telemetry::Telemetry::new(Store::connect("sqlite::memory:").await?);
        let mut cold = Backlog::new(&telemetry, "job");
        for index in 0..257 {
            let worker = schedule.worker(None);
            let error = worker
                .lookup(telemetry::admit_lookup(Provider::Musicbrainz))
                .await
                .unwrap_err();
            cold.push(error.downcast::<ColdLookup>()?.0, index.to_string());
        }
        assert!(cold.next(&schedule.window).is_none());
        let cached = schedule.worker(None);
        assert_eq!(cached.lookup(async { 42 }).await?, 42);
        cached
            .lookup(telemetry::admit_lookup(Provider::Netease))
            .await?;
        drop(request);
        for index in 0..257 {
            let (name, reservation) = cold.next(&schedule.window).unwrap();
            assert_eq!(name, index.to_string());
            let worker = schedule.worker(Some(reservation));
            worker
                .lookup(telemetry::admit_lookup(Provider::Musicbrainz))
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn commit_wait_releases_slot_and_uses_live_blockers() -> Result<()> {
        let mut schedule = Schedule::new(vec![("A".into(), false), ("B".into(), false)]);
        let first = schedule.worker(None);
        let second = schedule.worker(None);
        assert_eq!(schedule.next().as_deref(), Some("A"));
        assert_eq!(schedule.next().as_deref(), Some("B"));
        let stale = first.dependency("A", "B", "b/disc").unwrap();
        second.enter_commit().await?;
        let lanes = std::sync::Arc::new(Semaphore::new(1));
        let permit = lanes.clone().try_acquire_owned().unwrap();
        let mut queued = Box::pin(telemetry::dispatch_slot(
            lanes.clone(),
            permit,
            first.enter_commit(),
        ));
        assert!(queued.as_mut().now_or_never().is_none());
        assert_eq!(lanes.available_permits(), 1);
        schedule.finish("B");
        second.leave_commit();
        queued.await?;
        assert!(first.dependency("A", "B", "b/disc").is_none());
        schedule.wait("A".into(), stale);
        assert_eq!(schedule.next().as_deref(), Some("A"));
        assert!(schedule.next().is_none());
        first.leave_commit();
        Ok(())
    }
}
