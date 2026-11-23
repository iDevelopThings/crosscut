//! Neighbors and traces over the daemon's real parts, composed as [`search_tests`] composes
//! them: Git checkouts, the walk, the Tree-sitter extractor with the shipped plugins and the
//! SQLite store. The sources are the structural fixtures' clean files, one per shipped
//! language, committed per test; `tests/fixtures/edges/cases.json` names them, the
//! calls each test looks for and the files and edits the tests write.
//!
//! [`search_tests`]: crate::search_tests

use std::path::{Path, PathBuf};

use crosscut_contracts::capability::{Availability, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Confidence, Coverage, Cursor, GapReason, Page, PageRequest,
};
use crosscut_contracts::graph::{
    Direction, Edge, EdgeKind, EdgeTarget, GraphResult, NeighborQuery, Neighbors,
    StructuralQueries, Symbol, SymbolHandle, SymbolQuery, SymbolRef, TraceQuery, Traces,
};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::store::NameMatch;
use crosscut_contracts::workspace::WorkspaceLifecycle;

use crate::indexing_tests::cx;
use crate::indexing_tests::git_scratch::{git, on_one_root};
use crate::search_tests::Harness;

fn structural() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/structural")
}

/// The string at `path` in the cases.
fn case(path: &[&str]) -> String {
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edges/cases.json"),
    )
    .unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    for key in path {
        value = value[key].take();
    }
    value
        .as_str()
        .unwrap_or_else(|| panic!("the cases have no string at {path:?}"))
        .to_owned()
}

/// The entries of the array at `key` in the cases.
fn cases(key: &str) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/edges/cases.json"),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value[key].as_array().unwrap().clone()
}

/// A Git checkout holding the fixture's sources, committed.
fn checkout(to: &Path) -> PathBuf {
    for source in cases("sources") {
        let source = source.as_str().unwrap();
        let target = to.join(source);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(structural().join(source), target).unwrap();
    }
    git(to, &["init", "-q"]);
    git(to, &["config", "core.autocrlf", "false"]);
    git(to, &["add", "-A"]);
    git(to, &["commit", "-q", "-m", "fixture"]);
    to.to_path_buf()
}

/// Writes the file a case names, unstaged.
fn write(root: &Path, key: &str) {
    std::fs::write(root.join(case(&[key, "path"])), case(&[key, "text"])).unwrap();
}

fn qualified(symbol: &Symbol) -> &str {
    &symbol.handle.qualified_name
}

/// The one definition with this qualified name in `path`, by search.
fn find(harness: &Harness, workspace: WorkspaceId, path: &str, qualified_name: &str) -> Symbol {
    let name = qualified_name.rsplit('.').next().unwrap();
    let found = harness
        .search(
            workspace,
            SymbolQuery {
                name: NameMatch::Exact(name.into()),
                kinds: Vec::new(),
                under: None,
                page: PageRequest {
                    limit: 100,
                    after: None,
                },
            },
        )
        .unwrap();
    let mut matching: Vec<Symbol> = found
        .value
        .items
        .into_iter()
        .filter(|symbol| symbol.handle.path.as_str() == path && qualified(symbol) == qualified_name)
        .collect();
    assert_eq!(matching.len(), 1, "{qualified_name} in {path}");
    matching.remove(0)
}

/// The page of the one definition a handle names.
pub(crate) fn only_edges(answer: Answer<Neighbors>) -> Answer<Page<Edge>> {
    let Answer {
        revision,
        provenance,
        coverage,
        mut value,
    } = answer;
    assert_eq!(value.answers.len(), 1, "a handle names one definition");
    Answer {
        revision,
        provenance,
        coverage,
        value: value.answers.remove(0).edges,
    }
}

/// The paths of the one pair two handles name.
pub(crate) fn only_paths(answer: Answer<Traces>) -> Answer<Vec<Vec<Edge>>> {
    let Answer {
        revision,
        provenance,
        coverage,
        mut value,
    } = answer;
    assert_eq!(value.answers.len(), 1, "two handles name one pair");
    Answer {
        revision,
        provenance,
        coverage,
        value: value.answers.remove(0).paths,
    }
}

fn neighbors(
    harness: &Harness,
    workspace: WorkspaceId,
    symbol: &SymbolHandle,
    direction: Direction,
) -> GraphResult<Page<Edge>> {
    harness
        .registry
        .neighbors(
            &cx(),
            workspace,
            NeighborQuery {
                symbol: SymbolRef::Handle(symbol.clone()),
                direction,
                kinds: Vec::new(),
                page: PageRequest {
                    limit: 100,
                    after: None,
                },
            },
        )
        .map(only_edges)
}

fn trace(
    harness: &Harness,
    workspace: WorkspaceId,
    from: &Symbol,
    to: &Symbol,
    max_depth: u32,
    max_paths: u32,
) -> GraphResult<Vec<Vec<Edge>>> {
    harness
        .registry
        .trace_paths(
            &cx(),
            workspace,
            TraceQuery {
                from: SymbolRef::Handle(from.handle.clone()),
                to: SymbolRef::Handle(to.handle.clone()),
                max_depth,
                max_paths,
            },
        )
        .map(only_paths)
}

fn target(edge: &Edge) -> Option<&Symbol> {
    match &edge.to {
        EdgeTarget::Symbol(symbol) => Some(symbol),
        EdgeTarget::Unresolved(_) => None,
    }
}

/// An edge as `from -kind-> to@path (candidates)`, by qualified names.
fn spelled(from: &str, kind: EdgeKind, to: &str, path: &str, candidates: u32) -> String {
    format!("{from} -{kind:?}-> {to}@{path} ({candidates})")
}

/// Each edge as [`spelled`] gives it, `, resolved` added to the candidates of a resolved one.
fn spell(edges: &[Edge]) -> Vec<String> {
    edges
        .iter()
        .map(|edge| {
            let (to, path) = match &edge.to {
                EdgeTarget::Symbol(symbol) => (qualified(symbol), symbol.handle.path.as_str()),
                EdgeTarget::Unresolved(name) => (name.as_str(), "?"),
            };
            let line = spelled(
                edge.from.as_ref().map_or("-", qualified),
                edge.kind,
                to,
                path,
                edge.candidates,
            );
            match edge.confidence {
                Confidence::Inferred => line,
                Confidence::Resolved => line.replace(')', ", resolved)"),
            }
        })
        .collect()
}

/// The text of the checkout at an edge's site.
fn site_text(root: &Path, edge: &Edge) -> String {
    let bytes = std::fs::read(root.join(edge.site.path.as_str())).unwrap();
    String::from_utf8(bytes[edge.site.range.start as usize..edge.site.range.end as usize].to_vec())
        .unwrap()
}

/// In each language, a caller's outgoing edges hold the call it makes and the callee's
/// incoming edges hold the caller, both candidates with the site of the call, at the latest
/// revision; containment is resolved. A page of one continues by cursor. Status reports both
/// operations available for each language with rules.
#[test]
fn neighbors_give_callers_and_callees_with_their_sites_in_each_language() {
    on_one_root("edges-languages", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        let a = harness.open(&root);
        for language in harness.registry.status(&cx(), a).unwrap().languages {
            for operation in [Operation::GraphNeighbors, Operation::TracePaths] {
                assert_eq!(
                    language.capabilities.get(operation),
                    Availability::Available,
                    "{} {operation:?}",
                    language.id
                );
            }
        }
        let calls = cases("calls");
        assert_eq!(calls.len(), 3, "one call per language");
        for call in calls {
            let field = |key: &str| call[key].as_str().unwrap().to_owned();
            let path = field("path");
            let caller = find(&harness, a, &path, &field("caller"));
            let callee = find(&harness, a, &path, &field("callee"));
            let out = neighbors(&harness, a, &caller.handle, Direction::Outgoing).unwrap();
            assert_eq!(out.coverage, Coverage::Complete, "{path}");
            assert_eq!(out.revision, caller.handle.revision);
            let found: Vec<&Edge> = out
                .value
                .items
                .iter()
                .filter(|edge| target(edge) == Some(&callee))
                .collect();
            assert_eq!(found.len(), 1, "{path}: {:?}", spell(&out.value.items));
            let edge = found[0];
            assert_eq!(
                (edge.kind, edge.confidence, edge.candidates),
                (EdgeKind::Calls, Confidence::Inferred, 1),
                "{path}"
            );
            assert_eq!(edge.from.as_ref(), Some(&caller));
            assert_eq!(edge.site.path, caller.handle.path);
            assert_eq!(site_text(&root, edge), callee.name, "{path}");
            let into = neighbors(&harness, a, &callee.handle, Direction::Incoming).unwrap();
            let from: Vec<&Edge> = into
                .value
                .items
                .iter()
                .filter(|edge| edge.from.as_ref() == Some(&caller))
                .collect();
            assert_eq!(from.len(), 1, "{path}: {:?}", spell(&into.value.items));
            assert_eq!(
                (from[0].kind, from[0].confidence, &from[0].site),
                (EdgeKind::Calls, Confidence::Inferred, &edge.site)
            );
        }

        // Containment is the parse's own: resolved, both ways.
        let path = case(&["container", "path"]);
        let outer = find(&harness, a, &path, &case(&["container", "outer"]));
        let inner = find(&harness, a, &path, &case(&["container", "inner"]));
        let contains = spelled(
            qualified(&outer),
            EdgeKind::Contains,
            qualified(&inner),
            &path,
            1,
        )
        .replace(')', ", resolved)");
        let contained = neighbors(&harness, a, &outer.handle, Direction::Outgoing).unwrap();
        assert!(
            spell(&contained.value.items).contains(&contains),
            "{:?}",
            spell(&contained.value.items)
        );
        let container = neighbors(&harness, a, &inner.handle, Direction::Incoming).unwrap();
        assert_eq!(spell(&container.value.items)[0], contains);

        // A page of one site at a time gives the same edges.
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let page = harness
                .registry
                .neighbors(
                    &cx(),
                    a,
                    NeighborQuery {
                        symbol: SymbolRef::Handle(outer.handle.clone()),
                        direction: Direction::Outgoing,
                        kinds: Vec::new(),
                        page: PageRequest { limit: 1, after },
                    },
                )
                .map(only_edges)
                .unwrap();
            paged.extend(page.value.items);
            match page.value.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(spell(&paged), spell(&contained.value.items));
    });
}

/// A file edited just before the call, unstaged and unindexed, gives its new call as an
/// edge, and a handle the search gave before the edit still names its symbol.
#[test]
fn an_edit_made_just_before_the_call_is_in_the_edges() {
    on_one_root("edges-fresh", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        let a = harness.open(&root);
        let path = case(&["edit", "path"]);
        let callee = find(&harness, a, &path, &case(&["edit", "callee"]));
        let file = root.join(&path);
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(case(&["edit", "appended"]).as_bytes());
        std::fs::write(&file, bytes).unwrap();

        let into = neighbors(&harness, a, &callee.handle, Direction::Incoming).unwrap();
        assert!(into.revision.sequence > callee.handle.revision.sequence);
        let call = |caller: &str| spelled(caller, EdgeKind::Calls, qualified(&callee), &path, 1);
        assert_eq!(
            spell(&into.value.items),
            [
                call(&case(&["edit", "caller"])),
                call(&case(&["edit", "appended_caller"]))
            ]
        );
        let edge = &into.value.items[1];
        assert_eq!(site_text(&root, edge), callee.name);
        assert_eq!(target(edge).unwrap().handle.revision, into.revision);
    });
}

/// Two definitions of one name in different files make each call of it two candidate edges,
/// each saying there are two, never one confident edge; and the definitions' callers say the
/// same.
#[test]
fn two_same_named_definitions_in_different_files_give_ambiguous_candidates() {
    on_one_root("edges-ambiguous", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        write(&root, "duplicate");
        let a = harness.open(&root);
        let path = case(&["edit", "path"]);
        let other = case(&["duplicate", "path"]);
        let caller = find(&harness, a, &path, &case(&["edit", "caller"]));
        let callee = case(&["edit", "callee"]);
        let out = neighbors(&harness, a, &caller.handle, Direction::Outgoing).unwrap();
        let mut calls: Vec<String> = spell(&out.value.items)
            .into_iter()
            .filter(|edge| edge.contains(&format!("> {callee}@")))
            .collect();
        calls.sort();
        let call = |at: &str| spelled(qualified(&caller), EdgeKind::Calls, &callee, at, 2);
        let mut expected = vec![call(&path), call(&other)];
        expected.sort();
        assert_eq!(calls, expected);
        let duplicate = find(&harness, a, &other, &callee);
        let into = neighbors(&harness, a, &duplicate.handle, Direction::Incoming).unwrap();
        assert_eq!(spell(&into.value.items), [call(&other)]);
        assert!(
            into.value
                .items
                .iter()
                .all(|edge| edge.confidence == Confidence::Inferred)
        );
    });
}

/// A trace gives every path within its depth, shortest first; one a depth or a path limit cut
/// short says it is incomplete, and one that explored everything says it is complete, even
/// with no path. The chain is `a` calling `b` and `c`, `b` calling `c`, `c` calling `d`.
#[test]
fn a_trace_gives_the_paths_within_its_depth_and_says_when_a_bound_cut_it() {
    on_one_root("edges-trace", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        write(&root, "chain");
        let ws = harness.open(&root);
        let path = case(&["chain", "path"]);
        let [a, d] = ["a", "d"].map(|name| find(&harness, ws, &path, name));
        let names = |paths: &[Vec<Edge>]| -> Vec<Vec<String>> {
            paths
                .iter()
                .map(|path| {
                    let mut names = vec![qualified(path[0].from.as_ref().unwrap()).to_owned()];
                    names.extend(
                        path.iter()
                            .map(|edge| qualified(target(edge).unwrap()).to_owned()),
                    );
                    names
                })
                .collect()
        };
        let cut = |coverage: &Coverage| match coverage {
            Coverage::Complete => false,
            Coverage::Partial(gaps) => gaps.iter().any(|gap| gap.reason == GapReason::LimitReached),
        };

        let all = trace(&harness, ws, &a, &d, 3, 8).unwrap();
        assert_eq!(
            names(&all.value),
            [vec!["a", "c", "d"], vec!["a", "b", "c", "d"]]
        );
        assert_eq!(all.coverage, Coverage::Complete);
        for path in &all.value {
            for step in path.windows(2) {
                assert_eq!(
                    step[0].to,
                    EdgeTarget::Symbol(step[1].from.clone().unwrap())
                );
            }
        }

        let shallow = trace(&harness, ws, &a, &d, 2, 8).unwrap();
        assert_eq!(names(&shallow.value), [vec!["a", "c", "d"]]);
        assert!(cut(&shallow.coverage), "{:?}", shallow.coverage);

        let one = trace(&harness, ws, &a, &d, 3, 1).unwrap();
        assert_eq!(names(&one.value), [vec!["a", "c", "d"]]);
        assert!(cut(&one.coverage), "{:?}", one.coverage);

        // Within one edge d is not reached, and the paths through b and c go on.
        let none = trace(&harness, ws, &a, &d, 1, 8).unwrap();
        assert!(none.value.is_empty());
        assert!(cut(&none.coverage), "{:?}", none.coverage);

        // d calls nothing: no path, and nothing left unexplored.
        let back = trace(&harness, ws, &d, &a, 4, 8).unwrap();
        assert!(back.value.is_empty());
        assert_eq!(back.coverage, Coverage::Complete);
    });
}

/// A trace a bound cuts many times says so once per bound, with how much it cut: `start`
/// calls three names that each have more definitions than an edge lists, each of which calls
/// on, and `goal`. At depth 1 the path to `goal` is found, the names give one gap between
/// them and every path that could have gone on gives one gap between them.
#[test]
fn a_trace_lists_one_gap_per_bound_with_how_much_it_cut() {
    on_one_root("edges-trace-gaps", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        write(&root, "crowded");
        let ws = harness.open(&root);
        let path = case(&["crowded", "path"]);
        let [start, goal] = ["start", "goal"].map(|name| find(&harness, ws, &path, name));
        let found = trace(&harness, ws, &start, &goal, 1, 8).unwrap();
        assert_eq!(found.value.len(), 1);
        let Coverage::Partial(gaps) = &found.coverage else {
            panic!("a cut trace is partial");
        };
        let cuts: Vec<&str> = gaps
            .iter()
            .filter(|gap| gap.reason == GapReason::LimitReached)
            .map(|gap| gap.detail.as_str())
            .collect();
        assert_eq!(cuts.len(), 2, "{cuts:#?}");
        assert!(
            cuts.iter()
                .any(|detail| detail.starts_with("3 names have more than 8 definitions")),
            "{cuts:#?}"
        );
        // Eight candidates of each of three names went on.
        assert!(
            cuts.iter()
                .any(|detail| detail.contains("max_depth, 1 edges, where 24 paths went on")),
            "{cuts:#?}"
        );
    });
}

/// Once a declaration is deleted, the next revision has none of its edges, and its handle
/// names nothing.
#[test]
fn a_deleted_declarations_edges_are_gone_at_the_next_revision() {
    on_one_root("edges-deleted", |scratch| {
        let harness = Harness::new(scratch);
        let root = checkout(&scratch.join("a"));
        let a = harness.open(&root);
        let path = case(&["edit", "path"]);
        let caller = find(&harness, a, &path, &case(&["edit", "caller"]));
        let callee = find(&harness, a, &path, &case(&["edit", "callee"]));
        let before = neighbors(&harness, a, &callee.handle, Direction::Incoming).unwrap();
        assert_eq!(
            spell(&before.value.items),
            [spelled(
                qualified(&caller),
                EdgeKind::Calls,
                qualified(&callee),
                &path,
                1
            )]
        );

        let file = root.join(&path);
        let text = std::fs::read_to_string(&file).unwrap();
        let start = text.find(&case(&["edit", "deleted_from"])).unwrap();
        let to = case(&["edit", "deleted_to"]);
        let end = start + text[start..].find(&to).unwrap() + to.len();
        std::fs::write(&file, format!("{}{}", &text[..start], &text[end..])).unwrap();

        let after = neighbors(&harness, a, &callee.handle, Direction::Incoming).unwrap();
        assert!(after.revision.sequence > before.revision.sequence);
        assert_eq!(spell(&after.value.items), Vec::<String>::new());
        assert_eq!(
            after.coverage,
            Coverage::Complete,
            "an empty answer that is complete"
        );
        for direction in [Direction::Incoming, Direction::Outgoing] {
            let gone = neighbors(&harness, a, &caller.handle, direction).unwrap_err();
            assert!(
                matches!(&gone, DomainError::InvalidArgument(why) if why.contains(&caller.name)),
                "{gone:?}"
            );
        }
        assert!(matches!(
            trace(&harness, a, &caller, &callee, 2, 2),
            Err(DomainError::InvalidArgument(_))
        ));
    });
}

/// A handle or cursor of another workspace, even one of a checkout with the same files, is
/// refused as the wrong scope; a cursor of another call is refused as foreign.
#[test]
fn another_workspaces_handle_or_cursor_is_refused() {
    on_one_root("edges-scope", |scratch| {
        let harness = Harness::new(scratch);
        let a = harness.open(&checkout(&scratch.join("a")));
        let b = harness.open(&checkout(&scratch.join("b")));
        let path = case(&["container", "path"]);
        let outer = case(&["container", "outer"]);
        let mine = find(&harness, a, &path, &outer);
        let theirs = find(&harness, b, &path, &outer);
        let wrong = DomainError::WrongScope {
            expected: a,
            actual: b,
        };
        assert_eq!(
            neighbors(&harness, a, &theirs.handle, Direction::Outgoing).unwrap_err(),
            wrong
        );
        assert_eq!(trace(&harness, a, &mine, &theirs, 2, 2).unwrap_err(), wrong);
        assert_eq!(trace(&harness, a, &theirs, &mine, 2, 2).unwrap_err(), wrong);

        let page = |workspace, symbol: &Symbol, direction, after: Option<Cursor>| {
            harness
                .registry
                .neighbors(
                    &cx(),
                    workspace,
                    NeighborQuery {
                        symbol: SymbolRef::Handle(symbol.handle.clone()),
                        direction,
                        kinds: Vec::new(),
                        page: PageRequest { limit: 1, after },
                    },
                )
                .map(only_edges)
        };
        let out = Direction::Outgoing;
        let their_cursor = page(b, &theirs, out, None).unwrap().value.next.unwrap();
        assert_eq!(page(a, &mine, out, Some(their_cursor)).unwrap_err(), wrong);

        // My own cursor, but of the other direction, is not this call's.
        let my_cursor = page(a, &mine, out, None).unwrap().value.next.unwrap();
        let incoming = page(a, &mine, Direction::Incoming, Some(my_cursor));
        assert!(
            matches!(incoming, Err(DomainError::InvalidArgument(_))),
            "{incoming:?}"
        );
    });
}
