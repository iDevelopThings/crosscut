//! Symbol search over the daemon's real parts: Git checkouts, the walk, the Tree-sitter
//! extractor with the shipped plugins and the SQLite store, composed as the daemon composes
//! them, so `open` starts a pass. The walker counts its walks and can hold one at a gate,
//! and one test wraps the extractor to make one extension's rules unusable; both delegate to
//! the real parts. Two tests wrap the extractor to change what rules one extension has. The public multi-worktree, multi-repository case
//! through the MCP connection is in `tests/indexing.rs`.
//!
//! The sources are data in `tests/fixtures/indexing`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crosscut_contracts::capability::{Availability, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::evidence::{Coverage, GapReason, Page, PageRequest};
use crosscut_contracts::graph::{
    ExtractError, ExtractInput, ExtractionProfile, FactExtractor, FileFacts, GraphResult,
    ProfileChoice, StructuralQueries, Symbol, SymbolKind, SymbolQuery,
};
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{NameMatch, ViewStore};
use crosscut_contracts::walk::{TreeWalker, WalkEvent, WalkSummary};
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{CheckoutWalker, GitCheckoutProbe, GitSourceReader, RandomIds, SystemClock};
use crosscut_service::graph::{ReadLimits, StoredGraph};
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_sqlite::SqliteStore;

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root};
use crate::indexing_tests::{bytes_of, case, committed, cx, named, path, widgets_in};

const CONNECTION: ConnectionId = ConnectionId(1);

/// The Tree-sitter extractor, except that files ending `.{extension}` get `choice`: rules
/// that cannot be used, as when a plugin's query does not compile, or none at all.
struct Unusable {
    inner: TreeSitterExtractor,
    extension: String,
    choice: ProfileChoice,
}

impl Unusable {
    fn of(choice: ProfileChoice) -> Self {
        Self {
            inner: TreeSitterExtractor::new(&crate::plugins::all(), 64 << 20),
            extension: case("unusable_extension").as_str().unwrap().to_owned(),
            choice,
        }
    }
}

impl FactExtractor for Unusable {
    fn profile(&self, language: &LanguageId, path: &WorkspacePath) -> ProfileChoice {
        if path.as_str().ends_with(&format!(".{}", self.extension)) {
            return self.choice.clone();
        }
        self.inner.profile(language, path)
    }

    fn extract(
        &self,
        cx: &RequestContext,
        profile: &ExtractionProfile,
        input: ExtractInput<'_>,
    ) -> Result<FileFacts, ExtractError> {
        self.inner.extract(cx, profile, input)
    }
}

/// The checkout walker, counting its walks. While `closed`, a walk waits before it starts.
#[derive(Default)]
struct Gated {
    inner: CheckoutWalker,
    walks: AtomicUsize,
    closed: Mutex<bool>,
    opened: Condvar,
}

impl Gated {
    fn set_closed(&self, closed: bool) {
        *self.closed.lock().unwrap() = closed;
        self.opened.notify_all();
    }
}

impl TreeWalker for Gated {
    fn walk(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: crosscut_contracts::walk::Selection<'_>,
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<WalkSummary, ProbeError> {
        self.walks.fetch_add(1, Ordering::SeqCst);
        let mut closed = self.closed.lock().unwrap();
        while *closed {
            closed = self.opened.wait(closed).unwrap();
        }
        drop(closed);
        self.inner.walk(cx, root, selection, visit)
    }

    fn walk_paths(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: crosscut_contracts::walk::Selection<'_>,
        paths: &[crosscut_contracts::source::WorkspacePath],
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<(), ProbeError> {
        self.inner.walk_paths(cx, root, selection, paths, visit)
    }
}

pub(crate) struct Harness {
    store: Arc<SqliteStore>,
    pub(crate) registry: Registry,
    walker: Arc<Gated>,
    indexer: Arc<Indexer>,
}

impl Harness {
    pub(crate) fn new(scratch: &Scratch) -> Self {
        let plugins = crate::plugins::all();
        Self::with(
            scratch,
            Arc::new(TreeSitterExtractor::new(&plugins, 64 << 20)),
        )
    }

    fn with(scratch: &Scratch, extractor: Arc<dyn FactExtractor>) -> Self {
        Self::bounded(scratch, extractor, ReadLimits::default())
    }

    /// The shipped extractor, with `limits` on what one page of a graph read reads.
    pub(crate) fn with_read_limits(scratch: &Scratch, limits: ReadLimits) -> Self {
        let plugins = crate::plugins::all();
        Self::bounded(
            scratch,
            Arc::new(TreeSitterExtractor::new(&plugins, 64 << 20)),
            limits,
        )
    }

    fn bounded(scratch: &Scratch, extractor: Arc<dyn FactExtractor>, limits: ReadLimits) -> Self {
        let store = Arc::new(SqliteStore::open(&scratch.join("crosscut.db")).unwrap());
        let plugins = crate::plugins::all();
        let walker = Arc::new(Gated::default());
        let indexer = Indexer::new(
            IndexerParts {
                walker: walker.clone(),
                reader: Arc::new(GitSourceReader::new()),
                settings: Arc::new(crosscut_host::FileSettings),
                extractor,
                facts: store.clone(),
                views: store.clone(),
                hashes: store.clone(),
                registry: store.clone(),
                symbols: store.clone(),
                plugins: plugins.clone(),
                clock: Arc::new(SystemClock),
                watcher: crate::indexing_tests::patient_watcher(),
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
        )
        .with_read_limits(limits);
        let registry = Registry::new(
            Arc::new(GitCheckoutProbe::new()),
            store.clone(),
            Arc::new(RandomIds),
            Arc::new(SystemClock),
            plugins,
            RegistryOptions::default(),
        )
        .with_indexer(indexer.clone())
        .with_graph(Arc::new(graph));
        registry.connect(CONNECTION, "test");
        Self {
            store,
            registry,
            walker,
            indexer,
        }
    }

    /// Opens the checkout, which starts a pass without waiting for it.
    pub(crate) fn open(&self, root: &Path) -> WorkspaceId {
        self.registry
            .open(&cx(), CONNECTION, root)
            .unwrap()
            .description
            .workspace
    }

    pub(crate) fn search(
        &self,
        workspace: WorkspaceId,
        query: SymbolQuery,
    ) -> GraphResult<Page<Symbol>> {
        self.registry.search_symbols(&cx(), workspace, query)
    }

    pub(crate) fn latest(&self, workspace: WorkspaceId) -> u64 {
        self.store
            .latest(&cx(), workspace)
            .unwrap()
            .unwrap()
            .revision
            .sequence
    }
}

fn query(name: NameMatch, limit: u32) -> SymbolQuery {
    SymbolQuery {
        name,
        kinds: Vec::new(),
        under: None,
        page: PageRequest { limit, after: None },
    }
}

fn exact(name: &str) -> SymbolQuery {
    query(NameMatch::Exact(name.into()), 100)
}

fn paths(page: &Page<Symbol>) -> Vec<String> {
    let mut paths: Vec<String> = page
        .items
        .iter()
        .map(|symbol| symbol.handle.path.as_str().to_owned())
        .collect();
    paths.sort();
    paths
}

#[test]
fn a_search_waits_for_the_first_pass_and_names_its_revision_provider_and_coverage() {
    for_each_root("search-first", |scratch| {
        let harness = Harness::new(scratch);
        let a = harness.open(&committed("repo-a", &scratch.join("a")));

        // No `workspace.index`: the search waits for the pass `open` started.
        let answer = harness.search(a, exact("Widget")).unwrap();
        assert_eq!(paths(&answer.value), widgets_in("a"));
        assert_eq!(answer.revision.workspace_id, a);
        assert_eq!(answer.revision.sequence, harness.latest(a));
        assert!(
            answer
                .value
                .items
                .iter()
                .all(|symbol| symbol.handle.revision == answer.revision)
        );
        assert_eq!(answer.provenance.provider.name, "tree-sitter");
        assert_eq!(
            answer.coverage,
            Coverage::Complete,
            "a plain text file is no gap"
        );
        assert_eq!(answer.value.next, None);

        // A name nothing defines: complete and empty, not an incomplete search.
        let none = harness.search(a, exact("widget")).unwrap();
        assert!(none.value.items.is_empty());
        assert_eq!(none.coverage, Coverage::Complete);

        let status = harness.registry.status(&cx(), a).unwrap();
        for language in &status.languages {
            assert_eq!(
                language.capabilities.get(Operation::SearchSymbols),
                Availability::Available,
                "{}",
                language.id
            );
        }
    });
}

/// A search made while the pass `open` started is still walking waits for that pass rather
/// than queueing another. If the search only reached its wait after the pass ended, it reads
/// that pass's revision and the test still holds, so it can pass for the wrong reason but
/// never fail for one.
#[test]
fn a_search_during_the_first_pass_waits_for_it_and_starts_no_other() {
    for_each_root("search-during", |scratch| {
        let harness = Arc::new(Harness::new(scratch));
        let root = committed("repo-a", &scratch.join("a"));
        harness.walker.set_closed(true);
        let a = harness.open(&root);
        let searching = {
            let harness = harness.clone();
            std::thread::spawn(move || harness.search(a, exact("Widget")))
        };
        std::thread::sleep(Duration::from_millis(300));
        harness.walker.set_closed(false);
        let answer = searching.join().unwrap().unwrap();
        assert_eq!(paths(&answer.value), widgets_in("a"));
        assert_eq!(harness.walker.walks.load(Ordering::SeqCst), 1, "one pass");
    });
}

/// A symbol names the definitions it is inside and the lines of its name and body, as the
/// fixture's files hold them.
#[test]
fn a_symbol_carries_its_qualified_name_and_lines() {
    for_each_root("search-lines", |scratch| {
        let harness = Harness::new(scratch);
        let a = harness.open(&committed("repo-a", &scratch.join("a")));
        let found = harness
            .search(a, query(NameMatch::Prefix(named("members_prefix")), 100))
            .unwrap();
        let mut got: Vec<serde_json::Value> = found
            .value
            .items
            .iter()
            .map(|symbol| {
                let qualified = symbol
                    .containers
                    .iter()
                    .chain([&symbol.name])
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(".");
                serde_json::json!({
                    "path": symbol.handle.path.as_str(),
                    "qualified_name": qualified,
                    "line": symbol.name_line + 1,
                    "body_lines": [symbol.body_lines.first + 1, symbol.body_lines.last + 1],
                })
            })
            .collect();
        got.sort_by_key(|member| member["path"].as_str().unwrap().to_owned());
        assert_eq!(serde_json::Value::Array(got), case("members"));
    });
}

#[test]
fn a_prefix_ignores_case_and_kinds_and_a_directory_narrow_the_search() {
    for_each_root("search-narrow", |scratch| {
        let harness = Harness::new(scratch);
        let a = harness.open(&committed("repo-a", &scratch.join("a")));

        let prefix = harness
            .search(a, query(NameMatch::Prefix("wIDG".into()), 100))
            .unwrap();
        assert_eq!(paths(&prefix.value), widgets_in("a"));
        assert!(prefix.value.items.iter().all(|s| s.name == "Widget"));

        let mut types = exact("Widget");
        types.kinds = vec![SymbolKind::Type];
        assert_eq!(
            paths(&harness.search(a, types).unwrap().value),
            widgets_in("a")
        );
        let mut methods = exact("Widget");
        methods.kinds = vec![SymbolKind::Method];
        assert!(harness.search(a, methods).unwrap().value.items.is_empty());

        // A kind a language declares is searched; one nothing defines is refused rather than
        // answered with a complete empty page.
        let mut declared = exact("Widget");
        declared.kinds = vec![SymbolKind::from_word("type_parameter")];
        assert!(harness.search(a, declared).unwrap().value.items.is_empty());
        let mut unknown = exact("Widget");
        unknown.kinds = vec![SymbolKind::from_word("Type")];
        assert!(matches!(
            harness.search(a, unknown).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));

        let mut under = exact("Widget");
        under.under = Some(path(&named("second_source_dir")));
        assert_eq!(
            paths(&harness.search(a, under).unwrap().value),
            widgets_in("a_under_second_source_dir")
        );
    });
}

#[test]
fn pages_continue_by_cursor_and_another_workspace_cannot_present_one() {
    for_each_root("search-pages", |scratch| {
        let harness = Harness::new(scratch);
        let primary = committed("repo-a", &scratch.join("a"));
        add_worktree(&primary, &scratch.join("feature"), "feature");
        let a = harness.open(&primary);
        let feature = harness.open(&scratch.join("feature"));

        let first = harness
            .search(a, query(NameMatch::Exact("Widget".into()), 1))
            .unwrap();
        assert_eq!(first.value.items.len(), 1);
        let cursor = first.value.next.clone().expect("a second page");
        let mut next = query(NameMatch::Exact("Widget".into()), 1);
        next.page.after = Some(cursor.clone());
        let second = harness.search(a, next.clone()).unwrap();
        assert_eq!(second.revision, first.revision);
        let mut both = paths(&first.value);
        both.extend(paths(&second.value));
        both.sort();
        assert_eq!(both, widgets_in("a"));
        if let Some(rest) = &second.value.next {
            let mut last = next.clone();
            last.page.after = Some(rest.clone());
            assert!(harness.search(a, last).unwrap().value.items.is_empty());
        }

        // A cursor continues only the search that issued it.
        let mut other = next.clone();
        other.name = NameMatch::Prefix("W".into());
        assert!(
            matches!(
                harness.search(a, other).unwrap_err(),
                DomainError::InvalidArgument(_)
            ),
            "a cursor of another search"
        );

        // The sibling worktree shares the base, not the cursor.
        assert_eq!(
            harness.search(feature, next).unwrap_err(),
            DomainError::WrongScope {
                expected: feature,
                actual: a,
            }
        );
    });
}

/// A cursor holds its revision for a grace period, so page two after a pass that published
/// continues page one (ADR 0006 §1, Paging). A workspace holds at most eight cursors: the
/// least recently used one past that loses its revision to the next pass, and its next page
/// is refused as expired rather than answered from nothing.
#[test]
fn a_cursor_survives_a_publishing_pass_and_the_least_recently_used_past_eight_expires() {
    for_each_root("search-expired", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let source = root.join(named("first_source"));
        let original = std::fs::read(&source).unwrap();
        let mut edits = 0;
        let mut edit = |harness: &Harness| {
            edits += 1;
            let mut bytes = original.clone();
            bytes.extend(std::iter::repeat_n(b'\n', edits));
            std::fs::write(&source, bytes).unwrap();
            let report = harness.registry.index(&cx(), a).unwrap();
            assert!(report.published, "{report:?}");
            report.revision.unwrap()
        };

        let first = harness
            .search(a, query(NameMatch::Exact("Widget".into()), 1))
            .unwrap();
        let cursor = first.value.next.clone().expect("a second page");
        edit(&harness);
        let mut next = query(NameMatch::Exact("Widget".into()), 1);
        next.page.after = Some(cursor.clone());
        let second = harness.search(a, next.clone()).unwrap();
        assert_eq!(
            second.revision, first.revision,
            "page two continues page one"
        );
        assert_eq!(second.value.items.len(), 1);
        assert_ne!(second.value.items, first.value.items);

        // Eight more cursors, each on a revision of its own, push the first one out.
        for _ in 0..8 {
            edit(&harness);
            let page = harness
                .search(a, query(NameMatch::Exact("Widget".into()), 1))
                .unwrap();
            assert!(page.value.next.is_some());
        }
        let current = edit(&harness);
        assert_eq!(
            harness.search(a, next).unwrap_err(),
            DomainError::RevisionExpired {
                requested: first.revision,
                current,
            }
        );
        let (held, cursors) = harness.indexer.held(a);
        assert_eq!((held, cursors), (0, 8), "no reader holds a revision now");
    });
}

#[test]
fn a_file_that_does_not_parse_makes_the_answer_partial_and_names_it() {
    for_each_root("search-broken", |scratch| {
        let harness = Harness::new(scratch);
        let root = committed("repo-a", &scratch.join("a"));
        std::fs::write(
            root.join(named("broken_source")),
            bytes_of("broken_source_bytes"),
        )
        .unwrap();
        let a = harness.open(&root);

        let answer = harness.search(a, exact("Widget")).unwrap();
        assert_eq!(paths(&answer.value), widgets_in("a_with_broken"));
        let Coverage::Partial(gaps) = &answer.coverage else {
            panic!("{:?}", answer.coverage);
        };
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].reason, GapReason::ParseError);
        assert_eq!(gaps[0].path, Some(path(&named("broken_source"))));

        // Gaps are those beneath the directory searched.
        let mut under = exact("Widget");
        under.under = Some(path(&named("second_source_dir")));
        assert_eq!(
            harness.search(a, under).unwrap().coverage,
            Coverage::Complete
        );
    });
}

/// Files whose rules cannot be used, or that a language has no rules for, have no facts, so
/// the store cannot list them; the answer names them, in a workspace that has them only.
#[test]
fn files_no_rules_index_make_the_answer_partial_where_they_are() {
    for_each_root("search-unruled", |scratch| {
        let harness = Harness::with(scratch, Arc::new(Unusable::of(ProfileChoice::NoRules)));
        let b = harness.open(&committed("repo-b", &scratch.join("b")));
        let answer = harness.search(b, exact("Widget")).unwrap();
        assert_eq!(paths(&answer.value), widgets_in("b_without_unusable"));
        let Coverage::Partial(gaps) = &answer.coverage else {
            panic!("{:?}", answer.coverage);
        };
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].reason, GapReason::Other);
        let extension = case("unusable_extension").as_str().unwrap().to_owned();
        assert!(gaps[0].detail.starts_with("1 "), "{gaps:?}");
        assert!(
            gaps[0].detail.contains(&format!(".{extension}")),
            "{gaps:?}"
        );

        // A workspace with none of those files is complete.
        let a = harness.open(&committed("repo-a", &scratch.join("a")));
        assert_eq!(
            harness.search(a, exact("Widget")).unwrap().coverage,
            Coverage::Complete
        );
    });
}

/// A file no rules index that is added, renamed or removed after the first pass changes the
/// coverage of the next answer, which a walk of the changed paths alone settles.
#[test]
fn files_no_rules_index_are_counted_by_a_walk_of_changed_paths() {
    for_each_root("search-unruled-paths", |scratch| {
        let harness = Harness::with(scratch, Arc::new(Unusable::of(ProfileChoice::NoRules)));
        let root = committed("repo-a", &scratch.join("a"));
        let a = harness.open(&root);
        let complete = harness.search(a, exact("Widget")).unwrap();
        assert_eq!(complete.coverage, Coverage::Complete);
        let walks = harness.walker.walks.load(Ordering::SeqCst);
        let extension = case("unusable_extension").as_str().unwrap().to_owned();
        let details = |answer: &GraphResult<Page<Symbol>>| match &answer.as_ref().unwrap().coverage
        {
            Coverage::Complete => Vec::new(),
            Coverage::Partial(gaps) => gaps.iter().map(|gap| gap.detail.clone()).collect(),
        };

        for name in ["one", "two"] {
            let file = root.join(format!("extra/{name}.{extension}"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "unindexed\n").unwrap();
        }
        let added = details(&harness.search(a, exact("Widget")));
        assert_eq!(added.len(), 1, "{added:?}");
        assert!(added[0].starts_with("2 "), "{added:?}");
        assert!(added[0].contains(&format!(".{extension}")), "{added:?}");

        std::fs::rename(
            root.join(format!("extra/one.{extension}")),
            root.join(format!("extra/three.{extension}")),
        )
        .unwrap();
        let renamed = details(&harness.search(a, exact("Widget")));
        assert!(
            renamed.len() == 1 && renamed[0].starts_with("2 "),
            "{renamed:?}"
        );

        std::fs::remove_file(root.join(format!("extra/three.{extension}"))).unwrap();
        let one_left = details(&harness.search(a, exact("Widget")));
        assert!(
            one_left.len() == 1 && one_left[0].starts_with("1 "),
            "{one_left:?}"
        );

        std::fs::remove_dir_all(root.join("extra")).unwrap();
        assert_eq!(
            details(&harness.search(a, exact("Widget"))),
            Vec::<String>::new()
        );
        assert_eq!(
            harness.walker.walks.load(Ordering::SeqCst),
            walks,
            "walks of paths settled each answer"
        );
    });
}

/// Until this daemon's first pass of a workspace ends, which files no rules index is not
/// known, so an answer from a revision an earlier daemon published says so.
#[test]
fn an_answer_before_this_daemons_first_pass_ends_says_coverage_is_not_known() {
    for_each_root("search-restart", |scratch| {
        let root = committed("repo-a", &scratch.join("a"));
        {
            let earlier = Harness::new(scratch);
            let a = earlier.open(&root);
            earlier.registry.index(&cx(), a).unwrap();
        }
        let harness = Harness::new(scratch);
        harness.walker.set_closed(true);
        let a = harness.open(&root);
        let answer = harness.search(a, exact("Widget"));
        harness.walker.set_closed(false);
        let answer = answer.unwrap();
        assert_eq!(paths(&answer.value), widgets_in("a"));
        let Coverage::Partial(gaps) = &answer.coverage else {
            panic!("{:?}", answer.coverage);
        };
        // The walk is held, so this daemon's first pass cannot catch up within the bound:
        // the answer may also be older than a change made while no daemon watched.
        let reasons: Vec<GapReason> = gaps.iter().map(|gap| gap.reason).collect();
        assert_eq!(
            reasons,
            [GapReason::BackendLoading, GapReason::CheckoutChanged],
            "{gaps:?}"
        );
        // Once a pass ends, the answer is complete.
        harness.registry.index(&cx(), a).unwrap();
        assert_eq!(
            harness.search(a, exact("Widget")).unwrap().coverage,
            Coverage::Complete
        );
    });
}

#[test]
fn rules_that_cannot_be_used_are_unavailable_in_status_and_a_gap_where_their_files_are() {
    for_each_root("search-unusable", |scratch| {
        let extension = case("unusable_extension").as_str().unwrap().to_owned();
        let harness = Harness::with(
            scratch,
            Arc::new(Unusable::of(ProfileChoice::Unavailable(
                "the query does not compile".into(),
            ))),
        );
        let b = harness.open(&committed("repo-b", &scratch.join("b")));

        let answer = harness.search(b, exact("Widget")).unwrap();
        assert_eq!(paths(&answer.value), widgets_in("b_without_unusable"));
        let Coverage::Partial(gaps) = &answer.coverage else {
            panic!("{:?}", answer.coverage);
        };
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].reason, GapReason::Other);
        assert_eq!(gaps[0].path, None);
        assert!(
            gaps[0].detail.contains(&format!(".{extension}")),
            "{gaps:?}"
        );

        let status = harness.registry.status(&cx(), b).unwrap();
        let unavailable: Vec<_> = status
            .languages
            .iter()
            .filter(|language| {
                language.capabilities.get(Operation::SearchSymbols) != Availability::Available
            })
            .collect();
        assert_eq!(unavailable.len(), 1, "{:?}", status.languages);
    });
}
