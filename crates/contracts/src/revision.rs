//! Published workspace views and the reader providers use to stay inside one.

use std::path::Path;
use std::sync::Arc;

use crate::scope::WorkspaceRevision;
use crate::source::{ContentId, WorkspacePath};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileEntry {
    pub path: WorkspacePath,
    pub content: ContentId,
    pub size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChange {
    /// Added, or replaced with different bytes.
    Upsert(FileEntry),
    Remove(WorkspacePath),
}

/// Everything that differs between two revisions of one workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevisionDelta {
    pub from: WorkspaceRevision,
    pub to: WorkspaceRevision,
    pub changes: Vec<FileChange>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotError {
    NotInRevision(WorkspacePath),
    /// The bytes on disk no longer hash to the revision's `ContentId`.
    Superseded(WorkspacePath),
    Io(String),
}

/// One immutable revision of a workspace. Holding it keeps the revision alive.
pub trait Snapshot: Send + Sync {
    fn revision(&self) -> WorkspaceRevision;

    /// The checkout root on disk, for backends that load projects themselves.
    fn root(&self) -> &Path;

    fn entry(&self, path: &WorkspacePath) -> Option<FileEntry>;

    fn entries(&self) -> Box<dyn Iterator<Item = FileEntry> + '_>;

    /// Reads the bytes of this revision. A file that changed since returns `Superseded`,
    /// so a provider never answers for one revision from another revision's bytes.
    fn read(&self, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError>;
}
