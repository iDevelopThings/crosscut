//! Preamble and the lifecycle requests and responses, with their domain conversions.

use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::scope::{CheckoutKind, NestedCheckout, NestedKind, RepositoryKind};
use crosscut_contracts::store::{BaseMapKey, IndexCounts};
use crosscut_contracts::workspace::{
    IndexReport, IndexStatus, LanguageStatus, OpenedWorkspace, WorkspaceDescription,
    WorkspaceStatus,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{AttachmentIdStr, RepositoryIdStr, WireRevision, WorkspaceIdStr};

/// How the connection will be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// MCP over the pipe.
    Mcp,
    /// Newline-delimited JSON-RPC for the CLI and applications.
    Direct,
}

/// `daemon.status`: the daemon a client is managing, as it is now.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonStatus {
    /// The [`crate::PROTOCOL_VERSION`] the daemon speaks.
    pub protocol: u32,
    /// The daemon's build version.
    pub version: String,
    /// The daemon's process ID.
    pub pid: u32,
    /// The state directory the daemon serves, which names its pipe and holds its database.
    pub state_dir: String,
    /// Whole seconds since the daemon started listening.
    pub uptime_secs: u64,
    /// How long the daemon waits with no connection and no running call before it exits.
    pub idle_exit_secs: u64,
    /// Open connections, this one included.
    pub connections: u32,
    /// Calls holding a thread whose work has not stopped yet, cancelled ones included, across
    /// all connections.
    pub calls_running: u32,
    /// Calls admitted and waiting for a thread, across all connections.
    pub calls_waiting: u32,
}

/// `daemon.usage`: what the daemon's process tree uses of the machine. The tree is every
/// process the daemon started, directly or through others, as its job object records them.
/// Counters are cumulative, so a client derives rates from two samples by `uptime_ms`: per
/// process ID for `processes`, whose counters leave with an exited helper, or from
/// `lifetime`, which keeps them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonUsage {
    /// The daemon's uptime when the sample was taken, in milliseconds. Requests that arrive
    /// while one sample is being taken share the next, so two answers can carry the same
    /// value; skip a pair whose difference is zero.
    pub uptime_ms: u64,
    /// Logical processors: CPU time can grow this many milliseconds a millisecond.
    pub cpu_count: u32,
    /// The sum over `processes`. Summed working sets count shared pages more than once.
    pub total: UsageTotals,
    /// The daemon first, then each live process in its tree, each after the process that
    /// started it when that one still runs.
    pub processes: Vec<ProcessUsage>,
    /// Every process the tree has had, exited ones included.
    pub lifetime: LifetimeUsage,
    /// The Crosscut-owned base checkouts semantic workers read, and the disk budget they
    /// count against.
    pub base_checkouts: BaseCheckoutsUsage,
}

/// What base checkouts occupy on disk. A checkout's bytes are measured once it is prepared and
/// again after its last view releases it, so build output a backend writes beneath a held
/// checkout is counted from its release.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BaseCheckoutsUsage {
    /// Prepared checkouts, held or idle.
    pub checkouts: u32,
    /// Prepared checkouts at least one view holds.
    pub held: u32,
    /// Checkouts being written or prepared.
    pub preparing: u32,
    /// Bytes counted against the budget: prepared checkouts as last measured, preparations by
    /// the size of the files they write, and checkouts waiting to be deleted.
    pub bytes: u64,
    pub budget_bytes: u64,
}

/// What a process tree has used since it began, exited processes included.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LifetimeUsage {
    /// Processes that have belonged to the tree, the daemon included.
    pub processes_started: u64,
    pub cpu_time_ms: u64,
    pub io_read_bytes: u64,
    pub io_written_bytes: u64,
}

/// The sum of a process tree's [`ProcessUsage`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageTotals {
    pub processes: u32,
    pub cpu_time_ms: u64,
    pub resident_bytes: u64,
    pub committed_bytes: u64,
    pub io_read_bytes: u64,
    pub io_written_bytes: u64,
}

/// One live process of the daemon's tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessUsage {
    pub pid: u32,
    /// The process in the tree that started it; `None` for the daemon and for a process
    /// whose starter has exited.
    pub parent_pid: Option<u32>,
    /// The executable's file name.
    pub name: String,
    /// CPU time since the process started, across its threads, in milliseconds.
    pub cpu_time_ms: u64,
    /// Memory in physical RAM now (the working set), in bytes.
    pub resident_bytes: u64,
    /// Private memory committed for the process, resident or paged out, in bytes.
    pub committed_bytes: u64,
    /// Bytes read since the process started; on Windows all I/O, pipes included.
    pub io_read_bytes: u64,
    /// Bytes written since the process started; on Windows all I/O, pipes included.
    pub io_written_bytes: u64,
}

/// The first newline-delimited JSON line a client sends on the pipe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Preamble {
    /// The [`crate::PROTOCOL_VERSION`] the client speaks.
    pub crosscut: u32,
    pub mode: Mode,
    /// Free-form client name for diagnostics.
    pub client: String,
}

/// The daemon's one-line answer to a [`Preamble`]. After an accepted preamble the stream
/// belongs to the mode; after a refusal the daemon closes the connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreambleReply {
    /// The [`crate::PROTOCOL_VERSION`] the daemon speaks.
    pub crosscut: u32,
    /// Why the connection was refused, as a sentence to show the user. Absent when accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireRepositoryKind {
    Git,
    Plain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireCheckoutKind {
    Primary,
    LinkedWorktree,
    Submodule,
    Plain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireNestedKind {
    Submodule,
    Repository,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireOperation {
    SearchSymbols,
    FileOutline,
    GraphNeighbors,
    TracePaths,
    IndexCoverage,
    ChangeImpact,
    Architecture,
    Fan,
    Unreferenced,
    Definition,
    References,
    Diagnostics,
    PrepareRename,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireNested {
    /// Forward-slash path relative to the workspace root.
    pub relative_root: String,
    pub kind: WireNestedKind,
}

/// Fields shared by the open and status responses.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceDescriptionWire {
    pub repository_id: RepositoryIdStr,
    pub workspace_id: WorkspaceIdStr,
    /// Absolute resolved checkout root. It can differ from the opened path.
    pub root: String,
    pub repository_kind: WireRepositoryKind,
    pub checkout_kind: WireCheckoutKind,
    pub nested: Vec<WireNested>,
}

/// `workspace.open`: registers the checkout containing `root` and acquires an attachment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OpenRequest {
    /// Absolute path of the checkout, or of a directory inside it.
    pub root: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OpenResponse {
    #[serde(flatten)]
    pub description: WorkspaceDescriptionWire,
    pub attachment_id: AttachmentIdStr,
}

/// `workspace.status`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatusRequest {
    pub workspace_id: WorkspaceIdStr,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCapability {
    pub operation: WireOperation,
    pub available: bool,
    /// Present exactly when `available` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireLanguage {
    /// Opaque plugin-declared identifier.
    pub id: String,
    pub display_name: String,
    /// One entry per public operation, in a fixed order.
    pub capabilities: Vec<WireCapability>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatusResponse {
    #[serde(flatten)]
    pub description: WorkspaceDescriptionWire,
    /// Live attachments across all connections.
    pub attachments: u32,
    pub languages: Vec<WireLanguage>,
    /// Absent when this daemon does not index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<WireIndexStatus>,
    /// Edit applications the daemon found unfinished when it started and recovery
    /// finished, until this workspace's next `edit.apply`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered_edits: Vec<crate::edit::WireRecoveredEdit>,
}

/// How far a workspace's index is.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireIndexStatus {
    /// Whether a pass is running or waiting to run.
    pub running: bool,
    /// The last pass since the daemon started, when it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass: Option<IndexResponse>,
    /// The last pass since the daemon started, when it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<WireError>,
    /// The latest published revision's sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<WireRevision>,
    /// Totals of the latest revision's view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<WireIndexCounts>,
    /// Why the checkout is not watched, so reads of it are partial with
    /// `checkout_unwatched` until `workspace.index` brings it up to date. Absent while it
    /// is watched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unwatched: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireIndexCounts {
    pub files: u64,
    /// Files whose names are findable.
    pub indexed: u64,
    /// Indexed files whose facts record a range the parser could not read.
    pub with_parse_errors: u64,
}

/// `workspace.index`: runs a pass that starts after the call and waits for it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexRequest {
    pub workspace_id: WorkspaceIdStr,
}

/// What one indexing pass did.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexResponse {
    /// The workspace's latest revision after the pass, absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<WireRevision>,
    /// Whether the pass published a new revision.
    pub published: bool,
    /// The base map the view is published against, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The base this pass built, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_base: Option<String>,
    pub files: u64,
    /// Files the overlay changes or removes relative to the base.
    pub overlay_len: u32,
    /// Working files read and hashed because their stat was not cached.
    pub hashed: u64,
    /// Files parsed.
    pub extracted: u64,
    /// Files whose facts were already stored.
    pub reused: u64,
    /// Files whose facts could not be extracted; they stay coverage gaps.
    pub unextracted: u64,
    /// Paths the walk could not list and files that could not be read.
    pub gaps: u64,
}

/// `workspace.release`: releasing twice is not an error.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseRequest {
    pub workspace_id: WorkspaceIdStr,
    pub attachment_id: AttachmentIdStr,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseResponse {
    /// Whether the attachment was live.
    pub released: bool,
}

impl From<RepositoryKind> for WireRepositoryKind {
    fn from(kind: RepositoryKind) -> Self {
        match kind {
            RepositoryKind::Git => Self::Git,
            RepositoryKind::Plain => Self::Plain,
        }
    }
}

impl From<CheckoutKind> for WireCheckoutKind {
    fn from(kind: CheckoutKind) -> Self {
        match kind {
            CheckoutKind::Primary => Self::Primary,
            CheckoutKind::LinkedWorktree => Self::LinkedWorktree,
            CheckoutKind::Submodule => Self::Submodule,
            CheckoutKind::Plain => Self::Plain,
        }
    }
}

impl From<NestedKind> for WireNestedKind {
    fn from(kind: NestedKind) -> Self {
        match kind {
            NestedKind::Submodule => Self::Submodule,
            NestedKind::Repository => Self::Repository,
        }
    }
}

impl From<Operation> for WireOperation {
    fn from(operation: Operation) -> Self {
        match operation {
            Operation::SearchSymbols => Self::SearchSymbols,
            Operation::FileOutline => Self::FileOutline,
            Operation::GraphNeighbors => Self::GraphNeighbors,
            Operation::TracePaths => Self::TracePaths,
            Operation::IndexCoverage => Self::IndexCoverage,
            Operation::ChangeImpact => Self::ChangeImpact,
            Operation::Architecture => Self::Architecture,
            Operation::Fan => Self::Fan,
            Operation::Unreferenced => Self::Unreferenced,
            Operation::Definition => Self::Definition,
            Operation::References => Self::References,
            Operation::Diagnostics => Self::Diagnostics,
            Operation::PrepareRename => Self::PrepareRename,
        }
    }
}

impl From<&NestedCheckout> for WireNested {
    fn from(nested: &NestedCheckout) -> Self {
        Self {
            relative_root: nested.relative_root.as_str().to_owned(),
            kind: nested.kind.into(),
        }
    }
}

impl From<&WorkspaceDescription> for WorkspaceDescriptionWire {
    fn from(d: &WorkspaceDescription) -> Self {
        Self {
            repository_id: d.repository.into(),
            workspace_id: d.workspace.into(),
            root: d.root.to_string_lossy().into_owned(),
            repository_kind: d.repository_kind.into(),
            checkout_kind: d.checkout_kind.into(),
            nested: d.nested.iter().map(WireNested::from).collect(),
        }
    }
}

impl From<&OpenedWorkspace> for OpenResponse {
    fn from(opened: &OpenedWorkspace) -> Self {
        Self {
            description: (&opened.description).into(),
            attachment_id: opened.attachment.into(),
        }
    }
}

/// Lists every public operation, so a client sees what is missing and why.
fn wire_capabilities(set: &CapabilitySet) -> Vec<WireCapability> {
    Operation::ALL
        .iter()
        .map(|&operation| match set.get(operation) {
            Availability::Available => WireCapability {
                operation: operation.into(),
                available: true,
                reason: None,
            },
            Availability::Unavailable { reason } => WireCapability {
                operation: operation.into(),
                available: false,
                reason: Some(reason),
            },
        })
        .collect()
}

impl From<&LanguageStatus> for WireLanguage {
    fn from(language: &LanguageStatus) -> Self {
        Self {
            id: language.id.0.clone(),
            display_name: language.display_name.clone(),
            capabilities: wire_capabilities(&language.capabilities),
        }
    }
}

impl From<&WorkspaceStatus> for StatusResponse {
    fn from(status: &WorkspaceStatus) -> Self {
        Self {
            description: (&status.description).into(),
            attachments: status.attachments,
            languages: status.languages.iter().map(WireLanguage::from).collect(),
            index: status.index.as_ref().map(WireIndexStatus::from),
            recovered_edits: status
                .recovered_edits
                .iter()
                .filter_map(crate::edit::recovered_edit)
                .collect(),
        }
    }
}

fn base_hex(key: BaseMapKey) -> String {
    key.0.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl From<&IndexReport> for IndexResponse {
    fn from(report: &IndexReport) -> Self {
        Self {
            revision: report.revision.map(|r| WireRevision(r.sequence)),
            published: report.published,
            base: report.base.map(base_hex),
            built_base: report.built_base.map(base_hex),
            files: report.files,
            overlay_len: report.overlay_len,
            hashed: report.hashed,
            extracted: report.extracted,
            reused: report.reused,
            unextracted: report.unextracted,
            gaps: report.gaps,
        }
    }
}

impl From<IndexCounts> for WireIndexCounts {
    fn from(counts: IndexCounts) -> Self {
        Self {
            files: counts.files,
            indexed: counts.indexed,
            with_parse_errors: counts.with_parse_errors,
        }
    }
}

impl From<&IndexStatus> for WireIndexStatus {
    fn from(status: &IndexStatus) -> Self {
        let (last_pass, last_error) = match &status.last {
            None => (None, None),
            Some(Ok(report)) => (Some(report.into()), None),
            Some(Err(error)) => (None, Some(error.clone().into())),
        };
        Self {
            running: status.running,
            last_pass,
            last_error,
            revision: status.revision.map(|r| WireRevision(r.sequence)),
            counts: status.counts.map(WireIndexCounts::from),
            unwatched: status.unwatched.clone(),
        }
    }
}
