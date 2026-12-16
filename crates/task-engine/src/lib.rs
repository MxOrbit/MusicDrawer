//! Dependency and attempt scheduling for application-supplied work.

mod dependency;
mod engine;
mod memory;
mod retry;
mod work;

pub use dependency::{Dependency, DependencyDecision, Predecessor, Requirement};
pub use engine::{
    Attempt, CancellationStorage, Clock, Effects, Engine, Executor, Report, Storage, SystemClock,
    Verification,
};
pub use memory::{GraphError, MemoryStore, Snapshot};
pub use retry::{RetryBudget, RetryClass};
pub use work::{
    CancelScope, Claim, Dispatch, ExecutionMode, Failure, FailureKind, Readiness, ResourceReason,
    ResourceWait, RetryRecord, Status, Terminal, Wait, Wake, Work, WorkId, WorkSpec,
};

/// Milliseconds since the Unix epoch. Deadlines survive process restarts.
pub type Timestamp = i64;
