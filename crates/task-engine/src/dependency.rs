use serde::{Deserialize, Serialize};

use crate::WorkId;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Requirement {
    Success,
    Completion,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Dependency {
    pub predecessor: WorkId,
    pub requirement: Requirement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Predecessor {
    Active,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl Predecessor {
    pub fn is_terminal(self) -> bool {
        self != Self::Active
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DependencyDecision {
    Pending,
    Satisfied,
    Blocked,
}

impl Requirement {
    /// A workflow can advance after an ordinary result or a cancelled step.
    /// An interruption needs its own resolution before dependent work can run.
    pub fn check(self, prior: Predecessor) -> DependencyDecision {
        match (self, prior) {
            (_, Predecessor::Active) => DependencyDecision::Pending,
            (_, Predecessor::Succeeded)
            | (Self::Completion, Predecessor::Failed | Predecessor::Cancelled) => {
                DependencyDecision::Satisfied
            }
            _ => DependencyDecision::Blocked,
        }
    }
}
