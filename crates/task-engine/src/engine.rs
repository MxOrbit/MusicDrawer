use std::{
    any::Any,
    future::Future,
    num::NonZeroUsize,
    panic::AssertUnwindSafe,
    time::{SystemTime, UNIX_EPOCH},
};

use futures_util::FutureExt;

use crate::{
    CancelScope, Claim, Dispatch, Failure, FailureKind, ResourceWait, RetryClass, Terminal,
    Timestamp, WorkId,
};

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let millis = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => elapsed.as_millis() as i128,
            Err(error) => -(error.duration().as_millis() as i128),
        };
        millis.clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }
}

/// Persist claims and state changes before returning. Check dependencies and
/// the slot limit in the same transaction as a claim. Apply a completion only
/// to its active generation, with any associated result in the same commit.
pub trait Storage: Send + Sync {
    type Error;

    fn claim_next(
        &self,
        now: Timestamp,
        slots: NonZeroUsize,
    ) -> impl Future<Output = Result<Dispatch, Self::Error>> + Send;

    fn complete(
        &self,
        report: &Report,
        now: Timestamp,
        jitter_sample: u64,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

pub trait CancellationStorage: Storage {
    /// Persist cancellation before returning the IDs of in-flight workers that
    /// need a stop signal. These workers retain their slots until completion.
    fn cancel(
        &self,
        scope: &CancelScope,
    ) -> impl Future<Output = Result<Vec<WorkId>, Self::Error>> + Send;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effects {
    None,
    Uncertain,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Attempt {
    Succeeded,
    Failed {
        failure: Failure,
        effects: Effects,
    },
    /// Yield the slot at a safe checkpoint while retaining any reservation.
    Wait(ResourceWait),
    /// Yield while reconciling an already-started operation during cancellation.
    Reconcile(ResourceWait),
    /// Confirm that the worker has reached a safe point after cancellation.
    Cancelled,
    /// Stop at a durable checkpoint so the service can release the claim
    /// through the same recovery path it uses after an unplanned exit.
    Suspended,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verification {
    /// Evidence confirms the operation produced its full intended result.
    Applied,
    Unchanged,
    Uncertain(String),
}

pub trait Executor: Send + Sync {
    /// Apply or revalidate the claimed unit according to its execution mode.
    fn execute(&self, claim: &Claim) -> impl Future<Output = Attempt> + Send;

    /// Read back the result using the frozen inputs and operation intent.
    /// `Unchanged` requires evidence that replay is safe.
    fn verify(&self, claim: &Claim, failure: &Failure)
    -> impl Future<Output = Verification> + Send;
}

#[derive(Debug)]
pub struct Report {
    claim: Claim,
    pub(crate) resolution: Resolution,
}

impl Report {
    pub fn claim(&self) -> &Claim {
        &self.claim
    }

    pub fn is_suspended(&self) -> bool {
        matches!(self.resolution, Resolution::Suspended)
    }

    pub fn may_wait(&self) -> bool {
        matches!(
            self.resolution,
            Resolution::Retry(..) | Resolution::Wait(_) | Resolution::Reconcile(_)
        )
    }

    /// Record a failure after the adapter verified that no effects need
    /// reconciliation. Read-only operations can report this directly.
    pub fn verified_failure(claim: Claim, failure: Failure) -> Self {
        Self {
            claim,
            resolution: failure_resolution(failure),
        }
    }

    /// Park a claim at a safe point until the requested wake condition.
    pub fn resource_wait(claim: Claim, wait: ResourceWait) -> Self {
        Self {
            claim,
            resolution: Resolution::Wait(wait),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Resolution {
    Finish(Terminal),
    Retry(Failure, RetryClass),
    Wait(ResourceWait),
    Reconcile(ResourceWait),
    Cancelled,
    Suspended,
}

pub struct Engine<S, C> {
    store: S,
    clock: C,
    slots: NonZeroUsize,
}

impl<S: Storage, C: Clock> Engine<S, C> {
    pub fn new(store: S, clock: C, slots: NonZeroUsize) -> Self {
        Self {
            store,
            clock,
            slots,
        }
    }

    pub async fn claim_next(&self) -> Result<Dispatch, S::Error> {
        self.store.claim_next(self.clock.now(), self.slots).await
    }

    /// Run outside a storage transaction. Keep the report if committing fails
    /// so the same result can be submitted again without invoking the executor.
    pub async fn execute(&self, claim: Claim, executor: &impl Executor) -> Report {
        let resolution = match AssertUnwindSafe(async { executor.execute(&claim).await })
            .catch_unwind()
            .await
        {
            Ok(Attempt::Succeeded) => Resolution::Finish(Terminal::Succeeded),
            Ok(Attempt::Wait(wait)) => Resolution::Wait(wait),
            Ok(Attempt::Reconcile(wait)) => Resolution::Reconcile(wait),
            Ok(Attempt::Cancelled) => Resolution::Cancelled,
            Ok(Attempt::Suspended) => Resolution::Suspended,
            Ok(Attempt::Failed { failure, effects }) => {
                resolve_failure(executor, &claim, failure, effects).await
            }
            Err(payload) => Resolution::Finish(Terminal::NeedsReview {
                failure: panic_failure(payload),
                reason: "The worker panicked before confirming its effects".into(),
            }),
        };
        Report { claim, resolution }
    }

    pub async fn complete(&self, report: &Report) -> Result<bool, S::Error> {
        if report.is_suspended() {
            return Ok(false);
        }
        self.store
            .complete(report, self.clock.now(), rand::random())
            .await
    }
}

impl<S: CancellationStorage, C: Clock> Engine<S, C> {
    pub async fn cancel(&self, scope: &CancelScope) -> Result<Vec<WorkId>, S::Error> {
        self.store.cancel(scope).await
    }
}

async fn resolve_failure(
    executor: &impl Executor,
    claim: &Claim,
    failure: Failure,
    effects: Effects,
) -> Resolution {
    if effects == Effects::Uncertain || failure.kind == FailureKind::Retry(RetryClass::Unknown) {
        match AssertUnwindSafe(async { executor.verify(claim, &failure).await })
            .catch_unwind()
            .await
        {
            Ok(Verification::Applied)
                if matches!(failure.kind, FailureKind::Retry(_) | FailureKind::Permanent) =>
            {
                return Resolution::Finish(Terminal::Succeeded);
            }
            Ok(Verification::Applied | Verification::Unchanged) => {}
            Ok(Verification::Uncertain(reason)) => {
                return Resolution::Finish(Terminal::NeedsReview { failure, reason });
            }
            Err(payload) => {
                return Resolution::Finish(Terminal::NeedsReview {
                    failure,
                    reason: panic_failure(payload).detail,
                });
            }
        }
    }
    failure_resolution(failure)
}

fn failure_resolution(failure: Failure) -> Resolution {
    match failure.kind {
        FailureKind::Retry(class) => Resolution::Retry(failure, class),
        _ => Resolution::Finish(Terminal::Failed(failure)),
    }
}

fn panic_failure(payload: Box<dyn Any + Send>) -> Failure {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    Failure {
        kind: FailureKind::Panic,
        detail: format!("Task panicked: {message}"),
    }
}
