use std::{
    collections::HashMap,
    fmt,
    path::Path,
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
}

impl Activity {
    fn observe(
        &self,
        job: &str,
        path: &str,
        album: bool,
        snapshot: Snapshot,
        delay: Duration,
    ) -> Gate {
        if delay.is_zero() {
            return if snapshot.unavailable() {
                Gate::Busy
            } else {
                Gate::Ready
            };
        }
        self.waiting
            .lock()
            .expect("activity observations")
            .entry(job.to_owned())
            .or_default()
            .entry((path.to_owned(), album))
            .or_default()
            .observe(snapshot, Instant::now(), delay)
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
        let mut waiting = self.waiting.lock().expect("activity observations");
        for paths in waiting.values_mut() {
            for state in paths.values_mut() {
                for change in &changes {
                    state.record_own_change(
                        &change.path,
                        change.before.as_ref(),
                        change.after.as_ref(),
                    );
                }
            }
        }
    }

    pub(super) fn forget_path(&self, job: &str, path: &str, album: bool) {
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
    pub(super) async fn grace_status(&self, job: &Job, path: &str, album: bool) -> Result<Gate> {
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
