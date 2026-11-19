//! Preamble and the lifecycle requests and responses, with their domain conversions.

use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::scope::{CheckoutKind, NestedCheckout, NestedKind, RepositoryKind};
use crosscut_contracts::workspace::{
    LanguageStatus, OpenedWorkspace, WorkspaceDescription, WorkspaceStatus,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::{AttachmentIdStr, RepositoryIdStr, WorkspaceIdStr};

/// How the connection will be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// MCP over the pipe.
    Mcp,
    /// Newline-delimited JSON-RPC for the CLI and applications.
    Direct,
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

impl From<WireRepositoryKind> for RepositoryKind {
    fn from(kind: WireRepositoryKind) -> Self {
        match kind {
            WireRepositoryKind::Git => Self::Git,
            WireRepositoryKind::Plain => Self::Plain,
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

impl From<WireCheckoutKind> for CheckoutKind {
    fn from(kind: WireCheckoutKind) -> Self {
        match kind {
            WireCheckoutKind::Primary => Self::Primary,
            WireCheckoutKind::LinkedWorktree => Self::LinkedWorktree,
            WireCheckoutKind::Submodule => Self::Submodule,
            WireCheckoutKind::Plain => Self::Plain,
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

impl From<WireNestedKind> for NestedKind {
    fn from(kind: WireNestedKind) -> Self {
        match kind {
            WireNestedKind::Submodule => Self::Submodule,
            WireNestedKind::Repository => Self::Repository,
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
            Operation::Definition => Self::Definition,
            Operation::References => Self::References,
            Operation::Diagnostics => Self::Diagnostics,
            Operation::PrepareRename => Self::PrepareRename,
        }
    }
}

impl From<WireOperation> for Operation {
    fn from(operation: WireOperation) -> Self {
        match operation {
            WireOperation::SearchSymbols => Self::SearchSymbols,
            WireOperation::FileOutline => Self::FileOutline,
            WireOperation::GraphNeighbors => Self::GraphNeighbors,
            WireOperation::TracePaths => Self::TracePaths,
            WireOperation::IndexCoverage => Self::IndexCoverage,
            WireOperation::Definition => Self::Definition,
            WireOperation::References => Self::References,
            WireOperation::Diagnostics => Self::Diagnostics,
            WireOperation::PrepareRename => Self::PrepareRename,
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
        }
    }
}
