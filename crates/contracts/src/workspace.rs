//! Workspace lifecycle as transports see it. The service's registry implements it.

use std::path::{Path, PathBuf};

use crate::analysis::AnalysisQueries;
use crate::capability::CapabilitySet;
use crate::edit::{EditOperations, JournalRecord};
use crate::error::DomainError;
use crate::graph::StructuralQueries;
use crate::plugin::LanguageId;
use crate::resource::{RequestContext, Share};
use crate::scope::{
    AttachmentId, CheckoutKind, ConnectionId, NestedCheckout, RepositoryId, RepositoryKind,
    WorkspaceId, WorkspaceRevision,
};
use crate::semantic::SemanticQueries;
use crate::store::{BaseMapKey, IndexCounts};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceDescription {
    pub repository: RepositoryId,
    pub repository_kind: RepositoryKind,
    pub workspace: WorkspaceId,
    pub checkout_kind: CheckoutKind,
    /// The resolved checkout root. It can differ from the path that was opened.
    pub root: PathBuf,
    pub nested: Vec<NestedCheckout>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenedWorkspace {
    pub description: WorkspaceDescription,
    pub attachment: AttachmentId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanguageStatus {
    pub id: LanguageId,
    pub display_name: String,
    pub capabilities: CapabilitySet,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceStatus {
    pub description: WorkspaceDescription,
    /// Live attachments across all connections.
    pub attachments: u32,
    pub languages: Vec<LanguageStatus>,
    /// `None` when nothing in this process indexes workspaces.
    pub index: Option<IndexStatus>,
    /// Applications of this workspace's edit plans that recovery finished after a stop, until
    /// its next application (ADR 0007 §4).
    pub recovered_edits: Vec<JournalRecord>,
}

/// How far a workspace's index is.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IndexStatus {
    /// Whether a pass is running or waiting to run.
    pub running: bool,
    /// The last pass's outcome since the daemon started.
    pub last: Option<Result<IndexReport, DomainError>>,
    /// The latest published revision, and the totals of its view.
    pub revision: Option<WorkspaceRevision>,
    pub counts: Option<IndexCounts>,
    /// Why the checkout is not watched, so reads of it answer `CheckoutUnwatched`; `None`
    /// while it is watched (ADR 0006 §3).
    pub unwatched: Option<String>,
}

/// What one indexing pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IndexReport {
    /// The workspace's latest revision after the pass: a new one, or the one before when
    /// nothing changed.
    pub revision: Option<WorkspaceRevision>,
    /// The base map the revision's view is published against.
    pub base: Option<BaseMapKey>,
    pub files: u64,
    /// Files the view's overlay changes or removes relative to its base.
    pub overlay_len: u32,
    /// Whether this pass published a new revision.
    pub published: bool,
    /// The base this pass built, if it built one.
    pub built_base: Option<BaseMapKey>,
    /// Working files read and hashed because the stat cache did not vouch for them.
    pub hashed: u64,
    /// Files parsed, for the view or for a base this pass built.
    pub extracted: u64,
    /// Files whose facts were already stored, so nothing parsed them.
    pub reused: u64,
    /// Files whose facts could not be extracted or stored; they stay coverage gaps.
    pub unextracted: u64,
    /// Paths the walk saw but did not list, and files that could not be read.
    pub gaps: u64,
}

/// What one maintenance pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceReport {
    /// Live workspaces retired because their checkout is gone, or was replaced, and they
    /// were not opened for the retention period.
    pub retired: u32,
    /// Retired workspaces deleted because the retention period passed again, once their
    /// revisions, overlays, postings and stat records were deleted in earlier bounded steps.
    /// Whoever holds in-memory state for them, such as a compiler worker, drops it on this
    /// report.
    pub pruned: Vec<WorkspaceId>,
    /// Whether the pass stopped at its work limit with more left to do.
    pub more: bool,
}

pub trait WorkspaceLifecycle: Send + Sync {
    /// Announces a transport connection before its first request. Attachments can only be
    /// acquired by a connection that is currently connected.
    fn connect(&self, connection: ConnectionId);

    /// Registers the checkout containing `path` and acquires an attachment owned by `connection`.
    /// Opening the same checkout again returns the same workspace with a new attachment.
    ///
    /// Waits for no other repository's registration. A connection that is not connected is
    /// refused as [`DomainError::Cancelled`] before any work. If the connection disconnects
    /// before the attachment is recorded, the open fails the same way and leaves no
    /// attachment, even if the same ID has connected again meanwhile.
    fn open(
        &self,
        cx: &RequestContext,
        connection: ConnectionId,
        path: &Path,
    ) -> Result<OpenedWorkspace, DomainError>;

    fn status(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceStatus, DomainError>;

    /// Runs an indexing pass of the workspace that starts after this call and waits for it.
    /// Opening a workspace starts one without waiting. Cancelling `cx` stops the wait, not
    /// the pass, which others may be waiting for.
    fn index(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<IndexReport, DomainError>;

    /// Releases one attachment. Returns whether it was live. Releasing twice is not an error.
    /// Never touches the checkout or the store, so it cannot block. An ID that was never
    /// issued also reports `false`.
    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError>;

    /// Releases every attachment the connection owns and refuses it any more. Returns how
    /// many were released. An `open` still running for the connection acquires nothing.
    fn disconnect(&self, connection: ConnectionId) -> u32;

    /// The share a call naming `path` is admitted under: its repository's anchor, read from
    /// the filesystem alone ([`CheckoutProbe::anchor`](crate::host::CheckoutProbe::anchor)).
    /// No Git, no store; it may still touch the disk, so a transport calls it off its
    /// runtime. `None` when the path's repository cannot be told this way.
    fn share_of_root(&self, path: &Path) -> Option<Share>;

    /// The share a call naming `workspace` is admitted under. A map lookup that never waits.
    /// `None` for a workspace this daemon has not opened or resolved since it started.
    fn share_of_workspace(&self, workspace: WorkspaceId) -> Option<Share>;

    /// Validates a workspace ID at the point of use: registered, and its root is still the
    /// same directory incarnation. Every scoped operation calls this before doing work, so it
    /// costs one store read snapshot and one filesystem query, and takes no lock shared with
    /// other workspaces.
    fn resolve(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceDescription, DomainError>;

    /// One bounded pass of registry upkeep: retires live workspaces whose checkout is gone
    /// and that were not opened for the retention period, deletes in bounded steps what is
    /// stored for workspaces retired for longer than it, then prunes those it emptied. The
    /// daemon schedules it as background work. No request path runs it, so a failure here
    /// never fails an `open`. Repeat while the report says there is more.
    fn maintain(&self, cx: &RequestContext) -> Result<MaintenanceReport, DomainError>;
}

/// Every operation a transport dispatches to.
pub trait Operations:
    WorkspaceLifecycle + StructuralQueries + AnalysisQueries + SemanticQueries + EditOperations
{
}

impl<T: WorkspaceLifecycle + StructuralQueries + AnalysisQueries + SemanticQueries + EditOperations>
    Operations for T
{
}
