use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use task_engine::{Claim, WorkId};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::{SHUTDOWN, Stopping, check_cancelled, check_shutdown, interruptible, stopped};

tokio::task_local! {
    static TASK_SLOT: TaskScope;
}

pub(super) struct TaskSlot {
    pub id: WorkId,
    pub generation: u64,
    pub token: String,
    wake: Arc<Notify>,
    reactivations: mpsc::UnboundedSender<Reactivation>,
    parked: AtomicBool,
    end: watch::Sender<Option<SlotEnd>>,
}

pub(super) struct Reactivation {
    pub slot: Arc<TaskSlot>,
    pub grant: oneshot::Sender<()>,
}

#[derive(Debug)]
pub(super) struct ClaimEnded;

impl std::fmt::Display for ClaimEnded {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("The task no longer owns its execution claim")
    }
}

impl std::error::Error for ClaimEnded {}

#[derive(Debug)]
pub(super) struct ParkedCancelled;

impl std::fmt::Display for ParkedCancelled {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("The parked task's cancellation was settled")
    }
}

impl std::error::Error for ParkedCancelled {}

#[derive(Clone, Copy)]
pub(super) enum SlotEnd {
    Cancelled,
    ClaimEnded,
}

struct TaskScope(Arc<TaskSlot>);

impl Drop for TaskScope {
    fn drop(&mut self) {
        // A panic or aborted worker must stop lending its slot before the
        // dispatcher handles the outstanding durable claim.
        self.0.activate();
    }
}

impl TaskSlot {
    pub fn new(
        claim: &Claim,
        token: String,
        wake: Arc<Notify>,
        reactivations: mpsc::UnboundedSender<Reactivation>,
    ) -> Self {
        Self {
            id: claim.id().clone(),
            generation: claim.generation(),
            token,
            wake,
            reactivations,
            parked: AtomicBool::new(false),
            end: watch::channel(None).0,
        }
    }

    pub fn is_parked(&self) -> bool {
        self.parked.load(Ordering::Acquire) && self.end.borrow().is_none()
    }

    pub fn activate(&self) {
        self.parked.store(false, Ordering::Release);
    }

    pub fn finish(&self, end: SlotEnd) {
        self.end.send_replace(Some(end));
    }

    async fn finished(&self) -> anyhow::Error {
        let mut end = self.end.subscribe();
        let end = end
            .wait_for(Option::is_some)
            .await
            .expect("slot owner stays open");
        match end.expect("slot is finished") {
            SlotEnd::Cancelled => ParkedCancelled.into(),
            SlotEnd::ClaimEnded => ClaimEnded.into(),
        }
    }

    pub async fn scope(self: Arc<Self>, worker: impl Future<Output = ()>) {
        TASK_SLOT.scope(TaskScope(self), worker).await;
    }
}

/// Release the execution slot once the task has no active producer or workers.
/// Resume the original claim before running any more work or reconciliation.
/// The dispatcher can settle an effect-free cancellation while it is parked.
pub(in crate::application) async fn wait_for_task_slot<T>(
    wait: impl Future<Output = T>,
) -> Result<T> {
    let Ok(slot) = TASK_SLOT.try_with(|scope| scope.0.clone()) else {
        return interruptible(wait).await;
    };
    debug_assert!(!slot.is_parked());
    slot.parked.store(true, Ordering::Release);
    slot.wake.notify_one();
    let finished = slot.finished();
    tokio::pin!(finished);
    let result = tokio::select! {
        biased;
        error = &mut finished => return Err(error),
        result = interruptible(wait) => result,
    };
    check_shutdown()?;

    let (grant, ready) = oneshot::channel();
    slot.reactivations
        .send(Reactivation {
            slot: slot.clone(),
            grant,
        })
        .map_err(|_| ClaimEnded)?;
    tokio::select! {
        biased;
        _ = stopped(SHUTDOWN.try_with(Clone::clone).ok()) => Err(Stopping.into()),
        error = &mut finished => Err(error),
        granted = ready => {
            check_shutdown()?;
            if granted.is_err() {
                return Err(ClaimEnded.into());
            }
            check_cancelled()?;
            result
        }
    }
}
