use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::task::spawn_blocking;

use super::Application;
use crate::{
    domain::jobs::Job,
    infrastructure::filesystem::{
        FileIdentity,
        activity::{self, Gate, Grace, Scope, Snapshot, WriteEvidence},
    },
};

type JobActivity = HashMap<(String, bool), Grace>;
type BusyFiles = HashMap<String, HashMap<PathBuf, Instant>>;
type WatchChanges = HashMap<std::path::PathBuf, (Instant, Option<activity::EntryStamp>)>;
const WATCH_CHANGE_LIMIT: usize = 8192;
const WATCH_CHANGE_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct ObservationError(anyhow::Error);

impl fmt::Display for ObservationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "observe filesystem activity: {}", self.0)
    }
}

impl std::error::Error for ObservationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

#[derive(Clone, Default)]
pub(super) struct Activity {
    waiting: Arc<Mutex<HashMap<String, JobActivity>>>,
    busy: Arc<Mutex<HashMap<String, BusyFiles>>>,
    watch_changes: Arc<Mutex<WatchChanges>>,
}

impl Activity {
    fn observe(
        &self,
        job: &str,
        path: &str,
        album: bool,
        snapshot: Snapshot,
        delay: Duration,
    ) -> (Gate, BTreeSet<PathBuf>, Duration) {
        if delay.is_zero() {
            let gate = if snapshot.unavailable() {
                Gate::Busy
            } else {
                Gate::Ready
            };
            return (gate, snapshot.blockers(), Duration::ZERO);
        }
        let mut waiting = self.waiting.lock().expect("activity observations");
        let state = waiting
            .entry(job.to_owned())
            .or_default()
            .entry((path.to_owned(), album))
            .or_default();
        let now = Instant::now();
        let (paths, elapsed) = state.external_activity(&snapshot, now, delay);
        (state.observe(snapshot, now, delay), paths, elapsed)
    }

    pub(super) fn busy_for(
        &self,
        job: &str,
        input: &str,
        paths: &BTreeSet<PathBuf>,
        now: Instant,
    ) -> Duration {
        let mut jobs = self.busy.lock().expect("file busy timers");
        let files = jobs.entry(job.to_owned()).or_default();
        let starts = files.entry(input.to_owned()).or_default();
        starts.retain(|path, _| paths.contains(path));
        let mut first = now;
        for path in paths {
            first = first.min(*starts.entry(path.clone()).or_insert(now));
        }
        now.saturating_duration_since(first)
    }

    pub(super) fn reset_busy(&self, job: &str, input: &str) {
        if let Some(files) = self.busy.lock().expect("file busy timers").get_mut(job) {
            files.remove(input);
        }
    }

    pub(super) fn exclude_lookup(&self, job: &str, input: &str, elapsed: Duration) {
        if let Some(starts) = self
            .busy
            .lock()
            .expect("file busy timers")
            .get_mut(job)
            .and_then(|files| files.get_mut(input))
        {
            for start in starts.values_mut() {
                *start += elapsed;
            }
        }
    }

    pub(super) fn deletion_wait_count(&self, operation: &str) -> i64 {
        self.busy
            .lock()
            .expect("file busy timers")
            .get(operation)
            .and_then(|inputs| inputs.get(operation))
            .map_or(0, |paths| paths.len() as i64)
    }

    pub(super) fn note_file_busy(&self, job: &str, path: &str, now: Instant) {
        self.busy_for(job, path, &BTreeSet::from([PathBuf::from(path)]), now);
    }

    pub(super) fn observed_wait_count(&self, job: &str) -> i64 {
        self.busy
            .lock()
            .expect("file busy timers")
            .get(job)
            .map_or(0, |inputs| {
                inputs.values().map(HashMap::len).sum::<usize>() as i64
            })
    }

    pub(super) fn restore_busy(&self, job: &str, input: &str, elapsed: Duration) {
        let Some(start) = Instant::now().checked_sub(elapsed) else {
            return;
        };
        self.busy
            .lock()
            .expect("file busy timers")
            .entry(job.to_owned())
            .or_default()
            .entry(input.to_owned())
            .or_insert_with(|| HashMap::from([(input.into(), start)]));
    }

    pub(super) fn record_own(&self, root: &Path, evidence: WriteEvidence) {
        self.record_confirmed(root, evidence, None);
    }

    pub(super) fn record_replacement(
        &self,
        root: &Path,
        evidence: WriteEvidence,
        identity: &FileIdentity,
    ) {
        self.record_confirmed(root, evidence, Some(identity));
    }

    fn record_confirmed(
        &self,
        root: &Path,
        evidence: WriteEvidence,
        replacement: Option<&FileIdentity>,
    ) {
        let Ok(changes) = evidence.confirmed(root, replacement) else {
            return;
        };
        self.record_changes(&changes);
    }

    pub(super) fn record_entry(
        &self,
        path: &str,
        before: Option<activity::EntryStamp>,
        after: Option<activity::EntryStamp>,
    ) {
        self.record_changes(&[activity::OwnChange {
            path: path.into(),
            before,
            after,
        }]);
    }

    fn record_changes(&self, changes: &[activity::OwnChange]) {
        {
            let mut recent = self.watch_changes.lock().expect("watch activity");
            let now = Instant::now();
            if recent.len().saturating_add(changes.len()) > WATCH_CHANGE_LIMIT {
                recent.retain(|_, (time, _)| now.duration_since(*time) <= WATCH_CHANGE_INTERVAL);
            }
            if recent.len().saturating_add(changes.len()) > WATCH_CHANGE_LIMIT {
                recent.clear();
            }
            for change in changes.iter().take(WATCH_CHANGE_LIMIT) {
                recent.insert(change.path.clone(), (now, change.after.clone()));
            }
        }
        let mut waiting = self.waiting.lock().expect("activity observations");
        for paths in waiting.values_mut() {
            for state in paths.values_mut() {
                for change in changes {
                    state.record_own_change(
                        &change.path,
                        change.before.as_ref(),
                        change.after.as_ref(),
                    );
                }
            }
        }
    }

    pub(super) fn is_own_watch_change(
        &self,
        path: &str,
        stamp: &Option<activity::EntryStamp>,
        at: Instant,
    ) -> bool {
        let recorded = self
            .watch_changes
            .lock()
            .expect("watch activity")
            .get(Path::new(path))
            .cloned();
        let Some((recorded_at, expected)) = recorded else {
            return false;
        };
        let age = at
            .saturating_duration_since(recorded_at)
            .max(recorded_at.saturating_duration_since(at));
        age <= WATCH_CHANGE_INTERVAL && stamp == &expected
    }

    pub(super) fn forget_path(&self, job: &str, path: &str, album: bool) {
        self.reset_busy(job, path);
        if let Some(paths) = self
            .waiting
            .lock()
            .expect("activity observations")
            .get_mut(job)
        {
            paths.remove(&(path.to_owned(), album));
        }
    }

    pub(super) fn forget_job(&self, job: &str) {
        self.busy.lock().expect("file busy timers").remove(job);
        self.waiting
            .lock()
            .expect("activity observations")
            .remove(job);
    }
}

impl Application {
    /// The move adapter classifies permanent filesystem errors using its
    /// existing per-item outcome and recovery rules.
    pub(super) async fn check_commit_grace(
        &self,
        job: &Job,
        path: &str,
        album: bool,
    ) -> Result<()> {
        match self.check_grace(job, path, album).await {
            Err(error) if error.is::<ObservationError>() => Ok(()),
            result => result,
        }
    }

    /// For album moves, pass the complete source album directory.
    pub(super) async fn grace_status(
        &self,
        job: &Job,
        path: &str,
        album: bool,
    ) -> Result<(Gate, BTreeSet<PathBuf>, Duration)> {
        let delay = Duration::from_secs(self.source_grace_seconds(job, path).await?.unwrap_or(0));
        let root = self.root.clone();
        let relative = path.to_owned();
        let observed = spawn_blocking(move || {
            activity::snapshot(
                &root,
                if album {
                    Scope::Album(&relative)
                } else {
                    Scope::Track(&relative)
                },
            )
        })
        .await?
        .map_err(ObservationError)?;
        Ok(self.activity.observe(&job.id, path, album, observed, delay))
    }
}
