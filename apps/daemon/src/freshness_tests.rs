//! ADR 0006 through the composed service: the real registry, indexer, store, walker and
//! directory watch, on real Git checkouts. Two inputs are wrapped, and each wrapper says so:
//!
//! - **`Tapped`** wraps the real `DirectoryWatcher`. It can delay each delivery of changed
//!   paths, records what it delivered, can refuse to watch, and can inject an overflow the
//!   way the host reports one: a rescan through the sink, and a pending barrier resolved as
//!   `Lost`. The host's own tests prove the host does that on a real overflow.
//! - **`Counted`** wraps the real `CheckoutWalker`. It counts full walks and path walks, which
//!   are the passes, and can hold them.
//!
//! The 200-iteration loop through the real daemon and its MCP connection is in
//! `tests/freshness.rs`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Page};
use crosscut_contracts::evidence::{Coverage, GapReason, PageRequest, ProviderInfo};
use crosscut_contracts::graph::{StructuralQueries, Symbol, SymbolQuery};
use crosscut_contracts::host::{
    BarrierError, ChangeSink, ChangeWatcher, ProbeError, RescanReason, Unwatched, WatchGuard,
    WatchRules,
};
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::NameMatch;
use crosscut_contracts::walk::{Selection, SourceReader, TreeWalker, WalkEvent, WalkSummary};
use crosscut_contracts::workspace::{IndexReport, WorkspaceLifecycle};
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{
    CheckoutWalker, DirectoryWatcher, GitCheckoutProbe, GitSourceReader, RandomIds, SystemClock,
};
use crosscut_service::graph::StoredGraph;
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_sqlite::SqliteStore;

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git};
use crate::indexing_tests::{case, committed, cx, named};

const CONNECTION: ConnectionId = ConnectionId(1);

/// Longer than the 200 ms debounce and a small pass, so a background pass would have run.
const SETTLE: Duration = Duration::from_millis(600);

/// Between the real watch and the service. See the module documentation.
#[derive(Default)]
struct Tap {
    delay: Mutex<Duration>,
    /// Every path handed to the service, in order.
    delivered: Mutex<Vec<WorkspacePath>>,
    rescans: Mutex<Vec<RescanReason>>,
    /// The service's sinks, one per watch started.
    sinks: Mutex<Vec<Arc<dyn ChangeSink>>>,
    refuse: Mutex<Option<Unwatched>>,
    /// Barriers wait here while set, until an overflow is injected.
    hold: Mutex<bool>,
    released: Condvar,
    overflowed: AtomicBool,
    /// The next barrier injects an overflow after it returns.
    overflow_after: AtomicBool,
    barriers: AtomicUsize,
}

impl Tap {
    fn delay(&self, delay: Duration) {
        *self.delay.lock().unwrap() = delay;
    }

    /// Hands `path` to every watch's service sink, as the real watch hands a changed path.
    fn report(&self, path: &str) {
        let path = WorkspacePath::new(path).unwrap();
        for sink in self.sinks.lock().unwrap().iter() {
            sink.changed(vec![path.clone()]);
        }
    }

    fn delivered(&self) -> Vec<WorkspacePath> {
        self.delivered.lock().unwrap().clone()
    }

    /// An overflow as the host reports one: a rescan through every sink, and every barrier
    /// pending resolved as lost.
    fn overflow(&self) {
        for sink in self.sinks.lock().unwrap().iter() {
            sink.rescan(RescanReason::Overflow);
        }
        self.overflowed.store(true, Ordering::SeqCst);
        *self.hold.lock().unwrap() = false;
        self.released.notify_all();
    }
}

struct Tapped {
    inner: DirectoryWatcher,
    tap: Arc<Tap>,
}

impl ChangeWatcher for Tapped {
    fn watch(
        &self,
        root: &Path,
        rules: WatchRules,
        sink: Arc<dyn ChangeSink>,
    ) -> Result<Box<dyn WatchGuard>, Unwatched> {
        if let Some(why) = self.tap.refuse.lock().unwrap().clone() {
            return Err(why);
        }
        self.tap.sinks.lock().unwrap().push(sink.clone());
        let delayed = Arc::new(Delayed {
            sink: sink.clone(),
            tap: self.tap.clone(),
        });
        let inner = self.inner.watch(root, rules, delayed)?;
        Ok(Box::new(TappedGuard {
            inner,
            sink,
            tap: self.tap.clone(),
        }))
    }
}

struct Delayed {
    sink: Arc<dyn ChangeSink>,
    tap: Arc<Tap>,
}

impl ChangeSink for Delayed {
    fn changed(&self, paths: Vec<WorkspacePath>) {
        let delay = *self.tap.delay.lock().unwrap();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.tap
            .delivered
            .lock()
            .unwrap()
            .extend(paths.iter().cloned());
        self.sink.changed(paths);
    }

    fn rescan(&self, reason: RescanReason) {
        self.tap.rescans.lock().unwrap().push(reason.clone());
        self.sink.rescan(reason);
    }
}

struct TappedGuard {
    inner: Box<dyn WatchGuard>,
    sink: Arc<dyn ChangeSink>,
    tap: Arc<Tap>,
}

impl WatchGuard for TappedGuard {
    fn set_rules(&self, rules: WatchRules) {
        self.inner.set_rules(rules);
    }

    fn barrier(&self, cx: &RequestContext) -> Result<(), BarrierError> {
        self.tap.barriers.fetch_add(1, Ordering::SeqCst);
        let mut held = self.tap.hold.lock().unwrap();
        while *held {
            held = self.tap.released.wait(held).unwrap();
        }
        drop(held);
        if self.tap.overflowed.swap(false, Ordering::SeqCst) {
            return Err(BarrierError::Lost);
        }
        let result = self.inner.barrier(cx);
        if self.tap.overflow_after.swap(false, Ordering::SeqCst) {
            self.sink.rescan(RescanReason::Overflow);
        }
        result
    }

    fn unwatched(&self) -> Option<Unwatched> {
        self.inner.unwatched()
    }
}

/// The real walker, counting its walks and able to hold them.
#[derive(Default)]
struct Counted {
    inner: CheckoutWalker,
    walks: AtomicUsize,
    path_walks: AtomicUsize,
    hold: Mutex<bool>,
    released: Condvar,
}

impl Counted {
    fn passes(&self) -> usize {
        self.walks.load(Ordering::SeqCst) + self.path_walks.load(Ordering::SeqCst)
    }

    fn set_hold(&self, hold: bool) {
        *self.hold.lock().unwrap() = hold;
        self.released.notify_all();
    }

    fn wait_released(&self) {
        let mut held = self.hold.lock().unwrap();
        while *held {
            held = self.released.wait(held).unwrap();
        }
    }
}

impl TreeWalker for Counted {
    fn walk(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<WalkSummary, ProbeError> {
        self.walks.fetch_add(1, Ordering::SeqCst);
        self.wait_released();
        self.inner.walk(cx, root, selection, visit)
    }

    fn walk_paths(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: Selection<'_>,
        paths: &[WorkspacePath],
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<(), ProbeError> {
        self.path_walks.fetch_add(1, Ordering::SeqCst);
        self.wait_released();
        self.inner.walk_paths(cx, root, selection, paths, visit)
    }
}

struct Harness {
    db: PathBuf,
    registry: Registry,
    indexer: Arc<Indexer>,
    walker: Arc<Counted>,
    tap: Arc<Tap>,
}

impl Harness {
    fn new(scratch: &Scratch) -> Self {
        let db = scratch.join("crosscut.db");
        let store = Arc::new(SqliteStore::open(&db).unwrap());
        let plugins = crate::plugins::all();
        let walker = Arc::new(Counted::default());
        let tap = Arc::new(Tap::default());
        let indexer = Indexer::new(
            IndexerParts {
                walker: walker.clone(),
                reader: Arc::new(GitSourceReader::new()),
                settings: Arc::new(crosscut_host::FileSettings),
                extractor: Arc::new(TreeSitterExtractor::new(&plugins, 64 << 20)),
                facts: store.clone(),
                views: store.clone(),
                hashes: store.clone(),
                registry: store.clone(),
                symbols: store.clone(),
                plugins: plugins.clone(),
                clock: Arc::new(SystemClock),
                watcher: Arc::new(Tapped {
                    inner: DirectoryWatcher::default(),
                    tap: tap.clone(),
                }),
            },
            IndexerOptions::default(),
        );
        let graph = StoredGraph::new(
            store.clone(),
            store.clone(),
            ProviderInfo {
                name: "tree-sitter".into(),
                version: "test".into(),
            },
            &plugins,
        );
        let registry = Registry::new(
            Arc::new(GitCheckoutProbe::new()),
            store,
            Arc::new(RandomIds),
            Arc::new(SystemClock),
            plugins,
            RegistryOptions::default(),
        )
        .with_indexer(indexer.clone())
        .with_graph(Arc::new(graph));
        registry.connect(CONNECTION, "test");
        Self {
            db,
            registry,
            indexer,
            walker,
            tap,
        }
    }

    /// Opens the checkout and waits for its first pass, so what follows starts settled.
    fn open(&self, root: &Path) -> WorkspaceId {
        let workspace = self
            .registry
            .open(&cx(), CONNECTION, root)
            .unwrap()
            .description
            .workspace;
        self.registry.index(&cx(), workspace).unwrap();
        workspace
    }

    fn search_with(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        name: NameMatch,
        limit: u32,
    ) -> Result<Answer<Page<Symbol>>, DomainError> {
        self.registry.search_symbols(
            cx,
            workspace,
            SymbolQuery {
                name,
                kinds: Vec::new(),
                under: None,
                page: PageRequest { limit, after: None },
            },
        )
    }

    fn search(&self, workspace: WorkspaceId, name: &str) -> Answer<Page<Symbol>> {
        self.search_with(&cx(), workspace, NameMatch::Exact(name.into()), 100)
            .unwrap()
    }

    fn last(&self, workspace: WorkspaceId) -> IndexReport {
        let status = self.registry.status(&cx(), workspace).unwrap();
        status.index.unwrap().last.unwrap().unwrap()
    }

    /// The revisions the store keeps of the workspace. No public operation reports them, so
    /// the database is read directly, as `tests/indexing.rs` does after its daemon stops.
    fn retained(&self, workspace: WorkspaceId) -> i64 {
        retained(&self.db, workspace)
    }
}

pub(crate) fn retained(db: &Path, workspace: WorkspaceId) -> i64 {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    conn.query_row(
        "SELECT count(*) FROM revisions r JOIN maps m ON r.map = m.id WHERE m.workspace = ?1",
        [workspace.0.to_be_bytes().to_vec()],
        |row| row.get(0),
    )
    .unwrap()
}

fn paths(answer: &Answer<Page<Symbol>>) -> Vec<String> {
    let mut paths: Vec<String> = answer
        .value
        .items
        .iter()
        .map(|symbol| symbol.handle.path.as_str().to_owned())
        .collect();
    paths.sort();
    paths
}

fn gaps(answer: &Answer<Page<Symbol>>) -> Vec<GapReason> {
    match &answer.coverage {
        Coverage::Complete => Vec::new(),
        Coverage::Partial(gaps) => gaps.iter().map(|gap| gap.reason).collect(),
    }
}

/// The path of a source file at `stem` in the language `cases.json` defines new names in.
fn source(stem: &str) -> String {
    format!(
        "{stem}.{}",
        case("definition")["extension"].as_str().unwrap()
    )
}

/// Writes a file defining `name` as `cases.json` says, closing it before returning.
fn define(root: &Path, relative: &str, name: &str) {
    let file = root.join(relative);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let text = case("definition")["text"]
        .as_str()
        .unwrap()
        .replace("{name}", name);
    std::fs::write(file, text).unwrap();
}

/// Asserts the answer found the one definition at `path` and is complete.
fn found(answer: &Answer<Page<Symbol>>, path: &str) {
    assert_eq!(paths(answer), [path], "{answer:?}");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
}

fn not_found(answer: &Answer<Page<Symbol>>) {
    assert!(answer.value.items.is_empty(), "{answer:?}");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
}

/// The daemon's negative control, with no production seam: every delivery of the real watch
/// arrives 50 ms late, and each search still finds the name written just before it, because
/// the barrier waits for it. With `Indexer::current`'s barrier call removed, this run misses
/// names (recorded in the step's evidence). The cursor held throughout keeps the workspace at
/// its latest revision and the cursor's (ADR 0006 §1, Paging).
#[test]
#[ignore = "an acceptance gate: run by `scripts/check.ps1 -Acceptance`"]
fn every_search_finds_the_name_written_just_before_it_although_the_watch_delivers_late() {
    for_each_root("fresh-delayed", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        harness.tap.delay(Duration::from_millis(50));
        let first = harness
            .search_with(&cx(), a, NameMatch::Exact("Widget".into()), 1)
            .unwrap();
        let cursor = first.value.next.clone().expect("a second page");
        let mut most = 0;
        for i in 0..200 {
            let name = format!("Fresh{i}");
            define(&root, source(&format!("web/fresh{i}")).as_str(), &name);
            found(
                &harness.search(a, &name),
                source(&format!("web/fresh{i}")).as_str(),
            );
            let retained = harness.retained(a);
            most = most.max(retained);
            // The latest and the cursor's; no reader holds one between searches.
            assert!(
                retained <= 2,
                "iteration {i}: {retained} revisions retained"
            );
        }
        let mut next = SymbolQuery {
            name: NameMatch::Exact("Widget".into()),
            kinds: Vec::new(),
            under: None,
            page: PageRequest {
                limit: 1,
                after: Some(cursor),
            },
        };
        let second = harness
            .registry
            .search_symbols(&cx(), a, next.clone())
            .unwrap();
        assert_eq!(
            second.revision, first.revision,
            "page two continues page one"
        );
        assert_ne!(second.value.items, first.value.items);
        next.page.after = second.value.next.clone();
        eprintln!("most revisions retained during the loop: {most}");
    });
}

/// A touch runs one path pass that publishes nothing, and the query after it runs none.
#[test]
fn touching_a_file_runs_one_pass_that_publishes_nothing_and_the_next_query_runs_none() {
    for_each_root("fresh-touch", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let before = harness.search(a, "Widget");
        let passes = harness.walker.passes();
        let walks = harness.walker.walks.load(Ordering::SeqCst);
        let file = root.join(named("second_source").as_str());
        std::fs::write(&file, std::fs::read(&file).unwrap()).unwrap();

        let started = Instant::now();
        let touched = harness.search(a, "Widget");
        assert_eq!(touched.coverage, Coverage::Complete);
        assert_eq!(touched.revision, before.revision, "nothing published");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(harness.walker.passes(), passes + 1);
        assert_eq!(
            harness.walker.walks.load(Ordering::SeqCst),
            walks,
            "a path pass"
        );
        assert!(!harness.last(a).published);

        let again = harness.search(a, "Widget");
        assert_eq!(again.revision, before.revision);
        std::thread::sleep(SETTLE);
        assert_eq!(
            harness.walker.passes(),
            passes + 1,
            "no pass after the first"
        );
    });
}

/// Ticks from 1601 to the Unix epoch, as `FILETIME` counts them.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

fn now_ticks() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    u64::try_from(since.as_nanos() / 100).unwrap() + UNIX_EPOCH_TICKS
}

/// Sets the last write and metadata change times of `file` to `ticks`. Times set through a
/// handle are kept by the filesystem for later writes through it, which is what two writes in
/// one timer period look like.
fn hold_stamps(file: &std::fs::File, ticks: u64) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
    };
    let ticks = i64::try_from(ticks).unwrap();
    let info = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: ticks,
        ChangeTime: ticks,
        FileAttributes: 0,
    };
    // SAFETY: the handle is open for the call and `info` is a `FILE_BASIC_INFO` of the size
    // given.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw const info).cast(),
            u32::try_from(std::mem::size_of::<FILE_BASIC_INFO>()).unwrap(),
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
}

/// Racy writes: two writes of the same size whose stamps are equal, as two writes within one
/// timer period leave them, are both indexed, and a search between and after answers from the
/// bytes written before it, through a pass of the path and a full pass. The stamps are held through one handle at a time 1 s ahead, so the
/// first read always falls within the racy margin of the last write however long the search
/// takes. Once the margin has passed, one pass reads the file again and the next trusts its
/// stat, so a racy file costs one extra read. Red with `StatRecord::proves` ignoring when the
/// stat was taken: the second search answers the first write's name.
#[test]
fn two_same_size_writes_within_one_tick_are_both_indexed() {
    use std::io::{Seek, Write};
    for_each_root("fresh-racy", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        // The checkout's own files may have been read within the margin of their checkout: a
        // pass past it reads those again, so the full pass below counts the racy file alone.
        std::thread::sleep(Duration::from_millis(50));
        harness.registry.index(&cx(), a).unwrap();
        let relative = source("web/racy");
        let path = root.join(&relative);
        let text = |name: &str| {
            case("definition")["text"]
                .as_str()
                .unwrap()
                .replace("{name}", name)
        };
        let (first, second) = (text("RacyAaaa"), text("RacyBbbb"));
        assert_eq!(first.len(), second.len());
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let stamp = now_ticks() + 10_000_000;
        file.write_all(first.as_bytes()).unwrap();
        hold_stamps(&file, stamp);
        file.flush().unwrap();
        let reader = GitSourceReader::new();
        let held = reader.stat(&path).unwrap().unwrap();
        assert_eq!(held.modified_ticks, stamp);

        found(&harness.search(a, "RacyAaaa"), &relative);

        file.rewind().unwrap();
        file.write_all(second.as_bytes()).unwrap();
        file.flush().unwrap();
        assert_eq!(
            reader.stat(&path).unwrap().unwrap(),
            held,
            "the second write left every stamp as the first did"
        );
        // Held stamps also hold back the watch's notice, which a write that sets the same stamps
        // still gives, so the path is reported as the watch reports a write.
        harness.tap.report(&relative);
        found(&harness.search(a, "RacyBbbb"), &relative);
        not_found(&harness.search(a, "RacyAaaa"));

        // A full pass, as after a restart, distrusts the stat as well.
        let third = text("RacyCccc");
        file.rewind().unwrap();
        file.write_all(third.as_bytes()).unwrap();
        file.flush().unwrap();
        assert_eq!(reader.stat(&path).unwrap().unwrap(), held);
        let full = harness.registry.index(&cx(), a).unwrap();
        assert_eq!(full.hashed, 1, "only the racy file is read again: {full:?}");
        found(&harness.search(a, "RacyCccc"), &relative);
        drop(file);

        // Past the margin, a full pass reads the file once more and the next reads nothing.
        let until = stamp + crosscut_contracts::walk::RACY_MARGIN_TICKS;
        while now_ticks() <= until {
            std::thread::sleep(Duration::from_millis(50));
        }
        harness.registry.index(&cx(), a).unwrap();
        let after = harness.registry.index(&cx(), a).unwrap();
        assert_eq!(after.hashed, 0, "{after:?}");
        found(&harness.search(a, "RacyCccc"), &relative);
    });
}

/// Fifty edits within 100 ms cost one or two passes, and the query sees every one.
#[test]
fn a_burst_of_fifty_edits_costs_one_or_two_passes_and_the_query_sees_every_edit() {
    for_each_root("fresh-burst", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let passes = harness.walker.passes();
        let started = Instant::now();
        for i in 0..50 {
            define(
                &root,
                source(&format!("web/burst{i}")).as_str(),
                &format!("Burst{i}"),
            );
        }
        let burst = started.elapsed();
        let answer = harness
            .search_with(&cx(), a, NameMatch::Prefix("Burst".into()), 100)
            .unwrap();
        assert_eq!(answer.value.items.len(), 50, "{answer:?}");
        assert_eq!(answer.coverage, Coverage::Complete);
        std::thread::sleep(SETTLE);
        let ran = harness.walker.passes() - passes;
        assert!((1..=2).contains(&ran), "{ran} passes for the burst");
        eprintln!("50 edits in {burst:?} cost {ran} passes");
    });
}

/// More changed paths than a path pass takes become one full pass, not a pass of each path:
/// a branch switch or a generator touching thousands of files costs one walk.
#[test]
fn a_burst_past_the_path_limit_becomes_one_full_pass() {
    for_each_root("fresh-many", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let (walks, path_walks) = (
            harness.walker.walks.load(Ordering::SeqCst),
            harness.walker.path_walks.load(Ordering::SeqCst),
        );
        let many = crosscut_contracts::store::BATCH_LIMIT + 100;
        for i in 0..many {
            define(
                &root,
                source(&format!("many/m{i}")).as_str(),
                &format!("Many{i}"),
            );
        }
        for i in [0, many / 2, many - 1] {
            found(
                &harness.search(a, &format!("Many{i}")),
                source(&format!("many/m{i}")).as_str(),
            );
        }
        std::thread::sleep(SETTLE);
        assert_eq!(harness.walker.path_walks.load(Ordering::SeqCst), path_walks);
        let full = harness.walker.walks.load(Ordering::SeqCst) - walks;
        assert!((1..=2).contains(&full), "{full} full passes");
    });
}

/// A renamed directory moves its definitions, a directory un-ignored adds its own, and a
/// `crosscut.toml` edit applies its patterns, each seen by the next query.
#[test]
fn renames_unignores_and_walk_pattern_edits_are_seen_by_the_next_query() {
    for_each_root("fresh-directories", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        std::fs::write(root.join(".gitignore"), "hidden/\n").unwrap();
        define(&root, source("hidden/hidden").as_str(), "Hidden");
        define(&root, source("tools/tool").as_str(), "Tool");
        let a = harness.open(&root);
        not_found(&harness.search(a, "Hidden"));
        found(&harness.search(a, "Tool"), source("tools/tool").as_str());

        std::fs::rename(root.join("web"), root.join("web2")).unwrap();
        let widgets = harness.search(a, "Widget");
        assert_eq!(
            paths(&widgets),
            [
                named("first_source"),
                named("second_source").replacen("web/", "web2/", 1)
            ]
        );
        assert_eq!(widgets.coverage, Coverage::Complete);

        std::fs::write(root.join(".gitignore"), "").unwrap();
        found(
            &harness.search(a, "Hidden"),
            source("hidden/hidden").as_str(),
        );

        std::fs::write(
            root.join("crosscut.toml"),
            "[walk]\nexclude = [\"tools/\"]\n",
        )
        .unwrap();
        not_found(&harness.search(a, "Tool"));
        // The new rules reached the watch: a later file there is not counted.
        std::thread::sleep(SETTLE);
        let delivered = harness.tap.delivered().len();
        define(&root, source("tools/later").as_str(), "Later");
        not_found(&harness.search(a, "Later"));
        std::thread::sleep(SETTLE);
        assert_eq!(
            harness.tap.delivered().len(),
            delivered,
            "{:?}",
            harness.tap.delivered()
        );
    });
}

/// A rename that changes only a name's case, of a file or of a directory, leaves nothing at
/// the old spelling and lists the new one. Windows still opens the old spelling, so a walk of
/// paths that listed each changed path as the change spelled it would keep the old entry
/// beside the new one; and ReFS reports only the old spelling, so the new one must be found
/// from the disk.
#[test]
fn a_rename_that_changes_only_case_leaves_nothing_at_the_old_spelling() {
    for_each_root("fresh-case", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        define(&root, source("web/casea").as_str(), "CaseA");
        define(&root, source("tools/tool").as_str(), "Tool");
        let a = harness.open(&root);
        found(&harness.search(a, "CaseA"), source("web/casea").as_str());
        found(&harness.search(a, "Tool"), source("tools/tool").as_str());
        let walks = harness.walker.walks.load(Ordering::SeqCst);

        std::fs::rename(
            root.join(source("web/casea")),
            root.join(source("web/CaseA")),
        )
        .unwrap();
        found(&harness.search(a, "CaseA"), source("web/CaseA").as_str());

        std::fs::rename(root.join("tools"), root.join("Tools")).unwrap();
        found(&harness.search(a, "Tool"), source("Tools/tool").as_str());
        assert_eq!(
            harness.walker.walks.load(Ordering::SeqCst),
            walks,
            "walks of paths answered both"
        );
    });
}

/// An overflow while a barrier waits resolves it at once; the full catch-up that follows
/// answers completely, and the checkout is still watched.
#[test]
fn an_overflow_while_a_barrier_waits_resolves_it_into_a_full_catch_up() {
    for_each_root("fresh-overflow", |scratch| {
        let harness = Arc::new(Harness::new(scratch));
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let walks = harness.walker.walks.load(Ordering::SeqCst);
        define(&root, source("web/lost").as_str(), "Lost");
        *harness.tap.hold.lock().unwrap() = true;
        let barriers = harness.tap.barriers.load(Ordering::SeqCst);
        let searching = {
            let harness = harness.clone();
            std::thread::spawn(move || harness.search(a, "Lost"))
        };
        while harness.tap.barriers.load(Ordering::SeqCst) == barriers {
            std::thread::sleep(Duration::from_millis(5));
        }
        let injected = Instant::now();
        harness.tap.overflow();
        let answer = searching.join().unwrap();
        found(&answer, source("web/lost").as_str());
        assert!(
            injected.elapsed() < Duration::from_secs(1),
            "{:?}",
            injected.elapsed()
        );
        assert!(
            harness.walker.walks.load(Ordering::SeqCst) > walks,
            "a full catch-up"
        );
        assert_eq!(harness.indexer.unwatched(a), None, "still watched");
    });
}

/// The same for an overflow between the barrier and the catch-up.
#[test]
fn an_overflow_after_the_barrier_sends_the_call_to_a_full_catch_up() {
    for_each_root("fresh-overflow-after", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let walks = harness.walker.walks.load(Ordering::SeqCst);
        define(&root, source("web/after").as_str(), "After");
        harness.tap.overflow_after.store(true, Ordering::SeqCst);
        found(&harness.search(a, "After"), source("web/after").as_str());
        assert_eq!(
            harness.walker.walks.load(Ordering::SeqCst),
            walks + 1,
            "a full catch-up"
        );
        assert_eq!(harness.indexer.unwatched(a), None, "still watched");
    });
}

/// Repository state outside what the watch counts, each seen by the next query, with no pass
/// before it and nothing counted: `info/exclude`, `core.excludesFile`, a commit and a branch
/// switch. After the commit and the switch the base is chosen again, so the overlay is empty.
#[test]
fn repository_state_changes_are_seen_by_the_next_query_without_counting_anything() {
    for_each_root("fresh-state", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        define(&root, source("extra/extra").as_str(), "Extra");
        define(&root, source("more/more").as_str(), "More");
        let excludes = scratch.join("global-excludes");
        std::fs::write(&excludes, "").unwrap();
        git(
            &root,
            &["config", "core.excludesFile", &excludes.to_string_lossy()],
        );
        let a = harness.open(&root);
        found(&harness.search(a, "Extra"), source("extra/extra").as_str());
        found(&harness.search(a, "More"), source("more/more").as_str());

        let quiet = |change: &dyn Fn()| {
            std::thread::sleep(SETTLE);
            let (passes, delivered) = (harness.walker.passes(), harness.tap.delivered());
            change();
            std::thread::sleep(SETTLE);
            assert_eq!(
                harness.walker.passes(),
                passes,
                "a pass ran before the query"
            );
            assert_eq!(harness.tap.delivered(), delivered, "something counted");
        };

        quiet(&|| {
            let exclude = root.join(".git/info/exclude");
            let mut text = std::fs::read_to_string(&exclude).unwrap_or_default();
            text.push_str("extra/\n");
            std::fs::write(exclude, text).unwrap();
        });
        not_found(&harness.search(a, "Extra"));

        quiet(&|| std::fs::write(&excludes, "more/\n").unwrap());
        not_found(&harness.search(a, "More"));

        // An edit makes an overlay; committing it moves `HEAD`, and the base is chosen again.
        define(&root, named("second_source").as_str(), "Widget");
        let widgets = harness.search(a, "Widget");
        assert_eq!(
            paths(&widgets),
            [named("first_source"), named("second_source")]
        );
        let edited = harness.last(a);
        assert_eq!(edited.overlay_len, 1, "{edited:?}");
        quiet(&|| {
            git(&root, &["add", named("second_source").as_str()]);
            git(&root, &["commit", "-q", "-m", "edit"]);
        });
        let committed_answer = harness.search(a, "Widget");
        assert_eq!(committed_answer.coverage, Coverage::Complete);
        let after_commit = harness.last(a);
        assert_eq!(after_commit.overlay_len, 0, "{after_commit:?}");
        assert_ne!(after_commit.base, edited.base);

        // A branch whose tree holds what the checkout already has: switching to it changes no
        // file, and moves `HEAD`'s tree.
        define(&root, named("second_source").as_str(), "Gadget");
        found(
            &harness.search(a, "Gadget"),
            named("second_source").as_str(),
        );
        // Made without moving `HEAD`: a pass run while `HEAD` sat on it would build its tree's
        // base, and the next pass would rightly prefer that base.
        git(&root, &["add", named("second_source").as_str()]);
        let tree = git(&root, &["write-tree"]);
        let commit = git(
            &root,
            &["commit-tree", tree.trim(), "-p", "HEAD", "-m", "gadget"],
        );
        git(&root, &["branch", "gadget", commit.trim()]);
        found(
            &harness.search(a, "Gadget"),
            named("second_source").as_str(),
        );
        let staged = harness.last(a);
        assert_eq!(staged.overlay_len, 1, "{staged:?}");
        quiet(&|| {
            git(&root, &["switch", "-q", "gadget"]);
        });
        found(
            &harness.search(a, "Gadget"),
            named("second_source").as_str(),
        );
        let switched = harness.last(a);
        assert_eq!(switched.overlay_len, 0, "{switched:?}");
    });
}

/// A worktree deleted while watched is reported gone; recreated at the same path, it opens
/// and is watched again.
#[test]
fn a_worktree_deleted_while_watched_is_gone_and_once_recreated_is_watched_again() {
    for_each_root("fresh-lifetime", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let feature = scratch.join("feature");
        add_worktree(&root, &feature, "feature");
        let first = harness.open(&feature);
        assert_eq!(harness.indexer.unwatched(first), None);

        git(
            &root,
            &["worktree", "remove", "--force", &feature.to_string_lossy()],
        );
        assert!(!feature.exists());
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.indexer.unwatched(first) != Some(Unwatched::RootGone) {
            assert!(
                Instant::now() < deadline,
                "{:?}",
                harness.indexer.unwatched(first)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(
                harness.registry.status(&cx(), first),
                Err(DomainError::WorkspaceGone(_) | DomainError::WorkspaceReplaced { .. })
            ),
            "{:?}",
            harness.registry.status(&cx(), first)
        );

        git(&root, &["worktree", "prune"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-f",
                &feature.to_string_lossy(),
                "feature",
            ],
        );
        let second = harness.open(&feature);
        assert_eq!(harness.indexer.unwatched(second), None);
        define(&feature, source("web/back").as_str(), "Back");
        found(&harness.search(second, "Back"), source("web/back").as_str());
    });
}

/// A thousand calls with no edits run no pass, hand the service no cookie and leave `git
/// status` as it was, in a main checkout (cookie in `.git`) and a linked worktree (cookie in
/// the root).
#[test]
fn a_thousand_calls_with_no_edits_run_no_pass_and_leave_git_status_unchanged() {
    for_each_root("fresh-cookies", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let feature = scratch.join("feature");
        add_worktree(&root, &feature, "feature");
        for checkout in [&root, &feature] {
            let workspace = harness.open(checkout);
            harness.search(workspace, "Widget");
            std::thread::sleep(SETTLE);
            let status = git(checkout, &["status", "--porcelain", "--ignored"]);
            let passes = harness.walker.passes();
            let started = Instant::now();
            for _ in 0..1000 {
                let answer = harness.search(workspace, "Widget");
                assert_eq!(answer.coverage, Coverage::Complete);
            }
            let took = started.elapsed();
            std::thread::sleep(SETTLE);
            assert_eq!(harness.walker.passes(), passes, "{}", checkout.display());
            assert_eq!(
                harness.tap.delivered(),
                Vec::new(),
                "no cookie was handed over"
            );
            assert_eq!(
                git(checkout, &["status", "--porcelain", "--ignored"]),
                status
            );
            eprintln!(
                "{}: 1000 calls in {took:?}, {:?} each",
                checkout.display(),
                took / 1000
            );
        }
    });
}

/// A catch-up held past 2 s answers partial with `CheckoutChanged`.
#[test]
fn a_catch_up_held_past_two_seconds_answers_partial() {
    for_each_root("fresh-bound", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        harness.walker.set_hold(true);
        define(&root, source("web/slow").as_str(), "Slow");
        let started = Instant::now();
        let answer = harness.search(a, "Slow");
        let took = started.elapsed();
        harness.walker.set_hold(false);
        assert_eq!(gaps(&answer), [GapReason::CheckoutChanged], "{answer:?}");
        assert!(
            took >= Duration::from_secs(2) && took < Duration::from_millis(2500),
            "{took:?}"
        );
        found(&harness.search(a, "Slow"), source("web/slow").as_str());
    });
}

struct Flag(AtomicBool);

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> crosscut_contracts::BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

/// A cancelled waiter leaves while the pass completes and publishes for the other.
#[test]
fn a_cancelled_waiter_leaves_and_the_pass_publishes_for_the_other() {
    for_each_root("fresh-cancel", |scratch| {
        let harness = Arc::new(Harness::new(scratch));
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        harness.walker.set_hold(true);
        define(&root, source("web/both").as_str(), "Both");
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let mut leaving = cx();
        leaving.cancel = flag.clone();
        let left = {
            let harness = harness.clone();
            std::thread::spawn(move || {
                harness.search_with(&leaving, a, NameMatch::Exact("Both".into()), 10)
            })
        };
        let stays = {
            let harness = harness.clone();
            std::thread::spawn(move || harness.search(a, "Both"))
        };
        std::thread::sleep(Duration::from_millis(300));
        let cancelled = Instant::now();
        flag.0.store(true, Ordering::SeqCst);
        assert_eq!(left.join().unwrap().unwrap_err(), DomainError::Cancelled);
        assert!(cancelled.elapsed() < Duration::from_millis(200));
        harness.walker.set_hold(false);
        found(&stays.join().unwrap(), source("web/both").as_str());
    });
}

/// A cookie whose event is late (the delivery before it takes 1.5 s) fails the barrier at
/// 1 s, which answers partial and marks a rescan.
#[test]
fn a_late_cookie_fails_the_barrier_at_a_second_and_marks_a_rescan() {
    for_each_root("fresh-late-cookie", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        harness.tap.delay(Duration::from_millis(1500));
        define(&root, source("web/late").as_str(), "Late");
        // The write's event is being delivered, so the cookie's waits behind it.
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let answer = harness.search(a, "Late");
        let took = started.elapsed();
        assert_eq!(gaps(&answer), [GapReason::CheckoutChanged], "{answer:?}");
        assert!(
            took >= Duration::from_secs(1) && took < Duration::from_millis(1400),
            "{took:?}"
        );
        assert!(
            harness
                .tap
                .rescans
                .lock()
                .unwrap()
                .contains(&RescanReason::BarrierTimedOut)
        );
        harness.tap.delay(Duration::ZERO);
        found(&harness.search(a, "Late"), source("web/late").as_str());
        assert_eq!(
            harness.indexer.unwatched(a),
            None,
            "one timeout does not unwatch"
        );
    });
}

/// Three barriers in a row that time out unwatch the checkout until it is opened again:
/// opening it starts a new watch, and the next search is fresh (ADR 0006 §3).
#[test]
fn a_checkout_unwatched_by_three_timeouts_is_watched_again_once_reopened() {
    for_each_root("fresh-reopen", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        harness.tap.delay(Duration::from_millis(1500));
        for i in 0..3 {
            define(
                &root,
                source(&format!("web/slow{i}")).as_str(),
                &format!("Slow{i}"),
            );
            std::thread::sleep(Duration::from_millis(100));
            let answer = harness.search(a, &format!("Slow{i}"));
            assert!(!gaps(&answer).is_empty(), "{i}: {answer:?}");
        }
        assert_eq!(harness.indexer.unwatched(a), Some(Unwatched::TimedOut));
        let answer = harness.search(a, "Widget");
        assert_eq!(gaps(&answer), [GapReason::CheckoutUnwatched], "{answer:?}");

        harness.tap.delay(Duration::ZERO);
        let again = harness.open(&root);
        assert_eq!(again, a);
        assert_eq!(harness.indexer.unwatched(a), None, "watched again");
        define(&root, source("web/back").as_str(), "Back");
        found(&harness.search(a, "Back"), source("web/back").as_str());
    });
}

/// An unwatched checkout answers `CheckoutUnwatched` and runs no pass; status says why.
#[test]
fn an_unwatched_checkout_answers_unwatched_without_a_pass() {
    for_each_root("fresh-unwatched", |scratch| {
        let harness = Harness::new(scratch);
        *harness.tap.refuse.lock().unwrap() = Some(Unwatched::Remote);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let passes = harness.walker.passes();
        define(&root, source("web/unseen").as_str(), "Unseen");
        let answer = harness.search(a, "Unseen");
        assert!(answer.value.items.is_empty());
        assert_eq!(gaps(&answer), [GapReason::CheckoutUnwatched], "{answer:?}");
        let Coverage::Partial(gap) = &answer.coverage else {
            unreachable!()
        };
        assert!(
            gap[0].detail.contains("workspace.index"),
            "{}",
            gap[0].detail
        );
        std::thread::sleep(SETTLE);
        assert_eq!(harness.walker.passes(), passes);
        let status = harness.registry.status(&cx(), a).unwrap().index.unwrap();
        assert_eq!(status.unwatched, Some(Unwatched::Remote.to_string()));
    });
}

/// While eight cold passes run in one repository, a catch-up in another finishes within its
/// bound and a warm search there stays fast. Walking and reading are not yet bounded across
/// passes, so this records the result instead of failing (ADR 0006, Isolation).
#[test]
fn a_catch_up_beside_eight_cold_passes_is_recorded() {
    for_each_root("fresh-isolation", |scratch| {
        let harness = Harness::new(scratch);
        let busy = committed("repo-a", &scratch.join("busy"));
        for i in 0..400 {
            define(
                &busy,
                source(&format!("gen/g{i}")).as_str(),
                &format!("Generated{i}"),
            );
        }
        git(&busy, &["add", "-A"]);
        git(&busy, &["commit", "-q", "-m", "more"]);
        let quiet = committed("repo-b", &scratch.join("quiet"));
        let q = harness.open(&quiet);
        let worktrees: Vec<PathBuf> = (0..8)
            .map(|i| {
                let path = scratch.join(&format!("busy-{i}"));
                add_worktree(&busy, &path, &format!("b{i}"));
                for j in 0..50 {
                    define(
                        &path,
                        source(&format!("own/o{j}")).as_str(),
                        &format!("Own{i}x{j}"),
                    );
                }
                path
            })
            .collect();
        for path in &worktrees {
            harness.registry.open(&cx(), CONNECTION, path).unwrap();
        }
        define(&quiet, source("web/beside").as_str(), "Beside");
        let started = Instant::now();
        let answer = harness.search(q, "Beside");
        let catch_up = started.elapsed();
        let started = Instant::now();
        let warm = harness.search(q, "Other");
        let warm_took = started.elapsed();
        eprintln!(
            "isolation: catch-up {catch_up:?} ({:?}), warm search {warm_took:?} ({:?})",
            gaps(&answer),
            gaps(&warm)
        );
    });
}

/// Recorded on a large checkout, not run by the check: `CROSSCUT_MEASURE_ROOT` names the
/// checkout and `CROSSCUT_MEASURE_BUILD` the build command run in it (ADR 0006, Recorded on
/// GameEngine). Prints the CPU this process spends with only the real watch running over an
/// idle minute, the barrier's latency idle and during the build, the overflows and counted
/// changes the build causes with the first of their paths, and the process CPU over the build.
/// The CPU of the 200 idle barriers is printed too, since the build's figure includes its own.
#[test]
#[ignore = "a measurement on a checkout named by CROSSCUT_MEASURE_ROOT"]
fn measure_the_watch_on_a_large_checkout() {
    let root = PathBuf::from(std::env::var("CROSSCUT_MEASURE_ROOT").unwrap());
    let build = std::env::var("CROSSCUT_MEASURE_BUILD").unwrap();
    #[derive(Default)]
    struct Counting {
        changed: AtomicUsize,
        // The first counted paths, so a change a build causes can be attributed.
        paths: Mutex<Vec<WorkspacePath>>,
        overflows: AtomicUsize,
        rescans: AtomicUsize,
    }
    impl ChangeSink for Counting {
        fn changed(&self, paths: Vec<WorkspacePath>) {
            self.changed.fetch_add(paths.len(), Ordering::Relaxed);
            let mut kept = self.paths.lock().unwrap();
            let room = 40usize.saturating_sub(kept.len());
            kept.extend(paths.into_iter().take(room));
        }
        fn rescan(&self, reason: RescanReason) {
            self.rescans.fetch_add(1, Ordering::Relaxed);
            if reason == RescanReason::Overflow {
                self.overflows.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let sink = Arc::new(Counting::default());
    let rules = WatchRules {
        plugins: crate::plugins::all(),
        ..WatchRules::default()
    };
    let guard = DirectoryWatcher::default()
        .watch(&root, rules, sink.clone())
        .unwrap();

    let started = (Instant::now(), cpu());
    std::thread::sleep(Duration::from_secs(60));
    eprintln!(
        "idle minute: watch CPU {:?} over {:?}, {} changes counted",
        cpu() - started.1,
        started.0.elapsed(),
        sink.changed.load(Ordering::Relaxed)
    );

    // The barriers' own CPU, so the build's figure below can be split into watch and barriers.
    let barriers_cpu = cpu();
    let mut idle = Vec::new();
    for _ in 0..200 {
        let at = Instant::now();
        guard.barrier(&cx()).unwrap();
        idle.push(at.elapsed());
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!(
        "idle barrier: {}; process CPU {:?} for the 200 barriers",
        percentiles(&mut idle),
        cpu() - barriers_cpu
    );
    sink.paths.lock().unwrap().clear();

    let (changed, overflows) = (
        sink.changed.load(Ordering::Relaxed),
        sink.overflows.load(Ordering::Relaxed),
    );
    let started = (Instant::now(), cpu());
    let mut child = std::process::Command::new("cmd")
        .args(["/C", &build])
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut during = Vec::new();
    let mut failed = Vec::new();
    while child.try_wait().unwrap().is_none() {
        let at = Instant::now();
        match guard.barrier(&cx()) {
            Ok(()) => during.push(at.elapsed()),
            Err(error) => failed.push(format!("{error:?} after {:?}", at.elapsed())),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = child.wait().unwrap();
    eprintln!(
        "build ({status}) took {:?}: process CPU {:?}; {} changes counted; {} overflows; \
         {} rescans; barrier {}; {} failed barriers {failed:?}; unwatched {:?}",
        started.0.elapsed(),
        cpu() - started.1,
        sink.changed.load(Ordering::Relaxed) - changed,
        sink.overflows.load(Ordering::Relaxed) - overflows,
        sink.rescans.load(Ordering::Relaxed),
        percentiles(&mut during),
        failed.len(),
        guard.unwatched()
    );
    eprintln!(
        "counted during the build (first 40): {:?}",
        sink.paths.lock().unwrap()
    );
}

/// Recorded on a large checkout like the test above: the cold pass, then 40 searches each
/// after an edit of one source file, through the composed service. `CROSSCUT_MEASURE_FILE`
/// names the file edited, relative to the root, and is restored afterwards;
/// `CROSSCUT_MEASURE_DEFINITION` is the text appended to it, defining `{name}`.
#[test]
#[ignore = "a measurement on a checkout named by CROSSCUT_MEASURE_ROOT"]
fn measure_a_search_after_a_one_file_edit_on_a_large_checkout() {
    for_each_root("fresh-measure-search", |scratch| {
        let root = PathBuf::from(std::env::var("CROSSCUT_MEASURE_ROOT").unwrap());
        let file = root.join(std::env::var("CROSSCUT_MEASURE_FILE").unwrap());
        // Text appended to the file, defining `{name}` in its language.
        let definition = std::env::var("CROSSCUT_MEASURE_DEFINITION").unwrap();
        let original = std::fs::read(&file).unwrap();
        let harness = Harness::new(scratch);
        let started = Instant::now();
        let workspace = harness.open(&root);
        eprintln!("cold open and pass: {:?}", started.elapsed());
        let mut took = Vec::new();
        let mut partial = 0;
        for i in 0..40 {
            let mut bytes = original.clone();
            bytes.extend(definition.replace("{name}", &format!("Measure{i}")).bytes());
            std::fs::write(&file, bytes).unwrap();
            let at = Instant::now();
            let answer = harness.search(workspace, &format!("Measure{i}"));
            took.push(at.elapsed());
            // A checkout with files no rules index answers partial for them; only a freshness
            // gap is a miss of the promise.
            let fresh = !gaps(&answer).iter().any(|reason| {
                matches!(
                    reason,
                    GapReason::CheckoutChanged | GapReason::CheckoutUnwatched
                )
            });
            if !fresh || answer.value.items.len() != 1 {
                partial += 1;
                eprintln!(
                    "{i}: {} found, gaps {:?}",
                    answer.value.items.len(),
                    gaps(&answer)
                );
            } else if i == 0 {
                eprintln!("standing gaps: {:?}", gaps(&answer));
            }
        }
        std::fs::write(&file, &original).unwrap();
        eprintln!(
            "search after a one-file edit: {}; {partial} of 40 missed or stale",
            percentiles(&mut took)
        );
    });
}

/// This process's user and kernel CPU time.
fn cpu() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo-handle is always valid and the out-pointers are live locals.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(ok, 0);
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

fn percentiles(samples: &mut [Duration]) -> String {
    if samples.is_empty() {
        return "no samples".into();
    }
    samples.sort();
    let at = |p: usize| samples[(samples.len() * p / 100).min(samples.len() - 1)];
    format!(
        "n {}, p50 {:?}, p95 {:?}, max {:?}",
        samples.len(),
        at(50),
        at(95),
        samples[samples.len() - 1]
    )
}

/// Recorded on a large checkout: what one walk of a single changed path costs, against a
/// whole walk, through the real walker.
#[test]
#[ignore = "a measurement on a checkout named by CROSSCUT_MEASURE_ROOT"]
fn measure_a_walk_of_one_path_on_a_large_checkout() {
    let root = PathBuf::from(std::env::var("CROSSCUT_MEASURE_ROOT").unwrap());
    let file = WorkspacePath::new(&std::env::var("CROSSCUT_MEASURE_FILE").unwrap()).unwrap();
    let plugins = crate::plugins::all();
    let settings = crosscut_contracts::settings::WalkSettings::default();
    let walker = CheckoutWalker::default();
    let selection = || Selection {
        plugins: &plugins,
        settings: &settings,
    };
    let mut one = Vec::new();
    for _ in 0..20 {
        let at = Instant::now();
        walker
            .walk_paths(
                &cx(),
                &root,
                selection(),
                std::slice::from_ref(&file),
                &mut |_| {},
            )
            .unwrap();
        one.push(at.elapsed());
    }
    let at = Instant::now();
    walker.walk(&cx(), &root, selection(), &mut |_| {}).unwrap();
    eprintln!(
        "walk of one path: {}; whole walk {:?}",
        percentiles(&mut one),
        at.elapsed()
    );
}
