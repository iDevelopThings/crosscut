//! Workspace lifecycle as transports see it. The service's registry implements it.

use std::path::{Path, PathBuf};

use crate::capability::CapabilitySet;
use crate::error::DomainError;
use crate::plugin::LanguageId;
use crate::scope::{
    AttachmentId, CheckoutKind, ConnectionId, NestedCheckout, RepositoryId, RepositoryKind,
    WorkspaceId,
};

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
}

pub trait WorkspaceLifecycle: Send + Sync {
    /// Registers the checkout containing `path` and acquires an attachment owned by `connection`.
    /// Opening the same checkout again returns the same workspace with a new attachment.
    fn open(&self, connection: ConnectionId, path: &Path) -> Result<OpenedWorkspace, DomainError>;

    fn status(&self, workspace: WorkspaceId) -> Result<WorkspaceStatus, DomainError>;

    /// Releases one attachment. Returns whether it was live. Releasing twice is not an error.
    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError>;

    /// Releases every attachment the connection owns. Returns how many.
    fn disconnect(&self, connection: ConnectionId) -> u32;

    /// Validates a workspace ID at the point of use: registered, and its root is still the
    /// same directory incarnation. Every scoped operation calls this before doing work.
    fn resolve(&self, workspace: WorkspaceId) -> Result<WorkspaceDescription, DomainError>;
}
