use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch},
    time::Instant,
};

pub(crate) use crate::infrastructure::storage::RequestOutcome;
pub use crate::infrastructure::storage::Stage;
use crate::{
    domain::{
        diagnostics::SourceUsage,
        jobs::{JobPhase, JobProgress},
        stats::{JobStatistics, PATH_SAMPLE_LIMIT, Provider, ProviderWaiting},
    },
    infrastructure::storage::Store,
};

#[derive(Clone)]
pub struct Telemetry {
    store: Store,
    live: Arc<Mutex<LiveWaits>>,
    progress: Arc<Mutex<BTreeMap<String, LiveProgress>>>,
    request_tails: Arc<[RequestTail; Provider::COUNT]>,
    usage: Arc<Mutex<BTreeMap<String, PendingUsage>>>,
}

const ARCHIVE_PHASES: [JobPhase; 3] = [
    JobPhase::Executing,
    JobPhase::CheckingConflicts,
    JobPhase::PlanningArchive,
];

struct LiveProgress {
    value: JobProgress,
    archive_workers: [usize; ARCHIVE_PHASES.len()],
}

pub(super) struct ArchivePhase<'a> {
    telemetry: &'a Telemetry,
    job_id: &'a str,
    index: usize,
}

pub(super) struct ProgressPause<'a> {
    telemetry: &'a Telemetry,
    job_id: &'a str,
}

impl Drop for ProgressPause<'_> {
    fn drop(&mut self) {
        self.telemetry.set_progress_paused(self.job_id, false);
    }
}

impl Drop for ArchivePhase<'_> {
    fn drop(&mut self) {
        if let Some(progress) = self.telemetry.progress.lock().unwrap().get_mut(self.job_id) {
            let workers = &mut progress.archive_workers[self.index];
            *workers = workers.saturating_sub(1);
        }
    }
}

/// At most one pending counter set per job and service. A subscriber can
/// wait for events already observed without waiting for future requests.
#[derive(Default)]
struct PendingUsage {
    deltas: BTreeMap<Provider, SourceUsage>,
    submitted: u64,
    written: watch::Sender<u64>,
}

// All paths are kept internally for exact counts. Only a bounded sample is
// copied into snapshots. WaitGuard unregisters even when a lookup is cancelled.
#[derive(Default)]
struct LiveWaits {
    sequence: u64,
    jobs: BTreeMap<String, JobWaits>,
    measurements: BTreeMap<String, usize>,
}

type RequestTail = Mutex<Option<oneshot::Receiver<()>>>;

type JobWaits = BTreeMap<Provider, BTreeMap<String, BTreeMap<u64, Deadline>>>;

#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    pub instant: Option<Instant>,
    pub unix_ms: i64,
}

impl Telemetry {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            live: Arc::default(),
            progress: Arc::default(),
            request_tails: Arc::default(),
            usage: Arc::default(),
        }
    }

    pub fn job_progress(&self, job_id: &str) -> Option<JobProgress> {
        let jobs = self.progress.lock().unwrap();
        let progress = jobs.get(job_id)?;
        let mut value = progress.value;
        if value.phase == JobPhase::Executing
            && let Some(index) = progress.archive_workers.iter().position(|count| *count > 0)
        {
            let phase = ARCHIVE_PHASES[index];
            if phase != JobPhase::Executing {
                // Plans and checks can repeat and can finish before another
                // worker starts writing. The execution count has a different unit.
                value.phase = phase;
                value.completed = None;
                value.total = None;
            }
        }
        Some(value)
    }

    pub fn set_progress(
        &self,
        job_id: &str,
        phase: JobPhase,
        completed: Option<i64>,
        total: Option<i64>,
    ) {
        let value = JobProgress {
            phase,
            completed,
            total,
            paused: false,
        };
        let mut jobs = self.progress.lock().unwrap();
        if let Some(progress) = jobs.get_mut(job_id) {
            progress.value = value;
        } else {
            jobs.insert(
                job_id.to_owned(),
                LiveProgress {
                    value,
                    archive_workers: [0; ARCHIVE_PHASES.len()],
                },
            );
        }
    }

    pub fn advance_progress(&self, job_id: &str, amount: i64) {
        if let Some(progress) = self.progress.lock().unwrap().get_mut(job_id)
            && let Some(completed) = &mut progress.value.completed
        {
            *completed = completed.saturating_add(amount);
        }
    }

    pub fn clear_progress(&self, job_id: &str) {
        self.progress.lock().unwrap().remove(job_id);
    }

    pub(super) fn set_progress_paused(&self, job_id: &str, paused: bool) {
        if let Some(progress) = self.progress.lock().unwrap().get_mut(job_id) {
            progress.value.paused = paused;
        }
    }

    pub(super) fn pause_progress<'a>(&'a self, job_id: &'a str) -> ProgressPause<'a> {
        self.set_progress_paused(job_id, true);
        ProgressPause {
            telemetry: self,
            job_id,
        }
    }

    /// Archive workers may simultaneously plan, check, and publish. Count
    /// their active phases so a planning worker cannot mask an active write.
    pub(super) fn archive_phase<'a>(
        &'a self,
        job_id: &'a str,
        phase: JobPhase,
    ) -> Option<ArchivePhase<'a>> {
        let index = ARCHIVE_PHASES.iter().position(|&entry| entry == phase)?;
        let mut jobs = self.progress.lock().unwrap();
        let progress = jobs.get_mut(job_id)?;
        if progress.value.phase != JobPhase::Executing {
            return None;
        }
        progress.archive_workers[index] += 1;
        Some(ArchivePhase {
            telemetry: self,
            job_id,
            index,
        })
    }

    pub fn track(&self, job_id: &str, path: &str) -> Track {
        Track {
            telemetry: self.clone(),
            job_id: job_id.into(),
            path: path.into(),
        }
    }

    pub async fn snapshot(&self, job_id: &str) -> Result<Option<JobStatistics>> {
        // Check before opening the SQL snapshot. A completion racing this
        // read will either be in the snapshot or trigger one more refresh.
        let pending = self.live.lock().unwrap().measurements.contains_key(job_id);
        self.flush_usage(job_id).await;
        let Some(mut stats) = self.store.job_statistics(job_id, now_ms()).await? else {
            return Ok(None);
        };
        stats.stats_pending = pending;
        if stats.finished_at.is_none() {
            stats.provider_waiting = self.provider_waits(job_id);
        }
        Ok(Some(stats))
    }

    pub(super) async fn flush_usage(&self, job_id: &str) {
        let outstanding = self
            .usage
            .lock()
            .unwrap()
            .get(job_id)
            .map(|job| (job.written.subscribe(), job.submitted));
        if let Some((mut written, submitted)) = outstanding {
            let _ = written.wait_for(|count| *count >= submitted).await;
        }
    }

    pub(super) async fn grouped_album(&self, id: &str, directory: &str) {
        if let Err(error) = self.store.record_processed_album(id, directory).await {
            tracing::warn!(job = %id, %error, "could not count verified album directory");
            self.incomplete(id).await;
        }
    }

    async fn incomplete(&self, id: &str) {
        if let Err(error) = self.store.mark_usage_incomplete(id).await {
            tracing::warn!(job = %id, %error, "could not mark incomplete statistics");
        }
    }

    async fn write_usage(&self, id: String) {
        loop {
            let (deltas, submitted) = {
                let mut jobs = self.usage.lock().unwrap();
                let job = jobs.get_mut(&id).unwrap();
                (std::mem::take(&mut job.deltas), job.submitted)
            };
            for (provider, delta) in deltas {
                if let Err(error) = self.store.record_source_usage(&id, provider, delta).await {
                    tracing::warn!(job = %id, %error, ?provider, "could not record source usage");
                    self.incomplete(&id).await;
                }
            }
            let mut jobs = self.usage.lock().unwrap();
            let job = jobs.get(&id).unwrap();
            job.written.send_replace(submitted);
            if job.deltas.is_empty() {
                jobs.remove(&id);
                return;
            }
        }
    }

    pub(super) fn provider_waits(&self, job_id: &str) -> Vec<ProviderWaiting> {
        let mut pending = Vec::new();
        let now = Instant::now();
        let live = self.live.lock().unwrap();
        if let Some(waits) = live.jobs.get(job_id) {
            for (&provider, files) in waits {
                let mut result = ProviderWaiting {
                    provider,
                    resume_at: 0,
                    count: 0,
                    paths: Vec::new(),
                };
                for (path, waits) in files {
                    if let Some(deadline) = waits
                        .values()
                        .filter(|deadline| deadline.instant.is_none_or(|instant| instant > now))
                        .map(|deadline| deadline.unix_ms)
                        .max()
                    {
                        result.resume_at = result.resume_at.max(deadline);
                        result.count += 1;
                        if result.paths.len() < PATH_SAMPLE_LIMIT {
                            result.paths.push(path.clone());
                        }
                    }
                }
                if result.resume_at > 0 {
                    pending.push(result);
                }
            }
        }
        pending
    }
}

tokio::task_local! {
    static TRACK: Track;
    static DISPATCH_SLOT: Arc<DispatchSlot>;
    pub(super) static INTERVAL_WAITS: watch::Sender<usize>;
}

pub(super) struct DispatchSlot {
    lanes: Arc<Semaphore>,
    state: Mutex<SlotState>,
    acquired: Notify,
}

struct SlotState {
    permit: Option<OwnedSemaphorePermit>,
    active_http: usize,
    parked_http: usize,
}

#[cfg(test)]
pub(super) async fn dispatch_slot<F: Future>(
    lanes: Arc<Semaphore>,
    permit: OwnedSemaphorePermit,
    future: F,
) -> F::Output {
    DispatchSlot::new(lanes, permit).scope(future).await
}

impl DispatchSlot {
    pub(super) fn new(lanes: Arc<Semaphore>, permit: OwnedSemaphorePermit) -> Arc<Self> {
        Arc::new(Self {
            lanes,
            state: Mutex::new(SlotState {
                permit: Some(permit),
                active_http: 0,
                parked_http: 0,
            }),
            acquired: Notify::new(),
        })
    }

    pub(super) async fn scope<F: Future>(self: Arc<Self>, future: F) -> F::Output {
        DISPATCH_SLOT.scope(self, future).await
    }

    pub(super) fn http_parked(&self, branches: usize) -> bool {
        let state = self.state.lock().unwrap();
        state.active_http == 0 && state.parked_http >= branches && state.permit.is_none()
    }

    pub(super) fn release_current() {
        let _ = DISPATCH_SLOT.try_with(|slot| {
            let mut state = slot.state.lock().unwrap();
            debug_assert_eq!(state.active_http, 0);
            state.permit = None;
        });
    }

    async fn acquire(&self) {
        loop {
            let acquired = self.acquired.notified();
            if self.state.lock().unwrap().permit.is_some() {
                return;
            }
            tokio::select! {
                permit = self.lanes.clone().acquire_owned() => {
                    let permit = permit.expect("dispatch lanes stay open");
                    let mut state = self.state.lock().unwrap();
                    if state.permit.is_none() {
                        state.permit = Some(permit);
                        self.acquired.notify_waiters();
                    }
                    return;
                }
                _ = acquired => {}
            }
        }
    }
}

/// A file may fetch artwork and lyrics concurrently. Release its single
/// worker permit only when every outstanding HTTP branch has parked.
pub(crate) struct HttpAdmission {
    slot: Option<Arc<DispatchSlot>>,
    parked: bool,
}

struct IntervalWait(watch::Sender<usize>);

impl Drop for IntervalWait {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl HttpAdmission {
    pub(crate) async fn start() -> Self {
        let slot = DISPATCH_SLOT.try_with(Arc::clone).ok();
        let admission = Self {
            slot,
            parked: false,
        };
        if let Some(slot) = &admission.slot {
            slot.state.lock().unwrap().active_http += 1;
            slot.acquire().await;
        }
        admission
    }

    pub(crate) async fn wait<F: Future>(&mut self, wait: F) -> F::Output {
        if let Some(slot) = &self.slot {
            let mut state = slot.state.lock().unwrap();
            state.active_http -= 1;
            state.parked_http += 1;
            self.parked = true;
            if state.active_http == 0 {
                state.permit = None;
            }
        }
        let output = wait.await;
        if let Some(slot) = &self.slot {
            {
                let mut state = slot.state.lock().unwrap();
                state.parked_http -= 1;
                state.active_http += 1;
                self.parked = false;
            }
            slot.acquire().await;
        }
        output
    }

    pub(crate) async fn wait_interval<F: Future>(&mut self, wait: F) -> F::Output {
        let _wait = INTERVAL_WAITS.try_with(|waits| {
            waits.send_modify(|count| *count += 1);
            IntervalWait(waits.clone())
        });
        self.wait(wait).await
    }
}

impl Drop for HttpAdmission {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            let mut state = slot.state.lock().unwrap();
            if self.parked {
                state.parked_http -= 1;
            } else {
                state.active_http -= 1;
                if state.active_http == 0 && state.parked_http > 0 {
                    state.permit = None;
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct Track {
    telemetry: Telemetry,
    job_id: String,
    path: String,
}

impl Track {
    pub async fn start(&self) -> Result<()> {
        self.telemetry
            .store
            .start_file_statistics(&self.job_id, &self.path, now_ms())
            .await
    }

    pub async fn finish(&self) -> Result<()> {
        self.telemetry
            .store
            .finish_file_statistics(&self.job_id, &self.path, now_ms())
            .await
    }

    pub async fn begin_file_wait(&self) -> Result<()> {
        self.telemetry
            .store
            .begin_file_wait(&self.job_id, &self.path, now_ms())
            .await
    }

    pub async fn end_file_wait(&self) -> Result<()> {
        self.telemetry
            .store
            .end_file_wait(&self.job_id, &self.path, now_ms())
            .await
    }

    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        let output = TRACK.scope(self.clone(), future).await;
        self.telemetry.flush_usage(&self.job_id).await;
        output
    }

    pub async fn stage<F: Future>(&self, stage: Stage, future: F) -> F::Output {
        let started = Instant::now();
        let output = future.await;
        let elapsed = millis(started.elapsed());
        if let Err(error) = self
            .telemetry
            .store
            .record_stage(&self.job_id, stage, elapsed)
            .await
        {
            tracing::warn!(job = %self.job_id, %error, ?stage, "could not record job stage");
        }
        output
    }

    fn register(&self, provider: Provider, deadline: Deadline) -> WaitGuard {
        let mut live = self.telemetry.live.lock().unwrap();
        live.sequence += 1;
        let id = live.sequence;
        live.jobs
            .entry(self.job_id.clone())
            .or_default()
            .entry(provider)
            .or_default()
            .entry(self.path.clone())
            .or_default()
            .insert(id, deadline);
        WaitGuard {
            track: self.clone(),
            provider,
            id,
        }
    }

    async fn record_request(
        &self,
        provider: Provider,
        elapsed: i64,
        at: i64,
        outcome: RequestOutcome,
    ) {
        if let Err(error) = self
            .telemetry
            .store
            .record_provider_request(&self.job_id, &self.path, provider, elapsed, at, outcome)
            .await
        {
            tracing::warn!(job = %self.job_id, %error, ?provider, "could not record provider request");
            self.telemetry.incomplete(&self.job_id).await;
        }
    }

    async fn record_rate_wait(&self, provider: Provider, elapsed: i64) {
        if let Err(error) = self
            .telemetry
            .store
            .record_provider_wait(&self.job_id, provider, elapsed)
            .await
        {
            tracing::warn!(job = %self.job_id, %error, ?provider, "could not record provider wait");
            self.telemetry.incomplete(&self.job_id).await;
        }
    }
}

pub(crate) fn tracked() -> bool {
    TRACK.try_with(|_| ()).is_ok()
}

/// Account at the actual consumer, before an album's decision is attached
/// to its tracks. Never wait for SQL under a flight or provider lock.
pub(crate) fn source_usage(provider: Provider, usage: SourceUsage) {
    let _ = TRACK.try_with(|track| {
        let mut jobs = track.telemetry.usage.lock().unwrap();
        let job = jobs.entry(track.job_id.clone()).or_default();
        let delta = job.deltas.entry(provider).or_default();
        delta.network_requests += usage.network_requests;
        delta.cache_hits += usage.cache_hits;
        delta.shared_requests += usage.shared_requests;
        delta.associations += usage.associations;
        job.submitted += 1;
        if job.submitted == 1 {
            let telemetry = track.telemetry.clone();
            let id = track.job_id.clone();
            tokio::spawn(async move { telemetry.write_usage(id).await });
        }
    });
}

struct WaitGuard {
    track: Track,
    provider: Provider,
    id: u64,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut live = self.track.telemetry.live.lock().unwrap();
        let job = live.jobs.get_mut(&self.track.job_id).unwrap();
        let files = job.get_mut(&self.provider).unwrap();
        let path = files.get_mut(&self.track.path).unwrap();
        path.remove(&self.id);
        if path.is_empty() {
            files.remove(&self.track.path);
        }
        if files.is_empty() {
            job.remove(&self.provider);
        }
        if job.is_empty() {
            live.jobs.remove(&self.track.job_id);
        }
    }
}

/// A shared HTTP exchange may outlive its original job. Keep the job visible
/// to refreshers until the measurement's database write has completed.
struct Measurement {
    track: Track,
}

impl Measurement {
    fn start() -> Option<Self> {
        let track = TRACK.try_with(Clone::clone).ok()?;
        {
            let mut live = track.telemetry.live.lock().unwrap();
            *live.measurements.entry(track.job_id.clone()).or_default() += 1;
        }
        Some(Self { track })
    }
}

impl Drop for Measurement {
    fn drop(&mut self) {
        let mut live = self.track.telemetry.live.lock().unwrap();
        let count = live.measurements.get_mut(&self.track.job_id).unwrap();
        *count -= 1;
        if *count == 0 {
            live.measurements.remove(&self.track.job_id);
        }
    }
}

pub(crate) struct RateWait {
    measurement: Option<Measurement>,
    provider: Provider,
    started: Instant,
    visible: Option<WaitGuard>,
}

impl RateWait {
    pub(crate) fn start(provider: Provider) -> Self {
        Self {
            measurement: Measurement::start(),
            provider,
            started: Instant::now(),
            visible: None,
        }
    }

    pub(crate) fn show(&mut self, deadline: Deadline) {
        self.visible = self
            .measurement
            .as_ref()
            .map(|measurement| measurement.track.register(self.provider, deadline));
    }

    pub(crate) fn hide(&mut self) {
        self.visible = None;
    }

    // Start recording before HTTP dispatch, without awaiting a database
    // connection while holding the provider's request gate.
    pub(crate) fn finish(mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.persist()
    }

    fn persist(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.hide();
        let elapsed = millis(self.started.elapsed());
        let measurement = self.measurement.take().filter(|_| elapsed > 0)?;
        let provider = self.provider;
        spawn_if_runtime(async move {
            measurement.track.record_rate_wait(provider, elapsed).await;
        })
    }
}

impl Drop for RateWait {
    fn drop(&mut self) {
        self.persist();
    }
}

pub(crate) struct RequestTimer {
    measurement: Option<Measurement>,
    provider: Provider,
    started: Instant,
}

impl RequestTimer {
    pub(crate) fn start(provider: Provider) -> Self {
        // The sender may be cancelled while another job finishes the shared
        // exchange. Charge the wire attempt now and time its response separately.
        source_usage(
            provider,
            SourceUsage {
                network_requests: 1,
                ..SourceUsage::default()
            },
        );
        Self {
            measurement: Measurement::start(),
            provider,
            started: Instant::now(),
        }
    }

    pub(crate) async fn finish(mut self, outcome: RequestOutcome) {
        if let Some(record) = self.persist(outcome) {
            let _ = record.await;
        }
    }

    fn persist(&mut self, outcome: RequestOutcome) -> Option<tokio::task::JoinHandle<()>> {
        let measurement = self.measurement.take()?;
        let elapsed = millis(self.started.elapsed());
        let provider = self.provider;
        let at = now_ms();
        let (done, next) = oneshot::channel();
        let previous = measurement.track.telemetry.request_tails[provider as usize]
            .lock()
            .unwrap()
            .replace(next);
        // Reserve the write order synchronously when the attempt ends so an
        // out-of-order pool checkout cannot corrupt consecutive error counts.
        spawn_if_runtime(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            measurement
                .track
                .record_request(provider, elapsed, at, outcome)
                .await;
            let _ = done.send(());
        })
    }
}

impl Drop for RequestTimer {
    fn drop(&mut self) {
        self.persist(RequestOutcome::Cancelled);
    }
}

fn spawn_if_runtime(
    work: impl Future<Output = ()> + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    Some(tokio::runtime::Handle::try_current().ok()?.spawn(work))
}

pub(crate) fn now_ms() -> i64 {
    millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

pub(crate) fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn archive_progress_reflects_overlapping_worker_phases() -> Result<()> {
        let telemetry = Telemetry::new(Store::connect("sqlite::memory:").await?);
        telemetry.set_progress("archive", JobPhase::Executing, Some(0), Some(3));
        let planning = telemetry.archive_phase("archive", JobPhase::PlanningArchive);
        let checking = telemetry.archive_phase("archive", JobPhase::CheckingConflicts);
        let executing = telemetry.archive_phase("archive", JobPhase::Executing);
        telemetry.advance_progress("archive", 1);
        let progress = telemetry.job_progress("archive").unwrap();
        assert_eq!(progress.phase, JobPhase::Executing);
        assert_eq!((progress.completed, progress.total), (Some(1), Some(3)));

        drop(executing);
        let progress = telemetry.job_progress("archive").unwrap();
        assert_eq!(progress.phase, JobPhase::CheckingConflicts);
        assert_eq!((progress.completed, progress.total), (None, None));
        drop(checking);
        assert_eq!(
            telemetry.job_progress("archive").unwrap().phase,
            JobPhase::PlanningArchive
        );
        drop(planning);
        assert_eq!(
            telemetry.job_progress("archive").unwrap().completed,
            Some(1)
        );
        telemetry.clear_progress("archive");
        assert!(telemetry.job_progress("archive").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_finished_http_branch_does_not_hold_the_slot_for_its_parked_sibling() {
        let lanes = Arc::new(Semaphore::new(1));
        let permit = lanes.clone().acquire_owned().await.unwrap();
        let slot = DispatchSlot::new(lanes.clone(), permit);
        let (short_done, finished) = oneshot::channel();
        let (resume_long, long_started) = oneshot::channel();
        let task = tokio::spawn(slot.clone().scope(async move {
            tokio::join!(
                async move {
                    let mut admission = HttpAdmission::start().await;
                    admission
                        .wait(tokio::time::sleep(Duration::from_millis(30)))
                        .await;
                    drop(admission);
                    short_done.send(()).unwrap();
                },
                async move {
                    let mut admission = HttpAdmission::start().await;
                    resume_long.send(()).unwrap();
                    admission.wait(std::future::pending::<()>()).await;
                }
            );
        }));
        timeout(Duration::from_secs(2), long_started)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(2), finished)
            .await
            .unwrap()
            .unwrap();
        let next_file = timeout(Duration::from_secs(2), lanes.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(!task.is_finished());
        assert!(slot.http_parked(1));
        assert!(!slot.http_parked(2));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(next_file);
        assert_eq!(lanes.available_permits(), 1);
    }
}
