//! The graph analyses at the plan's workload, as an ignored run that prints what it measured,
//! as evidence rather than an assertion. Run alone, in release:
//! `cargo test -p crosscutd --release --bin crosscutd -- --ignored --exact analysis_scale_tests::analyses_at_the_plans_scale --nocapture`
//!
//! The shape of `crates/sqlite/tests/stores/scale.rs`: a base of 50,000 files, each with 40
//! definitions and 150 references of names drawn from a skewed distribution, in 64
//! directories, which the Go plugin's rules make 64 packages; and 8 workspaces on it, each
//! with a 300-file overlay. The store and the analyses are the daemon's real parts, through
//! [`GraphAnalysis`]; the snapshot is the indexer's [`StoreSnapshot`] over the store.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crosscut_contracts::analysis::{
    ArchitectureQuery, FanOrder, FanQuery, GraphAnalysis, UnreferencedQuery,
};
use crosscut_contracts::evidence::{PageRequest, ProviderInfo};
use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, ExtractionProfile, FactKey, FileFacts, Reach, ReferenceFact,
    SymbolKind,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::{RequestContext, UsageMeter};
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot, SnapshotBase};
use crosscut_contracts::scope::{
    CheckoutKind, RepositoryId, RepositoryKind, RootIdentity, Timestamp, WorkspaceId,
    WorkspaceRevision,
};
use crosscut_contracts::source::{ByteRange, ContentId, LineSpan, WorkspacePath};
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapKey, BaseOrigin, FactStore, IndexTarget, Overlay, Publication,
    RegistryStore, RepositoryRecord, ViewStore, WorkspaceRecord,
};
use crosscut_host::{GitSourceReader, ProcessTreeMeter};
use crosscut_service::graph::StoredGraph;
use crosscut_service::snapshot::{Revisions, StoreSnapshot};
use crosscut_sqlite::SqliteStore;

const FILES: u32 = 50_000;
const DEFS: u32 = 40;
const REFS: u32 = 150;
const WORKSPACES: u128 = 8;
const OVERLAY: u32 = 300;
const VOCABULARY: f64 = 50_000.0;
const FACTS_BATCH: usize = 300;
const KEY: BaseMapKey = BaseMapKey([7; 32]);

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A rank in `0..VOCABULARY`, log-uniform.
    fn rank(&mut self) -> u64 {
        let u = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        (VOCABULARY.powf(u) - 1.0) as u64
    }
}

fn name(rank: u64) -> String {
    format!("n{rank}")
}

fn facts(rng: &mut Rng) -> FileFacts {
    let r = |start: u32| ByteRange::new(start, start + 4).unwrap();
    FileFacts {
        definitions: (0..DEFS)
            .map(|i| DefinitionFact {
                name: name(rng.rank()),
                kind: if i % 4 == 0 {
                    SymbolKind::Type
                } else {
                    SymbolKind::Function
                },
                name_range: r(i * 100),
                body_range: ByteRange::new(i * 100, i * 100 + 90).unwrap(),
                name_line: i * 5,
                body_lines: LineSpan {
                    first: i * 5,
                    last: i * 5 + 4,
                },
                container: None,
                signature: Default::default(),
            })
            .collect(),
        references: (0..REFS)
            .map(|i| ReferenceFact {
                name: name(rng.rank()),
                kind: EdgeKind::Calls,
                range: r(i * 20 + 5),
                line: i,
                enclosing: Some(i % DEFS),
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}

pub(crate) fn profile() -> ExtractionProfile {
    ExtractionProfile {
        language: LanguageId("go".into()),
        dialect: "go".into(),
        grammar_version: "scale".into(),
        rules_version: 1,
        extractor_version: 1,
    }
}

pub(crate) fn content(n: u32) -> ContentId {
    let mut bytes = [0xa5; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    ContentId(bytes)
}

fn entry(file: u32, content_of: u32) -> FileEntry {
    FileEntry {
        path: WorkspacePath::new(&format!("x/m{:02}/f{file}.go", file % 64)).unwrap(),
        content: content(content_of),
        size: 1,
        extraction: Some(profile()),
    }
}

pub(crate) fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn store_facts(store: &SqliteStore, rng: &mut Rng, entries: &[FileEntry]) {
    let records: Vec<(FactKey, FileFacts)> = entries
        .iter()
        .map(|e| (e.fact_key().unwrap(), facts(rng)))
        .collect();
    for batch in records.chunks(FACTS_BATCH) {
        store.put_many(&cx(), batch.to_vec()).unwrap();
    }
}

pub(crate) fn index(store: &SqliteStore, target: IndexTarget) {
    let mut after = None;
    loop {
        after = store.index_names(&cx(), target, after).unwrap().next;
        if after.is_none() {
            return;
        }
    }
}

pub(crate) fn register(store: &SqliteStore, id: u128) {
    let identity = RootIdentity {
        volume_serial: 1,
        file_id: id,
        created_ticks: 1,
    };
    let repository = RepositoryRecord {
        id: RepositoryId(id),
        kind: RepositoryKind::Git,
        anchor: PathBuf::from(format!(r"C:\src\r{id}\.git")),
        anchor_identity: identity,
        parent: None,
        created_at: Timestamp(1),
    };
    let workspace = WorkspaceRecord {
        id: WorkspaceId(id),
        repository: RepositoryId(id),
        kind: CheckoutKind::Primary,
        root: PathBuf::from(format!(r"C:\src\r{id}")),
        identity,
        nested: Vec::new(),
        created_at: Timestamp(1),
        last_opened_at: Timestamp(1),
        retired_at: None,
    };
    (store as &dyn RegistryStore)
        .update(&cx(), move |tx| {
            tx.put_repository(&repository)?;
            tx.put_workspace(&workspace)
        })
        .unwrap();
}

pub(crate) fn publish(store: &SqliteStore, workspace: u128, sequence: u64, overlay: Overlay) {
    store
        .publish(
            &cx(),
            Publication {
                revision: WorkspaceRevision {
                    workspace_id: WorkspaceId(workspace),
                    sequence,
                },
                overlay,
            },
        )
        .unwrap();
    index(store, IndexTarget::Overlay(WorkspaceId(workspace)));
}

fn committed() -> u64 {
    // The test runs alone, so joining a job of its own measures this process only.
    static METER: std::sync::OnceLock<ProcessTreeMeter> = std::sync::OnceLock::new();
    let meter = METER.get_or_init(|| ProcessTreeMeter::join().unwrap());
    meter.sample().processes[0].committed_bytes
}

pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1 << 20) as f64
}

#[test]
#[ignore = "minutes of work at the plan's scale; run alone with --release"]
fn analyses_at_the_plans_scale() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/analysis-scale")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(SqliteStore::open(&dir.join("crosscut.db")).unwrap());
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let began = Instant::now();

    let base: Vec<FileEntry> = (0..FILES).map(|i| entry(i, i)).collect();
    store_facts(&store, &mut rng, &base);
    let origin = BaseOrigin {
        tree: None,
        conversion: [0; 32],
    };
    for batch in base.chunks(BATCH_LIMIT) {
        store
            .extend_base(&cx(), KEY, &origin, batch.to_vec())
            .unwrap();
    }
    store.seal_base(&cx(), KEY).unwrap();
    index(&store, IndexTarget::Base(KEY));
    // Each workspace replaces 300 files of its own with new content.
    for w in 1..=WORKSPACES {
        register(&store, w);
        let first = (w as u32 - 1) * OVERLAY * 7;
        let changed: Vec<FileEntry> = (first..first + OVERLAY)
            .map(|i| entry(i, FILES * w as u32 + i))
            .collect();
        store_facts(&store, &mut rng, &changed);
        publish(
            &store,
            w,
            1,
            Overlay::Replace {
                base: Some(KEY),
                changes: changed.into_iter().map(FileChange::Upsert).collect(),
            },
        );
    }
    println!("store built in {:.1?}", began.elapsed());

    let plugins = crate::plugins::all();
    let graph = StoredGraph::new(
        store.clone(),
        store.clone(),
        ProviderInfo {
            name: "tree-sitter".into(),
            version: "scale".into(),
        },
        &plugins,
    );
    let revisions = Arc::new(Revisions::default());
    let reader = Arc::new(GitSourceReader::new());
    let snapshot = |w: u128, sequence: u64| -> Arc<dyn Snapshot> {
        let revision = WorkspaceRevision {
            workspace_id: WorkspaceId(w),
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
    let fan = FanQuery {
        order: FanOrder::Total,
        kinds: Vec::new(),
        limit: 20,
    };
    let time = |label: &str, f: &dyn Fn() -> usize| -> Duration {
        let start = Instant::now();
        let n = f();
        let took = start.elapsed();
        println!("  {label:<58} {took:>10.1?}  ({n} items)");
        took
    };
    let run = |label: &str, snap: &Arc<dyn Snapshot>| {
        time(&format!("{label}: fan, top 20"), &|| {
            block_on(graph.fan(&cx(), snap.clone(), fan.clone()))
                .unwrap()
                .value
                .len()
        })
    };

    let before = committed();
    let first = snapshot(1, 1);
    run("workspace 1, first call (builds the base's anchor)", &first);
    let after_anchor = committed();
    run("workspace 1, again", &first);
    time("workspace 1: unreferenced, first page of 100", &|| {
        block_on(graph.unreferenced(
            &cx(),
            first.clone(),
            UnreferencedQuery {
                kinds: Vec::new(),
                under: None,
                page: PageRequest {
                    limit: 100,
                    after: None,
                },
            },
        ))
        .unwrap()
        .value
        .items
        .len()
    });
    time("workspace 1: architecture", &|| {
        block_on(graph.architecture(
            &cx(),
            first.clone(),
            ArchitectureQuery {
                max_packages: 50,
                max_dependencies: 1024,
                max_entry_points: 50,
                max_symbols: 20,
            },
        ))
        .unwrap()
        .value
        .dependencies
        .len()
    });
    for w in 2..=WORKSPACES {
        run(
            &format!("workspace {w}, first call (a layer of 600 paths)"),
            &snapshot(w, 1),
        );
    }
    let after_layers = committed();
    // A one-file edit in workspace 1: new content for one of its overlay files.
    let edited = entry(0, 9_000_000);
    store_facts(&store, &mut rng, std::slice::from_ref(&edited));
    publish(
        &store,
        1,
        2,
        Overlay::Amend {
            from: 1,
            changes: vec![FileChange::Upsert(edited)],
        },
    );
    let second = snapshot(1, 2);
    run("workspace 1 after a one-file edit, first call", &second);
    run("workspace 1 after a one-file edit, again", &second);
    // Rotating through every workspace, each kept.
    for w in 2..=WORKSPACES {
        run(&format!("workspace {w}, kept"), &snapshot(w, 1));
    }
    let end = committed();
    println!(
        "committed: {:.0} MiB before, +{:.0} MiB for the anchor, +{:.0} MiB for 7 layers, \
         +{:.0} MiB after the edit (process-wide: SQLite's cache included)",
        mib(before),
        mib(after_anchor.saturating_sub(before)),
        mib(after_layers.saturating_sub(after_anchor)),
        mib(end.saturating_sub(after_layers)),
    );
    drop(graph);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
