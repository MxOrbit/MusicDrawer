use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    convert::Infallible,
    fmt,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

use crate::{
    CancelScope, CancellationStorage, Dependency, Dispatch, Readiness, Report, Status, Storage,
    Timestamp, Work, WorkId, WorkSpec,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphError {
    Duplicate(WorkId),
    Missing(WorkId),
    Cycle(WorkId),
    DiscoveryClosed(WorkId),
    CancelledScope(WorkId),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate(id) => write!(f, "Work already exists: {id:?}"),
            Self::Missing(id) => write!(f, "Missing work: {id:?}"),
            Self::Cycle(id) => write!(f, "Work has a cyclic dependency: {id:?}"),
            Self::DiscoveryClosed(id) => write!(f, "Dependency discovery is closed: {id:?}"),
            Self::CancelledScope(id) => write!(f, "Work belongs to a cancelled scope: {id:?}"),
        }
    }
}

impl std::error::Error for GraphError {}

/// In-process storage for independent execution and testing. All transitions
/// share a short lock and the executor always runs outside it.
#[derive(Clone, Default)]
pub struct MemoryStore {
    state: Arc<Mutex<State>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Snapshot {
    work: Vec<Work>,
    next_index: usize,
    round_end: usize,
    signals: BTreeMap<String, u64>,
    cancelled_runs: BTreeSet<String>,
    cancelled_steps: BTreeSet<(String, String)>,
}

#[derive(Default)]
struct State {
    snapshot: Snapshot,
    index: BTreeMap<WorkId, usize>,
}

impl MemoryStore {
    /// Insert a batch atomically. Dependencies can name an existing item or
    /// an item declared anywhere in this batch.
    pub fn submit(&self, specs: Vec<WorkSpec>) -> Result<(), GraphError> {
        let mut state = self.state.lock().unwrap();
        validate_graph(state.snapshot.work.iter().map(Work::spec).chain(&specs))?;
        for spec in &specs {
            if state.snapshot.cancelled_runs.contains(&spec.id.run)
                || state
                    .snapshot
                    .cancelled_steps
                    .contains(&(spec.id.run.clone(), spec.id.step.clone()))
            {
                return Err(GraphError::CancelledScope(spec.id.clone()));
            }
        }
        for spec in specs {
            let index = state.snapshot.work.len();
            state.index.insert(spec.id.clone(), index);
            state.snapshot.work.push(Work::new(spec));
        }
        Ok(())
    }

    pub fn extend_dependencies(
        &self,
        id: &WorkId,
        dependencies: Vec<Dependency>,
        seal: bool,
        now: Timestamp,
    ) -> Result<(), GraphError> {
        let mut state = self.state.lock().unwrap();
        let index = state
            .index
            .get(id)
            .copied()
            .ok_or_else(|| GraphError::Missing(id.clone()))?;
        let work = &state.snapshot.work[index];
        if !work.discovery_open(now) {
            return Err(GraphError::DiscoveryClosed(id.clone()));
        }
        let mut spec = work.spec().clone();
        spec.dependencies.extend(dependencies);
        if seal {
            spec.discovery_deadline = None;
        }
        validate_graph(
            state
                .snapshot
                .work
                .iter()
                .enumerate()
                .map(|(i, work)| if i == index { &spec } else { work.spec() }),
        )?;
        state.snapshot.work[index].replace_spec(spec);
        Ok(())
    }

    pub fn get(&self, id: &WorkId) -> Option<Work> {
        self.state.lock().unwrap().work(id).cloned()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().snapshot.clone()
    }

    pub fn restore(snapshot: Snapshot) -> Result<Self, GraphError> {
        validate_graph(snapshot.work.iter().map(Work::spec))?;
        let index = snapshot
            .work
            .iter()
            .enumerate()
            .map(|(index, work)| (work.spec().id.clone(), index))
            .collect();
        Ok(Self {
            state: Arc::new(Mutex::new(State { snapshot, index })),
        })
    }

    pub fn signal_version(&self, key: &str) -> u64 {
        self.state.lock().unwrap().signal_version(key)
    }

    /// Record the change before notifying the caller's dispatch loop.
    pub fn signal(&self, key: &str) {
        let mut state = self.state.lock().unwrap();
        let version = state.snapshot.signals.entry(key.to_owned()).or_default();
        *version = version.saturating_add(1);
    }
}

impl Storage for MemoryStore {
    type Error = Infallible;

    async fn claim_next(
        &self,
        now: Timestamp,
        slots: NonZeroUsize,
    ) -> Result<Dispatch, Self::Error> {
        Ok(self.state.lock().unwrap().claim_next(now, slots))
    }

    async fn complete(
        &self,
        report: &Report,
        now: Timestamp,
        jitter_sample: u64,
    ) -> Result<bool, Self::Error> {
        let mut state = self.state.lock().unwrap();
        let Some(&index) = state.index.get(report.claim().id()) else {
            return Ok(false);
        };
        Ok(state.snapshot.work[index].complete(report, now, jitter_sample))
    }
}

impl CancellationStorage for MemoryStore {
    async fn cancel(&self, scope: &CancelScope) -> Result<Vec<WorkId>, Self::Error> {
        let mut state = self.state.lock().unwrap();
        match scope {
            CancelScope::Run(run) => {
                state.snapshot.cancelled_runs.insert(run.clone());
            }
            CancelScope::Step { run, step } => {
                state
                    .snapshot
                    .cancelled_steps
                    .insert((run.clone(), step.clone()));
            }
            CancelScope::Work(_) => {}
        }
        let mut active = Vec::new();
        for work in &mut state.snapshot.work {
            if scope.contains(&work.spec().id) && work.request_cancel() {
                active.push(work.spec().id.clone());
            }
        }
        Ok(active)
    }
}

impl State {
    fn work(&self, id: &WorkId) -> Option<&Work> {
        self.index.get(id).map(|&index| &self.snapshot.work[index])
    }

    fn signal_version(&self, key: &str) -> u64 {
        self.snapshot.signals.get(key).copied().unwrap_or_default()
    }

    fn claim_next(&mut self, now: Timestamp, slots: NonZeroUsize) -> Dispatch {
        let active = self
            .snapshot
            .work
            .iter()
            .filter(|work| matches!(work.status(), Status::Running { .. }))
            .count();
        loop {
            let mut next_wake_at = None;
            let mut changed = false;
            let len = self.snapshot.work.len();
            let end = self.snapshot.round_end.min(len);
            let start = self.snapshot.next_index.min(end);
            // Fix the end of this round so continuous submissions cannot
            // postpone a wrap to earlier waiters. New work can still run
            // immediately when the current round has no ready work.
            for index in (start..end).chain(0..start).chain(end..len) {
                let readiness = self.snapshot.work[index].readiness(
                    now,
                    |id| self.work(id).map(Work::status),
                    |key| self.signal_version(key),
                );
                let wake_at = match readiness {
                    Readiness::Pending(wake_at) => wake_at,
                    Readiness::Ready { expires_at } if active >= slots.get() => expires_at,
                    _ => {
                        if let Some(claim) =
                            self.snapshot.work[index].apply_readiness(readiness, now)
                        {
                            if !(start..end).contains(&index) {
                                self.snapshot.round_end = len;
                            }
                            self.snapshot.next_index = index + 1;
                            return Dispatch::Claimed(claim);
                        }
                        changed = true;
                        None
                    }
                };
                if let Some(time) = wake_at {
                    next_wake_at =
                        Some(next_wake_at.map_or(time, |next: Timestamp| next.min(time)));
                }
            }
            if !changed {
                return Dispatch::Idle { next_wake_at };
            }
            // Terminal changes can affect earlier entries in submission order.
        }
    }
}

fn validate_graph<'a>(specs: impl IntoIterator<Item = &'a WorkSpec>) -> Result<(), GraphError> {
    let mut remaining = BTreeMap::new();
    let mut successors = BTreeMap::<&WorkId, Vec<&WorkId>>::new();
    let mut ready = VecDeque::new();
    for spec in specs {
        if remaining
            .insert(&spec.id, spec.dependencies.len())
            .is_some()
        {
            return Err(GraphError::Duplicate(spec.id.clone()));
        }
        if spec.dependencies.is_empty() {
            ready.push_back(&spec.id);
        }
        for dependency in &spec.dependencies {
            successors
                .entry(&dependency.predecessor)
                .or_default()
                .push(&spec.id);
        }
    }
    if let Some(missing) = successors.keys().find(|id| !remaining.contains_key(*id)) {
        return Err(GraphError::Missing((*missing).clone()));
    }
    while let Some(id) = ready.pop_front() {
        remaining.remove(id);
        for successor in successors.remove(id).into_iter().flatten() {
            let count = remaining
                .get_mut(successor)
                .expect("successor still has a predecessor");
            *count -= 1;
            if *count == 0 {
                ready.push_back(successor);
            }
        }
    }
    match remaining.into_keys().next() {
        Some(id) => Err(GraphError::Cycle(id.clone())),
        None => Ok(()),
    }
}
