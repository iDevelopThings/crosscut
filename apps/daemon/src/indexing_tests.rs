//! The indexer over the daemon's real parts: Git checkouts, the walk, the `gix` tree reader,
//! the Tree-sitter extractor with the shipped plugins, and the SQLite store. Nothing is a test
//! double. The registry is composed without an indexer so that `open` starts no pass of its
//! own, and each test runs exactly the passes it asserts on; the daemon's own composition,
//! where `open` starts one, is exercised through the pipe in `tests/indexing.rs`.
//!
//! The sources are data in `tests/fixtures/indexing`, copied and committed per test.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
pub(crate) mod git_scratch;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::graph::{EdgeKind, FileFacts, SymbolKind};
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::revision::FileEntry;
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::scope::{
    ConnectionId, NestedKind, Timestamp, WorkspaceId, WorkspaceRevision,
};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::{
    BaseMapKey, BaseMapState, DefinitionHit, GapFile, HashCacheStore, HitCursor, HitPage,
    IndexCounts, NameMatch, PAGE_LIMIT, ReferenceHit, RegistryStore, StoreResult, SymbolIndex,
    ViewStore, WorkspaceRecord,
};
use crosscut_contracts::walk::{
    ChangesError, FileStat, GitChange, Selection, SourceBytes, SourceReader, TreeEvent,
};
use crosscut_contracts::workspace::{IndexReport, PassPhase, WorkspaceLifecycle};
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{CheckoutWalker, GitCheckoutProbe, GitSourceReader, RandomIds, SystemClock};
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_sqlite::SqliteStore;
use git_scratch::{Scratch, add_worktree, for_each_root, git, on_one_root};

const CONNECTION: ConnectionId = ConnectionId(1);

pub(crate) fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/indexing")
}

/// A value of `cases.json`, which names the files the tests edit and what they find.
pub(crate) fn case(name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(fixtures().join("cases.json")).unwrap();
    let cases: serde_json::Value = serde_json::from_str(&text).unwrap();
    cases[name].clone()
}

/// The path a case names.
pub(crate) fn named(name: &str) -> String {
    case(name).as_str().unwrap().to_owned()
}

/// The bytes of the fixture file a case names.
pub(crate) fn bytes_of(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(named(name))).unwrap()
}

/// The paths of the `Widget` definitions a scenario finds.
pub(crate) fn widgets_in(scenario: &str) -> Vec<String> {
    case("widgets")[scenario]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect()
}

/// The real watch, with barriers that wait 30 s instead of ADR 0006's 1 s. These tests are
/// about indexing and search, not freshness under load: with every test of the binary
/// running at once, a cookie's event can take longer than a second (most often under the
/// system temp directory, which antivirus scans), and the gap that answers it would be one
/// these tests do not expect. The 1 s bound is tested in `freshness_tests` and the host's
/// watch tests.
pub(crate) fn patient_watcher() -> Arc<dyn crosscut_contracts::host::ChangeWatcher> {
    Arc::new(crosscut_host::DirectoryWatcher::new(
        crosscut_host::WatchOptions {
            barrier_timeout: std::time::Duration::from_secs(30),
            ..crosscut_host::WatchOptions::default()
        },
    ))
}

pub(crate) fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn content(bytes: &[u8]) -> ContentId {
    ContentId(*blake3::hash(bytes).as_bytes())
}

pub(crate) fn path(text: &str) -> WorkspacePath {
    WorkspacePath::new(text).unwrap()
}

/// Copies a fixture repository to `to` and commits it. The repository's own configuration
/// fixes its line endings, so the tree's bytes as a checkout writes them are the copied bytes
/// whatever the user's global configuration says.
pub(crate) fn committed(name: &str, to: &Path) -> PathBuf {
    let from = fixtures().join(name);
    copy(&from, to);
    git(to, &["init", "-q"]);
    git(to, &["config", "core.autocrlf", "false"]);
    git(to, &["add", "-A"]);
    git(to, &["commit", "-q", "-m", "fixture"]);
    to.to_path_buf()
}

pub(crate) fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The store's name lookups, with a hook run once just before the next `counts`.
struct Interposed {
    store: Arc<SqliteStore>,
    between: Arc<Between>,
}

type Between = std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>;

impl SymbolIndex for Interposed {
    fn definitions(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<DefinitionHit>> {
        self.store
            .definitions(cx, revision, name, kinds, under, after, limit)
    }

    fn definitions_named(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        names: &[String],
        limit_each: u32,
    ) -> StoreResult<Vec<Vec<DefinitionHit>>> {
        self.store
            .definitions_named(cx, revision, names, limit_each)
    }

    fn definition_names(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<String>> {
        self.store.definition_names(cx, revision, after, limit)
    }

    fn references_to(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &str,
        kinds: &[EdgeKind],
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<ReferenceHit>> {
        self.store
            .references_to(cx, revision, name, kinds, after, limit)
    }

    fn file_facts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>> {
        self.store.file_facts(cx, revision, path)
    }

    fn counts(&self, cx: &RequestContext, revision: WorkspaceRevision) -> StoreResult<IndexCounts> {
        let hook = self.between.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.store.counts(cx, revision)
    }

    fn gaps(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<GapFile>> {
        self.store.gaps(cx, revision, under, after, limit)
    }
}

struct Harness {
    between: Arc<Between>,
    store: Arc<SqliteStore>,
    registry: Registry,
    indexer: Arc<Indexer>,
    extractor: Arc<TreeSitterExtractor>,
}

impl Harness {
    fn new(scratch: &Scratch) -> Self {
        Self::reading_through(scratch, Arc::new(GitSourceReader::new()))
    }

    fn reading_through(scratch: &Scratch, reader: Arc<dyn SourceReader>) -> Self {
        let store = Arc::new(SqliteStore::open(&scratch.join("crosscut.db")).unwrap());
        let plugins = crate::plugins::all();
        // The cache is bounded by Tree-sitter's heap across the whole process, which every
        // test running beside this one shares; a budget they cannot fill keeps the trees the
        // incremental-parse assertions rely on.
        let extractor = Arc::new(TreeSitterExtractor::new(&plugins, 4 << 30));
        let between = Arc::new(Between::default());
        let indexer = Indexer::new(
            IndexerParts {
                walker: Arc::new(CheckoutWalker::new()),
                reader,
                settings: Arc::new(crosscut_host::FileSettings),
                extractor: extractor.clone(),
                facts: store.clone(),
                views: store.clone(),
                hashes: store.clone(),
                registry: store.clone(),
                symbols: Arc::new(Interposed {
                    store: store.clone(),
                    between: between.clone(),
                }),
                plugins: plugins.clone(),
                clock: Arc::new(SystemClock),
                watcher: crate::indexing_tests::patient_watcher(),
            },
            IndexerOptions::default(),
        );
        let registry = Registry::new(
            Arc::new(GitCheckoutProbe::new()),
            store.clone(),
            Arc::new(RandomIds),
            Arc::new(SystemClock),
            plugins,
            RegistryOptions::default(),
        );
        registry.connect(CONNECTION, "test");
        Self {
            between,
            store,
            registry,
            indexer,
            extractor,
        }
    }

    fn open(&self, root: &Path) -> WorkspaceRecord {
        let id = self
            .registry
            .open(&cx(), CONNECTION, root)
            .unwrap()
            .description
            .workspace;
        self.record(id)
    }

    fn record(&self, id: WorkspaceId) -> WorkspaceRecord {
        let store: &dyn RegistryStore = &*self.store;
        store
            .view(&cx(), |registry| registry.workspace(id))
            .unwrap()
            .unwrap()
    }

    fn index(&self, record: &WorkspaceRecord) -> IndexReport {
        self.indexer
            .index(&cx(), record.clone())
            .unwrap_or_else(|error| panic!("index {}: {error:?}", record.root.display()))
    }

    fn parses(&self) -> u64 {
        let stats = self.extractor.stats();
        stats.fresh_parses + stats.incremental_parses
    }

    /// The paths of every `Widget` definition the workspace's latest revision finds, and how
    /// many candidates the lookup examined to find them.
    fn widgets(&self, record: &WorkspaceRecord) -> (Vec<String>, usize) {
        let revision = self
            .store
            .latest(&cx(), record.id)
            .unwrap()
            .unwrap()
            .revision;
        let (page, examined) = self
            .store
            .find_definitions(
                &cx(),
                revision,
                &NameMatch::Exact("Widget".into()),
                &[],
                None,
                None,
                PAGE_LIMIT,
            )
            .unwrap();
        assert!(page.next.is_none());
        let mut paths: Vec<String> = page
            .hits
            .iter()
            .map(|hit| hit.path.as_str().to_owned())
            .collect();
        paths.sort();
        (paths, examined)
    }

    fn base_content(&self, base: BaseMapKey, at: &str) -> Option<ContentId> {
        self.store
            .base_entries(&cx(), base, None, PAGE_LIMIT)
            .unwrap()
            .into_iter()
            .find(|entry| entry.path.as_str() == at)
            .map(|entry| entry.content)
    }
}

#[test]
fn two_worktrees_of_one_commit_share_one_base_and_the_second_parses_nothing() {
    for_each_root("index-siblings", |scratch| {
        let harness = Harness::new(scratch);
        let primary = committed("repo-a", &scratch.join("repo"));
        add_worktree(&primary, &scratch.join("feature"), "feature");
        let primary = harness.open(&primary);
        let feature = harness.open(&scratch.join("feature"));

        let first = harness.index(&primary);
        let base = first
            .base
            .expect("a committed checkout is published on its tree's base");
        assert_eq!(first.built_base, Some(base), "{first:?}");
        assert!(first.published, "{first:?}");
        assert_eq!((first.files, first.overlay_len), (3, 0), "{first:?}");
        assert_eq!(first.extracted, 2, "two source files: {first:?}");
        assert_eq!(first.unextracted + first.gaps, 0, "{first:?}");

        let parses = harness.parses();
        let second = harness.index(&feature);
        assert_eq!(second.base, Some(base), "{second:?}");
        assert_eq!(second.built_base, None, "{second:?}");
        assert_eq!((second.files, second.overlay_len), (3, 0), "{second:?}");
        assert_eq!((second.extracted, second.reused), (0, 2), "{second:?}");
        assert_eq!(harness.parses(), parses, "the sibling parsed nothing");
        assert_eq!(
            harness.widgets(&feature).0,
            widgets_in("a"),
            "the sibling's names are findable on the shared base"
        );
    });
}

#[test]
fn a_base_built_while_a_worktree_has_unstaged_edits_holds_the_trees_bytes() {
    for_each_root("index-unstaged", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        add_worktree(&root, &scratch.join("clean"), "clean");
        let first = named("first_source");
        let committed_bytes = std::fs::read(root.join(&first)).unwrap();
        let edited = bytes_of("first_source_edit");
        std::fs::write(root.join(&first), &edited).unwrap();
        let edited_record = harness.open(&root);

        let report = harness.index(&edited_record);
        let base = report.base.unwrap();
        assert_eq!(report.built_base, Some(base), "{report:?}");
        assert_eq!(report.overlay_len, 1, "only the edited file: {report:?}");
        assert_eq!(
            harness.base_content(base, &first),
            Some(content(&committed_bytes)),
            "the base holds the tree's bytes, not the working ones"
        );
        let entry = harness
            .store
            .entry(&cx(), report.revision.unwrap(), &path(&first))
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.content,
            content(&edited),
            "the overlay holds the edit"
        );

        let clean = harness.open(&scratch.join("clean"));
        let parses = harness.parses();
        let sibling = harness.index(&clean);
        assert_eq!(sibling.base, Some(base), "{sibling:?}");
        assert_eq!(sibling.overlay_len, 0, "{sibling:?}");
        assert_eq!(harness.parses(), parses, "the clean sibling parsed nothing");
    });
}

/// A snapshot of a checkout published on its tree's base names that tree and the checkout's
/// conversion hash, and its differences are its overlay alone: what a semantic worker loads
/// once and what it applies per view.
#[test]
fn a_snapshot_on_a_tree_base_names_the_tree_and_its_differences_are_the_overlay() {
    use crosscut_contracts::revision::{FileChange, Snapshot, TreeId};
    for_each_root("index-snapshot-base", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        add_worktree(&root, &scratch.join("clean"), "clean");
        let first = named("first_source");
        let edited = bytes_of("first_source_edit");
        std::fs::write(root.join(&first), &edited).unwrap();
        let edited_record = harness.open(&root);
        let clean_record = harness.open(&scratch.join("clean"));
        harness.index(&edited_record);
        harness.index(&clean_record);

        let snapshot = |record: &WorkspaceRecord| {
            harness
                .indexer
                .snapshot(&cx(), record.clone(), None)
                .unwrap()
        };
        let (edited, clean) = (snapshot(&edited_record), snapshot(&clean_record));
        let tree = TreeId(git(&root, &["rev-parse", "HEAD^{tree}"]).trim().to_owned());
        let base = edited.base().expect("published on its tree's base");
        assert_eq!(base.tree.as_ref(), Some(&tree));
        assert_ne!(base.conversion, [0; 32], "a Git checkout's conversion hash");
        assert_eq!(
            clean.base(),
            Some(base.clone()),
            "the sibling names the same base"
        );

        let entry = harness
            .store
            .entry(&cx(), edited.revision(), &path(&first))
            .unwrap()
            .unwrap();
        assert_eq!(entry.content, content(&edited_bytes(&root, &first)));
        assert_eq!(
            edited.differences(&cx(), None, PAGE_LIMIT).unwrap(),
            vec![FileChange::Upsert(entry)],
            "only the edit, not the view's other files"
        );
        assert_eq!(
            clean.differences(&cx(), None, PAGE_LIMIT).unwrap(),
            Vec::new()
        );
    });
}

#[test]
fn a_base_that_also_holds_a_nested_checkouts_tree_names_no_tree() {
    use crosscut_contracts::revision::Snapshot;
    for_each_root("index-snapshot-nested", |scratch| {
        let harness = Harness::new(scratch);
        let (superproject, _) = git_scratch::superproject_with_submodule(scratch);
        let record = harness.open(&superproject);
        let report = harness.index(&record);
        assert!(report.base.is_some(), "{report:?}");
        let snapshot = harness
            .indexer
            .snapshot(&cx(), record.clone(), None)
            .unwrap();
        let base = snapshot.base().expect("published on a tree base");
        assert_eq!(base.map, report.base.unwrap());
        assert_eq!(
            base.tree, None,
            "no one tree's checkout writes the submodule's files too"
        );
        assert_ne!(base.conversion, [0; 32], "the root checkout's conversion");
    });
}

#[test]
fn a_base_built_from_a_listing_names_no_tree_and_no_conversion() {
    use crosscut_contracts::revision::Snapshot;
    for_each_root("index-snapshot-listing", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        harness.index(&record);
        bulk(&root, 1100, true);
        let grown = harness.index(&record);
        let snapshot = harness
            .indexer
            .snapshot(&cx(), record.clone(), None)
            .unwrap();
        let base = snapshot.base().expect("published on the listing's base");
        assert_eq!(Some(base.map), grown.base, "{grown:?}");
        assert_eq!((base.tree, base.conversion), (None, [0; 32]));
        assert_eq!(
            snapshot.differences(&cx(), None, PAGE_LIMIT).unwrap(),
            Vec::new(),
            "the listing base is the whole view"
        );
    });
}

fn edited_bytes(root: &Path, at: &str) -> Vec<u8> {
    std::fs::read(root.join(at)).unwrap()
}

#[test]
fn a_reindex_reads_only_what_changed_parses_it_incrementally_and_keeps_one_revision() {
    for_each_root("index-again", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let first = harness.index(&record);

        let unchanged = harness.index(&record);
        assert!(!unchanged.published, "{unchanged:?}");
        assert_eq!(unchanged.revision, first.revision);
        assert_eq!(
            (unchanged.hashed, unchanged.extracted),
            (0, 0),
            "{unchanged:?}"
        );

        let before = harness.extractor.stats().incremental_parses;
        std::fs::write(
            root.join(named("second_source")),
            bytes_of("second_source_edit"),
        )
        .unwrap();
        let edited = harness.index(&record);
        assert!(edited.published, "{edited:?}");
        assert_eq!(
            edited.base, first.base,
            "an edit amends the overlay: {edited:?}"
        );
        assert_eq!(edited.overlay_len, 1, "{edited:?}");
        assert_eq!((edited.hashed, edited.extracted), (1, 1), "{edited:?}");
        assert_eq!(
            harness.extractor.stats().incremental_parses,
            before + 1,
            "the edit was parsed from the tree of the content before it"
        );

        std::fs::remove_file(root.join("README.txt")).unwrap();
        let removed = harness.index(&record);
        assert_eq!((removed.files, removed.overlay_len), (2, 2), "{removed:?}");
        let stats = harness
            .store
            .stats(
                &cx(),
                record.id,
                &[path("README.txt"), path(&named("first_source"))],
            )
            .unwrap();
        assert!(stats[0].is_none(), "a removed file's stat is forgotten");
        assert!(stats[1].is_some());

        for old in [first.revision.unwrap(), edited.revision.unwrap()] {
            assert!(
                harness
                    .store
                    .entries(&cx(), old, None, None, PAGE_LIMIT)
                    .is_err(),
                "revision {old:?} was collected"
            );
        }
    });
}

#[test]
fn a_lookup_in_one_repository_or_worktree_examines_none_of_anothers_candidates() {
    for_each_root("index-isolated", |scratch| {
        let harness = Harness::new(scratch);
        let a = committed("repo-a", &scratch.join("a"));
        add_worktree(&a, &scratch.join("a-edit"), "edit");
        std::fs::write(
            scratch.join("a-edit").join(named("extra_source")),
            bytes_of("extra_source_bytes"),
        )
        .unwrap();
        let b = committed("repo-b", &scratch.join("b"));
        let a = harness.open(&a);
        let a_edit = harness.open(&scratch.join("a-edit"));
        let b = harness.open(&b);
        for record in [&a, &a_edit, &b] {
            harness.index(record);
        }

        for (record, expected) in [
            (&a, widgets_in("a")),
            (&a_edit, widgets_in("a_with_extra")),
            (&b, widgets_in("b")),
        ] {
            let (found, examined) = harness.widgets(record);
            assert_eq!(found, expected, "{}", record.root.display());
            assert_eq!(
                examined,
                found.len(),
                "{} examined another view's candidates",
                record.root.display()
            );
        }
    });
}

#[test]
fn status_lists_a_nested_independent_repository_once_indexed_and_keeps_it_on_reopen() {
    for_each_root("index-nested", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        committed("repo-b", &root.join("vendor-b"));
        let record = harness.open(&root);
        let nested = |harness: &Harness| {
            harness
                .registry
                .status(&cx(), record.id)
                .unwrap()
                .description
                .nested
                .into_iter()
                .map(|n| (n.relative_root.as_str().to_owned(), n.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(nested(&harness), [], "the probe reads only submodules");

        let report = harness.index(&record);
        let expected = [("vendor-b".to_owned(), NestedKind::Repository)];
        assert_eq!(nested(&harness), expected);
        harness.open(&root);
        assert_eq!(
            nested(&harness),
            expected,
            "reopening keeps what the walk found"
        );
        // The nested repository's files are in the view, beneath it.
        assert_eq!(report.files, 3 + 3, "{report:?}");
        assert_eq!(
            harness.widgets(&record).0,
            widgets_in("a_with_b_at_vendor_b")
        );
    });
}

/// Adds `count` plain files beneath `bulk/`, or removes them.
fn bulk(root: &Path, count: usize, add: bool) {
    let dir = root.join("bulk");
    if add {
        std::fs::create_dir_all(&dir).unwrap();
        for n in 0..count {
            std::fs::write(dir.join(format!("{n:05}.txt")), format!("{n}\n")).unwrap();
        }
    } else {
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn an_overlay_that_would_outgrow_its_bound_moves_the_view_to_another_base() {
    for_each_root("index-overflow", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let tree_base = harness.index(&record).base.unwrap();

        bulk(&root, 1100, true);
        let grown = harness.index(&record);
        let listing = grown.base.unwrap();
        assert_ne!(listing, tree_base, "{grown:?}");
        assert_eq!(grown.built_base, Some(listing), "{grown:?}");
        assert_eq!((grown.files, grown.overlay_len), (1103, 0), "{grown:?}");

        bulk(&root, 1100, false);
        let shrunk = harness.index(&record);
        assert_eq!(
            shrunk.base,
            Some(tree_base),
            "back on the tree's base: {shrunk:?}"
        );
        assert_eq!(shrunk.built_base, None, "{shrunk:?}");
        assert_eq!((shrunk.files, shrunk.overlay_len), (3, 0), "{shrunk:?}");
        assert_eq!(harness.widgets(&record).0, widgets_in("a"));
    });
}

#[test]
fn a_base_left_being_collected_is_collected_to_the_end_then_built_again() {
    for_each_root("index-deleting", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let tree_base = harness.index(&record).base.unwrap();
        // Off the tree's base, which nothing then refers to; a collection stopped after
        // one entry leaves it being deleted.
        bulk(&root, 1100, true);
        harness.index(&record);
        assert!(
            !harness
                .store
                .collect_bases(&cx(), Timestamp(i64::MAX as u64), 1)
                .unwrap()
        );
        assert_eq!(
            harness.store.base_state(&cx(), tree_base).unwrap(),
            Some(BaseMapState::Deleting)
        );

        bulk(&root, 1100, false);
        let rebuilt = harness.index(&record);
        assert_eq!(rebuilt.base, Some(tree_base), "{rebuilt:?}");
        assert_eq!(rebuilt.built_base, Some(tree_base), "{rebuilt:?}");
        assert_eq!(
            harness.store.base_state(&cx(), tree_base).unwrap(),
            Some(BaseMapState::Sealed)
        );
        assert_eq!(harness.widgets(&record).0, widgets_in("a"));
    });
}

#[test]
fn concurrent_passes_of_two_worktrees_build_their_base_once() {
    for_each_root("index-concurrent", |scratch| {
        let harness = Harness::new(scratch);
        let primary = committed("repo-a", &scratch.join("repo"));
        add_worktree(&primary, &scratch.join("feature"), "feature");
        let records = [
            harness.open(&primary),
            harness.open(&scratch.join("feature")),
        ];
        let reports: Vec<IndexReport> = std::thread::scope(|scope| {
            let handles: Vec<_> = records
                .iter()
                .map(|record| scope.spawn(|| harness.index(record)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(reports[0].base, reports[1].base, "{reports:?}");
        assert_eq!(
            reports.iter().filter(|r| r.built_base.is_some()).count(),
            1,
            "{reports:?}"
        );
        assert_eq!(
            reports.iter().map(|r| r.extracted).sum::<u64>(),
            2,
            "each source file parsed once: {reports:?}"
        );
    });
}

/// A reader whose first working-file read waits until the test lets it go.
struct HeldReader {
    inner: GitSourceReader,
    gate: std::sync::Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
}

impl HeldReader {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: GitSourceReader::new(),
            gate: std::sync::Mutex::new((false, false)),
            changed: std::sync::Condvar::new(),
        })
    }

    /// Waits until a read is held.
    fn wait_held(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut gate = self.gate.lock().unwrap();
        while !gate.0 {
            assert!(std::time::Instant::now() < deadline, "no read was held");
            gate = self
                .changed
                .wait_timeout(gate, std::time::Duration::from_millis(20))
                .unwrap()
                .0;
        }
    }

    fn let_go(&self) {
        self.gate.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

impl SourceReader for HeldReader {
    fn read(&self, cx: &RequestContext, path: &Path) -> Result<Option<SourceBytes>, ProbeError> {
        let mut gate = self.gate.lock().unwrap();
        gate.0 = true;
        self.changed.notify_all();
        while !gate.1 {
            gate = self.changed.wait(gate).unwrap();
        }
        drop(gate);
        self.inner.read(cx, path)
    }

    fn stat(&self, path: &Path) -> Result<Option<FileStat>, ProbeError> {
        self.inner.stat(path)
    }

    fn tree(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        tree: &TreeId,
        prefix: Option<&WorkspacePath>,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(TreeEvent) -> std::ops::ControlFlow<()>,
    ) -> Result<(), ProbeError> {
        self.inner
            .tree(cx, checkout, tree, prefix, selection, visit)
    }

    fn changes(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        base: &ChangeBase,
        visit: &mut dyn FnMut(GitChange) -> std::ops::ControlFlow<()>,
    ) -> Result<(), ChangesError> {
        self.inner.changes(cx, checkout, base, visit)
    }

    fn at_commit(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        spec: &str,
        paths: &[WorkspacePath],
    ) -> Result<crosscut_contracts::walk::CommitFiles, ChangesError> {
        self.inner.at_commit(cx, checkout, spec, paths)
    }
}

#[test]
fn a_running_pass_reports_its_phase_and_what_it_has_walked_and_read() {
    on_one_root("index-progress", |scratch| {
        let reader = HeldReader::new();
        let harness = Harness::reading_through(scratch, reader.clone());
        let root = committed("repo-a", &scratch.join("repo"));
        // An unstaged file, so the pass reads a working file.
        std::fs::write(root.join("README.txt"), "edited\n").unwrap();
        let record = harness.open(&root);
        let indexer = harness.indexer.clone();
        let pass = std::thread::spawn({
            let record = record.clone();
            move || indexer.index(&cx(), record)
        });
        reader.wait_held();
        let status = harness.indexer.status(&cx(), record.id).unwrap();
        assert!(status.running, "{status:?}");
        let progress = status
            .progress
            .expect("a running pass reports its progress");
        assert_eq!(progress.phase, PassPhase::Reading, "{progress:?}");
        assert!(
            progress.full,
            "the first pass walks the whole checkout: {progress:?}"
        );
        assert_eq!(progress.walked, 3, "{progress:?}");
        assert_eq!(progress.read, 0, "{progress:?}");
        reader.let_go();
        assert!(pass.join().unwrap().unwrap().published);
        let status = harness.indexer.status(&cx(), record.id).unwrap();
        assert!(!status.running && status.progress.is_none(), "{status:?}");
    });
}

struct Cancelled;

impl CancelSignal for Cancelled {
    fn is_cancelled(&self) -> bool {
        true
    }

    fn cancelled(&self) -> crosscut_contracts::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[test]
fn a_requester_that_gives_up_stops_waiting_and_the_pass_still_publishes() {
    for_each_root("index-cancel", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let mut cancelled = cx();
        cancelled.cancel = Arc::new(Cancelled);
        assert_eq!(
            harness.indexer.index(&cancelled, record.clone()),
            Err(DomainError::Cancelled)
        );
        // The pass the abandoned request asked for runs to its end all the same.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let finished = loop {
            let status = harness.indexer.status(&cx(), record.id).unwrap();
            if !status.running && status.last.is_some() {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "{status:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let report = finished.last.unwrap().unwrap();
        assert!(report.published, "{report:?}");
        assert_eq!(finished.revision, report.revision);
        assert_eq!(finished.counts.map(|c| (c.files, c.indexed)), Some((3, 2)));
        let next = harness.index(&record);
        assert!(!next.published, "{next:?}");
        assert_eq!(next.revision, report.revision);
    });
}

#[test]
fn status_answers_for_the_latest_revision_when_a_pass_collects_the_one_it_read() {
    for_each_root("index-status-race", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let read = harness.index(&record).revision;
        // Between status's read of the latest revision and its totals, a pass publishes
        // another and collects the one status read.
        let indexer = harness.indexer.clone();
        let racing = record.clone();
        *harness.between.lock().unwrap() = Some(Box::new(move || {
            std::fs::write(racing.root.join("README.txt"), "edited\n").unwrap();
            assert!(indexer.index(&cx(), racing).unwrap().published);
        }));
        let status = harness.indexer.status(&cx(), record.id).unwrap();
        assert!(
            harness.between.lock().unwrap().is_none(),
            "the pass ran in between"
        );
        assert_ne!(status.revision, read);
        assert_eq!(
            status.revision,
            harness
                .store
                .latest(&cx(), record.id)
                .unwrap()
                .map(|r| r.revision)
        );
        assert_eq!(status.counts.map(|c| c.files), Some(3));
    });
}

#[test]
fn an_amendment_the_overlay_cannot_hold_moves_the_view_to_another_base() {
    for_each_root("index-amend-overflow", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let tree_base = harness.index(&record).base.unwrap();
        // Two batches that each fit one amendment, but not one overlay together.
        let dir = root.join("bulk");
        std::fs::create_dir_all(&dir).unwrap();
        for n in 0..600 {
            std::fs::write(dir.join(format!("a{n:04}.txt")), "a\n").unwrap();
        }
        let first = harness.index(&record);
        assert_eq!(first.base, Some(tree_base), "{first:?}");
        assert_eq!(first.overlay_len, 600, "{first:?}");
        for n in 0..600 {
            std::fs::write(dir.join(format!("b{n:04}.txt")), "b\n").unwrap();
        }
        let second = harness.index(&record);
        assert_ne!(second.base, Some(tree_base), "{second:?}");
        assert_eq!(second.built_base, second.base, "{second:?}");
        assert_eq!((second.files, second.overlay_len), (1203, 0), "{second:?}");
    });
}

#[test]
fn a_requester_that_gives_up_leaves_the_others_their_answer() {
    for_each_root("index-cancel-one", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("repo"));
        let record = harness.open(&root);
        let mut cancelled = cx();
        cancelled.cancel = Arc::new(Cancelled);
        let (gave_up, waited) = std::thread::scope(|scope| {
            let gave_up = scope.spawn(|| harness.indexer.index(&cancelled, record.clone()));
            let waited = scope.spawn(|| harness.indexer.index(&cx(), record.clone()));
            (gave_up.join().unwrap(), waited.join().unwrap())
        });
        assert_eq!(gave_up, Err(DomainError::Cancelled));
        let waited = waited.unwrap();
        assert!(waited.revision.is_some(), "{waited:?}");
    });
}

#[test]
fn a_submodule_that_is_not_checked_out_stays_listed_after_a_pass() {
    for_each_root("index-submodule", |scratch| {
        let harness = Harness::new(scratch);
        let (superproject, _) = git_scratch::superproject_with_submodule(scratch);
        git(
            &superproject,
            &["submodule", "deinit", "-q", "-f", "libs/lib"],
        );
        let record = harness.open(&superproject);
        let listed = |harness: &Harness| {
            harness
                .registry
                .status(&cx(), record.id)
                .unwrap()
                .description
                .nested
                .into_iter()
                .map(|n| (n.relative_root.as_str().to_owned(), n.kind))
                .collect::<Vec<_>>()
        };
        let expected = [("libs/lib".to_owned(), NestedKind::Submodule)];
        assert_eq!(listed(&harness), expected, "the probe reads .gitmodules");
        harness.index(&record);
        assert_eq!(
            listed(&harness),
            expected,
            "a pass keeps what the probe read"
        );
    });
}

/// Writes a workspace's settings file.
fn settings(root: &Path, text: &str) {
    std::fs::write(root.join(crosscut_contracts::settings::SETTINGS_FILE), text).unwrap();
}

/// A checkout's `exclude` drops tracked files from its next revision and removing the
/// pattern brings them back. A base built from Git's trees lists what the walk lists, so it
/// is keyed by the walk settings as well as the trees: otherwise what a key holds would depend
/// on which worktree built it first. Here the excluded directory is larger than an overlay can
/// hold, so a worktree that excludes it cannot be served from the base of one that does not,
/// and gets the tree's base under its own settings, with only its untracked settings file
/// in the overlay. A worktree with equal settings shares that base.
#[test]
fn walk_settings_choose_a_revisions_files_and_key_its_tree_base() {
    for_each_root("index-settings", |scratch| {
        let harness = Harness::new(scratch);
        let repo = committed("repo-a", &scratch.join("repo"));
        bulk(&repo, 1100, true);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "bulk"]);
        add_worktree(&repo, &scratch.join("feature"), "feature");
        add_worktree(&repo, &scratch.join("other"), "other");
        let primary = harness.open(&repo);
        let feature = harness.open(&scratch.join("feature"));
        let other = harness.open(&scratch.join("other"));

        let full = harness.index(&primary);
        assert_eq!((full.files, full.overlay_len), (1103, 0), "{full:?}");
        let full = full.base.unwrap();

        let exclude = "[walk]\nexclude = [\"BULK/\"]\n";
        settings(&feature.root, exclude);
        let narrowed = harness.index(&feature);
        let base = narrowed.base.unwrap();
        assert_ne!(base, full, "{narrowed:?}");
        assert_eq!(narrowed.built_base, Some(base), "{narrowed:?}");
        assert_eq!(
            (narrowed.files, narrowed.overlay_len),
            (4, 1),
            "{narrowed:?}"
        );
        assert!(harness.base_content(base, "bulk/00000.txt").is_none());
        assert!(harness.base_content(base, "crosscut.toml").is_none());
        assert_eq!(harness.widgets(&feature).0, widgets_in("a"));

        settings(&other.root, exclude);
        let same = harness.index(&other);
        assert_eq!((same.base, same.built_base), (Some(base), None), "{same:?}");

        // Without the pattern the files are back, on the full tree's base.
        settings(&feature.root, "[walk]\nexclude = []\n");
        let back = harness.index(&feature);
        assert_eq!((back.base, back.built_base), (Some(full), None), "{back:?}");
        assert_eq!((back.files, back.overlay_len), (1104, 1), "{back:?}");
    });
}

/// A settings file the pass cannot use fails it with the mistake named, and the workspace
/// keeps serving its previous revision, with status reporting why.
#[test]
fn a_wrong_settings_file_fails_the_pass_and_the_previous_revision_keeps_serving() {
    for_each_root("index-bad-settings", |scratch| {
        let harness = Harness::new(scratch);
        let record = harness.open(&committed("repo-a", &scratch.join("repo")));
        let first = harness.index(&record).revision.unwrap();
        // A shipped plugin's table, named only through the plugin.
        let id = crate::plugins::all()[0].id();
        for (text, named) in [
            ("[walk]\nexclud = []\n".to_owned(), "line 2".to_owned()),
            ("[walk]\nexclude = [\"src/\"\n".into(), "line 2".into()),
            (
                "[languages.cobol]\n".into(),
                "no language is named cobol".into(),
            ),
            (
                format!("[languages.{id}]\nunknown = 3\n"),
                format!("languages.{id}.unknown: is not a known key"),
            ),
            (
                format!("[languages.{id}.server]\nargs = [1]\n"),
                format!("languages.{id}.server.args[0]: is an integer, not a string"),
            ),
            (
                format!("[languages.{id}.server]\nprogram = \"x.exe\"\n"),
                format!("languages.{id}.server.program: is not a known key"),
            ),
        ] {
            settings(&record.root, &text);
            let message = match harness.indexer.index(&cx(), record.clone()) {
                Err(DomainError::InvalidArgument(message)) => message,
                other => panic!("{text:?}: {other:?}"),
            };
            assert!(
                message.starts_with("crosscut.toml: ") && message.contains(&named),
                "{text:?}: {message}"
            );
            let status = harness.indexer.status(&cx(), record.id).unwrap();
            assert_eq!(status.revision, Some(first), "{text:?}");
            assert!(matches!(status.last, Some(Err(_))), "{text:?}");
            assert_eq!(harness.widgets(&record).0, widgets_in("a"), "{text:?}");
        }
        settings(
            &record.root,
            &format!("[languages.{id}.server]\nargs = [\"--log\", \"1\"]\n"),
        );
        let fixed = harness.index(&record);
        assert!(fixed.published, "{fixed:?}");
        assert_eq!(harness.widgets(&record).0, widgets_in("a"));

        // A workspace whose first pass fails has no revision: a query reports why.
        let fresh = committed("repo-a", &scratch.join("fresh"));
        settings(&fresh, "[walk]\nexclud = []\n");
        let fresh = harness.open(&fresh);
        match harness.indexer.snapshot(&cx(), fresh, None) {
            Err(DomainError::InvalidArgument(message)) => {
                assert!(message.contains("exclud"), "{message}")
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a snapshot of a workspace whose pass failed"),
        }
    });
}
