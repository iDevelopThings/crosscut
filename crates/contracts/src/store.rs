//! Persistence interfaces. The SQLite adapter and in-memory test doubles implement them.
//!
//! Workspace identity and edit-journal records are durable. Extraction facts can be rebuilt.

use std::path::PathBuf;
use std::sync::Arc;

use crate::edit::{EditPlanId, JournalRecord};
use crate::graph::{FactKey, FileFacts};
use crate::revision::{FileEntry, RevisionDelta};
use crate::scope::{
    CheckoutKind, NestedCheckout, RepositoryId, RepositoryKind, RootIdentity, WorkspaceId,
    WorkspaceRevision,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreError(pub String);

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryRecord {
    pub id: RepositoryId,
    pub kind: RepositoryKind,
    /// The Git common directory, or the root of a plain repository.
    pub anchor: PathBuf,
    /// Identity of the anchor directory. A repository deleted and recloned at the same path
    /// is a different repository.
    pub anchor_identity: RootIdentity,
    /// The superproject's repository, for a submodule.
    pub parent: Option<RepositoryId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceRecord {
    pub id: WorkspaceId,
    pub repository: RepositoryId,
    pub kind: CheckoutKind,
    /// Last known path. An attribute, never the key.
    pub root: PathBuf,
    pub identity: RootIdentity,
    /// Set once the checkout was found replaced or gone. Kept so an old ID gets a precise error.
    pub retired: bool,
    /// Checkouts beneath the root from the latest probe, so status survives a restart.
    pub nested: Vec<NestedCheckout>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegistryState {
    pub repositories: Vec<RepositoryRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
}

/// Durable repository and workspace identity. Attachments are not stored.
pub trait RegistryStore: Send + Sync {
    fn load(&self) -> StoreResult<RegistryState>;

    /// Inserts or replaces by ID.
    fn put_repository(&self, record: &RepositoryRecord) -> StoreResult<()>;

    /// Inserts or replaces by ID, including the whole nested list.
    fn put_workspace(&self, record: &WorkspaceRecord) -> StoreResult<()>;
}

/// Immutable extraction results shared by every checkout with the same bytes.
pub trait FactStore: Send + Sync {
    fn get(&self, key: &FactKey) -> StoreResult<Option<Arc<FileFacts>>>;

    fn put(&self, key: &FactKey, facts: &FileFacts) -> StoreResult<()>;
}

/// File maps of published revisions. A reader sees a whole revision or none of it.
pub trait ViewStore: Send + Sync {
    /// Publishes the first revision of a workspace from a complete file list.
    fn publish_initial(
        &self,
        revision: WorkspaceRevision,
        entries: &[FileEntry],
    ) -> StoreResult<()>;

    /// Publishes `delta.to` atomically.
    fn publish(&self, delta: &RevisionDelta) -> StoreResult<()>;

    fn latest(&self, workspace: WorkspaceId) -> StoreResult<Option<WorkspaceRevision>>;

    fn entries(&self, revision: WorkspaceRevision) -> StoreResult<Vec<FileEntry>>;

    /// Drops revisions older than `keep_from` that no reader holds.
    fn collect(&self, workspace: WorkspaceId, keep_from: u64) -> StoreResult<()>;
}

pub trait EditJournalStore: Send + Sync {
    fn record(&self, record: &JournalRecord) -> StoreResult<()>;

    /// Records that are neither committed nor rolled back, for recovery at startup.
    fn unfinished(&self) -> StoreResult<Vec<JournalRecord>>;

    fn remove(&self, plan: EditPlanId) -> StoreResult<()>;
}
