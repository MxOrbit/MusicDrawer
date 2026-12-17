use serde::{Deserialize, Serialize};

use crate::{
    Dependency, DependencyDecision, Predecessor, Report, RetryBudget, RetryClass, Timestamp,
    engine::Resolution,
};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct WorkId {
    pub run: String,
    pub step: String,
    pub stage: String,
    pub item: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkSpec {
    pub id: WorkId,
    pub input_version: String,
    pub dependencies: Vec<Dependency>,
    /// An open dependency set cannot dispatch until its producer seals it.
    pub discovery_deadline: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FailureKind {
    Permanent,
    Internal,
    Panic,
    Retry(RetryClass),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailureKind,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RetryRecord {
    pub failure: Failure,
    pub not_before: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ExecutionMode {
    Execute,
    Revalidate,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ResourceReason {
    Contention(String),
    Unavailable(String),
    RateLimited(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Wake {
    At(Timestamp),
    /// Read `observed` before probing the resource. A later version releases
    /// the wait even if it arrived before the worker committed the deferral.
    Signal {
        key: String,
        observed: u64,
        deadline: Option<Timestamp>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceWait {
    pub reason: ResourceReason,
    pub wake: Wake,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Wait {
    Retry { not_before: Timestamp },
    Resource(ResourceWait),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Terminal {
    Succeeded,
    Failed(Failure),
    RetryExhausted(Failure),
    NeedsReview { failure: Failure, reason: String },
    Blocked { by: WorkId, interrupted: bool },
    MissingDependency { predecessor: WorkId },
    DiscoveryTimedOut,
    ResourceTimedOut(ResourceReason),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    Running {
        started_at: Timestamp,
        cancel_requested: bool,
    },
    Waiting(Wait),
    Finished(Terminal),
    Cancelled,
}

impl Status {
    pub fn predecessor(&self) -> Predecessor {
        match self {
            Self::Pending | Self::Running { .. } | Self::Waiting(_) => Predecessor::Active,
            Self::Cancelled => Predecessor::Cancelled,
            Self::Finished(Terminal::Succeeded) => Predecessor::Succeeded,
            Self::Finished(
                Terminal::Failed(Failure {
                    kind: FailureKind::Permanent,
                    ..
                })
                | Terminal::RetryExhausted(_)
                | Terminal::Blocked {
                    interrupted: false, ..
                }
                | Terminal::ResourceTimedOut(_),
            ) => Predecessor::Failed,
            Self::Finished(_) => Predecessor::Interrupted,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CancelScope {
    Work(WorkId),
    Step { run: String, step: String },
    Run(String),
}

impl CancelScope {
    pub fn contains(&self, id: &WorkId) -> bool {
        match self {
            Self::Work(work) => id == work,
            Self::Step { run, step } => id.run == *run && id.step == *step,
            Self::Run(run) => id.run == *run,
        }
    }
}

#[derive(Debug)]
pub struct Claim {
    id: WorkId,
    input_version: String,
    generation: u64,
    started_at: Timestamp,
    mode: ExecutionMode,
    is_retry: bool,
}

impl Claim {
    pub fn id(&self) -> &WorkId {
        &self.id
    }

    pub fn input_version(&self) -> &str {
        &self.input_version
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    /// This claim was released from a scheduled retry.
    pub fn is_retry(&self) -> bool {
        self.is_retry
    }
}

#[derive(Debug)]
pub enum Dispatch {
    Claimed(Claim),
    /// Repoll on a commit, cancellation, new submission, resource change, or
    /// the next timestamp. With no timestamp, wait for a notification.
    Idle {
        next_wake_at: Option<Timestamp>,
    },
}

#[derive(Debug)]
pub enum Readiness {
    /// A signalled resource can still expire while it waits for an execution slot.
    Ready {
        expires_at: Option<Timestamp>,
    },
    Pending(Option<Timestamp>),
    Finish(Terminal),
}

/// Current-version state for one durable unit, including its claim generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Work {
    spec: WorkSpec,
    status: Status,
    generation: u64,
    mode: ExecutionMode,
    retry_budget: RetryBudget,
    last_retry: Option<RetryRecord>,
}

impl Work {
    pub fn new(spec: WorkSpec) -> Self {
        Self {
            spec,
            status: Status::Pending,
            generation: 0,
            mode: ExecutionMode::Execute,
            retry_budget: RetryBudget::default(),
            last_retry: None,
        }
    }

    pub fn spec(&self) -> &WorkSpec {
        &self.spec
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn retry_budget(&self) -> &RetryBudget {
        &self.retry_budget
    }

    pub fn last_retry(&self) -> Option<&RetryRecord> {
        self.last_retry.as_ref()
    }

    /// Evaluate predecessors and wake conditions using the same storage view
    /// as the claim or terminal update.
    pub fn readiness<'a>(
        &self,
        now: Timestamp,
        predecessor: impl Fn(&WorkId) -> Option<&'a Status>,
        signal_version: impl Fn(&str) -> u64,
    ) -> Readiness {
        match &self.status {
            Status::Pending => self.check_dependencies(now, predecessor),
            Status::Waiting(Wait::Retry { not_before }) => at(now, *not_before),
            Status::Waiting(Wait::Resource(wait)) => match &wait.wake {
                Wake::At(time) => at(now, *time),
                Wake::Signal {
                    key,
                    observed,
                    deadline,
                } => {
                    if deadline.is_some_and(|time| now >= time) {
                        Readiness::Finish(Terminal::ResourceTimedOut(wait.reason.clone()))
                    } else if signal_version(key) > *observed {
                        Readiness::Ready {
                            expires_at: *deadline,
                        }
                    } else {
                        Readiness::Pending(*deadline)
                    }
                }
            },
            Status::Running { .. } | Status::Finished(_) | Status::Cancelled => {
                Readiness::Pending(None)
            }
        }
    }

    fn check_dependencies<'a>(
        &self,
        now: Timestamp,
        predecessor: impl Fn(&WorkId) -> Option<&'a Status>,
    ) -> Readiness {
        let mut pending = false;
        let mut blocked_by = None;
        for dependency in &self.spec.dependencies {
            let Some(prior) = predecessor(&dependency.predecessor) else {
                return Readiness::Finish(Terminal::MissingDependency {
                    predecessor: dependency.predecessor.clone(),
                });
            };
            let predecessor_status = prior.predecessor();
            match dependency.requirement.check(predecessor_status) {
                DependencyDecision::Pending => pending = true,
                DependencyDecision::Satisfied => {}
                DependencyDecision::Blocked => {
                    let root = match prior {
                        Status::Finished(Terminal::Blocked { by, .. }) => by,
                        _ => &dependency.predecessor,
                    };
                    if predecessor_status == Predecessor::Interrupted {
                        return Readiness::Finish(Terminal::Blocked {
                            by: root.clone(),
                            interrupted: true,
                        });
                    }
                    blocked_by.get_or_insert(root);
                }
            }
        }
        // A completion-only successor must wait for all the inputs to settle.
        // Another predecessor can still interrupt the decision.
        match self.spec.discovery_deadline {
            Some(deadline) if now >= deadline => Readiness::Finish(Terminal::DiscoveryTimedOut),
            Some(deadline) => Readiness::Pending(Some(deadline)),
            None if pending => Readiness::Pending(None),
            None => match blocked_by {
                Some(by) => Readiness::Finish(Terminal::Blocked {
                    by: by.clone(),
                    interrupted: false,
                }),
                None => Readiness::Ready { expires_at: None },
            },
        }
    }

    /// Apply a readiness decision made in this transaction. Pass `Ready` only
    /// when a slot is available. `Finish` can be applied regardless of slots.
    pub fn apply_readiness(&mut self, readiness: Readiness, now: Timestamp) -> Option<Claim> {
        if !matches!(self.status, Status::Pending | Status::Waiting(_)) {
            return None;
        }
        match readiness {
            Readiness::Pending(_) => return None,
            Readiness::Finish(result) => {
                self.status = Status::Finished(result);
                return None;
            }
            Readiness::Ready { .. } => {}
        }
        let Some(generation) = self.generation.checked_add(1) else {
            self.status = Status::Finished(Terminal::Failed(Failure {
                kind: FailureKind::Internal,
                detail: "Claim generation exhausted".into(),
            }));
            return None;
        };
        let is_retry = matches!(self.status, Status::Waiting(Wait::Retry { .. }));
        self.generation = generation;
        self.status = Status::Running {
            started_at: now,
            cancel_requested: false,
        };
        Some(Claim {
            id: self.spec.id.clone(),
            input_version: self.spec.input_version.clone(),
            generation,
            started_at: now,
            mode: self.mode,
            is_retry,
        })
    }

    /// Verify ownership of the in-flight generation in the current storage view.
    pub fn owns_claim(&self, claim: &Claim) -> bool {
        matches!(self.status, Status::Running { started_at, .. } if started_at == claim.started_at)
            && self.spec.id == claim.id
            && self.generation == claim.generation
            && self.spec.input_version == claim.input_version
    }

    /// Release an abandoned claim or reopen work after verifying safe continuation.
    /// A user continuation can renew the retry allowance. Startup preserves it.
    /// The next claim always advances the saved generation.
    pub fn reopen(&mut self, renew_retry_budget: bool) {
        self.status = Status::Pending;
        if renew_retry_budget {
            self.retry_budget = RetryBudget::default();
            self.last_retry = None;
        }
    }

    /// Record a proven outcome from the business journal or resolve an abandoned
    /// claim as requiring review. The adapter must first verify its generation.
    pub fn settle(&mut self, outcome: Option<Terminal>) {
        self.status = outcome.map_or(Status::Cancelled, Status::Finished);
    }

    /// Return true if an in-flight worker needs a stop signal.
    pub fn request_cancel(&mut self) -> bool {
        match &mut self.status {
            Status::Running {
                cancel_requested, ..
            } => {
                *cancel_requested = true;
                return true;
            }
            Status::Pending | Status::Waiting(_) => self.status = Status::Cancelled,
            Status::Finished(_) | Status::Cancelled => {}
        }
        false
    }

    /// Apply one report from the current claim. A duplicate or stale report
    /// leaves the work and budget untouched.
    pub fn complete(&mut self, report: &Report, now: Timestamp, jitter_sample: u64) -> bool {
        if !self.owns_claim(report.claim()) {
            return false;
        }
        let Status::Running {
            started_at,
            cancel_requested,
        } = self.status
        else {
            unreachable!("a claim must be in flight")
        };
        self.status = match &report.resolution {
            // Preserve confirmed results and reconciliation evidence if a
            // cancellation races with the worker crossing its safe checkpoint.
            Resolution::Finish(result) => Status::Finished(result.clone()),
            Resolution::Cancelled => Status::Cancelled,
            Resolution::Suspended => return false,
            Resolution::Retry(..) | Resolution::Wait(_) if cancel_requested => Status::Cancelled,
            Resolution::Retry(failure, class) => self.retry(failure, *class, now, jitter_sample),
            Resolution::Wait(wait) | Resolution::Reconcile(wait) => self.wait(wait, started_at),
        };
        true
    }

    fn retry(
        &mut self,
        failure: &Failure,
        class: RetryClass,
        now: Timestamp,
        jitter: u64,
    ) -> Status {
        let Some(not_before) = self.retry_budget.schedule(class, now, jitter) else {
            return Status::Finished(Terminal::RetryExhausted(failure.clone()));
        };
        if class == RetryClass::FileChanged {
            self.mode = ExecutionMode::Revalidate;
        }
        self.last_retry = Some(RetryRecord {
            failure: failure.clone(),
            not_before,
        });
        Status::Waiting(Wait::Retry { not_before })
    }

    fn wait(&self, wait: &ResourceWait, started_at: Timestamp) -> Status {
        let valid = match &wait.wake {
            Wake::At(time) => *time > started_at,
            Wake::Signal { key, .. } => !key.is_empty(),
        };
        if valid {
            Status::Waiting(Wait::Resource(wait.clone()))
        } else {
            Status::Finished(Terminal::Failed(Failure {
                kind: FailureKind::Internal,
                detail: "Resource wait has no future wake condition".into(),
            }))
        }
    }

    pub(crate) fn discovery_open(&self, now: Timestamp) -> bool {
        self.status == Status::Pending
            && self
                .spec
                .discovery_deadline
                .is_some_and(|deadline| now < deadline)
    }

    pub(crate) fn replace_spec(&mut self, spec: WorkSpec) {
        self.spec = spec;
    }
}

fn at(now: Timestamp, time: Timestamp) -> Readiness {
    if now >= time {
        Readiness::Ready { expires_at: None }
    } else {
        Readiness::Pending(Some(time))
    }
}
