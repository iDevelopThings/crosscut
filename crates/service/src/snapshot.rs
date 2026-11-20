//! Revisions readers hold, and the [`Snapshot`] a provider reads one through.
//!
//! **Holding.** A reader holds the revision it answers from for the whole call, and the
//! indexer collects only revisions below the oldest one held ([`Revisions::keep_from`]). A
//! revision is held only if no collection can have dropped it already: each workspace keeps a
//! floor, the `keep_from` of its last collection, and a revision below it is refused. The
//! first time this process sees a workspace the floor is its latest revision, since an earlier
//! process may have collected anything older. So a reader that read `latest` just before a
//! pass published and collected it finds its revision below the floor and asks again, and a
//! cursor naming a collected revision is refused rather than answered from nothing.
//!
//! The lock guards two small maps per workspace and is never held across a store call.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot, SnapshotBase, SnapshotError};
use crosscut_contracts::scope::{WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::ViewStore;
use crosscut_contracts::walk::SourceReader;

/// The revisions readers hold, per workspace.
#[derive(Default)]
pub struct Revisions {
    workspaces: Mutex<HashMap<WorkspaceId, Holds>>,
}

#[derive(Default)]
struct Holds {
    /// Revisions below this sequence may have been collected.
    floor: Option<u64>,
    /// Readers per held sequence.
    held: BTreeMap<u64, usize>,
}

impl Revisions {
    /// Holds `revision` unless a collection may have dropped it. `latest` is the workspace's
    /// latest sequence as the caller read it before calling; a revision newer than that was
    /// never published as far as the caller knows.
    pub fn hold(self: &Arc<Self>, revision: WorkspaceRevision, latest: u64) -> Option<Hold> {
        let mut workspaces = lock(&self.workspaces);
        let holds = workspaces.entry(revision.workspace_id).or_default();
        let floor = *holds.floor.get_or_insert(latest);
        if revision.sequence < floor || revision.sequence > latest {
            return None;
        }
        *holds.held.entry(revision.sequence).or_default() += 1;
        Some(Hold {
            revisions: self.clone(),
            revision,
        })
    }

    /// The sequence below which a collection of the workspace may drop revisions, now that
    /// `newest` is published: the oldest one held, or `newest`. Raises the floor to it, so
    /// no reader holds a revision the collection is about to drop.
    pub fn keep_from(&self, workspace: WorkspaceId, newest: u64) -> u64 {
        let mut workspaces = lock(&self.workspaces);
        let holds = workspaces.entry(workspace).or_default();
        let oldest = holds.held.keys().next().copied().unwrap_or(newest);
        let keep = oldest.min(newest).max(holds.floor.unwrap_or(0));
        holds.floor = Some(keep);
        keep
    }

    /// Forgets a workspace whose record was pruned. Its ID is never used again.
    pub fn forget(&self, workspace: WorkspaceId) {
        lock(&self.workspaces).remove(&workspace);
    }

    fn release(&self, revision: WorkspaceRevision) {
        let mut workspaces = lock(&self.workspaces);
        let Some(holds) = workspaces.get_mut(&revision.workspace_id) else {
            return;
        };
        if let Some(count) = holds.held.get_mut(&revision.sequence) {
            *count -= 1;
            if *count == 0 {
                holds.held.remove(&revision.sequence);
            }
        }
    }
}

/// A held revision, released on drop.
pub struct Hold {
    revisions: Arc<Revisions>,
    revision: WorkspaceRevision,
}

impl Hold {
    pub fn revision(&self) -> WorkspaceRevision {
        self.revision
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.revisions.release(self.revision);
    }
}

/// One held revision, read through the view store and the checkout on disk.
pub struct StoreSnapshot {
    hold: Hold,
    root: PathBuf,
    views: Arc<dyn ViewStore>,
    reader: Arc<dyn SourceReader>,
}

impl StoreSnapshot {
    pub fn new(
        hold: Hold,
        root: PathBuf,
        views: Arc<dyn ViewStore>,
        reader: Arc<dyn SourceReader>,
    ) -> Self {
        Self {
            hold,
            root,
            views,
            reader,
        }
    }
}

impl Snapshot for StoreSnapshot {
    fn revision(&self) -> WorkspaceRevision {
        self.hold.revision
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn entry(
        &self,
        cx: &RequestContext,
        path: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError> {
        Ok(self.views.entry(cx, self.hold.revision, path)?)
    }

    fn entries(
        &self,
        cx: &RequestContext,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError> {
        Ok(self
            .views
            .entries(cx, self.hold.revision, under, after, limit)?)
    }

    /// `None` until base maps record the tree and conversion they were built from; a
    /// consumer then reads [`Snapshot::differences`] as the whole view.
    fn base(&self) -> Option<SnapshotBase> {
        None
    }

    /// The whole view, since [`Snapshot::base`] names none. Paged, but not within the
    /// contract's [`BATCH_LIMIT`](crosscut_contracts::store::BATCH_LIMIT) total until bases
    /// are reported; no consumer reads it yet.
    fn differences(
        &self,
        cx: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        let entries = self.entries(cx, None, after, limit)?;
        Ok(entries.into_iter().map(FileChange::Upsert).collect())
    }

    fn read(&self, cx: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        let Some(entry) = self.entry(cx, path)? else {
            return Err(SnapshotError::NotInRevision(path.clone()));
        };
        let on_disk = path
            .as_str()
            .split('/')
            .fold(self.root.clone(), |at, part| at.join(part));
        match self.reader.read(cx, &on_disk) {
            Ok(Some(read)) if read.content == entry.content => Ok(read.bytes.into()),
            Ok(_) => Err(SnapshotError::Superseded(path.clone())),
            Err(ProbeError::Interrupted(why)) => Err(SnapshotError::Interrupted(why)),
            Err(other) => Err(SnapshotError::Io(format!("{other:?}"))),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(sequence: u64) -> WorkspaceRevision {
        WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence,
        }
    }

    #[test]
    fn a_held_revision_bounds_collection_until_it_is_released() {
        let revisions = Arc::new(Revisions::default());
        let held = revisions.hold(rev(5), 5).unwrap();
        assert_eq!(revisions.keep_from(WorkspaceId(1), 6), 5);
        assert_eq!(revisions.keep_from(WorkspaceId(2), 6), 6, "per workspace");
        drop(held);
        assert_eq!(revisions.keep_from(WorkspaceId(1), 7), 7);
    }

    /// A reader reads `latest` as 5, then a pass publishes 6 and collects below it before
    /// the reader holds 5. The hold is refused, so the reader asks again instead of reading
    /// a collected revision.
    #[test]
    fn a_revision_collected_between_reading_latest_and_holding_it_is_refused() {
        let revisions = Arc::new(Revisions::default());
        assert!(
            revisions.hold(rev(4), 4).is_some(),
            "first sight sets the floor"
        );
        assert_eq!(revisions.keep_from(WorkspaceId(1), 6), 6);
        assert!(revisions.hold(rev(5), 5).is_none());
        assert!(revisions.hold(rev(6), 6).is_some());
    }

    /// An earlier process may have collected anything below the latest revision.
    #[test]
    fn a_workspace_first_seen_holds_nothing_older_than_its_latest_revision() {
        let revisions = Arc::new(Revisions::default());
        assert!(revisions.hold(rev(3), 8).is_none());
        assert!(revisions.hold(rev(9), 8).is_none(), "never published");
        assert!(revisions.hold(rev(8), 8).is_some());
    }
}
