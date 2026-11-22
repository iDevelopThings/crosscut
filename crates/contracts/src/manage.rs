//! What the direct client manages: the workspaces and who holds them, the maintenance
//! scheduler, and the semantic workers with their views. Each answer that describes a
//! workspace carries its identity and, where it has one, its revision.
//!
//! These are not agent operations: a transport offers them to an application managing
//! Crosscut (the direct client), never as model tools, since releasing or restarting what
//! another session holds is the user's decision, not a model's.

use std::path::PathBuf;
use std::time::Duration;

use crate::error::DomainError;
use crate::plugin::LanguageId;
use crate::project::ProjectCandidate;
use crate::resource::RequestContext;
use crate::scope::{
    AttachmentId, ConnectionId, RepositoryId, Timestamp, WorkspaceId, WorkspaceRevision,
};
use crate::semantic::Readiness;
use crate::workspace::{IndexStatus, WorkspaceDescription};

/// One live attachment, with the connection that owns it and the name that connection's
/// client gave in its preamble.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttachmentInfo {
    pub attachment: AttachmentId,
    pub connection: ConnectionId,
    pub client: String,
}

/// Where a listing of workspaces continues: after this workspace of this repository.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkspaceCursor {
    pub repository: RepositoryId,
    pub workspace: WorkspaceId,
}

/// One page of live workspaces, by repository then workspace ID, and where the next starts.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkspacePage {
    pub entries: Vec<WorkspaceEntry>,
    pub next: Option<WorkspaceCursor>,
}

/// Most workspaces one page lists, and how many when a request names no limit.
pub const MAX_LISTED_WORKSPACES: u32 = 256;
pub const DEFAULT_LISTED_WORKSPACES: u32 = 50;

/// Most retired workspaces the maintenance status lists.
pub const MAX_LISTED_RETIRED: u32 = crate::store::PAGE_LIMIT - 1;

/// A live registered workspace as the client manages it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceEntry {
    pub description: WorkspaceDescription,
    pub last_opened_at: Timestamp,
    /// Live attachments across every connection, oldest connection first.
    pub attachments: Vec<AttachmentInfo>,
    /// Its pass state and latest revision, without the totals `workspace.status` adds.
    /// `None` when nothing in this process indexes workspaces.
    pub index: Option<IndexStatus>,
}

/// What one maintenance cycle did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CycleReport {
    pub retired: u32,
    /// Workspaces whose records were deleted, with everything stored for them.
    pub pruned: Vec<WorkspaceId>,
    pub facts_deleted: u64,
    /// Whether the base sweep reached the end.
    pub bases_swept: bool,
    /// Why the cycle ended early, if it did. The next cycle continues where it stopped.
    pub failed: Option<DomainError>,
}

/// A retired workspace whose record is kept, so its old ID gets a precise error, until its
/// stored state is drained and the record pruned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetiredWorkspace {
    pub workspace: WorkspaceId,
    pub repository: RepositoryId,
    pub root: PathBuf,
    pub retired_at: Timestamp,
    /// When maintenance starts draining it and then prunes it: its retirement plus the
    /// retention period.
    pub drain_after: Timestamp,
}

/// Where the maintenance scheduler stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceStatus {
    /// Whether a scheduler runs in this process. Without one nothing below changes.
    pub scheduled: bool,
    /// Whether a cycle is running now.
    pub cycle_running: bool,
    /// Cycles ended since the daemon started, completed or not.
    pub cycles: u64,
    pub last: Option<CycleReport>,
    pub last_ended_at: Option<Timestamp>,
    /// The period from one cycle's start to the next's.
    pub interval: Duration,
    /// Retired workspaces still recorded, oldest retirement first, at most
    /// [`MAX_LISTED_RETIRED`].
    pub retired: Vec<RetiredWorkspace>,
    /// Whether more are recorded than `retired` lists.
    pub retired_truncated: bool,
}

/// A worker's number in this daemon, given when its key is first used. It names the worker
/// to restart, and means nothing in another daemon.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WorkerNumber(pub u64);

/// What a worker is doing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerRun {
    /// Its process is starting, or restarting after a stop.
    Starting,
    Running,
    /// Not running: never started, stopped idle, or not needed since. The next call that
    /// needs it starts it.
    Stopped,
    /// Given up after repeated failures; a call tries it again after `retry_in`.
    GivenUp {
        reason: String,
        retry_in: Option<Duration>,
    },
}

/// Where a view reads its files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewCheckout {
    /// The workspace's own checkout, as it is on disk.
    Own,
    /// A shared base checkout, with the workspace's differences overlaid.
    SharedBase,
}

/// One view of a worker: one project of one workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewState {
    pub workspace: WorkspaceId,
    pub language: LanguageId,
    pub project: ProjectCandidate,
    /// The revision the view answers for; `None` for a view its worker gave up.
    pub revision: Option<WorkspaceRevision>,
    pub readiness: Readiness,
    /// `None` for a view its worker gave up.
    pub checkout: Option<ViewCheckout>,
    /// Requests using the view now.
    pub busy: u32,
}

/// One worker of the semantic service, with its views.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerState {
    pub number: WorkerNumber,
    pub language: LanguageId,
    /// The backend's sharing key, which means nothing outside it; shown for diagnosis.
    pub sharing_key: String,
    pub run: WorkerRun,
    /// Consecutive failures since its last answer.
    pub failures: u32,
    pub in_flight: u32,
    /// The running worker's policy; `None` while it is not running.
    pub max_views: Option<u32>,
    pub max_concurrent_requests: Option<u32>,
    pub idle_stop: Option<Duration>,
    pub views: Vec<ViewState>,
}

/// How warming one project went.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WarmOutcome {
    /// Its view was opened by this call.
    Opened,
    /// Its view was already open at this revision or a later one.
    AlreadyOpen,
    /// It could not be opened, as the error says; the first query that needs it tries again.
    Failed(DomainError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WarmedView {
    pub language: LanguageId,
    pub project: ProjectCandidate,
    pub outcome: WarmOutcome,
}

/// What warming a workspace did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WarmReport {
    pub workspace: WorkspaceId,
    /// The revision the views were opened at.
    pub revision: WorkspaceRevision,
    pub views: Vec<WarmedView>,
    /// Whether every project the plugins discover was tried: `false` when discovery stopped
    /// at [`MAX_WARMED`] projects.
    pub complete: bool,
}

/// Most projects one warm opens, across its languages. A worker's own `max_views` still
/// bounds what it holds, so warming more than that would close views it just opened.
pub const MAX_WARMED: u32 = 64;

/// The management surface. The workspace registry implements it over the indexer, the
/// semantic service and the maintenance scheduler it was composed with.
pub trait Management: Send + Sync {
    /// A page of at most `limit` live registered workspaces (clamped to
    /// `1..=MAX_LISTED_WORKSPACES`), by repository then workspace ID, starting after
    /// `after`, with their attachments and their index's pass state. Costs one store
    /// snapshot of the page (plus the repositories it passes), and per entry a map lookup
    /// and its latest revision.
    fn workspaces(
        &self,
        cx: &RequestContext,
        after: Option<WorkspaceCursor>,
        limit: u32,
    ) -> Result<WorkspacePage, DomainError>;

    /// Where maintenance stands, with the retired workspaces still recorded.
    fn maintenance(&self, cx: &RequestContext) -> Result<MaintenanceStatus, DomainError>;

    /// Starts a maintenance cycle now, unless one is running, which then counts, and waits
    /// for it to end. Cancelling `cx` stops the wait, not the cycle.
    fn run_maintenance(&self, cx: &RequestContext) -> Result<MaintenanceStatus, DomainError>;

    /// Every worker the semantic service keeps, with its views: those of `workspace` alone
    /// when it is named, and then only workers holding or having given up one of them.
    fn workers(
        &self,
        cx: &RequestContext,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<WorkerState>, DomainError>;

    /// Stops the worker and starts it again with its views reopened, clearing a give-up.
    /// Waits for the new worker; a worker that is not running is started.
    fn restart_worker(
        &self,
        cx: &RequestContext,
        worker: WorkerNumber,
    ) -> Result<WorkerState, DomainError>;

    /// Opens the views of the workspace's projects, as each language's discovery finds them,
    /// at its current revision, so its first query does not wait for a load. Waits for
    /// each view to open. A project that fails is reported and fails nothing else.
    fn warm(&self, cx: &RequestContext, workspace: WorkspaceId) -> Result<WarmReport, DomainError>;
}

/// A change of state a client may want to know of without polling. Each names what to read
/// again; it is sent once the change is visible to that read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// A connection opened or closed.
    Connections,
    /// A workspace was opened, gained or lost an attachment, or was pruned.
    Workspace(WorkspaceId),
    /// A workspace's pass started (`running`) or ended, with its latest revision then.
    Index {
        workspace: WorkspaceId,
        running: bool,
        revision: Option<WorkspaceRevision>,
    },
    /// A worker started, stopped, was given up or restarted, or opened or closed a view.
    Worker(WorkerNumber),
    /// A maintenance cycle ended.
    Maintenance,
}

/// Where changes go. Called with locks held, so it must never block or call back.
pub trait ChangeSink: Send + Sync {
    fn changed(&self, change: Change);
}

/// A component's sink, set once at composition; changes before then, or without one, go
/// nowhere.
#[derive(Default)]
pub struct Notifier(std::sync::OnceLock<std::sync::Arc<dyn ChangeSink>>);

impl Notifier {
    pub fn set(&self, sink: std::sync::Arc<dyn ChangeSink>) {
        let _ = self.0.set(sink);
    }

    pub fn send(&self, change: Change) {
        if let Some(sink) = self.0.get() {
            sink.changed(change);
        }
    }
}
