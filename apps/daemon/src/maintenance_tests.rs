//! The maintenance scheduler over the daemon's real parts: a real store, the checkout walker,
//! the Tree-sitter extractor and the Git probe. Two wrappers delegate to the store: the stat
//! cache, to stop the scheduler after a batch or refuse one step, and, in one test, the view
//! store, to collect bases at the moment a pass publishes. Nothing else is a test double.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry, SnapshotBase};
use crosscut_contracts::scope::{ConnectionId, Timestamp, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BaseMapKey, BaseMapState, BaseOrigin, HashCacheStore, IndexCursor, IndexProgress, IndexTarget,
    Overlay, PAGE_LIMIT, Publication, PublishedRevision, RegistryStore, StatRecord, StoreError,
    StoreResult, ViewStore,
};
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{CheckoutWalker, GitCheckoutProbe, GitSourceReader, RandomIds, SystemClock};
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::maintenance::{CycleReport, Maintenance, MaintenanceOptions};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_sqlite::SqliteStore;

use crate::indexing_tests::git_scratch::{Scratch, for_each_root};
use crate::indexing_tests::{committed, cx, named, path};

const CONNECTION: ConnectionId = ConnectionId(1);
const WAIT: Duration = Duration::from_secs(60);

/// The store's stat cache. While `stop_armed`, the first drain step that leaves stat records
/// behind stops the scheduler, so it stops between two of a workspace's batches. While
/// `refuse_armed`, one drain step is refused as a constraint failure.
struct Stats {
    inner: Arc<SqliteStore>,
    stop_armed: AtomicBool,
    refuse_armed: AtomicBool,
    scheduler: OnceLock<Arc<Maintenance>>,
}

impl HashCacheStore for Stats {
    fn stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        paths: &[WorkspacePath],
    ) -> StoreResult<Vec<Option<StatRecord>>> {
        self.inner.stats(cx, workspace, paths)
    }

    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool> {
        if self.refuse_armed.swap(false, Ordering::SeqCst) {
            return Err(StoreError::Constraint("a row another table names".into()));
        }
        let done = HashCacheStore::forget_workspace(&*self.inner, cx, workspace, limit)?;
        if !done && self.stop_armed.swap(false, Ordering::SeqCst) {
            self.scheduler.get().expect("the scheduler is set").stop();
        }
        Ok(done)
    }

    fn record_stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        upserts: Vec<StatRecord>,
        removals: Vec<WorkspacePath>,
    ) -> StoreResult<()> {
        self.inner.record_stats(cx, workspace, upserts, removals)
    }
}

/// The daemon's parts over one store, with the stat cache and view store `stats` and `views`.
struct Parts {
    store: Arc<SqliteStore>,
    stats: Arc<Stats>,
    registry: Arc<Registry>,
}

impl Parts {
    fn new(scratch: &Scratch, views: impl FnOnce(Arc<SqliteStore>) -> Arc<dyn ViewStore>) -> Self {
        let store = Arc::new(SqliteStore::open(&scratch.join("crosscut.db")).unwrap());
        let stats = Arc::new(Stats {
            inner: store.clone(),
            stop_armed: AtomicBool::new(false),
            refuse_armed: AtomicBool::new(false),
            scheduler: OnceLock::new(),
        });
        let views = views(store.clone());
        let parts = Self {
            registry: Arc::new(Registry::new(
                Arc::new(GitCheckoutProbe::new()),
                store.clone(),
                Arc::new(RandomIds),
                Arc::new(SystemClock),
                crate::plugins::all(),
                RegistryOptions {
                    // Gone and unopened since now is long enough, and so is retired since.
                    retention: Duration::ZERO,
                    // One stat record per step, so the drain takes several.
                    maintenance_drain_limit: 1,
                    ..RegistryOptions::default()
                },
            )),
            store,
            stats,
        };
        let indexer = parts.indexer(views, Duration::ZERO);
        Self {
            registry: Arc::new(
                Arc::into_inner(parts.registry)
                    .unwrap()
                    .with_indexer(indexer),
            ),
            ..parts
        }
    }

    /// An indexer over these parts, sweeping only what is older than `grace`.
    fn indexer(&self, views: Arc<dyn ViewStore>, grace: Duration) -> Arc<Indexer> {
        let plugins = crate::plugins::all();
        Indexer::new(
            IndexerParts {
                walker: Arc::new(CheckoutWalker::new()),
                reader: Arc::new(GitSourceReader::new()),
                settings: Arc::new(crosscut_host::FileSettings),
                extractor: Arc::new(TreeSitterExtractor::new(&plugins, 64 << 20)),
                facts: self.store.clone(),
                views,
                hashes: self.stats.clone(),
                registry: self.store.clone(),
                symbols: self.store.clone(),
                plugins,
                clock: Arc::new(SystemClock),
                watcher: crate::indexing_tests::patient_watcher(),
            },
            IndexerOptions {
                sweep_grace: grace,
                ..IndexerOptions::default()
            },
        )
    }

    fn open(&self, root: &std::path::Path) -> WorkspaceId {
        self.registry.connect(CONNECTION, "test");
        self.registry
            .open(&cx(), CONNECTION, root)
            .unwrap()
            .description
            .workspace
    }

    /// One cycle of a scheduler over these parts that sweeps with `sweeper`, then stopped.
    fn cycle(&self, sweeper: Arc<Indexer>) -> CycleReport {
        let scheduler = Maintenance::start(self.lifecycle(), Some(sweeper), options()).unwrap();
        let cycle = scheduler.wait_for(1, WAIT).expect("a cycle ended");
        scheduler.stop();
        assert!(scheduler.wait_stopped(WAIT), "stopped");
        cycle
    }

    fn lifecycle(&self) -> Arc<dyn WorkspaceLifecycle> {
        self.registry.clone()
    }

    fn record(&self, workspace: WorkspaceId) -> Option<crosscut_contracts::store::WorkspaceRecord> {
        (self.store.clone() as Arc<dyn RegistryStore>)
            .view(&cx(), |registry| registry.workspace(workspace))
            .unwrap()
    }
}

/// Cycles back to back, with no pause, the first at once. One cycle ends long before the
/// next, so the report a test waits for is the first cycle's.
fn options() -> MaintenanceOptions {
    MaintenanceOptions {
        interval: Duration::from_secs(600),
        first: Duration::ZERO,
        pause: Duration::ZERO,
        ..MaintenanceOptions::default()
    }
}

/// Maintenance retires a workspace whose checkout is gone, drains its revisions and stat
/// records in batches, prunes its record and sweeps the facts and base nothing refers to any
/// more. Stopped between two batches, it leaves a retired record naming what remains, and a
/// scheduler started afresh, as after a restart, finishes the work. A drain the store
/// refuses fails the cycle rather than passing for a reopened workspace, and a sweep keeps
/// what is younger than its grace.
#[test]
fn the_scheduler_drains_a_retired_workspace_and_a_stopped_drain_resumes() {
    for_each_root("maintenance", |scratch| {
        let parts = Parts::new(scratch, |store| store);
        let root = committed("repo-a", &scratch.join("a"));
        let workspace = parts.open(&root);
        let base = parts
            .registry
            .index(&cx(), workspace)
            .unwrap()
            .base
            .expect("the pass published against a base");
        let sources = [path(&named("first_source")), path(&named("second_source"))];
        let stats = |id| parts.store.stats(&cx(), id, &sources).unwrap();
        assert!(stats(workspace).iter().all(Option::is_some));
        std::fs::remove_dir_all(&root).unwrap();
        std::thread::sleep(Duration::from_millis(5));

        // The first cycle retires it, the second drains it until the scheduler is stopped.
        parts.stats.stop_armed.store(true, Ordering::SeqCst);
        let scheduler = Maintenance::start(
            parts.lifecycle(),
            None,
            MaintenanceOptions {
                interval: Duration::from_millis(20),
                ..options()
            },
        )
        .unwrap();
        parts.stats.scheduler.set(scheduler.clone()).ok().unwrap();
        assert!(scheduler.wait_stopped(WAIT), "stopped");
        let record = parts
            .record(workspace)
            .expect("kept until the rest is deleted");
        assert!(record.retired_at.is_some(), "{record:?}");
        assert!(parts.store.latest(&cx(), workspace).unwrap().is_none());
        assert!(
            stats(workspace).iter().any(Option::is_some),
            "a stat record is left"
        );

        // A refused drain step fails the cycle, and the record stays. The sweeps still run,
        // within an hour's grace, as do the next cycle's.
        let patient = || parts.indexer(parts.store.clone(), Duration::from_secs(3600));
        parts.stats.refuse_armed.store(true, Ordering::SeqCst);
        let refused = parts.cycle(patient());
        assert!(
            matches!(
                refused.failed,
                Some(DomainError::Store(StoreError::Constraint(_)))
            ),
            "{refused:?}"
        );
        assert!(refused.pruned.is_empty() && parts.record(workspace).is_some());

        // Resumed: the record is pruned, but a base and facts younger than the grace stay.
        let patient = parts.cycle(patient());
        assert_eq!(patient.failed, None);
        assert_eq!(patient.pruned, [workspace]);
        assert_eq!(parts.record(workspace), None);
        assert!(stats(workspace).iter().all(Option::is_none));
        assert_eq!(patient.facts_deleted, 0, "{patient:?}");
        assert!(parts.store.base_state(&cx(), base).unwrap().is_some());

        // Past the grace, they go.
        let swept = parts.cycle(parts.indexer(parts.store.clone(), Duration::ZERO));
        assert_eq!(swept.failed, None);
        assert!(swept.facts_deleted > 0, "{swept:?}");
        assert!(swept.bases_swept, "{swept:?}");
        assert_eq!(parts.store.base_state(&cx(), base).unwrap(), None);
    });
}

/// The view store, which once collects every base no revision refers to, whatever its age,
/// just before a publication against a base: the base sweep running between a pass's choice
/// of a base and its publication.
struct CollectBeforePublish {
    inner: Arc<SqliteStore>,
    armed: AtomicBool,
    /// The revision whose publication the collection preceded.
    raced: Arc<Mutex<Option<WorkspaceRevision>>>,
}

impl ViewStore for CollectBeforePublish {
    fn base_state(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
    ) -> StoreResult<Option<BaseMapState>> {
        self.inner.base_state(cx, key)
    }

    fn extend_base(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        origin: &BaseOrigin,
        entries: Vec<FileEntry>,
    ) -> StoreResult<()> {
        self.inner.extend_base(cx, key, origin, entries)
    }

    fn base_entries(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>> {
        self.inner.base_entries(cx, key, after, limit)
    }

    fn seal_base(&self, cx: &RequestContext, key: BaseMapKey) -> StoreResult<()> {
        self.inner.seal_base(cx, key)
    }

    fn publish(&self, cx: &RequestContext, publication: Publication) -> StoreResult<()> {
        let against_base = matches!(publication.overlay, Overlay::Replace { base: Some(_), .. });
        if against_base && self.armed.swap(false, Ordering::SeqCst) {
            *self.raced.lock().unwrap() = Some(publication.revision);
            while !self
                .inner
                .collect_bases(cx, Timestamp(i64::MAX as u64), PAGE_LIMIT)?
            {}
        }
        self.inner.publish(cx, publication)
    }

    fn latest(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> StoreResult<Option<PublishedRevision>> {
        self.inner.latest(cx, workspace)
    }

    fn revision_base(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
    ) -> StoreResult<Option<SnapshotBase>> {
        self.inner.revision_base(cx, revision)
    }

    fn entry(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<FileEntry>> {
        self.inner.entry(cx, revision, path)
    }

    fn entries(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>> {
        self.inner.entries(cx, revision, under, after, limit)
    }

    fn index_names(
        &self,
        cx: &RequestContext,
        target: IndexTarget,
        after: Option<IndexCursor>,
    ) -> StoreResult<IndexProgress> {
        self.inner.index_names(cx, target, after)
    }

    fn overlay(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileChange>> {
        self.inner.overlay(cx, revision, after, limit)
    }

    fn collect_revisions(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        keep: &[u64],
        limit: u32,
    ) -> StoreResult<bool> {
        self.inner.collect_revisions(cx, workspace, keep, limit)
    }

    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool> {
        ViewStore::forget_workspace(&*self.inner, cx, workspace, limit)
    }

    fn collect_bases(
        &self,
        cx: &RequestContext,
        created_before: Timestamp,
        limit: u32,
    ) -> StoreResult<bool> {
        self.inner.collect_bases(cx, created_before, limit)
    }
}

/// A base the sweep collects after a pass chose it and before the pass publishes is chosen,
/// and here built, again, so that same pass publishes: the revision published is the one
/// whose publication the collection preceded, which a later pass would not reuse.
#[test]
fn a_pass_whose_base_is_collected_before_it_publishes_chooses_again() {
    for_each_root("maintenance-race", |scratch| {
        let raced = Arc::new(Mutex::new(None));
        let parts = Parts::new(scratch, |store| {
            Arc::new(CollectBeforePublish {
                inner: store,
                armed: AtomicBool::new(true),
                raced: raced.clone(),
            })
        });
        let workspace = parts.open(&committed("repo-a", &scratch.join("a")));
        let report = parts.registry.index(&cx(), workspace).unwrap();
        let base = report.base.expect("published against a base");
        let raced = raced
            .lock()
            .unwrap()
            .expect("a collection preceded a publication");
        assert_eq!(report.revision, Some(raced));
        assert_eq!(
            parts.store.base_state(&cx(), base).unwrap(),
            Some(BaseMapState::Sealed)
        );
        assert_eq!(
            parts.store.latest(&cx(), workspace).unwrap().unwrap().base,
            Some(base)
        );
    });
}
