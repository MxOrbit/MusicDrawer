use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot},
    time::Instant,
};

pub(crate) use crate::infrastructure::storage::RequestOutcome;
pub use crate::infrastructure::storage::Stage;
use crate::{
    domain::stats::{JobStatistics, PATH_SAMPLE_LIMIT, Provider, ProviderWaiting},
    infrastructure::storage::Store,
};

#[derive(Clone)]
pub struct Telemetry {
    store: Store,
    live: Arc<Mutex<LiveWaits>>,
    request_tails: Arc<[RequestTail; Provider::COUNT]>,
}

// All paths are kept internally for exact counts. Only a bounded sample is
// copied into snapshots. WaitGuard unregisters even when a lookup is cancelled.
#[derive(Default)]
struct LiveWaits {
    sequence: u64,
    jobs: BTreeMap<String, JobWaits>,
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
            request_tails: Arc::default(),
        }
    }

    pub fn track(&self, job_id: &str, path: &str) -> Track {
        Track {
            telemetry: self.clone(),
            job_id: job_id.into(),
            path: path.into(),
        }
    }

    pub async fn snapshot(&self, job_id: &str) -> Result<Option<JobStatistics>> {
        let Some(mut stats) = self.store.job_statistics(job_id, now_ms()).await? else {
            return Ok(None);
        };
        if stats.finished_at.is_none() {
            stats.provider_waiting = self.provider_waits(job_id);
        }
        Ok(Some(stats))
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
                if result.count > 0 {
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
}

struct DispatchSlot {
    lanes: Arc<Semaphore>,
    state: Mutex<SlotState>,
    acquired: Notify,
}

struct SlotState {
    permit: Option<OwnedSemaphorePermit>,
    active_http: usize,
    parked_http: usize,
}

pub(super) async fn dispatch_slot<F: Future>(
    lanes: Arc<Semaphore>,
    permit: OwnedSemaphorePermit,
    future: F,
) -> F::Output {
    DISPATCH_SLOT
        .scope(
            Arc::new(DispatchSlot {
                lanes,
                state: Mutex::new(SlotState {
                    permit: Some(permit),
                    active_http: 0,
                    parked_http: 0,
                }),
                acquired: Notify::new(),
            }),
            future,
        )
        .await
}

impl DispatchSlot {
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
        TRACK.scope(self.clone(), future).await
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
        self,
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
        }
    }

    async fn record_rate_wait(self, provider: Provider, elapsed: i64) {
        if let Err(error) = self
            .telemetry
            .store
            .record_provider_wait(&self.job_id, provider, elapsed)
            .await
        {
            tracing::warn!(job = %self.job_id, %error, ?provider, "could not record provider wait");
        }
    }
}

pub(crate) fn tracked() -> bool {
    TRACK.try_with(|_| ()).is_ok()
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

pub(crate) struct RateWait {
    track: Option<Track>,
    provider: Provider,
    started: Instant,
    visible: Option<WaitGuard>,
}

impl RateWait {
    pub(crate) fn start(provider: Provider) -> Self {
        Self {
            track: TRACK.try_with(Clone::clone).ok(),
            provider,
            started: Instant::now(),
            visible: None,
        }
    }

    pub(crate) fn show(&mut self, deadline: Deadline) {
        self.visible = self
            .track
            .as_ref()
            .map(|track| track.register(self.provider, deadline));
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
        let track = self.track.take().filter(|_| elapsed > 0)?;
        spawn_if_runtime(track.record_rate_wait(self.provider, elapsed))
    }
}

impl Drop for RateWait {
    fn drop(&mut self) {
        self.persist();
    }
}

pub(crate) struct RequestTimer {
    track: Option<Track>,
    provider: Provider,
    started: Instant,
}

impl RequestTimer {
    pub(crate) fn start(provider: Provider) -> Self {
        Self {
            track: TRACK.try_with(Clone::clone).ok(),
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
        let track = self.track.take()?;
        let elapsed = millis(self.started.elapsed());
        let provider = self.provider;
        let at = now_ms();
        let (done, next) = oneshot::channel();
        let previous = track.telemetry.request_tails[provider as usize]
            .lock()
            .unwrap()
            .replace(next);
        // Reserve the write order synchronously when the attempt ends so an
        // out-of-order pool checkout cannot corrupt consecutive error counts.
        spawn_if_runtime(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            track.record_request(provider, elapsed, at, outcome).await;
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
    async fn a_finished_http_branch_does_not_hold_the_slot_for_its_parked_sibling() {
        let lanes = Arc::new(Semaphore::new(1));
        let permit = lanes.clone().acquire_owned().await.unwrap();
        let (short_done, finished) = oneshot::channel();
        let (resume_long, long_started) = oneshot::channel();
        let task = tokio::spawn(dispatch_slot(lanes.clone(), permit, async move {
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
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(next_file);
        assert_eq!(lanes.available_permits(), 1);
    }
}
