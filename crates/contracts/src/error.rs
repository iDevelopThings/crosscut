//! Typed failures every transport maps the same way.

use std::fmt;

use crate::capability::Operation;
use crate::edit::EditPlanId;
use crate::graph::Symbol;
use crate::host::ProbeError;
use crate::project::ProjectCandidate;
use crate::resource::Interruption;
use crate::scope::{WorkspaceId, WorkspaceRevision};
use crate::source::WorkspacePath;
use crate::store::StoreError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DomainError {
    /// The ID was never issued by this registry.
    UnknownWorkspace(WorkspaceId),
    /// Another checkout now occupies the path: a different directory, or the same directory
    /// registered under another repository. `current` names it once it has been opened.
    WorkspaceReplaced {
        requested: WorkspaceId,
        /// The workspace now registered at that path, if it has been opened.
        current: Option<WorkspaceId>,
    },
    /// The checkout no longer exists at its last known path, or its record was retired and
    /// its own directory is there again with no other workspace registered for it. Opening
    /// the checkout where it now is returns the same workspace ID, unless the directory has
    /// since become part of another repository.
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
    /// No edit plan has this ID: it was applied, evicted, or prepared before the daemon
    /// restarted. Prepare it again.
    UnknownPlan(EditPlanId),
    /// The plan no longer matches its workspace: the bytes of `paths` changed, or the
    /// revision, the project's inputs or the plan's completeness keep it from applying, as
    /// `detail` says. Nothing was written. Prepare it again.
    PlanStale {
        paths: Vec<WorkspacePath>,
        detail: String,
    },
    Unavailable {
        operation: Operation,
        reason: String,
    },
    /// Several project contexts apply and the choice changes the answer.
    Ambiguous {
        alternatives: Vec<ProjectCandidate>,
    },
    /// The path given to `open` is not a usable root. Never carries
    /// [`ProbeError::Interrupted`]; convert a probe failure with `From`.
    InvalidRoot(ProbeError),
    InvalidArgument(String),
    /// No definition starts on the zero-based `line` of `path` (with the name asked for, when
    /// one was). `nearest` are the file's definitions closest to the line, nearest first, so
    /// the caller can name one of them.
    NoSymbolAt {
        path: WorkspacePath,
        line: u32,
        name: Option<String>,
        nearest: Vec<Symbol>,
    },
    Cancelled,
    DeadlineExceeded,
    /// The work could not start now: a queue is full, or the checkout being opened kept
    /// being replaced while it was inspected. Retrying later may succeed. The text says
    /// which limit refused it.
    Busy(String),
    /// The file at this path changed on disk after the revision being answered, before its
    /// bytes were read. The newer revision answers once indexed, so the service computes the
    /// call again on it; a client that still gets this sees it as busy.
    Superseded(String),
    /// The work needs more memory than the whole machine-wide budget, so no amount of
    /// waiting lets it start. A well-formed request: never [`DomainError::InvalidArgument`].
    OverBudget {
        requested_bytes: u64,
        total_bytes: u64,
    },
    /// Never carries [`StoreError::Interrupted`], [`StoreError::Busy`] or
    /// [`StoreError::ForeignCursor`]; convert a store failure with `From`.
    Store(StoreError),
    /// The filesystem refused a query about a registered checkout, such as access denied.
    Io(String),
    Internal(String),
}

impl From<Interruption> for DomainError {
    fn from(why: Interruption) -> Self {
        match why {
            Interruption::Cancelled => Self::Cancelled,
            Interruption::DeadlineExceeded => Self::DeadlineExceeded,
        }
    }
}

/// Why a call on a file that moved on under it was refused.
pub fn superseded(path: &str) -> String {
    format!("{path} changed on disk after the revision being answered")
}

/// Why a full store queue refused a call.
pub const STORE_BUSY: &str = "the store's queue for this repository is full";

/// An interrupted store call is the request's interruption, a full store queue is the
/// service being busy, and a foreign cursor is the caller's argument. None is a failure of
/// the store.
impl From<StoreError> for DomainError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Interrupted(why) => why.into(),
            StoreError::Busy => Self::Busy(STORE_BUSY.into()),
            StoreError::ForeignCursor(detail) => Self::InvalidArgument(detail),
            other => Self::Store(other),
        }
    }
}

/// An interrupted probe is the request's interruption. Anything else describes the root.
impl From<ProbeError> for DomainError {
    fn from(error: ProbeError) -> Self {
        match error {
            ProbeError::Interrupted(why) => why.into(),
            other => Self::InvalidRoot(other),
        }
    }
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownWorkspace(_) => f.write_str("no workspace has this ID"),
            Self::WorkspaceReplaced { .. } => {
                f.write_str("the checkout was replaced by another at the same path")
            }
            Self::WorkspaceGone(_) => f.write_str("the checkout no longer exists"),
            Self::RevisionExpired { .. } => f.write_str("the revision is no longer current"),
            Self::WrongScope { .. } => f.write_str("the handle belongs to another workspace"),
            Self::UnknownPlan(_) => f.write_str("no edit plan has this ID"),
            Self::PlanStale { detail, .. } => write!(f, "the edit plan is stale: {detail}"),
            Self::Unavailable { reason, .. } => write!(f, "the operation is unavailable: {reason}"),
            Self::Ambiguous { alternatives } => {
                write!(f, "{} project contexts apply", alternatives.len())
            }
            Self::InvalidRoot(error) => write!(f, "the path is not a usable root: {error:?}"),
            Self::InvalidArgument(detail) => write!(f, "invalid argument: {detail}"),
            Self::NoSymbolAt { path, line, .. } => write!(
                f,
                "no definition starts on line {} of {}",
                line.saturating_add(1),
                path.as_str()
            ),
            Self::Cancelled => f.write_str("the request was cancelled"),
            Self::DeadlineExceeded => f.write_str("the request ran out of time"),
            Self::Busy(reason) => write!(f, "the service is busy: {reason}"),
            Self::Superseded(path) => write!(f, "{}", superseded(path)),
            Self::OverBudget {
                requested_bytes,
                total_bytes,
            } => write!(
                f,
                "the work needs {requested_bytes} bytes and the whole budget is {total_bytes}"
            ),
            Self::Store(error) => write!(f, "the store failed: {error:?}"),
            Self::Io(detail) => write!(f, "the filesystem refused: {detail}"),
            Self::Internal(detail) => write!(f, "internal error: {detail}"),
        }
    }
}

impl std::error::Error for DomainError {}
