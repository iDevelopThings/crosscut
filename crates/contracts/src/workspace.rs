//! Workspace lifecycle as transports see it. The service's registry implements it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::analysis::AnalysisQueries;
use crate::anchor::AnchorQueries;
use crate::capability::CapabilitySet;
use crate::edit::{EditOperations, JournalRecord};
use crate::error::DomainError;
use crate::graph::StructuralQueries;
use crate::host::Preparation;
use crate::manage::Management;
use crate::manage::ViewCheckout;
use crate::plugin::LanguageId;
use crate::project::ProjectCandidate;
use crate::resource::{RequestContext, Share};
use crate::scope::{
    AttachmentId, CheckoutKind, ConnectionId, NestedCheckout, RepositoryId, RepositoryKind,
    WorkspaceId, WorkspaceRevision,
};
use crate::semantic::{Readiness, SemanticQueries};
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
    /// The workspace's semantic views of this language: what a call on each project waits
    /// for now. A project with none has no view open yet; its first call opens one.
    pub views: Vec<SemanticViewStatus>,
}

/// One semantic view of a workspace, one project's, and how far it is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SemanticViewStatus {
    pub project: ProjectCandidate,
    /// `None` until the view is open, and for a view whose worker was given up.
    pub checkout: Option<ViewCheckout>,
    pub phase: ViewPhase,
    /// Why the view reads the workspace's own checkout rather than a shared base: the base
    /// of its committed tree failed to prepare.
    pub fallback: Option<String>,
}

/// How far a semantic view is. A call on it waits through every phase before `Ready`,
/// except that one answered while `Loading` or `Reloading` says so in its coverage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViewPhase {
    /// Being opened on its worker's running server: by a call, preparing its base checkout
    /// while `preparation` says what that is doing (a build can take minutes), else opening
    /// the view on the server; or by a restart, on a new server after the last one stopped.
    /// `for_` is how long the opening has taken so far. A worker's first start, before any
    /// view opens, is not shown.
    Opening {
        for_: Duration,
        preparation: Option<Preparation>,
    },
    /// Open; its server is loading the project, as the readiness it reports.
    Open(Readiness),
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
    /// The checkouts it links, in the order they are read. Empty until something is asked of
    /// its graph.
    pub links: Vec<LinkStatus>,
}

/// A checkout a workspace links (ADR 0009).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkStatus {
    /// Its root as a path from the workspace's, or as `crosscut.toml` or the build names it
    /// when it could not be opened.
    pub path: String,
    pub workspace: Option<WorkspaceId>,
    pub package: bool,
    /// Why it is not read.
    pub problem: Option<String>,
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
    /// How far the running pass has got, while `running`.
    pub progress: Option<PassProgress>,
}

/// What a running pass is doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PassPhase {
    /// Asked for, and waiting for the pass before it to end.
    Waiting,
    /// Listing the checkout's files, or the paths that changed.
    Walking,
    /// Reading and hashing the files the stat cache does not vouch for.
    Reading,
    /// Choosing or building a base and publishing the revision.
    Publishing,
    /// Parsing the files whose facts are not stored.
    Extracting,
    /// Writing the name postings that make the files findable.
    Posting,
}

/// How far a running pass has got. The counts grow as it goes; none is a total, since a
/// pass learns how much there is only as it walks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PassProgress {
    pub phase: PassPhase,
    /// A whole walk of the root, rather than of the paths that changed.
    pub full: bool,
    /// Since the pass began, or was asked for while `Waiting`.
    pub elapsed: std::time::Duration,
    /// Files the walk listed.
    pub walked: u64,
    /// Files whose content is known: read and hashed, or vouched for by the stat cache.
    pub read: u64,
    /// Files parsed.
    pub extracted: u64,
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
    /// Announces a transport connection before its first request, with the name its client
    /// gave, which management answers show beside its attachments. Attachments can only be
    /// acquired by a connection that is currently connected.
    fn connect(&self, connection: ConnectionId, client: &str);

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
    WorkspaceLifecycle
    + StructuralQueries
    + AnalysisQueries
    + AnchorQueries
    + SemanticQueries
    + EditOperations
    + Management
{
}

impl<
    T: WorkspaceLifecycle
        + StructuralQueries
        + AnalysisQueries
        + AnchorQueries
        + SemanticQueries
        + EditOperations
        + Management,
> Operations for T
{
}
