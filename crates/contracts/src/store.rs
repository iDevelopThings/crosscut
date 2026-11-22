//! Persistence interfaces. The SQLite adapter and in-memory test doubles implement them.
//!
//! Rules every interface here follows, because every later store copies their shape:
//!
//! - **Bounded reads.** A read is a keyed lookup or a page of at most [`PAGE_LIMIT`] rows that
//!   continues from a key, each served by an index. Nothing returns a whole table and no
//!   consumer keeps a full copy in memory.
//! - **Bounded atomic writes.** A write is one batch of at most [`BATCH_LIMIT`] items applied
//!   wholly or not at all. The bound limits how long the single writer is held, which is what
//!   an interactive write waits for. A caller with more items sends several batches. Where
//!   items vary widely in size the interface also bounds what they carry, as
//!   [`FACT_ROW_LIMIT`] does for facts.
//! - **Bounded key lists.** A lookup by a list of keys takes at most [`PAGE_LIMIT`] keys and
//!   refuses more with [`StoreError::BatchTooLarge`].
//! - **Derived rows are written by bounded calls too.** Whatever the store derives from a
//!   write, such as the name postings behind [`SymbolIndex`], is never written as a side
//!   effect of unbounded size. The caller drives it with a call that does a bounded amount
//!   and reports what is left.
//! - **Nothing grows without a collection rule.** Each kind of stored state names the bounded
//!   call that removes what is no longer referred to. State keyed by a workspace is deleted
//!   in bounded batches before the workspace's record, which goes last, so a stop at any
//!   point leaves the retired record still naming what remains.
//! - **Request control.** Every call takes the [`RequestContext`]. The class and origin place
//!   it in the store's fair queues. A caller that is cancelled or out of time while it waits
//!   for a connection or for the writer leaves the queue with [`StoreError::Interrupted`] and
//!   its work does not run. Work that has started runs to its end.
//!
//! Workspace identity and edit-journal records are durable. Everything else can be rebuilt.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::edit::{EditPlanId, JournalRecord, JournalState};
use crate::graph::{DefinitionFact, EdgeKind, FactKey, FileFacts, ReferenceFact, SymbolKind};
use crate::plugin::LanguageId;
use crate::resource::{Interruption, RequestContext};
use crate::revision::{FileChange, FileEntry, SnapshotBase, TreeId};
use crate::scope::{
    CheckoutKind, NestedCheckout, RepositoryId, RepositoryKind, RootIdentity, Timestamp,
    WorkspaceId, WorkspaceRevision,
};
use crate::source::{ContentId, WorkspacePath};

/// Most rows one read returns. A larger `limit` is clamped.
pub const PAGE_LIMIT: u32 = 1024;

/// Most items one write batch carries. A larger batch is refused with
/// [`StoreError::BatchTooLarge`] and nothing is written.
pub const BATCH_LIMIT: usize = 1024;

/// Most definitions plus references one write carries in total, whether stored as facts
/// ([`FactStore::put_many`]) or derived as postings ([`ViewStore::index_names`]), so a batch
/// of generated files cannot hold the writer for seconds. It is also the most one file may
/// yield: a record larger than this is refused, and the indexer reports the file as a
/// coverage gap instead of indexing it.
pub const FACT_ROW_LIMIT: usize = 65_536;

/// Most posting rows one call writes or deletes ([`ViewStore::index_names`] and the
/// collection calls), in whole files. Smaller than [`FACT_ROW_LIMIT`] because a posting row
/// costs two index insertions at scattered keys where a fact row costs none of its own: on
/// the plan's workload, 65,536 posting rows held the single writer for 1.6 seconds, which
/// every other repository's write then waits behind. One file with more rows than this is
/// still written alone in one call, so that worst case remains for a generated file.
pub const POSTING_ROW_BATCH: usize = 8_192;

/// Most revision sequences one [`ViewStore::collect_revisions`] call is told to keep. A
/// larger list is refused with [`StoreError::BatchTooLarge`] and nothing is deleted.
pub const KEEP_LIMIT: usize = 256;

/// Why a store call failed. Callers retry, report or refuse to start depending on the case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreError {
    /// A queue was full or the database was locked past the wait limit. Retrying may succeed.
    Busy,
    /// The caller was cancelled or ran out of time before its work started. Nothing ran.
    Interrupted(Interruption),
    /// A write broke a schema rule, such as a reference to a missing record.
    Constraint(String),
    /// A stored value cannot be decoded, or the file is damaged.
    Corrupt(String),
    /// The database was written by a newer schema than this build knows.
    Incompatible {
        found: u32,
        supported: u32,
    },
    /// A value cannot be stored faithfully, such as a path that is not valid Unicode.
    Unrepresentable(String),
    /// A write carried more than [`BATCH_LIMIT`] items or more than its row limit, a key
    /// list more than [`PAGE_LIMIT`] keys, or an overlay would outgrow [`BATCH_LIMIT`]
    /// files. Nothing was written. The caller sends less, or builds a new base.
    BatchTooLarge {
        items: usize,
    },
    /// A continuation cursor this call did not issue: malformed, or issued by a call over
    /// other records, so continuing from it would skip or repeat them. Nothing was read or
    /// written. The caller's argument is wrong, not the store.
    ForeignCursor(String),
    Io(String),
    /// A defect in the store itself, such as a statement that does not match its schema, or
    /// a write job that panicked. Retrying will not help.
    Internal(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Key for comparing checkout roots on a case-insensitive filesystem: components lower-cased
/// and joined with `/`. The store indexes it. Identity, never this key, decides sameness.
pub fn root_key(root: &Path) -> String {
    root.components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

// ---------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------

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
    pub created_at: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceRecord {
    pub id: WorkspaceId,
    pub repository: RepositoryId,
    pub kind: CheckoutKind,
    /// Last known path. An attribute, never the key.
    pub root: PathBuf,
    pub identity: RootIdentity,
    /// Submodules beneath the root, from the latest probe.
    pub nested: Vec<NestedCheckout>,
    pub created_at: Timestamp,
    pub last_opened_at: Timestamp,
    /// Set once the checkout was found replaced, or gone and unused for the retention period.
    /// The record is kept, so an old ID gets a precise error, until it is pruned.
    pub retired_at: Option<Timestamp>,
}

impl WorkspaceRecord {
    pub fn is_live(&self) -> bool {
        self.retired_at.is_none()
    }
}

/// Position in the order of [`RegistryRead::live_workspaces_opened_before`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenedCursor {
    pub last_opened_at: Timestamp,
    pub workspace: WorkspaceId,
}

/// Indexed reads of repository and workspace records, all from one consistent state of the
/// store: a read snapshot, or the transaction in progress.
pub trait RegistryRead {
    fn repository(&self, id: RepositoryId) -> StoreResult<Option<RepositoryRecord>>;

    fn repository_by_anchor(
        &self,
        kind: RepositoryKind,
        anchor_identity: &RootIdentity,
    ) -> StoreResult<Option<RepositoryRecord>>;

    fn workspace(&self, id: WorkspaceId) -> StoreResult<Option<WorkspaceRecord>>;

    /// Live and retired records of one directory incarnation in a repository, live first,
    /// then most recently retired. A directory incarnation gets one record that is retired
    /// and revived in place, so the list is short by construction; at most [`PAGE_LIMIT`].
    fn workspaces_by_identity(
        &self,
        repository: RepositoryId,
        identity: &RootIdentity,
    ) -> StoreResult<Vec<WorkspaceRecord>>;

    /// Live records whose root has this [`root_key`]. Registration retires the previous
    /// occupant of a path, so the list is short by construction; at most [`PAGE_LIMIT`].
    fn live_workspaces_at(&self, root: &Path) -> StoreResult<Vec<WorkspaceRecord>>;

    /// One page of repositories ordered by ID, starting after `after`. For status reports.
    fn repositories(
        &self,
        after: Option<RepositoryId>,
        limit: u32,
    ) -> StoreResult<Vec<RepositoryRecord>>;

    /// One page of a repository's live workspaces ordered by ID, starting after `after`.
    fn live_workspaces_in(
        &self,
        repository: RepositoryId,
        after: Option<WorkspaceId>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>>;

    /// One page of live workspaces last opened before `before`, oldest first, starting after
    /// `after`. Maintenance uses it to find checkouts that were removed and never reopened.
    fn live_workspaces_opened_before(
        &self,
        before: Timestamp,
        after: Option<OpenedCursor>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>>;

    /// The first `limit` workspaces retired before `retired_before`, oldest retirement
    /// first, then by ID: exactly those [`RegistryTransaction::prune_retired`] deletes with
    /// the same arguments. Maintenance deletes what else is stored for them, in bounded
    /// batches, before it prunes them.
    fn retired_workspaces_before(
        &self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>>;
}

/// Reads and writes inside one write transaction of the store.
pub trait RegistryTransaction: RegistryRead {
    /// Inserts or replaces by ID.
    fn put_repository(&mut self, record: &RepositoryRecord) -> StoreResult<()>;

    /// Inserts or replaces by ID, including the whole nested list.
    fn put_workspace(&mut self, record: &WorkspaceRecord) -> StoreResult<()>;

    /// Deletes up to `limit` workspaces retired before `retired_before`, oldest first, then
    /// repositories left with no workspace and no child repository. Returns the deleted
    /// workspaces for the report. Fewer than `limit` means none are left.
    ///
    /// A record is deleted last. What else the store keys by a workspace, its revisions,
    /// overlays and postings ([`ViewStore::forget_workspace`]) and its stat records
    /// ([`HashCacheStore::forget_workspace`]), is deleted first in bounded batches by
    /// maintenance, for the workspaces [`RegistryRead::retired_workspaces_before`] lists.
    /// A record that still has such rows fails the transaction with
    /// [`StoreError::Constraint`], so nothing can be left that no record names. Unfinished
    /// edit-journal records do not hold a record back; recovery owns them.
    /// A `limit` above [`BATCH_LIMIT`] is refused with [`StoreError::BatchTooLarge`], never
    /// clamped, so a short result always means the end.
    fn prune_retired(
        &mut self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>>;
}

/// The work of one registry transaction. It runs on the store's writer, so it must only read
/// and write through the transaction: no filesystem access, no process, no lock, no waiting,
/// and a bounded number of operations. Everything it needs from outside is captured by value.
pub type RegistryJob = Box<dyn FnOnce(&mut dyn RegistryTransaction) -> StoreResult<()> + Send>;

/// Durable repository and workspace identity. Attachments are not stored.
///
/// The store's single writer is the only point where registrations are serialized. A
/// find-or-create is one [`RegistryStore::transact`] job that reads and then writes, so two
/// concurrent registrations of one checkout cannot both create it and no caller needs a lock
/// of its own around the store.
pub trait RegistryStore: Send + Sync {
    /// Runs `job` against one read snapshot. `job` runs on the calling thread.
    fn read(
        &self,
        cx: &RequestContext,
        job: &mut dyn FnMut(&dyn RegistryRead) -> StoreResult<()>,
    ) -> StoreResult<()>;

    /// Runs `job` in one write transaction: committed if it returns `Ok`, rolled back
    /// entirely if it returns `Err` or panics. Returns the job's result.
    fn transact(&self, cx: &RequestContext, job: RegistryJob) -> StoreResult<()>;
}

impl dyn RegistryStore + '_ {
    /// [`RegistryStore::read`] returning the job's value.
    pub fn view<T>(
        &self,
        cx: &RequestContext,
        job: impl FnOnce(&dyn RegistryRead) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut job = Some(job);
        let mut value = None;
        self.read(cx, &mut |registry| {
            let job = job
                .take()
                .ok_or_else(|| StoreError::Internal("a read job was run twice".into()))?;
            value = Some(job(registry)?);
            Ok(())
        })?;
        value.ok_or_else(|| StoreError::Internal("a read job was not run".into()))
    }

    /// [`RegistryStore::transact`] returning the job's value.
    pub fn update<T: Send + 'static>(
        &self,
        cx: &RequestContext,
        job: impl FnOnce(&mut dyn RegistryTransaction) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        let slot = Arc::new(Mutex::new(None));
        let filled = slot.clone();
        self.transact(
            cx,
            Box::new(move |registry| {
                let value = job(registry)?;
                *filled.lock().unwrap_or_else(|held| held.into_inner()) = Some(value);
                Ok(())
            }),
        )?;
        slot.lock()
            .unwrap_or_else(|held| held.into_inner())
            .take()
            .ok_or_else(|| StoreError::Internal("a write job was not run".into()))
    }
}

// ---------------------------------------------------------------------------------------
// Extraction facts
// ---------------------------------------------------------------------------------------

/// Immutable extraction results shared by every checkout with the same bytes under the same
/// rules. Storing a record writes that record and nothing else: making its names findable in
/// a view is [`ViewStore::index_names`], a separate bounded call.
pub trait FactStore: Send + Sync {
    /// Which keys already have a record, in order. An indexing pass asks before it parses, so
    /// a byte-identical sibling checkout parses nothing. At most [`PAGE_LIMIT`] keys.
    ///
    /// The pass stores the file entries that name a content before it asks, not after. A
    /// record an entry names is never collected, so an answer of `true` then stays true;
    /// asked first, an old record nothing yet refers to could be collected between the
    /// answer and the entry, and the file would stay a gap.
    fn present(&self, cx: &RequestContext, keys: &[FactKey]) -> StoreResult<Vec<bool>>;

    /// One result per key, in order, for a prefix of the keys: the answer stops before a
    /// record that would take the definitions and references returned past
    /// [`FACT_ROW_LIMIT`], and always covers the first key. The caller asks again for the
    /// keys left over. At most [`PAGE_LIMIT`] keys.
    fn get_many(
        &self,
        cx: &RequestContext,
        keys: &[FactKey],
    ) -> StoreResult<Vec<Option<Arc<FileFacts>>>>;

    /// One result per key, in order, for every key: [`FactStore::get_many`] asked again for
    /// the keys each bounded answer left out, at most [`PAGE_LIMIT`] keys a call. Each answer
    /// covers its first key, so this ends after at most one call per key.
    fn get_all(
        &self,
        cx: &RequestContext,
        keys: &[FactKey],
    ) -> StoreResult<Vec<Option<Arc<FileFacts>>>> {
        let mut all = Vec::with_capacity(keys.len());
        while all.len() < keys.len() {
            let rest = &keys[all.len()..];
            let asked = &rest[..rest.len().min(PAGE_LIMIT as usize)];
            let got = self.get_many(cx, asked)?;
            if got.is_empty() || got.len() > asked.len() {
                return Err(StoreError::Corrupt(format!(
                    "a fact read of {} keys answered {}",
                    asked.len(),
                    got.len()
                )));
            }
            all.extend(got);
        }
        Ok(all)
    }

    /// Stores every record in one transaction. A key that already has a record is left as it
    /// is, since equal keys mean equal facts. Bounded by [`BATCH_LIMIT`] records and by
    /// [`FACT_ROW_LIMIT`] definitions, references and unreadable ranges in total; a single
    /// record above [`FACT_ROW_LIMIT`] can never be stored.
    ///
    /// Refused with [`StoreError::Unrepresentable`], and nothing written, when a record is
    /// not well formed: a range that ends before it starts, or a `container` or `enclosing`
    /// that is not the index of one of the record's own definitions. What is stored can
    /// therefore be indexed into without checking.
    fn put_many(&self, cx: &RequestContext, facts: Vec<(FactKey, FileFacts)>) -> StoreResult<()>;

    /// Examines up to `limit` records, continuing after `after`, and deletes those that no
    /// file map refers to and that were stored before `stored_before`, so a record an
    /// indexing pass has just written is not collected before its view is published. The
    /// bound is on records examined, not deleted: a store in which every record is in use
    /// costs a sweep the same as one full of garbage.
    fn collect_unreferenced(
        &self,
        cx: &RequestContext,
        stored_before: Timestamp,
        after: Option<SweepCursor>,
        limit: u32,
    ) -> StoreResult<Sweep>;
}

/// Where a collection sweep continues. Opaque to the caller. `scope` names the sweep that
/// issued it; a cursor presented to another sweep is refused with
/// [`StoreError::ForeignCursor`], never read as a position in the wrong records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SweepCursor {
    pub scope: u64,
    pub position: u64,
}

/// What one bounded step of a collection sweep did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sweep {
    pub deleted: u32,
    /// `None` when the sweep reached the end.
    pub next: Option<SweepCursor>,
}

// ---------------------------------------------------------------------------------------
// File maps
// ---------------------------------------------------------------------------------------

/// Identifies a shared base file map. The indexer computes it as a hash over everything that
/// determines the map: the tree it describes (a Git tree, or the listing of a directory
/// without Git), the checkout's conversion settings, and which extraction profile applies to
/// which files. Checkouts that agree on all of these share one base and store nothing more
/// than their differences from it.
///
/// A base is not rebuilt for every commit. The indexer publishes a checkout against a sealed
/// base its repository already has, with the checkout's differences as the overlay, and
/// builds a new base only when no existing one leaves an overlay within [`BATCH_LIMIT`]. A
/// repository therefore holds a handful of bases, not one per worktree or commit, which is
/// what the disk price of per-base postings depends on.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BaseMapKey(pub [u8; 32]);

/// What a base map was built from, kept with it so a snapshot can name the tree to check out
/// ([`SnapshotBase`]). Its key already covers it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaseOrigin {
    /// The one Git tree whose checkout, under `conversion`, writes every file the base holds.
    /// The checkout may write more: the walk settings and the plugins' selection leave some
    /// files out of the base. `None` for a base made from a listing, or from several checkouts' trees (a
    /// repository with nested checkouts), which no single tree reproduces.
    pub tree: Option<TreeId>,
    /// The conversion settings hash of the checkout the tree base was made from
    /// ([`WalkedGit::conversion`](crate::walk::WalkedGit::conversion)). All zeros for a
    /// listing base, whose key covers its files' content and not how they were converted.
    pub conversion: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BaseMapState {
    /// Entries are still being added. No revision may refer to it yet.
    Building,
    Sealed,
    /// Being deleted by [`ViewStore::collect_bases`], because nothing referred to it. It
    /// can no longer be extended, sealed, indexed or published against. A caller that needs
    /// this base calls `collect_bases` until the state is `None`, then builds it again.
    Deleting,
}

/// A new revision of one workspace: a base, plus the workspace's differences from it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Publication {
    pub revision: WorkspaceRevision,
    pub overlay: Overlay,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Overlay {
    /// The overlay of the previous revision `from` with these changes applied on top, at
    /// most [`BATCH_LIMIT`] of them. The base is unchanged. `from` must be the workspace's
    /// latest revision. Refused with
    /// [`StoreError::BatchTooLarge`], carrying the size it would reach, when the resulting
    /// overlay would exceed [`BATCH_LIMIT`] files.
    Amend { from: u64, changes: Vec<FileChange> },
    /// A different base, or the first revision. `changes` is the complete overlay relative
    /// to `base`: files the workspace adds, replaces or lacks. With no base it is the whole
    /// file list, so only a view of at most [`BATCH_LIMIT`] files goes without one. A
    /// directory without Git gets a base like any other, keyed by its listing.
    ///
    /// An overlay never exceeds [`BATCH_LIMIT`] files, which is what bounds every lookup
    /// that merges it with its base. One that would is the signal to build a new base that
    /// already contains the changes; [`PublishedRevision::overlay_len`] lets the indexer
    /// see that coming.
    Replace {
        base: Option<BaseMapKey>,
        changes: Vec<FileChange>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublishedRevision {
    pub revision: WorkspaceRevision,
    pub base: Option<BaseMapKey>,
    /// Files in the view.
    pub files: u64,
    /// Entries in the overlay: files the workspace adds, replaces or lacks relative to its
    /// base. At most [`BATCH_LIMIT`].
    pub overlay_len: u32,
}

/// What [`ViewStore::index_names`] works on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    /// A base map, building or sealed.
    Base(BaseMapKey),
    /// The overlay files of a workspace, in whichever retained revision holds them.
    Overlay(WorkspaceId),
}

/// Where a pass of [`ViewStore::index_names`] continues. Opaque to the caller. `scope`
/// names the target that issued it; a cursor presented with another target is refused with
/// [`StoreError::ForeignCursor`], so a pass can never skip files and report that it finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexCursor {
    pub scope: u64,
    pub position: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IndexProgress {
    /// Files posted by this call.
    pub posted: u32,
    /// Where the pass continues; `None` when it has examined every unposted file. Not a
    /// count of what is left: an exact one would need a scan, or a counter kept by every
    /// write that touches a shared file.
    pub next: Option<IndexCursor>,
}

/// File maps of published revisions. A reader sees a whole revision or none of it.
///
/// A retired workspace's revisions are deleted by [`ViewStore::forget_workspace`] before its
/// registry record is pruned. Base maps are shared, so they are collected, with their
/// postings, by [`ViewStore::collect_bases`] once nothing refers to them.
pub trait ViewStore: Send + Sync {
    fn base_state(&self, cx: &RequestContext, key: BaseMapKey)
    -> StoreResult<Option<BaseMapState>>;

    /// Adds entries to a base that is being built, creating it on the first call with
    /// `origin`. Refused with [`StoreError::Constraint`] once the base is sealed, for an
    /// `origin` other than the one it was created with, or for a path the base already has
    /// with a different entry: entries are added, never replaced. An entry equal to the one
    /// stored is accepted and changes nothing, since a base's key determines its origin and
    /// entries, so a build that was interrupted is finished by running it again whole.
    fn extend_base(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        origin: &BaseOrigin,
        entries: Vec<FileEntry>,
    ) -> StoreResult<()>;

    /// One page of a base's own entries in path order, starting after `after`, whether it is
    /// building or sealed: what the indexer compares a checkout with to choose the base that
    /// leaves it the smallest overlay. Empty for a base that does not exist.
    fn base_entries(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>>;

    /// Makes the base immutable and usable by revisions.
    fn seal_base(&self, cx: &RequestContext, key: BaseMapKey) -> StoreResult<()>;

    /// Publishes a revision atomically. Its sequence must be greater than every sequence
    /// ever published for the workspace, including revisions since collected, and its base,
    /// if any, sealed. The workspace must be registered and live. Refused with
    /// [`StoreError::Constraint`] when a path is changed twice in one publication.
    ///
    /// The store keeps the overlay minimal, so the caller need not know what the base
    /// holds: an upsert equal to the base's entry for that path, or a removal of a path the
    /// base does not have, leaves no overlay entry. That costs one keyed probe per change.
    fn publish(&self, cx: &RequestContext, publication: Publication) -> StoreResult<()>;

    fn latest(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> StoreResult<Option<PublishedRevision>>;

    /// The base `revision` is stored against, with the origin the base was created with:
    /// what a semantic worker needs to load that base once for every view on it. `None` for
    /// a revision with no base. Refused like [`ViewStore::entry`] for a revision that is not
    /// stored.
    fn revision_base(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
    ) -> StoreResult<Option<SnapshotBase>>;

    fn entry(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<FileEntry>>;

    /// One page of a revision's files in path order, starting after `after`, optionally only
    /// those beneath the directory `under`. Base and overlay are merged by the store. Costs
    /// the page plus the overlay's files in the range, including versions superseded in
    /// revisions [`ViewStore::collect_revisions`] has not yet removed; [`SymbolIndex::gaps`]
    /// and [`SymbolIndex::counts`] pay the same. The indexer therefore collects after it
    /// publishes, not on a timer.
    fn entries(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>>;

    /// Makes findable, through [`SymbolIndex`], the names of files whose entry and facts are
    /// both stored but whose postings are not yet written. One call examines at most
    /// [`PAGE_LIMIT`] entries of the target's stored list of unposted files, continuing
    /// after `after`, and writes whole files up to [`POSTING_ROW_BATCH`] posting rows. A pass
    /// is the calls from `after: None` until `next` is `None`. The indexer runs a pass
    /// after storing facts and entries, in either order; lookups meanwhile answer from
    /// what is posted and report the rest as gaps.
    ///
    /// An entry joins the unposted list when it is added. One whose facts are not stored
    /// is passed over at one keyed probe and stays a gap, to be picked up by a later pass;
    /// an entry with no extraction profile never joins. The store keeps no position of its
    /// own, so a pass costs in proportion to the unposted entries, not to the file map.
    ///
    /// Postings of a base are shared by every checkout on it and written once. Postings of
    /// a workspace's overlay belong to one stored version of one file, so they are written
    /// once per changed file, serve every revision whose overlay holds that version, and
    /// are deleted by [`ViewStore::collect_revisions`] when no revision does. A revision's
    /// lookups therefore never change except to gain files. Only current files are
    /// posted: a version superseded before it was posted stays a gap in the older
    /// revisions that hold it.
    fn index_names(
        &self,
        cx: &RequestContext,
        target: IndexTarget,
        after: Option<IndexCursor>,
    ) -> StoreResult<IndexProgress>;

    /// One page, in path order, of the revision's overlay: exactly the files in which the
    /// workspace differs from its base. A consumer that already holds state for the base,
    /// such as a compiler worker shared between sibling checkouts, reads this instead of
    /// the whole view.
    fn overlay(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileChange>>;

    /// Drops every revision of the workspace except the latest and those whose sequence is in
    /// `keep`, oldest first and each one whole, together with the overlay versions and their
    /// postings that no remaining revision holds (ADR 0006 §1, Paging). The caller owns the
    /// snapshots and cursors handed to readers and passes every sequence any of them still
    /// holds, so nothing a reader can see is dropped, and holding an old revision never keeps
    /// the revisions after it. `keep` holds at most [`KEEP_LIMIT`] sequences; a sequence in it
    /// that is not stored is ignored. One call deletes at most `limit` revisions, at most
    /// [`PAGE_LIMIT`] overlay files and at most [`POSTING_ROW_BATCH`] posting rows, and
    /// returns `true` when nothing but the latest and `keep` is left. This is what keeps a
    /// long-lived worktree's edit history out of its reads and lookups and off the disk.
    fn collect_revisions(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        keep: &[u64],
        limit: u32,
    ) -> StoreResult<bool>;

    /// Deletes what is stored for a retired workspace: first its revisions, oldest first,
    /// then the overlay files and postings they leave behind. One call deletes at most
    /// `limit` revisions and overlay files together and at most [`POSTING_ROW_BATCH`]
    /// posting rows, and returns `true` when nothing is left, after which its record can be
    /// pruned. Refused with [`StoreError::Constraint`] for a live workspace.
    ///
    /// No overlay file is deleted while a revision is left, and the newest revisions go
    /// last, so a workspace revived between two calls has its newest revisions whole, and
    /// can amend the latest, or has none, and its next publication must be a `Replace`.
    /// The highest sequence ever published is kept until the workspace's record is pruned,
    /// so a workspace revived after `true` still cannot reuse a sequence.
    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool>;

    /// Deletes base maps no revision refers to that were created before `created_before`,
    /// with their postings, one base at a time: at most `limit` entries and at most
    /// [`POSTING_ROW_BATCH`] posting rows per call. Returns `true` when none are left. A
    /// base it has started on is [`BaseMapState::Deleting`] until it is gone, and is
    /// finished whatever cutoff later calls pass.
    fn collect_bases(
        &self,
        cx: &RequestContext,
        created_before: Timestamp,
        limit: u32,
    ) -> StoreResult<bool>;
}

// ---------------------------------------------------------------------------------------
// Name lookups over a view
// ---------------------------------------------------------------------------------------

/// How a name is matched. Every mode is served by an index seek on the name, never by
/// reading every fact of the view.
///
/// There is no substring or fuzzy mode: ranked search reads the view's distinct names
/// through [`SymbolIndex::definition_names`] and looks each chosen name up exactly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NameMatch {
    Exact(String),
    /// Ignoring case.
    Prefix(String),
}

/// Where a hit list continues. Opaque: the store chooses an order it can continue by index
/// seeks, and only promises that it is stable for one revision and groups hits by name. It
/// carries a position in the base's postings and one in the overlay's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HitCursor(pub Vec<u8>);

/// One page of hits. `next` is `None` when the list is complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HitPage<T> {
    pub hits: Vec<T>,
    pub next: Option<HitCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefinitionHit {
    pub path: WorkspacePath,
    pub content: ContentId,
    /// The plugin whose rules produced the fact.
    pub language: LanguageId,
    /// Position in the file's [`FileFacts::definitions`].
    pub index: u32,
    pub definition: DefinitionFact,
    /// The names of the definitions it is inside, following `container` outward; outermost
    /// first. Stored with the posting, so a hit costs no further read.
    pub containers: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferenceHit {
    pub path: WorkspacePath,
    pub content: ContentId,
    /// The plugin whose rules produced the fact.
    pub language: LanguageId,
    /// Position in the file's [`FileFacts::references`].
    pub index: u32,
    pub reference: ReferenceFact,
    /// The definition the reference occurs in, which is the source of the edge. Carried
    /// here so an incoming-edge page needs no second read per hit.
    pub enclosing: Option<DefinitionFact>,
}

/// A file a lookup may miss, and why: what [`SymbolIndex::gaps`] lists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GapFile {
    pub file: FileEntry,
    pub kind: GapKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GapKind {
    /// Its names are findable, but its facts record ranges the parser could not read, so
    /// definitions there may be missing.
    ParseErrors,
    /// None of its names are findable: its facts are not stored, or not yet posted.
    NotIndexed,
}

/// Whole-view totals.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IndexCounts {
    pub files: u64,
    /// Files whose names are findable.
    pub indexed: u64,
    /// Indexed files whose facts record a range the parser could not read.
    pub with_parse_errors: u64,
}

/// Name lookups that answer for exactly the files of one revision. Symbol search and edge
/// exploration are built on them.
///
/// **How it is stored.** Name postings (name, file, position) are kept per base map, shared
/// by every checkout on that base, and per workspace for the files of its overlay. A lookup
/// seeks both in the same order and merges the two streams; a base hit is dropped when the
/// overlay replaces or removes its file, which is one keyed probe. A design that seeks one
/// name index shared by all repositories and then filters by the view does not meet the
/// bound below.
///
/// **Cost of one call.** At most `limit` hits plus the candidates examined to find them, and
/// a call stops with `next` set once it has examined [`PAGE_LIMIT`] candidates, so no call
/// is unbounded whatever `kinds` and `under` reject. Neither the size of the overlay nor the
/// facts of another base, workspace or repository enter into it, and continuing a list
/// repeats none of the earlier pages' work. Candidates include overlay files superseded in
/// revisions that are still retained, until [`ViewStore::collect_revisions`] removes them.
///
/// **What it answers for.** The files whose postings [`ViewStore::index_names`] has written.
/// [`SymbolIndex::counts`] and [`SymbolIndex::gaps`] report the rest.
pub trait SymbolIndex: Send + Sync {
    /// Definitions in the view whose name matches. Empty `kinds` means every kind. An
    /// exact match seeks the name itself, so names that differ from it only by case are
    /// never read. Case is ignored character by character, so a prefix matches whatever
    /// follows it. A limit of zero is treated as one. A cursor belongs to the call that
    /// returned it: the same revision, match, kinds and directory. Presented with any
    /// other it is refused, as [`StoreError::ForeignCursor`], never answered with an empty
    /// or restarted list.
    #[allow(clippy::too_many_arguments)]
    fn definitions(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<DefinitionHit>>;

    /// Definitions named exactly each of `names`, at most `limit_each` per name, one list
    /// per name in order. What resolving the outgoing references of one symbol needs, in one
    /// call instead of one per reference. Per name it costs two seeks and the candidates
    /// examined, which stop at `limit_each` hits or four times that many candidates,
    /// whichever comes first; candidates are definitions with exactly that name, so only
    /// files the overlay replaces and superseded overlay versions are examined without
    /// being hits. At most [`PAGE_LIMIT`] names and [`BATCH_LIMIT`] rows in all
    /// (`names.len() * limit_each`), refused beyond. A list may be incomplete.
    fn definitions_named(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        names: &[String],
        limit_each: u32,
    ) -> StoreResult<Vec<Vec<DefinitionHit>>>;

    /// One page of the distinct names of the view's definitions, in the order of their
    /// lower-case fold and then the name itself, after `after` when given. What ranked
    /// search scores. It may hold a name only a file the overlay replaces still defines, or
    /// a superseded overlay version, so an exact lookup of a name can find nothing; it never
    /// misses a posted definition's name. One range seek of a list of the base's distinct
    /// names, kept with its postings, and one of the overlay's postings; at most
    /// [`PAGE_LIMIT`] names, a limit of zero being treated as one. Fewer than `limit` means
    /// the list is complete.
    fn definition_names(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<String>>;

    /// References in the view that mention exactly `name`: the reverse edges of every
    /// definition with that name. Empty `kinds` means every kind.
    fn references_to(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &str,
        kinds: &[EdgeKind],
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<ReferenceHit>>;

    /// One file's entry and facts, for outlines and outgoing edges. A keyed lookup; the
    /// facts are at most [`FACT_ROW_LIMIT`] rows.
    fn file_facts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>>;

    /// Totals for the whole view: the base map's totals, kept as its postings are written,
    /// corrected for the files the overlay replaces or removes. That correction is at most
    /// one keyed probe per overlay file, so the call is bounded by [`BATCH_LIMIT`] probes.
    /// There are no per-directory totals, because nothing short of reading the directory's
    /// files could answer them.
    fn counts(&self, cx: &RequestContext, revision: WorkspaceRevision) -> StoreResult<IndexCounts>;

    /// One page, in path order, of files in the view that structural rules apply to but that
    /// a lookup may miss: files whose facts are not stored or not yet posted, and files with
    /// unreadable ranges. A file with no extraction profile has no symbols to miss and is not
    /// listed. Served from a list of gaps the store keeps beside the postings, so a fully
    /// indexed view answers with one seek that finds nothing; it is never computed by
    /// reading the view.
    fn gaps(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<GapFile>>;
}

// ---------------------------------------------------------------------------------------
// Stat cache
// ---------------------------------------------------------------------------------------

/// What a file looked like when it was last hashed. Unchanged values mean unchanged bytes,
/// unless the stat was [racy](crate::walk::FileStat::racy) when it was taken.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatRecord {
    pub path: WorkspacePath,
    pub size: u64,
    /// Last write time in 100 ns ticks.
    pub modified_ticks: u64,
    /// Metadata change time in 100 ns ticks, which a tool that restores timestamps cannot
    /// set back. Zero where the filesystem does not report it.
    pub changed_ticks: u64,
    /// When the stat was taken, in 100 ns ticks since 1601
    /// ([`SourceBytes::stat_taken_ticks`](crate::walk::SourceBytes::stat_taken_ticks)).
    pub taken_ticks: u64,
    pub content: ContentId,
}

impl StatRecord {
    /// Whether `stat`, just read from the file, proves it still holds `content`: its values
    /// are the recorded ones and they were not racy when recorded. A racy record is read
    /// again on the next pass, which records the stat anew, so a file stays racy only until
    /// a pass reads it a timer period after its last write.
    pub fn proves(&self, stat: &crate::walk::FileStat) -> bool {
        self.size == stat.size
            && self.modified_ticks == stat.modified_ticks
            && self.changed_ticks == stat.changed_ticks
            && !stat.racy(self.taken_ticks)
    }
}

/// What lets an indexing pass avoid re-reading files: a stat cache per workspace. Every
/// [`ContentId`] here was learned by hashing the file's working bytes once, never taken from
/// Git's index, whose blob IDs do not prove the bytes on disk.
pub trait HashCacheStore: Send + Sync {
    /// One result per path, in order, for any file of one workspace. At most [`PAGE_LIMIT`]
    /// paths.
    fn stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        paths: &[WorkspacePath],
    ) -> StoreResult<Vec<Option<StatRecord>>>;

    /// Deletes up to `limit` stat records of a retired workspace, a limit of zero being
    /// treated as one. Returns `true` when none are left, after which its record can be
    /// pruned. Refused with [`StoreError::Constraint`] for a live workspace.
    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool>;

    /// Upserts and removals in one transaction. Both lists count toward [`BATCH_LIMIT`].
    /// Refused with [`StoreError::Constraint`] unless the workspace is registered and live,
    /// so nothing is added to a workspace maintenance is draining.
    fn record_stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        upserts: Vec<StatRecord>,
        removals: Vec<WorkspacePath>,
    ) -> StoreResult<()>;
}

// ---------------------------------------------------------------------------------------
// Edit journal
// ---------------------------------------------------------------------------------------

/// The edit journal (ADR 0007 §4). A record holds its plan's files with the content IDs
/// recovery tells its own writes by; the staged bytes themselves are files beside their
/// targets. Live applications remove their record when they end; records recovery finished
/// are kept for `workspace.status` until the workspace's next application removes them.
pub trait EditJournalStore: Send + Sync {
    /// Records a plan in [`JournalState::Staged`] with its operations, once. More than
    /// [`BATCH_LIMIT`] operations are refused with [`StoreError::BatchTooLarge`].
    fn begin(&self, cx: &RequestContext, record: JournalRecord) -> StoreResult<()>;

    /// Records progress. Only the state is written, however large the plan is, but for the
    /// paths a [`JournalState::Conflicted`] names.
    fn advance(
        &self,
        cx: &RequestContext,
        plan: EditPlanId,
        state: JournalState,
    ) -> StoreResult<()>;

    /// One page, ordered by plan ID, of records still [`JournalState::Staged`] or
    /// [`JournalState::Applying`], for recovery at startup.
    fn unfinished(
        &self,
        cx: &RequestContext,
        after: Option<EditPlanId>,
        limit: u32,
    ) -> StoreResult<Vec<JournalRecord>>;

    /// Up to `limit` of the workspace's records in a final state (committed, rolled back or
    /// conflicted), ordered by plan ID: what recovery left to report.
    fn finished(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<Vec<JournalRecord>>;

    /// Deletes a record and its operations. Deleting one that is gone is not an error.
    fn remove(&self, cx: &RequestContext, plan: EditPlanId) -> StoreResult<()>;
}

// ---------------------------------------------------------------------------------------
// Maintenance
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StoreUsage {
    /// Bytes the database occupies on disk, write-ahead log included.
    pub disk_bytes: u64,
}

pub trait StoreMaintenance: Send + Sync {
    /// For the disk budget and resource reports.
    fn usage(&self, cx: &RequestContext) -> StoreResult<StoreUsage>;
}

#[cfg(test)]
mod tests {
    use super::root_key;
    use std::path::Path;

    #[test]
    fn root_key_ignores_case_separators_and_trailing_separators() {
        let key = root_key(Path::new(r"F:\Work\Engine"));
        assert_eq!(key, root_key(Path::new("f:/work/engine/")));
        assert_ne!(key, root_key(Path::new(r"F:\Work\Engine2")));
    }
}
