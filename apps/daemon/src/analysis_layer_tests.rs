//! The analyses' layered model against a model built from every fact: after each edit, fan,
//! unreferenced and architecture from a graph that kept its anchor and layers it equal those
//! from a fresh graph, which builds its anchor from that same snapshot. The edits are the
//! cases a layer has to correct anchor files for, and one that falls back to an anchor.
//!
//! The store is the daemon's real one; the files are Go by profile, so the Go plugin's rules
//! make each directory a package and `go.mod` a manifest.

use std::path::PathBuf;
use std::sync::Arc;

use crosscut_contracts::analysis::{
    ArchitectureQuery, FanOrder, FanQuery, GraphAnalysis, UnreferencedQuery,
};
use crosscut_contracts::evidence::{PageRequest, ProviderInfo};
use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, FactKey, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot, SnapshotBase};
use crosscut_contracts::scope::{WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::{ByteRange, LineSpan, WorkspacePath};
use crosscut_contracts::store::{
    BaseMapKey, BaseOrigin, FactStore, IndexTarget, Overlay, ViewStore,
};
use crosscut_host::GitSourceReader;
use crosscut_service::graph::StoredGraph;
use crosscut_service::snapshot::{Revisions, StoreSnapshot};
use crosscut_sqlite::SqliteStore;

use crate::analysis_scale_tests::{block_on, content, cx, index, profile, publish, register};

const KEY: BaseMapKey = BaseMapKey([9; 32]);

/// A file's facts: its definitions, each on its own line, and its references, all inside
/// the first definition.
fn facts(defs: &[&str], refs: &[&str]) -> FileFacts {
    let r = |start: u32| ByteRange::new(start, start + 4).unwrap();
    FileFacts {
        definitions: defs
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let i = i as u32;
                DefinitionFact {
                    name: (*name).into(),
                    kind: SymbolKind::Function,
                    name_range: r(i * 1000),
                    body_range: ByteRange::new(i * 1000, i * 1000 + 900).unwrap(),
                    name_line: i * 10,
                    body_lines: LineSpan {
                        first: i * 10,
                        last: i * 10 + 9,
                    },
                    container: None,
                    signature: Default::default(),
                }
            })
            .collect(),
        references: refs
            .iter()
            .enumerate()
            .map(|(i, name)| ReferenceFact {
                name: (*name).into(),
                kind: EdgeKind::Calls,
                range: r(i as u32 * 10 + 5),
                line: i as u32,
                enclosing: (!defs.is_empty()).then_some(0),
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}

/// A Go file at `path` with content `n` and these facts, stored.
fn file(store: &SqliteStore, path: &str, n: u32, defs: &[&str], refs: &[&str]) -> FileEntry {
    let entry = FileEntry {
        path: WorkspacePath::new(path).unwrap(),
        content: content(n),
        size: 1,
        extraction: Some(profile()),
    };
    let key: FactKey = entry.fact_key().unwrap();
    store
        .put_many(&cx(), vec![(key, facts(defs, refs))])
        .unwrap();
    entry
}

fn remove(path: &str) -> FileChange {
    FileChange::Remove(WorkspacePath::new(path).unwrap())
}

#[test]
fn a_layer_answers_as_a_model_built_from_every_fact() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/analysis-layer")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(SqliteStore::open(&dir.join("crosscut.db")).unwrap());

    // The base: packages a, b, c and d. B and Moving are b's alone; Ghost is named in c but
    // defined nowhere; Shared is named once, in a2.
    let base = vec![
        file(&store, "a/a1.go", 1, &["A", "Shared"], &["B"]),
        file(&store, "a/a2.go", 2, &["Lonely"], &["Shared"]),
        file(&store, "b/b1.go", 3, &["B", "Moving"], &[]),
        file(&store, "c/c1.go", 4, &["C"], &["Moving", "Lonely"]),
        file(&store, "c/c2.go", 5, &["Spare"], &["A", "Ghost"]),
        file(&store, "d/main.go", 6, &["main"], &["C", "Spare"]),
    ];
    let origin = BaseOrigin {
        tree: None,
        conversion: [0; 32],
    };
    store.extend_base(&cx(), KEY, &origin, base).unwrap();
    store.seal_base(&cx(), KEY).unwrap();
    index(&store, IndexTarget::Base(KEY));
    register(&store, 1);
    // The anchor's own revision differs from the base in c1.
    publish(
        &store,
        1,
        1,
        Overlay::Replace {
            base: Some(KEY),
            changes: vec![FileChange::Upsert(file(
                &store,
                "c/c1.go",
                11,
                &["C", "Extra"],
                &["Moving", "Lonely"],
            ))],
        },
    );

    let plugins = crate::plugins::all();
    let graph = || {
        StoredGraph::new(
            store.clone(),
            store.clone(),
            ProviderInfo {
                name: "tree-sitter".into(),
                version: "layer".into(),
            },
            &plugins,
        )
    };
    let kept = graph();
    let revisions = Arc::new(Revisions::default());
    let reader = Arc::new(GitSourceReader::new());
    let snapshot = |sequence: u64| -> Arc<dyn Snapshot> {
        let revision = WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence,
        };
        Arc::new(StoreSnapshot::new(
            revisions.hold(revision, sequence).unwrap(),
            Some(SnapshotBase {
                map: KEY,
                tree: None,
                conversion: [0; 32],
            }),
            dir.clone(),
            store.clone(),
            reader.clone(),
        ))
    };
    let answers = |graph: &StoredGraph, snap: &Arc<dyn Snapshot>| {
        let fan = block_on(graph.fan(
            &cx(),
            snap.clone(),
            FanQuery {
                order: FanOrder::Total,
                kinds: Vec::new(),
                limit: 1000,
            },
        ))
        .unwrap();
        let unreferenced = block_on(graph.unreferenced(
            &cx(),
            snap.clone(),
            UnreferencedQuery {
                kinds: Vec::new(),
                under: None,
                page: PageRequest {
                    limit: 1000,
                    after: None,
                },
            },
        ))
        .unwrap();
        let architecture = block_on(graph.architecture(
            &cx(),
            snap.clone(),
            ArchitectureQuery {
                max_packages: 50,
                max_dependencies: 1024,
                max_entry_points: 50,
                max_symbols: 50,
            },
        ))
        .unwrap();
        format!("{fan:#?}\n{unreferenced:#?}\n{architecture:#?}")
    };

    // The kept graph builds its anchor at revision 1.
    let mut last = answers(&kept, &snapshot(1));
    assert_eq!(last, answers(&graph(), &snapshot(1)));
    let edits: Vec<(&str, Vec<FileChange>)> = vec![
        (
            "Ghost gains its first definition, in b",
            vec![FileChange::Upsert(file(
                &store,
                "b/b2.go",
                21,
                &["Ghost"],
                &[],
            ))],
        ),
        (
            "Moving's sole defining package changes from b to a",
            vec![
                FileChange::Upsert(file(&store, "b/b1.go", 31, &["B"], &[])),
                FileChange::Upsert(file(&store, "a/a3.go", 32, &["Moving"], &[])),
            ],
        ),
        (
            "Shared loses its last reference",
            vec![FileChange::Upsert(file(
                &store,
                "a/a2.go",
                41,
                &["Lonely"],
                &[],
            ))],
        ),
        (
            "c2 is renamed into package a, and a2 is deleted",
            vec![
                remove("c/c2.go"),
                FileChange::Upsert(file(&store, "a/c2.go", 5, &["Spare"], &["A", "Ghost"])),
                remove("a/a2.go"),
            ],
        ),
        (
            "a manifest is added: the revision is built as an anchor of its own",
            vec![FileChange::Upsert(FileEntry {
                path: WorkspacePath::new("go.mod").unwrap(),
                content: content(61),
                size: 1,
                extraction: None,
            })],
        ),
    ];
    for (at, (about, changes)) in edits.into_iter().enumerate() {
        let sequence = at as u64 + 2;
        publish(
            &store,
            1,
            sequence,
            Overlay::Amend {
                from: sequence - 1,
                changes,
            },
        );
        let layered = answers(&kept, &snapshot(sequence));
        let built = answers(&graph(), &snapshot(sequence));
        assert_eq!(layered, built, "{about}");
        assert_ne!(layered, last, "{about}: the edit changes no answer");
        last = layered;
    }
    drop(kept);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
