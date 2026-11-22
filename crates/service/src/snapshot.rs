//! Revisions readers hold, and the [`Snapshot`] a provider reads one through.
//!
//! **Holding.** A reader holds the revision it answers from for the whole call, and a cursor
//! holds its page's revision for a grace period after its last use (ADR 0006 §1, Paging): 5
//! minutes, at most 8 cursors per workspace, the least recently used going first. A pass
//! collects every revision that is neither held nor the latest ([`Revisions::keep`]), so
//! holding an old revision never holds the ones after it.
//!
//! A revision is held only if no collection can have dropped it already: each workspace keeps
//! the `newest` of its last collection, below which only the sequences that collection kept
//! remain. The first time this process sees a workspace that bound is its latest revision,
//! since an earlier process may have collected anything older. So a reader that read
//! `latest` just before a pass published and collected it finds its revision gone and asks
//! again, and a cursor naming a collected revision is refused rather than answered from
//! nothing.
//!
//! The lock guards small maps per workspace and is never held across a store call.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot, SnapshotBase, SnapshotError};
use crosscut_contracts::scope::{Timestamp, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{KEEP_LIMIT, ViewStore};
use crosscut_contracts::walk::SourceReader;

/// How long a cursor holds its revision after its last use.
pub const CURSOR_GRACE_MS: u64 = 5 * 60 * 1000;

/// Most cursor revisions a workspace holds.
pub const CURSOR_LIMIT: usize = 8;

/// The revisions readers hold, per workspace.
#[derive(Default)]
pub struct Revisions {
    workspaces: Mutex<HashMap<WorkspaceId, Holds>>,
}

#[derive(Default)]
struct Holds {
    /// The latest sequence at the last collection: below it only `kept` may remain.
    bound: Option<u64>,
    /// What the last collection kept below `bound`.
    kept: BTreeSet<u64>,
    /// Readers per held sequence.
    held: BTreeMap<u64, usize>,
    /// Cursor revisions with their last use, least recently used first.
    cursors: VecDeque<(u64, Timestamp)>,
}

impl Holds {
    /// Drops cursors past their grace or beyond the limit.
    fn expire(&mut self, now: Timestamp) {
        self.cursors
            .retain(|(_, used)| now.0.saturating_sub(used.0) < CURSOR_GRACE_MS);
        while self.cursors.len() > CURSOR_LIMIT {
            self.cursors.pop_front();
        }
    }
}

impl Revisions {
    /// Holds `revision` unless a collection may have dropped it. `latest` is the workspace's
    /// latest sequence as the caller read it before calling; a revision newer than that was
    /// never published as far as the caller knows.
    pub fn hold(self: &Arc<Self>, revision: WorkspaceRevision, latest: u64) -> Option<Hold> {
        let mut workspaces = lock(&self.workspaces);
        let holds = workspaces.entry(revision.workspace_id).or_default();
        let bound = *holds.bound.get_or_insert(latest);
        let alive = revision.sequence >= bound || holds.kept.contains(&revision.sequence);
        if !alive || revision.sequence > latest {
            return None;
        }
        *holds.held.entry(revision.sequence).or_default() += 1;
        Some(Hold {
            revisions: self.clone(),
            revision,
        })
    }

    /// Keeps `revision` for a cursor until [`CURSOR_GRACE_MS`] after `now`, or after a later
    /// use. The least recently used cursor beyond [`CURSOR_LIMIT`] is let go, and the next
    /// collection takes its revision.
    pub fn keep_cursor(&self, revision: WorkspaceRevision, now: Timestamp) {
        let mut workspaces = lock(&self.workspaces);
        let holds = workspaces.entry(revision.workspace_id).or_default();
        holds
            .cursors
            .retain(|(sequence, _)| *sequence != revision.sequence);
        holds.cursors.push_back((revision.sequence, now));
        holds.expire(now);
    }

    /// The sequences a collection of the workspace must keep besides `newest`, now that it
    /// is published: those readers and cursors hold. Records them, so no reader holds a
    /// revision the collection is about to drop. `None` when there are more than a
    /// collection may be told about, and nothing is collected then.
    pub fn keep(&self, workspace: WorkspaceId, newest: u64, now: Timestamp) -> Option<Vec<u64>> {
        let mut workspaces = lock(&self.workspaces);
        let holds = workspaces.entry(workspace).or_default();
        holds.expire(now);
        let keep: BTreeSet<u64> = holds
            .held
            .keys()
            .copied()
            .chain(holds.cursors.iter().map(|(sequence, _)| *sequence))
            .filter(|sequence| *sequence < newest)
            .collect();
        if keep.len() > KEEP_LIMIT {
            return None;
        }
        holds.bound = Some(newest);
        holds.kept.clone_from(&keep);
        Some(keep.into_iter().collect())
    }

    /// How many revisions of the workspace readers and cursors hold, for a test of the
    /// retention bound.
    pub fn held(&self, workspace: WorkspaceId) -> (usize, usize) {
        let workspaces = lock(&self.workspaces);
        workspaces
            .get(&workspace)
            .map_or((0, 0), |holds| (holds.held.len(), holds.cursors.len()))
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
    /// The held revision's base, read once: a revision never changes its base.
    base: Option<SnapshotBase>,
    root: PathBuf,
    views: Arc<dyn ViewStore>,
    reader: Arc<dyn SourceReader>,
}

impl StoreSnapshot {
    pub fn new(
        hold: Hold,
        base: Option<SnapshotBase>,
        root: PathBuf,
        views: Arc<dyn ViewStore>,
        reader: Arc<dyn SourceReader>,
    ) -> Self {
        Self {
            hold,
            base,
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

    fn base(&self) -> Option<SnapshotBase> {
        self.base.clone()
    }

    /// The revision's overlay against its base; with no base, the whole view, which the
    /// indexer keeps within [`BATCH_LIMIT`](crosscut_contracts::store::BATCH_LIMIT) files
    /// by giving a larger view a base of its own.
    fn differences(
        &self,
        cx: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        // Without a base the overlay map holds the whole view, so this is the whole view.
        Ok(self.views.overlay(cx, self.hold.revision, after, limit)?)
    }

    fn read(&self, cx: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        let Some(entry) = self.entry(cx, path)? else {
            return Err(SnapshotError::NotInRevision(path.clone()));
        };
        self.read_entry(cx, &entry)
    }

    fn read_entry(
        &self,
        cx: &RequestContext,
        entry: &FileEntry,
    ) -> Result<Arc<[u8]>, SnapshotError> {
        let path = &entry.path;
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

    fn at(ms: u64) -> Timestamp {
        Timestamp(ms)
    }

    /// A held old revision is kept and the revisions after it are not.
    #[test]
    fn a_held_revision_is_kept_and_holds_none_of_the_revisions_after_it() {
        let revisions = Arc::new(Revisions::default());
        let held = revisions.hold(rev(5), 5).unwrap();
        assert_eq!(revisions.keep(WorkspaceId(1), 9, at(0)), Some(vec![5]));
        assert_eq!(
            revisions.keep(WorkspaceId(2), 9, at(0)),
            Some(vec![]),
            "per workspace"
        );
        assert!(revisions.hold(rev(5), 9).is_some(), "kept");
        assert!(revisions.hold(rev(7), 9).is_none(), "collected");
        drop(held);
    }

    /// A reader reads `latest` as 5, then a pass publishes 6 and collects before the reader
    /// holds 5. The hold is refused, so the reader asks again instead of reading a collected
    /// revision.
    #[test]
    fn a_revision_collected_between_reading_latest_and_holding_it_is_refused() {
        let revisions = Arc::new(Revisions::default());
        drop(revisions.hold(rev(4), 4).unwrap());
        assert_eq!(revisions.keep(WorkspaceId(1), 6, at(0)), Some(vec![]));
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

    /// A cursor keeps its revision for five minutes after its last use, at most eight per
    /// workspace, the least recently used going first.
    #[test]
    fn cursors_keep_their_revision_for_the_grace_period_and_at_most_eight() {
        let revisions = Arc::new(Revisions::default());
        drop(revisions.hold(rev(1), 1));
        revisions.keep_cursor(rev(1), at(0));
        assert_eq!(revisions.keep(WorkspaceId(1), 2, at(1000)), Some(vec![1]));
        // Used again at four minutes: kept until nine.
        revisions.keep_cursor(rev(1), at(4 * 60_000));
        assert_eq!(
            revisions.keep(WorkspaceId(1), 3, at(8 * 60_000)),
            Some(vec![1])
        );
        assert_eq!(
            revisions.keep(WorkspaceId(1), 4, at(9 * 60_000)),
            Some(vec![])
        );
        assert!(revisions.hold(rev(1), 4).is_none(), "expired and collected");

        for sequence in 10..20 {
            revisions.keep_cursor(rev(sequence), at(10 * 60_000 + sequence));
        }
        assert_eq!(
            revisions.keep(WorkspaceId(1), 30, at(10 * 60_000 + 30)),
            Some((12..20).collect::<Vec<_>>()),
            "the two least recently used of ten go"
        );
    }
}
