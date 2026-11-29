//! The management methods of direct mode, with their domain conversions: the workspaces and
//! who holds them, maintenance, and the semantic workers with their views. They are on
//! [`crate::visit_management`], never on the MCP catalog.

use crosscut_contracts::manage::{
    AttachmentInfo, CycleReport, MaintenanceStatus, RetiredWorkspace, ViewCheckout, ViewState,
    WarmOutcome, WarmReport, WarmedView, WorkerRun, WorkerState, WorkspaceCursor, WorkspaceEntry,
    WorkspacePage,
};
use crosscut_contracts::semantic::Readiness;
use crosscut_contracts::workspace::{PassPhase, PassProgress};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{WireCandidate, WireError, candidate};
use crate::id::{AttachmentIdStr, RepositoryIdStr, WireRevision, WorkspaceIdStr};
use crate::message::{WireIndexStatus, WorkspaceDescriptionWire};

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// `workspace.list`: a page of live workspaces.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceListRequest {
    /// Most workspaces to list, from 1 to 256; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`, to continue after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<WireWorkspaceCursor>,
}

/// Where a listing continues: after this workspace of this repository.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireWorkspaceCursor {
    pub repository_id: RepositoryIdStr,
    pub workspace_id: WorkspaceIdStr,
}

/// A page of live registered workspaces, by repository then workspace ID.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceListResponse {
    pub workspaces: Vec<WireWorkspaceEntry>,
    /// Present when more follow: pass it back as `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<WireWorkspaceCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireWorkspaceEntry {
    #[serde(flatten)]
    pub description: WorkspaceDescriptionWire,
    /// When it was last opened, in milliseconds since the Unix epoch.
    pub last_opened_at_ms: u64,
    /// Live attachments across every connection, oldest connection first. Release one with
    /// `workspace.release` from any connection.
    pub attachments: Vec<WireAttachment>,
    /// Its index's pass state and latest revision, without the totals `workspace.status`
    /// gives; absent when this daemon does not index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<WireIndexStatus>,
}

/// One live attachment and who holds it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireAttachment {
    pub attachment_id: AttachmentIdStr,
    /// The connection that owns it, as `daemon.connections` lists it.
    pub connection_id: u64,
    /// The name that connection's client gave in its preamble.
    pub client: String,
}

/// What a running pass is doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WirePassPhase {
    Waiting,
    Walking,
    Reading,
    Publishing,
    Extracting,
    Posting,
}

/// How far a running pass has got. The counts grow as it goes; none is a total.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePassProgress {
    pub phase: WirePassPhase,
    /// A whole walk of the root, rather than of the paths that changed.
    pub full: bool,
    /// Since the pass began, or was asked for while waiting.
    pub elapsed_ms: u64,
    /// Files the walk listed.
    pub walked: u64,
    /// Files whose content is known, read or vouched for by the stat cache.
    pub read: u64,
    /// Files parsed.
    pub extracted: u64,
}

/// `maintenance.status` and `maintenance.run` take no parameters.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceRequest {}

/// Where the maintenance scheduler stands.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MaintenanceResponse {
    /// Whether a scheduler runs in this daemon.
    pub scheduled: bool,
    /// Whether a cycle is running now.
    pub cycle_running: bool,
    /// Cycles ended since the daemon started, completed or not.
    pub cycles: u64,
    /// From one cycle's start to the next's.
    pub interval_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cycle: Option<WireCycleReport>,
    /// When the last cycle ended, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ended_at_ms: Option<u64>,
    /// Retired workspaces still recorded, awaiting draining and pruning, oldest first; at
    /// most 1023.
    pub retired: Vec<WireRetiredWorkspace>,
    /// Whether more are recorded than `retired` lists.
    pub retired_truncated: bool,
}

/// What one maintenance cycle did.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCycleReport {
    /// Live workspaces retired because their checkout is gone.
    pub retired: u32,
    /// Workspaces deleted with everything stored for them.
    pub pruned: Vec<WorkspaceIdStr>,
    pub facts_deleted: u64,
    /// Whether the base sweep reached the end.
    pub bases_swept: bool,
    /// Why the cycle ended early; the next continues where it stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<WireError>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRetiredWorkspace {
    pub workspace_id: WorkspaceIdStr,
    pub repository_id: RepositoryIdStr,
    /// Its last known root.
    pub root: String,
    pub retired_at_ms: u64,
    /// When maintenance drains what is stored for it and prunes its record.
    pub drain_after_ms: u64,
}

/// `semantic.workers`: every worker, or those holding a view of one workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkersRequest {
    /// Only this workspace's views, and the workers holding one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceIdStr>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkersResponse {
    pub workers: Vec<WireWorker>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireWorkerRun {
    Starting,
    Running,
    /// Not running; the next call that needs it starts it.
    Stopped,
    /// Given up after repeated failures, as `reason` says.
    GivenUp,
}

/// One semantic worker with its views.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireWorker {
    /// Its number in this daemon, which `semantic.restart_worker` names.
    pub worker: u64,
    pub language: String,
    /// The backend's sharing key, for diagnosis only.
    pub sharing_key: String,
    pub state: WireWorkerRun,
    /// Why it was given up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When a call tries a given-up worker again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
    /// Consecutive failures since its last answer.
    pub failures: u32,
    pub in_flight: u32,
    /// The running worker's policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_views: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_stop_secs: Option<u64>,
    pub views: Vec<WireView>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireReadiness {
    Loading,
    Ready,
    /// Loaded once, now re-reading project inputs; answers may be partial.
    Reloading,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireViewCheckout {
    /// The workspace's own checkout, as it is on disk.
    Own,
    /// A shared base checkout with the workspace's differences overlaid.
    SharedBase,
}

/// One view: one project of one workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireView {
    pub workspace_id: WorkspaceIdStr,
    pub language: String,
    pub project: WireCandidate,
    /// The revision it answers for; absent for a view its worker gave up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<WireRevision>,
    pub readiness: WireReadiness,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<WireViewCheckout>,
    /// Requests using it now.
    pub busy: u32,
}

/// `semantic.restart_worker`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestartWorkerRequest {
    /// The worker's number from `semantic.workers`.
    pub worker: u64,
}

/// The worker after its restart, with the views it reopened.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RestartWorkerResponse {
    pub worker: WireWorker,
}

/// `semantic.warm`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WarmRequest {
    pub workspace_id: WorkspaceIdStr,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WarmResponse {
    pub workspace_id: WorkspaceIdStr,
    /// The revision the views were opened at.
    pub revision: WireRevision,
    pub views: Vec<WireWarmedView>,
    /// `false` when discovery listed more projects than one warm opens.
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireWarmOutcome {
    /// Opened by this call.
    Opened,
    /// Already open at this revision or a later one.
    AlreadyOpen,
    /// Could not be opened, as `error` says; the first query that needs it tries again.
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireWarmedView {
    pub language: String,
    pub project: WireCandidate,
    pub outcome: WireWarmOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

impl From<PassPhase> for WirePassPhase {
    fn from(phase: PassPhase) -> Self {
        match phase {
            PassPhase::Waiting => Self::Waiting,
            PassPhase::Walking => Self::Walking,
            PassPhase::Reading => Self::Reading,
            PassPhase::Publishing => Self::Publishing,
            PassPhase::Extracting => Self::Extracting,
            PassPhase::Posting => Self::Posting,
        }
    }
}

impl From<&PassProgress> for WirePassProgress {
    fn from(progress: &PassProgress) -> Self {
        Self {
            phase: progress.phase.into(),
            full: progress.full,
            elapsed_ms: millis(progress.elapsed),
            walked: progress.walked,
            read: progress.read,
            extracted: progress.extracted,
        }
    }
}

impl From<&AttachmentInfo> for WireAttachment {
    fn from(info: &AttachmentInfo) -> Self {
        Self {
            attachment_id: info.attachment.into(),
            connection_id: info.connection.0,
            client: info.client.clone(),
        }
    }
}

impl From<&WorkspaceEntry> for WireWorkspaceEntry {
    fn from(entry: &WorkspaceEntry) -> Self {
        Self {
            description: (&entry.description).into(),
            last_opened_at_ms: entry.last_opened_at.0,
            attachments: entry.attachments.iter().map(WireAttachment::from).collect(),
            index: entry.index.as_ref().map(WireIndexStatus::from),
        }
    }
}

impl From<&WorkspacePage> for WorkspaceListResponse {
    fn from(page: &WorkspacePage) -> Self {
        Self {
            workspaces: page.entries.iter().map(WireWorkspaceEntry::from).collect(),
            next_cursor: page.next.map(WireWorkspaceCursor::from),
        }
    }
}

impl From<WorkspaceCursor> for WireWorkspaceCursor {
    fn from(cursor: WorkspaceCursor) -> Self {
        Self {
            repository_id: cursor.repository.into(),
            workspace_id: cursor.workspace.into(),
        }
    }
}

impl From<WireWorkspaceCursor> for WorkspaceCursor {
    fn from(cursor: WireWorkspaceCursor) -> Self {
        Self {
            repository: cursor.repository_id.0,
            workspace: cursor.workspace_id.0,
        }
    }
}

impl From<&CycleReport> for WireCycleReport {
    fn from(report: &CycleReport) -> Self {
        Self {
            retired: report.retired,
            pruned: report.pruned.iter().map(|&id| id.into()).collect(),
            facts_deleted: report.facts_deleted,
            bases_swept: report.bases_swept,
            failure: report.failed.clone().map(WireError::from),
        }
    }
}

impl From<&RetiredWorkspace> for WireRetiredWorkspace {
    fn from(retired: &RetiredWorkspace) -> Self {
        Self {
            workspace_id: retired.workspace.into(),
            repository_id: retired.repository.into(),
            root: retired.root.to_string_lossy().into_owned(),
            retired_at_ms: retired.retired_at.0,
            drain_after_ms: retired.drain_after.0,
        }
    }
}

impl From<&MaintenanceStatus> for MaintenanceResponse {
    fn from(status: &MaintenanceStatus) -> Self {
        Self {
            scheduled: status.scheduled,
            cycle_running: status.cycle_running,
            cycles: status.cycles,
            interval_secs: status.interval.as_secs(),
            last_cycle: status.last.as_ref().map(WireCycleReport::from),
            last_ended_at_ms: status.last_ended_at.map(|at| at.0),
            retired: status
                .retired
                .iter()
                .map(WireRetiredWorkspace::from)
                .collect(),
            retired_truncated: status.retired_truncated,
        }
    }
}

impl From<ViewCheckout> for WireViewCheckout {
    fn from(checkout: ViewCheckout) -> Self {
        match checkout {
            ViewCheckout::Own => Self::Own,
            ViewCheckout::SharedBase => Self::SharedBase,
        }
    }
}

fn readiness(readiness: &Readiness) -> (WireReadiness, Option<String>) {
    match readiness {
        Readiness::Loading => (WireReadiness::Loading, None),
        Readiness::Ready => (WireReadiness::Ready, None),
        Readiness::Reloading => (WireReadiness::Reloading, None),
        Readiness::Failed { reason } => (WireReadiness::Failed, Some(reason.clone())),
    }
}

impl From<&ViewState> for WireView {
    fn from(view: &ViewState) -> Self {
        let (readiness, reason) = readiness(&view.readiness);
        Self {
            workspace_id: view.workspace.into(),
            language: view.language.0.clone(),
            project: candidate(&view.project),
            revision: view.revision.map(|r| WireRevision(r.sequence)),
            readiness,
            reason,
            checkout: view.checkout.map(WireViewCheckout::from),
            busy: view.busy,
        }
    }
}

impl From<&WorkerState> for WireWorker {
    fn from(worker: &WorkerState) -> Self {
        let (state, reason, retry_in_ms) = match &worker.run {
            WorkerRun::Starting => (WireWorkerRun::Starting, None, None),
            WorkerRun::Running => (WireWorkerRun::Running, None, None),
            WorkerRun::Stopped => (WireWorkerRun::Stopped, None, None),
            WorkerRun::GivenUp { reason, retry_in } => (
                WireWorkerRun::GivenUp,
                Some(reason.clone()),
                retry_in.map(millis),
            ),
        };
        Self {
            worker: worker.number.0,
            language: worker.language.0.clone(),
            sharing_key: worker.sharing_key.clone(),
            state,
            reason,
            retry_in_ms,
            failures: worker.failures,
            in_flight: worker.in_flight,
            max_views: worker.max_views,
            max_concurrent_requests: worker.max_concurrent_requests,
            idle_stop_secs: worker.idle_stop.map(|idle| idle.as_secs()),
            views: worker.views.iter().map(WireView::from).collect(),
        }
    }
}

impl From<&[WorkerState]> for WorkersResponse {
    fn from(workers: &[WorkerState]) -> Self {
        Self {
            workers: workers.iter().map(WireWorker::from).collect(),
        }
    }
}

impl From<&WarmedView> for WireWarmedView {
    fn from(view: &WarmedView) -> Self {
        let (outcome, error) = match &view.outcome {
            WarmOutcome::Opened => (WireWarmOutcome::Opened, None),
            WarmOutcome::AlreadyOpen => (WireWarmOutcome::AlreadyOpen, None),
            WarmOutcome::Failed(error) => (WireWarmOutcome::Failed, Some(error.clone().into())),
        };
        Self {
            language: view.language.0.clone(),
            project: candidate(&view.project),
            outcome,
            error,
        }
    }
}

impl From<&WarmReport> for WarmResponse {
    fn from(report: &WarmReport) -> Self {
        Self {
            workspace_id: report.workspace.into(),
            revision: WireRevision(report.revision.sequence),
            views: report.views.iter().map(WireWarmedView::from).collect(),
            complete: report.complete,
        }
    }
}
