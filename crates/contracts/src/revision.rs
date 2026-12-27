//! Published workspace views and the reader providers use to stay inside one.

use std::path::Path;
use std::sync::Arc;

use crate::graph::{ExtractionProfile, FactKey};
use crate::resource::{Interruption, RequestContext};
use crate::scope::WorkspaceRevision;
use crate::source::{ContentId, WorkspacePath};
use crate::store::{BaseMapKey, StoreError};

/// One file of a view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileEntry {
    pub path: WorkspacePath,
    pub content: ContentId,
    pub size: u64,
    /// The extraction whose facts describe this file in this view. `None` for a file no
    /// plugin has structural rules for, or one that was skipped; coverage reports the reason.
    pub extraction: Option<ExtractionProfile>,
}

impl FileEntry {
    pub fn fact_key(&self) -> Option<FactKey> {
        self.extraction.clone().map(|profile| FactKey {
            content: self.content,
            profile,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChange {
    /// Added, or replaced with different bytes or a different extraction.
    Upsert(FileEntry),
    Remove(WorkspacePath),
}

/// A Git tree object name in hex, as Git prints it. Opaque outside the host adapter.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TreeId(pub String);

/// The shared base a snapshot is stored against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotBase {
    pub map: BaseMapKey,
    /// The Git tree the base map describes, when it was built from one. A base built from
    /// the listing of a directory without Git cannot be checked out again and has none.
    pub tree: Option<TreeId>,
    /// Hash of the checkout's conversion settings (line endings and filters). With the tree
    /// it determines the bytes of every file in the base.
    pub conversion: [u8; 32],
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
    Store(StoreError),
    Interrupted(Interruption),
}

impl From<StoreError> for SnapshotError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Interrupted(why) => Self::Interrupted(why),
            other => Self::Store(other),
        }
    }
}

/// A checkout a workspace links, read beside it.
#[derive(Clone)]
pub struct LinkedCheckout {
    /// Its root as a path from the workspace's: `../Engine`.
    pub prefix: String,
    /// Fetched by a build, so a site means one of its definitions only when it says so.
    pub package: bool,
    pub snapshot: Arc<dyn Snapshot>,
    /// Which links, by their place in the list, its own files can name: itself and what it
    /// links.
    pub sees: Vec<usize>,
}

/// One immutable revision of a workspace. Holding it keeps the revision from being collected.
///
/// The file map lives in the view store, so every lookup can fail or be interrupted, and a
/// listing comes in pages. A view of a large repository is never materialised in memory.
pub trait Snapshot: Send + Sync {
    fn revision(&self) -> WorkspaceRevision;

    /// The checkout root on disk, for backends that load projects themselves.
    fn root(&self) -> &Path;

    fn entry(
        &self,
        cx: &RequestContext,
        path: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError>;

    /// One page of files in path order, starting after `after`, optionally only those beneath
    /// the directory `under`.
    fn entries(
        &self,
        cx: &RequestContext,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError>;

    /// The shared base this view is stored against, if any. Two snapshots with the same base
    /// hold the same files except for their [`Snapshot::differences`], so a backend that
    /// has loaded the base can serve either by applying those alone.
    fn base(&self) -> Option<SnapshotBase>;

    /// One page, in path order, of the files in which this view differs from its base: at
    /// most [`BATCH_LIMIT`](crate::store::BATCH_LIMIT) in all. With no base it is the whole
    /// view, which is then that small.
    fn differences(
        &self,
        cx: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError>;

    /// The checkouts the workspace links, each at the revision this read sees (ADR 0009). A
    /// path beneath one's `prefix` is a file of it.
    fn links(&self) -> &[LinkedCheckout] {
        &[]
    }

    /// Reads the bytes of this revision. A file that changed since returns `Superseded`,
    /// so a provider never answers for one revision from another revision's bytes.
    fn read(&self, cx: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError>;

    /// [`Snapshot::read`] of a file whose entry the caller already holds from this snapshot,
    /// such as one of a page of [`Snapshot::entries`], without looking the entry up again.
    fn read_entry(
        &self,
        cx: &RequestContext,
        entry: &FileEntry,
    ) -> Result<Arc<[u8]>, SnapshotError> {
        self.read(cx, &entry.path)
    }
}
