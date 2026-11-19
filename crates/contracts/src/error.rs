//! Typed failures every transport maps the same way.

use std::fmt;

use crate::capability::Operation;
use crate::host::ProbeError;
use crate::project::ProjectCandidate;
use crate::scope::{WorkspaceId, WorkspaceRevision};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DomainError {
    /// The ID was never issued by this registry.
    UnknownWorkspace(WorkspaceId),
    /// The checkout was removed and another now occupies its path.
    WorkspaceReplaced {
        requested: WorkspaceId,
        /// The workspace now registered at that path, if it has been opened.
        current: Option<WorkspaceId>,
    },
    /// The checkout no longer exists at its last known path.
    WorkspaceGone(WorkspaceId),
    RevisionExpired {
        requested: WorkspaceRevision,
        current: WorkspaceRevision,
    },
    /// A handle, cursor or plan was presented with a workspace it does not belong to.
    WrongScope {
        expected: WorkspaceId,
        actual: WorkspaceId,
    },
    Unavailable {
        operation: Operation,
        reason: String,
    },
    /// Several project contexts apply and the choice changes the answer.
    Ambiguous {
        alternatives: Vec<ProjectCandidate>,
    },
    InvalidRoot(ProbeError),
    InvalidArgument(String),
    Cancelled,
    DeadlineExceeded,
    /// The queue is full. Retrying later may succeed.
    Busy,
    Store(String),
    Internal(String),
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DomainError {}
