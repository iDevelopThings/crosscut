//! Fixture and dispatch tests. Set `CROSSCUT_BLESS=1` to rewrite fixtures after an intended change.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crosscut_contracts::analysis::{
    AnalysisQueries, Architecture, ArchitectureQuery, ChangeBase, ChangeImpact, ChangeKind,
    ChangedFileSummary, ChangedSymbol, EntryPoint, FanOrder, FanQuery, ImpactCaller, ImpactQuery,
    Package, PackageDependency, Ranked, UnreferencedQuery,
};
use crosscut_contracts::anchor::{
    Anchor, AnchorLocation, AnchorStatus, AnchorTarget, CommitId, CreatedAnchor, RangeShape,
    TextHash,
};
use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::edit::{
    EditOperations, EditOutcome, EditPlanId, JournalOperation, JournalRecord, JournalState,
    PreparedEdit, PreviewEdit, PreviewFile, RenameQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Confidence, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest, Provenance,
    ProviderInfo,
};
use crosscut_contracts::graph::{
    CoverageReport, Direction, Edge, EdgeKind, EdgeTarget, GraphResult, Matched, NeighborQuery,
    Neighbors, RankBasis, RankQuery, RankedSymbol, SiteLocation, SourceMember, Sources,
    StructuralQueries, Symbol, SymbolEdges, SymbolHandle, SymbolKind, SymbolQuery, SymbolRef,
    SymbolSource, TextMatch, TextQuery, TracePair, TraceQuery, Traces, UnsupportedFiles,
};
use crosscut_contracts::host::{Preparation, ProbeError};
use crosscut_contracts::manage::*;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::project::ProjectCandidate;
use crosscut_contracts::resource::{Interruption, RequestContext, Share};
use crosscut_contracts::scope::*;
use crosscut_contracts::semantic::{
    AnsweredCall, AnsweredCallHierarchy, AnsweredCallItem, AnsweredDiagnostic, AnsweredDiagnostics,
    AnsweredHover, AnsweredLocation, CallDirection, CallHierarchyQuery, DefinitionQuery,
    DiagnosticScope, DiagnosticsQuery, GeneratedDocument, GeneratedTextQuery, HoverQuery,
    ImplementationsQuery, QueryPosition, ReferencesQuery, ResolvedFile, SemanticQueries,
    SemanticResult, Severity,
};
use crosscut_contracts::source::{
    ByteRange, CharPosition, CharSpan, ContentId, LineSpan, WorkspacePath,
};
use crosscut_contracts::store::{BaseMapKey, IndexCounts, NameMatch, StoreError};
use crosscut_contracts::workspace::*;
use crosscut_protocol::*;
use schemars::schema_for;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(format!("{name}.json"))
}

/// The Rust value must serialize to the fixture, and the fixture must deserialize back to it.
fn check<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, value: &T) {
    let actual = serde_json::to_value(value).unwrap();
    let path = fixture_path(name);
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&actual).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
    }
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing fixture {}: {e}", path.display()));
    let expected: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        actual, expected,
        "serialized value differs from fixture {name}"
    );
    let back: T = serde_json::from_value(expected).unwrap();
    assert_eq!(
        &back, value,
        "fixture {name} does not deserialize to the value"
    );
}

const REPO: u128 = 0x1111;
const WS: u128 = 0x2222;
const ATT: u128 = 0x3333;
const PLAN: u128 = 0x5555;

fn description() -> WorkspaceDescription {
    WorkspaceDescription {
        repository: RepositoryId(REPO),
        repository_kind: RepositoryKind::Git,
        workspace: WorkspaceId(WS),
        checkout_kind: CheckoutKind::LinkedWorktree,
        root: PathBuf::from(r"F:\work\toy-feature"),
        nested: vec![NestedCheckout {
            relative_root: WorkspacePath::new("vendor/lib").unwrap(),
            kind: NestedKind::Submodule,
        }],
    }
}

fn progress() -> PassProgress {
    PassProgress {
        phase: PassPhase::Extracting,
        full: true,
        elapsed: Duration::from_millis(1250),
        walked: 120,
        read: 120,
        extracted: 40,
    }
}

fn toy_project() -> ProjectCandidate {
    ProjectCandidate {
        source_files: None,
        key: "toy.proj".into(),
        kind_label: "toy project".into(),
        display_name: "Toy".into(),
        anchor: Some(WorkspacePath::new("toy.proj").unwrap()),
    }
}

fn workspace_entries() -> Vec<WorkspaceEntry> {
    vec![WorkspaceEntry {
        description: description(),
        last_opened_at: Timestamp(1_763_000_000_000),
        attachments: vec![AttachmentInfo {
            attachment: AttachmentId(ATT),
            connection: ConnectionId(4),
            client: "coordinator".into(),
        }],
        index: status().index,
    }]
}

fn workspace_page() -> WorkspacePage {
    WorkspacePage {
        entries: workspace_entries(),
        next: Some(WorkspaceCursor {
            repository: RepositoryId(REPO),
            workspace: WorkspaceId(WS),
        }),
    }
}

fn maintenance_status() -> MaintenanceStatus {
    MaintenanceStatus {
        scheduled: true,
        cycle_running: false,
        cycles: 3,
        last: Some(CycleReport {
            retired: 1,
            pruned: vec![WorkspaceId(0x4444)],
            facts_deleted: 12,
            bases_swept: true,
            failed: Some(DomainError::Cancelled),
        }),
        last_ended_at: Some(Timestamp(1_763_000_060_000)),
        interval: Duration::from_secs(3600),
        retired: vec![RetiredWorkspace {
            workspace: WorkspaceId(0x6666),
            repository: RepositoryId(REPO),
            root: PathBuf::from(r"F:\work\toy-old"),
            retired_at: Timestamp(1_762_000_000_000),
            drain_after: Timestamp(1_764_592_000_000),
        }],
        retired_truncated: false,
    }
}

fn workers() -> Vec<WorkerState> {
    vec![
        WorkerState {
            number: WorkerNumber(1),
            language: LanguageId("toy".into()),
            sharing_key: "toy:base".into(),
            run: WorkerRun::Running,
            failures: 0,
            in_flight: 1,
            max_views: Some(8),
            max_concurrent_requests: Some(4),
            idle_stop: Some(Duration::from_secs(900)),
            views: vec![ViewState {
                workspace: WorkspaceId(WS),
                language: LanguageId("toy".into()),
                project: toy_project(),
                revision: Some(WorkspaceRevision {
                    workspace_id: WorkspaceId(WS),
                    sequence: 7,
                }),
                readiness: crosscut_contracts::semantic::Readiness::Ready,
                checkout: Some(ViewCheckout::SharedBase),
                busy: 1,
            }],
        },
        WorkerState {
            number: WorkerNumber(2),
            language: LanguageId("toy".into()),
            sharing_key: "toy:own".into(),
            run: WorkerRun::GivenUp {
                reason: "toy-server exited with 1".into(),
                retry_in: Some(Duration::from_secs(30)),
            },
            failures: 4,
            in_flight: 0,
            max_views: None,
            max_concurrent_requests: None,
            idle_stop: None,
            views: vec![ViewState {
                workspace: WorkspaceId(WS),
                language: LanguageId("toy".into()),
                project: toy_project(),
                revision: None,
                readiness: crosscut_contracts::semantic::Readiness::Failed {
                    reason: "toy-server exited with 1".into(),
                },
                checkout: None,
                busy: 0,
            }],
        },
    ]
}

fn warm_report() -> WarmReport {
    WarmReport {
        workspace: WorkspaceId(WS),
        revision: WorkspaceRevision {
            workspace_id: WorkspaceId(WS),
            sequence: 7,
        },
        views: vec![
            WarmedView {
                language: LanguageId("toy".into()),
                project: toy_project(),
                outcome: WarmOutcome::Opened,
            },
            WarmedView {
                language: LanguageId("toy".into()),
                project: ProjectCandidate {
                    source_files: None,
                    key: "other.proj".into(),
                    anchor: Some(WorkspacePath::new("other.proj").unwrap()),
                    ..toy_project()
                },
                outcome: WarmOutcome::Failed(DomainError::Busy("a queue is full".into())),
            },
        ],
        complete: true,
    }
}

fn opened() -> OpenedWorkspace {
    OpenedWorkspace {
        description: description(),
        attachment: AttachmentId(ATT),
    }
}

fn status() -> WorkspaceStatus {
    let mut caps = CapabilitySet::all_unavailable("toy backend not installed");
    caps.set(Operation::SearchSymbols, Availability::Available);
    caps.set(Operation::FileOutline, Availability::Available);
    WorkspaceStatus {
        description: description(),
        attachments: 2,
        languages: vec![LanguageStatus {
            id: LanguageId("toy".into()),
            display_name: "Toy".into(),
            capabilities: caps,
            views: vec![
                SemanticViewStatus {
                    project: toy_project(),
                    checkout: None,
                    phase: ViewPhase::Opening {
                        for_: Duration::from_secs(95),
                        preparation: Some(Preparation {
                            activity: "running `toy build`".into(),
                            running_for: Duration::from_secs(80),
                        }),
                    },
                    fallback: None,
                },
                SemanticViewStatus {
                    project: toy_project(),
                    checkout: Some(ViewCheckout::Own),
                    phase: ViewPhase::Open(crosscut_contracts::semantic::Readiness::Ready),
                    fallback: Some(
                        "the base checkout of the committed tree did not prepare".into(),
                    ),
                },
            ],
        }],
        index: Some(IndexStatus {
            running: true,
            last: Some(Ok(report())),
            revision: report().revision,
            counts: Some(IndexCounts {
                files: 120,
                indexed: 96,
                with_parse_errors: 2,
            }),
            unwatched: None,
            progress: Some(progress()),
        }),
        links: Vec::new(),
        recovered_edits: vec![JournalRecord {
            plan: EditPlanId(PLAN),
            workspace: WorkspaceId(WS),
            state: JournalState::Conflicted {
                paths: vec![WorkspacePath::new("src/widget.toy").unwrap()],
            },
            operations: ["src/main.toy", "src/widget.toy"]
                .into_iter()
                .map(|path| JournalOperation {
                    path: WorkspacePath::new(path).unwrap(),
                    expected: Some(ContentId([1; 32])),
                    replacement: Some(ContentId([2; 32])),
                })
                .collect(),
        }],
    }
}

fn report() -> IndexReport {
    IndexReport {
        revision: Some(WorkspaceRevision {
            workspace_id: WorkspaceId(WS),
            sequence: 1_763_600_000_000,
        }),
        base: Some(BaseMapKey([0xab; 32])),
        files: 120,
        overlay_len: 3,
        published: true,
        built_base: None,
        hashed: 5,
        extracted: 2,
        reused: 94,
        unextracted: 1,
        gaps: 0,
    }
}

fn revision() -> WorkspaceRevision {
    WorkspaceRevision {
        workspace_id: WorkspaceId(WS),
        sequence: 1_763_600_000_000,
    }
}

fn symbol(path: &str, containers: &[&str], name: &str, kind: SymbolKind, at: u32) -> Symbol {
    let containers: Vec<String> = containers.iter().map(|&c| c.to_owned()).collect();
    Symbol {
        handle: SymbolHandle {
            revision: revision(),
            path: WorkspacePath::new(path).unwrap(),
            name_range: ByteRange::new(at, at + name.len() as u32).unwrap(),
            qualified_name: SymbolHandle::qualify(&containers, name),
        },
        name: name.into(),
        containers,
        kind,
        language: LanguageId("toy".into()),
        body: ByteRange::new(at - 6, at + 40).unwrap(),
        // Zero-based in the domain; the wire numbers lines from 1.
        name_line: at / 10,
        body_lines: LineSpan {
            first: at / 10,
            last: at / 10 + 2,
        },
        signature: Default::default(),
    }
}

fn toy_provenance() -> Provenance {
    Provenance {
        provider: ProviderInfo {
            name: "tree-sitter".into(),
            version: "0.1.0".into(),
        },
        project: None,
    }
}

/// `Widget.render`, named by its location, with a call to a name two files define, one to a
/// name none defines, one at file level, and the containment of `render`, with more to come.
fn neighbors_answer() -> Answer<Neighbors> {
    let render = symbol(
        "src/widget.toy",
        &["Widget"],
        "render",
        SymbolKind::Method,
        160,
    );
    let site = |at: u32, length: u32| SiteLocation {
        path: WorkspacePath::new("src/widget.toy").unwrap(),
        range: ByteRange::new(at, at + length).unwrap(),
        line: at / 10,
    };
    let draw = |path: &str, at: u32| {
        EdgeTarget::Symbol(symbol(path, &[], "draw", SymbolKind::Function, at))
    };
    let call = |to: EdgeTarget, candidates: u32| Edge {
        from: Some(render.clone()),
        to,
        kind: EdgeKind::Calls,
        confidence: Confidence::Inferred,
        candidates,
        site: site(180, 4),
    };
    let edges = Page {
        items: vec![
            Edge {
                from: Some(symbol(
                    "src/widget.toy",
                    &[],
                    "Widget",
                    SymbolKind::Type,
                    120,
                )),
                to: EdgeTarget::Symbol(render.clone()),
                kind: EdgeKind::Contains,
                confidence: Confidence::Resolved,
                candidates: 1,
                site: site(160, 6),
            },
            call(draw("src/canvas.toy", 40), 2),
            call(draw("src/paper.toy", 70), 2),
            Edge {
                to: EdgeTarget::Unresolved("blit".into()),
                candidates: 0,
                site: site(190, 4),
                ..call(draw("src/canvas.toy", 40), 0)
            },
            Edge {
                from: None,
                to: EdgeTarget::Symbol(render.clone()),
                kind: EdgeKind::References,
                confidence: Confidence::Inferred,
                candidates: 1,
                site: site(20, 6),
            },
        ],
        next: Some(Cursor {
            revision: revision(),
            token: "o160.4".into(),
        }),
    };
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Complete,
        value: Neighbors {
            matched: Matched::ONE,
            answers: vec![SymbolEdges {
                symbol: render,
                edges,
            }],
        },
    }
}

/// A trace from `main` to `draw`, a name two files define: one path of two calls to the
/// first, which its depth cut short, and none to the second.
fn trace_answer() -> Answer<Traces> {
    let main = symbol("src/main.toy", &[], "main", SymbolKind::Function, 10);
    let run = symbol("src/main.toy", &[], "run", SymbolKind::Function, 60);
    let draw = symbol("src/canvas.toy", &[], "draw", SymbolKind::Function, 40);
    let other_draw = symbol("src/paper.toy", &[], "draw", SymbolKind::Function, 70);
    let call = |from: &Symbol, to: &Symbol, at: u32| Edge {
        from: Some(from.clone()),
        to: EdgeTarget::Symbol(to.clone()),
        kind: EdgeKind::Calls,
        confidence: Confidence::Inferred,
        candidates: 1,
        site: SiteLocation {
            path: from.handle.path.clone(),
            range: ByteRange::new(at, at + to.name.len() as u32).unwrap(),
            line: at / 10,
        },
    };
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::LimitReached,
            path: None,
            detail: "main (function, src/main.toy:2) to draw (function, src/canvas.toy:5): the \
                     trace stopped at max_depth, 2 edges"
                .into(),
        }]),
        value: Traces {
            from: Matched::ONE,
            to: Matched {
                total: 2,
                total_exact: true,
                answered: 2,
            },
            answers: vec![
                TracePair {
                    from: main.clone(),
                    to: draw.clone(),
                    paths: vec![vec![call(&main, &run, 30), call(&run, &draw, 80)]],
                },
                TracePair {
                    from: main.clone(),
                    to: other_draw,
                    paths: Vec::new(),
                },
            ],
        },
    }
}

/// `render` modified and `blit` removed, with a caller of each, one a dangling site.
fn impact_answer() -> Answer<ChangeImpact> {
    let render = symbol(
        "src/widget.toy",
        &["Widget"],
        "render",
        SymbolKind::Method,
        160,
    );
    let main = symbol("src/main.toy", &[], "main", SymbolKind::Function, 10);
    let site = |at: u32, length: u32| SiteLocation {
        path: WorkspacePath::new("src/main.toy").unwrap(),
        range: ByteRange::new(at, at + length).unwrap(),
        line: at / 10,
    };
    let call = |to: EdgeTarget, candidates: u32, at: u32| Edge {
        from: Some(main.clone()),
        to,
        kind: EdgeKind::Calls,
        confidence: Confidence::Inferred,
        candidates,
        site: site(at, 6),
    };
    let changed =
        |change: ChangeKind, name: &str, containers: Vec<String>, lines: LineSpan| ChangedSymbol {
            change,
            path: render.handle.path.clone(),
            name: name.into(),
            containers,
            kind: SymbolKind::Method,
            signature: Default::default(),
            language: LanguageId("toy".into()),
            lines,
            symbol: None,
        };
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Complete,
        value: ChangeImpact {
            files: vec![ChangedFileSummary {
                path: render.handle.path.clone(),
                change: ChangeKind::Modified,
                language: Some(LanguageId("toy".into())),
                outside_definitions: true,
            }],
            symbols: vec![
                ChangedSymbol {
                    symbol: Some(render.clone()),
                    ..changed(
                        ChangeKind::Modified,
                        "render",
                        vec!["Widget".into()],
                        render.body_lines,
                    )
                },
                changed(
                    ChangeKind::Removed,
                    "blit",
                    Vec::new(),
                    LineSpan {
                        first: 30,
                        last: 31,
                    },
                ),
            ],
            callers: vec![
                ImpactCaller {
                    of: 0,
                    depth: 1,
                    edge: call(EdgeTarget::Symbol(render.clone()), 1, 30),
                },
                ImpactCaller {
                    of: 1,
                    depth: 1,
                    edge: call(EdgeTarget::Unresolved("blit".into()), 0, 44),
                },
            ],
            unsupported: vec![UnsupportedFiles {
                extension: ".lock".into(),
                files: 1,
                example: WorkspacePath::new("Cargo.lock").unwrap(),
            }],
        },
    }
}

fn ranked(symbol: Symbol, fan_in: u32, fan_out: u32) -> Ranked {
    Ranked {
        symbol,
        fan_in,
        sole_fan_in: fan_in - 1,
        fan_out,
    }
}

/// Two packages depending on each other, one entry point of two, cut by the package bound.
fn architecture_answer() -> Answer<Architecture> {
    let main = symbol("app/main.toy", &[], "main", SymbolKind::Function, 10);
    let draw = symbol("lib/canvas.toy", &[], "draw", SymbolKind::Function, 40);
    let package = |root: &str, manifest: Option<&str>, files: u32| Package {
        language: LanguageId("toy".into()),
        root: root.into(),
        manifest: manifest.map(|m| WorkspacePath::new(m).unwrap()),
        files,
        definitions: files * 3,
    };
    let dependency = |from: u32, to: u32, path: &str| PackageDependency {
        from,
        to,
        references: 2 + from,
        example: SiteLocation {
            path: WorkspacePath::new(path).unwrap(),
            range: ByteRange::new(30, 34).unwrap(),
            line: 2,
        },
    };
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::LimitReached,
            path: None,
            detail: "2 of 3 packages are listed".into(),
        }]),
        value: Architecture {
            packages: vec![
                package("lib", Some("lib/lib.toyproj"), 4),
                package("app", None, 1),
            ],
            packages_total: 3,
            dependencies: vec![
                dependency(1, 0, "app/main.toy"),
                dependency(0, 1, "lib/canvas.toy"),
            ],
            dependencies_total: 2,
            cycles: vec![vec![0, 1]],
            entry_points: vec![EntryPoint {
                symbol: main,
                role: "program".into(),
            }],
            entry_points_total: 2,
            most_connected: vec![ranked(draw, 3, 1)],
        },
    }
}

fn fan_answer() -> Answer<Vec<Ranked>> {
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Complete,
        value: vec![
            ranked(
                symbol("lib/canvas.toy", &[], "draw", SymbolKind::Function, 40),
                3,
                1,
            ),
            ranked(
                symbol("app/main.toy", &[], "main", SymbolKind::Function, 10),
                1,
                2,
            ),
        ],
    }
}

fn unreferenced_answer() -> Answer<Page<Symbol>> {
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Complete,
        value: Page {
            items: vec![symbol(
                "lib/old.toy",
                &[],
                "spare",
                SymbolKind::Function,
                20,
            )],
            next: Some(Cursor {
                revision: revision(),
                token: "unref.0a0b.0.1".into(),
            }),
        },
    }
}

fn handle_text(symbol: &Symbol) -> String {
    WireSymbol::from(symbol).handle
}

/// A page of two symbols with more to come, missing one file that did not parse.
fn answer() -> Answer<Page<Symbol>> {
    Answer {
        revision: revision(),
        provenance: Provenance {
            provider: ProviderInfo {
                name: "tree-sitter".into(),
                version: "0.1.0".into(),
            },
            project: None,
        },
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::ParseError,
            path: Some(WorkspacePath::new("src/broken.toy").unwrap()),
            detail: "the parser could not read part of the file".into(),
        }]),
        value: Page {
            items: vec![
                symbol("src/widget.toy", &[], "Widget", SymbolKind::Type, 120),
                symbol(
                    "src/widget.toy",
                    &["Widget"],
                    "widget_count",
                    SymbolKind::Other("rule".into()),
                    300,
                ),
            ],
            next: Some(Cursor {
                revision: revision(),
                token: "0a0b".into(),
            }),
        },
    }
}

/// The first page of a file's outline: the file did not parse throughout, so the outline is
/// partial and names it.
fn outline_answer() -> Answer<Page<Symbol>> {
    let mut outline = answer();
    outline.coverage = Coverage::Partial(vec![CoverageGap {
        reason: GapReason::ParseError,
        path: Some(WorkspacePath::new("src/widget.toy").unwrap()),
        detail: "the parser could not read part of the file".into(),
    }]);
    outline.value.next = Some(Cursor {
        revision: revision(),
        token: "outline.0a0b.2".into(),
    });
    outline
}

/// A symbol's declaration text.
fn source_answer() -> Answer<Sources> {
    let mut source = answer();
    source.coverage = Coverage::Complete;
    Answer {
        revision: source.revision,
        provenance: source.provenance,
        coverage: source.coverage,
        value: Sources {
            matched: Matched::ONE,
            // A long definition's head and its member, as a source answer gives them unless
            // the whole text is asked for.
            answers: vec![SymbolSource {
                symbol: source.value.items.remove(0),
                text: Some("type Widget {".into()),
                members: Some(vec![SourceMember {
                    name: "size".into(),
                    kind: SymbolKind::Field,
                    name_line: 13,
                    body_lines: LineSpan {
                        first: 13,
                        last: 13,
                    },
                    signature: "size: u32".into(),
                }]),
            }],
        },
    }
}

fn text_cursor_text() -> String {
    format!(
        "ws_{:032x}.{}.text.0123456789abcdef.7372632f7769646765742e746f79.42",
        WS,
        revision().sequence
    )
}

/// A page of two matches, one inside a symbol and one at file level, with more to come and
/// one file that changed on disk.
fn text_answer() -> Answer<Page<TextMatch>> {
    let widget = symbol("src/widget.toy", &[], "Widget", SymbolKind::Type, 120);
    let found = |at: u32, line: u32, preview: &str, from: u32, symbol: Option<Symbol>| TextMatch {
        path: WorkspacePath::new("src/widget.toy").unwrap(),
        range: ByteRange::new(at, at + 6).unwrap(),
        span: CharSpan {
            start: CharPosition { line, column: 2 },
            end: CharPosition { line, column: 8 },
        },
        preview: preview.into(),
        preview_column: from,
        symbol,
    };
    Answer {
        revision: revision(),
        provenance: toy_provenance(),
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::CheckoutChanged,
            path: Some(WorkspacePath::new("src/moved.toy").unwrap()),
            detail: "the file changed on disk after the answer's revision was indexed".into(),
        }]),
        value: Page {
            items: vec![
                found(4, 0, "# Widget kinds", 0, None),
                found(126, 12, "Widget.size", 2, Some(widget)),
            ],
            next: Some(Cursor {
                revision: revision(),
                token: "text.0123456789abcdef.7372632f7769646765742e746f79.42".into(),
            }),
        },
    }
}

fn rank_cursor_text() -> String {
    format!(
        "ws_{:032x}.{}.rank.0123456789abcdef.576964676574.",
        WS,
        revision().sequence
    )
}

/// A ranked page: a prefix match and a misspelling, with more to come.
fn rank_answer() -> Answer<Page<RankedSymbol>> {
    let mut page = answer();
    let mut items = std::mem::take(&mut page.value.items).into_iter();
    Answer {
        revision: page.revision,
        provenance: page.provenance,
        coverage: Coverage::Complete,
        value: Page {
            items: vec![
                RankedSymbol {
                    symbol: items.next().unwrap(),
                    basis: RankBasis::Prefix,
                },
                RankedSymbol {
                    symbol: items.next().unwrap(),
                    basis: RankBasis::Misspelling { edits: 2 },
                },
            ],
            next: Some(Cursor {
                revision: revision(),
                token: "rank.0123456789abcdef.576964676574.".into(),
            }),
        },
    }
}

/// A workspace's totals and a page of two of its gaps, with a language no rules index.
fn coverage_answer() -> Answer<CoverageReport> {
    let gap = |reason, path: &str, detail: &str| CoverageGap {
        reason,
        path: Some(WorkspacePath::new(path).unwrap()),
        detail: detail.into(),
    };
    Answer {
        revision: revision(),
        provenance: Provenance {
            provider: ProviderInfo {
                name: "tree-sitter".into(),
                version: "0.1.0".into(),
            },
            project: None,
        },
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::Other,
            path: None,
            detail: "3 toy files ending in .toyx: no structural rules".into(),
        }]),
        value: CoverageReport {
            files: 120,
            files_indexed: 98,
            files_with_parse_errors: 1,
            gaps: Page {
                items: vec![
                    gap(
                        GapReason::ParseError,
                        "src/broken.toy",
                        "the parser could not read part of the file",
                    ),
                    gap(
                        GapReason::BackendLoading,
                        "src/new.toy",
                        "the file is not indexed yet",
                    ),
                ],
                next: Some(Cursor {
                    revision: revision(),
                    token: "gaps.0a0b".into(),
                }),
            },
            unsupported: vec![UnsupportedFiles {
                extension: ".ps1".into(),
                files: 4,
                example: WorkspacePath::new("scripts/build.ps1").unwrap(),
            }],
            unsupported_scan_cut: false,
        },
    }
}

/// A definition in the workspace, one in an SDK and one in a generated document, from a
/// search that left a project unsearched.
fn definition_answer() -> Answer<Vec<AnsweredLocation>> {
    Answer {
        revision: revision(),
        provenance: Provenance {
            provider: ProviderInfo {
                name: "toy-server".into(),
                version: "2.0".into(),
            },
            project: Some(ProjectContextId(0x51)),
        },
        coverage: Coverage::Partial(vec![CoverageGap {
            reason: GapReason::NotSearched,
            path: Some(WorkspacePath::new("samples/app.toyproj").unwrap()),
            detail: "uses the project as a built file".into(),
        }]),
        value: vec![
            AnsweredLocation {
                file: ResolvedFile::Workspace(WorkspacePath::new("src/widget.toy").unwrap()),
                range: ByteRange::new(120, 126).unwrap(),
                // Zero-based in the domain; the wire numbers lines from 1.
                lines: Some(LineSpan {
                    first: 12,
                    last: 12,
                }),
                // A character column, not a byte one: the line holds non-ASCII text before.
                span: Some(CharSpan {
                    start: CharPosition {
                        line: 12,
                        column: 7,
                    },
                    end: CharPosition {
                        line: 12,
                        column: 13,
                    },
                }),
            },
            AnsweredLocation {
                file: ResolvedFile::External(PathBuf::from(r"C:\sdk\toy\core.toy")),
                range: ByteRange::new(4, 9).unwrap(),
                lines: None,
                span: None,
            },
            AnsweredLocation {
                file: ResolvedFile::Generated(GeneratedDocument {
                    project: WorkspacePath::new("src/app.toyproj").unwrap(),
                    generator: "ToyGen.Widgets".into(),
                    hint_name: "Widget.g.toy".into(),
                }),
                range: ByteRange::new(30, 36).unwrap(),
                lines: None,
                span: None,
            },
        ],
    }
}

/// A page of references: the definition answer's locations, with a cursor for more.
fn references_answer() -> Answer<Page<AnsweredLocation>> {
    let definitions = definition_answer();
    Answer {
        revision: definitions.revision,
        provenance: definitions.provenance,
        coverage: definitions.coverage,
        value: Page {
            items: definitions.value,
            next: Some(Cursor {
                revision: revision(),
                token: "0a0b".into(),
            }),
        },
    }
}

/// A hover with a signature, documentation and the range it is about.
fn hover_answer() -> Answer<Option<AnsweredHover>> {
    let definitions = definition_answer();
    Answer {
        revision: definitions.revision,
        provenance: definitions.provenance,
        coverage: Coverage::Complete,
        value: Some(AnsweredHover {
            signature: Some("int Widget.Size".into()),
            documentation: Some("The widget's size.".into()),
            range: definitions.value.into_iter().next(),
        }),
    }
}

/// A function's outgoing calls: one callee outside the workspace with two sites, a page of
/// one with a cursor for more.
fn call_hierarchy_answer() -> Answer<AnsweredCallHierarchy> {
    let mut locations = definition_answer().value.into_iter();
    let (asked, external) = (locations.next().unwrap(), locations.next().unwrap());
    let item = |name: &str, kind, location| AnsweredCallItem {
        name: name.into(),
        kind,
        detail: Some("Widget".into()),
        location,
    };
    Answer {
        revision: revision(),
        provenance: definition_answer().provenance,
        coverage: Coverage::Complete,
        value: AnsweredCallHierarchy {
            item: Some(item("Grow", SymbolKind::Method, asked.clone())),
            calls: Page {
                items: vec![AnsweredCall {
                    item: item("Clamp", SymbolKind::Function, external),
                    sites: vec![asked.clone(), asked],
                }],
                next: Some(Cursor {
                    revision: revision(),
                    token: "0a0b".into(),
                }),
            },
        },
    }
}

/// A file's diagnostics: an error with a code in the workspace and a warning without one in
/// a generated document.
fn diagnostics_answer() -> Answer<AnsweredDiagnostics> {
    let mut locations = definition_answer().value.into_iter();
    let in_file = locations.next().unwrap();
    let generated = locations.nth(1).unwrap();
    Answer {
        revision: revision(),
        provenance: definition_answer().provenance,
        coverage: Coverage::Complete,
        value: AnsweredDiagnostics {
            analyzed: DiagnosticScope::File(WorkspacePath::new("src/widget.toy").unwrap()),
            diagnostics: Page {
                items: vec![
                    AnsweredDiagnostic {
                        location: in_file,
                        severity: Severity::Error,
                        code: Some("TOY0103".into()),
                        message: "`Size` does not exist".into(),
                    },
                    AnsweredDiagnostic {
                        location: generated,
                        severity: Severity::Warning,
                        code: None,
                        message: "unused".into(),
                    },
                ],
                next: None,
            },
        },
    }
}

fn generated_text_answer() -> Answer<String> {
    Answer {
        revision: revision(),
        provenance: definition_answer().provenance,
        coverage: Coverage::Complete,
        value: "partial class Widget { int Size; }\n".into(),
    }
}

/// A rename of `Size` to `Extent` in two files, one with two edits.
fn rename_answer() -> Answer<PreparedEdit> {
    let edit = |start, line, column, old: &str| PreviewEdit {
        range: ByteRange::new(start, start + old.len() as u32).unwrap(),
        lines: LineSpan {
            first: line,
            last: line,
        },
        span: CharSpan {
            start: CharPosition { line, column },
            end: CharPosition {
                line,
                column: column + old.chars().count() as u32,
            },
        },
        old_text: old.into(),
        new_text: "Extent".into(),
    };
    Answer {
        revision: revision(),
        provenance: definition_answer().provenance,
        coverage: Coverage::Complete,
        value: PreparedEdit {
            plan: EditPlanId(PLAN),
            files: vec![
                PreviewFile {
                    path: WorkspacePath::new("src/main.toy").unwrap(),
                    edits: vec![edit(40, 2, 4, "Size")],
                },
                PreviewFile {
                    path: WorkspacePath::new("src/widget.toy").unwrap(),
                    edits: vec![edit(12, 0, 12, "Size"), edit(90, 6, 8, "Size")],
                },
            ],
        },
    }
}

fn apply_outcome() -> EditOutcome {
    EditOutcome {
        applied: vec![WorkspacePath::new("src/main.toy").unwrap()],
        conflicts: vec![WorkspacePath::new("src/widget.toy").unwrap()],
        revision: Some(WorkspaceRevision {
            workspace_id: WorkspaceId(WS),
            sequence: 43,
        }),
    }
}

fn unreferenced_cursor_text() -> String {
    format!(
        "{}.1763600000000.unref.0a0b.0.1",
        WorkspaceIdStr(WorkspaceId(WS))
    )
}

fn cursor_text() -> String {
    format!("{}.1763600000000.0a0b", WorkspaceIdStr(WorkspaceId(WS)))
}

#[test]
fn preamble_fixture() {
    let preamble = Preamble {
        crosscut: PROTOCOL_VERSION,
        mode: Mode::Mcp,
        client: "toy-client/1.0".into(),
        replace: false,
    };
    check("preamble", &preamble);
    check(
        "preamble.replace",
        &Preamble {
            crosscut: PROTOCOL_VERSION + 1,
            mode: Mode::Direct,
            client: "coordinator".into(),
            replace: true,
        },
    );
    check(
        "daemon_connections.response",
        &DaemonConnections {
            connections: vec![
                WireConnection {
                    connection_id: 1,
                    client: "claude-code".into(),
                    mode: Mode::Mcp,
                    connected_secs: 340,
                    calls: 2,
                    this: false,
                },
                WireConnection {
                    connection_id: 4,
                    client: "coordinator".into(),
                    mode: Mode::Direct,
                    connected_secs: 0,
                    calls: 0,
                    this: true,
                },
            ],
        },
    );
    check("daemon_log.request", &DaemonLogRequest { lines: Some(20) });
    check(
        "daemon_log.response",
        &DaemonLog {
            path: r"C:\Users\Toy\AppData\Local\crosscut\daemon.log".into(),
            exists: true,
            size_bytes: 5120,
            lines: vec![
                "crosscutd 0.1.0: listening on \\\\.\\pipe\\crosscut-0123456789abcdef".into(),
                "crosscutd: connection 1 from claude-code closed, releasing 1 attachments".into(),
            ],
            truncated: true,
        },
    );
    check(
        "daemon_config.response",
        &DaemonConfig {
            state_dir: r"C:\Users\Toy\AppData\Local\crosscut".into(),
            idle_exit_secs: 900,
            git_executable: None,
            base_checkout_disk_budget_bytes: 32 << 30,
            memory_budget_bytes: 16 << 30,
            environment: vec![
                WireSetting {
                    name: "CROSSCUT_IDLE_EXIT_SECS".into(),
                    value: Some("900".into()),
                    meaning: "seconds without connections or calls before the daemon exits".into(),
                },
                WireSetting {
                    name: "CROSSCUT_GIT".into(),
                    value: None,
                    meaning: "the Git executable the daemon runs".into(),
                },
            ],
        },
    );
    check(
        "notification_changed.index",
        &WireChange::Index {
            workspace_id: WorkspaceId(WS).into(),
            running: false,
            revision: Some(WireRevision(7)),
        },
    );
    check("notification_changed.lagged", &WireChange::Lagged);
    check(
        "daemon_status.response",
        &DaemonStatus {
            protocol: PROTOCOL_VERSION,
            version: "0.1.0".into(),
            pid: 4242,
            state_dir: r"C:\Users\Toy\AppData\Local\crosscut".into(),
            uptime_secs: 3600,
            idle_exit_secs: 900,
            connections: 2,
            calls_running: 1,
            calls_waiting: 3,
        },
    );
    let daemon = ProcessUsage {
        pid: 4242,
        parent_pid: None,
        name: "crosscutd.exe".into(),
        label: None,
        cpu_time_ms: 1500,
        resident_bytes: 40 << 20,
        committed_bytes: 60 << 20,
        io_read_bytes: 1 << 20,
        io_written_bytes: 2 << 20,
    };
    let helper = ProcessUsage {
        pid: 5151,
        parent_pid: Some(4242),
        name: "toy-server.exe".into(),
        label: Some("toy language server".into()),
        cpu_time_ms: 20,
        resident_bytes: 8 << 20,
        committed_bytes: 12 << 20,
        io_read_bytes: 4096,
        io_written_bytes: 512,
    };
    check(
        "daemon_usage.response",
        &DaemonUsage {
            uptime_ms: 3_600_250,
            cpu_count: 16,
            total: UsageTotals {
                processes: 2,
                cpu_time_ms: 1520,
                resident_bytes: 48 << 20,
                committed_bytes: 72 << 20,
                io_read_bytes: (1 << 20) + 4096,
                io_written_bytes: (2 << 20) + 512,
            },
            processes: vec![daemon, helper],
            lifetime: LifetimeUsage {
                processes_started: 41,
                cpu_time_ms: 2_870,
                io_read_bytes: 3 << 20,
                io_written_bytes: 5 << 20,
            },
            base_checkouts: BaseCheckoutsUsage {
                checkouts: 2,
                held: 1,
                preparing: 1,
                bytes: 3 << 30,
                budget_bytes: 32 << 30,
            },
            memory: MemoryBudgetUsage {
                total_bytes: 16 << 30,
                claimed_bytes: 1 << 30,
                waiting: 0,
                grants: vec![WireGrant {
                    label: "toy language server".into(),
                    bytes: 1 << 30,
                    repository_id: Some(RepositoryId(REPO).into()),
                    pid: Some(5151),
                }],
            },
        },
    );
    check(
        "preamble_reply.refused",
        &PreambleReply {
            crosscut: PROTOCOL_VERSION,
            refused: Some("This client speaks Crosscut protocol 2 but the running daemon speaks 1. Restart the daemon with `crosscut daemon stop`.".into()),
            pid: Some(4242),
            stopping: false,
        },
    );
    check(
        "preamble_reply.replaced",
        &PreambleReply {
            crosscut: PROTOCOL_VERSION,
            refused: Some("This client speaks Crosscut protocol 2 but this daemon speaks 1; it is stopping so the client can start its own.".into()),
            pid: Some(4242),
            stopping: true,
        },
    );
    let accepted = PreambleReply {
        crosscut: PROTOCOL_VERSION,
        refused: None,
        pid: None,
        stopping: false,
    };
    assert_eq!(
        serde_json::to_value(&accepted).unwrap(),
        json!({"crosscut": PROTOCOL_VERSION})
    );
    let direct = serde_json::to_value(Mode::Direct).unwrap();
    assert_eq!(direct, json!("direct"));
}

#[test]
fn lifecycle_request_fixtures() {
    check(
        "workspace_open.request",
        &OpenRequest {
            root: r"F:\work\toy-feature".into(),
        },
    );
    check(
        "workspace_status.request",
        &StatusRequest {
            workspace_id: WorkspaceId(WS).into(),
        },
    );
    check(
        "workspace_release.request",
        &ReleaseRequest {
            workspace_id: WorkspaceId(WS).into(),
            attachment_id: AttachmentId(ATT).into(),
        },
    );
    check(
        "workspace_index.request",
        &IndexRequest {
            workspace_id: WorkspaceId(WS).into(),
        },
    );
    check(
        "graph_search_symbols.request",
        &SearchSymbolsRequest {
            workspace_id: WorkspaceId(WS).into(),
            name: "Wid".into(),
            matching: WireNameMatch::Prefix,
            kinds: vec!["type".into(), "rule".into()],
            under: Some("src".into()),
            limit: Some(2),
            cursor: Some(cursor_text()),
        },
    );
    check(
        "graph_file_outline.request",
        &FileOutlineRequest {
            workspace_id: WorkspaceId(WS).into(),
            path: Some("src/widget.toy".into()),
            paths: None,
            limit: Some(2),
            cursor: Some(outline_cursor_text()),
        },
    );
    check(
        "graph_index_coverage.request",
        &IndexCoverageRequest {
            workspace_id: WorkspaceId(WS).into(),
            under: Some("src".into()),
            limit: Some(2),
            cursor: Some(gaps_cursor_text()),
        },
    );
    check(
        "graph_symbol_source.request",
        &SymbolSourceRequest {
            workspace_id: WorkspaceId(WS).into(),
            symbol: Some(WireSymbolRef::Name(WireSymbolName {
                name: "Widget".into(),
            })),
            symbols: None,
            full: true,
        },
    );
    check(
        "graph_search_text.request",
        &SearchTextRequest {
            workspace_id: WorkspaceId(WS).into(),
            pattern: "Widget\\.\\w+".into(),
            regex: true,
            case_sensitive: false,
            under: Some("src".into()),
            limit: Some(2),
            cursor: Some(text_cursor_text()),
        },
    );
    check(
        "graph_rank_symbols.request",
        &RankSymbolsRequest {
            workspace_id: WorkspaceId(WS).into(),
            name: "Widgte".into(),
            kinds: vec!["type".into(), "rule".into()],
            under: Some("src".into()),
            limit: Some(2),
            cursor: Some(rank_cursor_text()),
        },
    );
    check(
        "graph_neighbors.request",
        &NeighborsRequest {
            workspace_id: WorkspaceId(WS).into(),
            symbol: WireSymbolRef::At(WireSymbolAt {
                path: "src/widget.toy".into(),
                line: 17,
                name: Some("render".into()),
            }),
            direction: WireDirection::Outgoing,
            kinds: vec![WireEdgeKind::Calls, WireEdgeKind::Contains],
            limit: Some(4),
            cursor: Some(cursor_text()),
        },
    );
    check(
        "graph_trace_paths.request",
        &TracePathsRequest {
            workspace_id: WorkspaceId(WS).into(),
            from: WireSymbolRef::Handle(handle_text(&symbol(
                "src/main.toy",
                &[],
                "main",
                SymbolKind::Function,
                10,
            ))),
            to: WireSymbolRef::Name(WireSymbolName {
                name: "draw".into(),
            }),
            max_depth: Some(2),
            max_paths: Some(3),
        },
    );
    check(
        "graph_change_impact.request",
        &ChangeImpactRequest {
            workspace_id: WorkspaceId(WS).into(),
            base: WireChangeBase::Commit,
            commit: Some("HEAD~1".into()),
            depth: Some(2),
            max_callers: Some(10),
        },
    );
    check(
        "graph_architecture.request",
        &ArchitectureRequest {
            workspace_id: WorkspaceId(WS).into(),
            max_packages: Some(2),
            max_dependencies: Some(5),
            max_entry_points: Some(1),
            max_symbols: Some(1),
        },
    );
    check(
        "graph_fan.request",
        &FanRequest {
            workspace_id: WorkspaceId(WS).into(),
            by: WireFanOrder::FanIn,
            kinds: vec![WireSymbolKind("function".into())],
            limit: Some(2),
        },
    );
    check(
        "graph_unreferenced.request",
        &UnreferencedRequest {
            workspace_id: WorkspaceId(WS).into(),
            kinds: vec![WireSymbolKind("function".into())],
            under: Some("lib".into()),
            limit: Some(1),
            cursor: Some(unreferenced_cursor_text()),
        },
    );
    check(
        "semantic_definition.request",
        &DefinitionRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: WireFilePosition {
                path: "src/main.toy".into(),
                line: Some(4),
                column: Some(9),
                offset: None,
            },
        },
    );
    check(
        "semantic_references.request",
        &ReferencesRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: Some(WireFilePosition {
                path: "src/main.toy".into(),
                line: None,
                column: None,
                offset: Some(120),
            }),
            positions: None,
            include_declaration: Some(false),
            page: WirePageRequest {
                limit: Some(3),
                cursor: Some(cursor_text()),
            },
        },
    );
    check(
        "semantic_diagnostics.request",
        &DiagnosticsRequest {
            workspace_id: WorkspaceId(WS).into(),
            path: Some("src/widget.toy".into()),
            paths: None,
            scope: WireDiagnosticsScope::Project,
            page: WirePageRequest {
                limit: None,
                cursor: None,
            },
        },
    );
    check(
        "semantic_generated_text.request",
        &GeneratedTextRequest {
            workspace_id: WorkspaceId(WS).into(),
            path: "src/main.toy".into(),
            project: "src/app.toyproj".into(),
            generator: "ToyGen.Widgets".into(),
            hint_name: "Widget.g.toy".into(),
            revision: revision().into(),
        },
    );
    check(
        "semantic_hover.request",
        &HoverRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: WireFilePosition {
                path: "src/main.toy".into(),
                line: Some(4),
                column: Some(9),
                offset: None,
            },
        },
    );
    check(
        "semantic_implementations.request",
        &ImplementationsRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: WireFilePosition {
                path: "src/main.toy".into(),
                line: None,
                column: None,
                offset: Some(120),
            },
            page: WirePageRequest {
                limit: Some(3),
                cursor: Some(cursor_text()),
            },
        },
    );
    check(
        "semantic_call_hierarchy.request",
        &CallHierarchyRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: WireFilePosition {
                path: "src/main.toy".into(),
                line: Some(4),
                column: None,
                offset: None,
            },
            direction: WireCallDirection::Outgoing,
            page: WirePageRequest {
                limit: Some(1),
                cursor: None,
            },
        },
    );
    check(
        "semantic_prepare_rename.request",
        &PrepareRenameRequest {
            workspace_id: WorkspaceId(WS).into(),
            at: WireFilePosition {
                path: "src/widget.toy".into(),
                line: Some(1),
                column: Some(13),
                offset: None,
            },
            new_name: "Extent".into(),
        },
    );
    check(
        "edit_apply.request",
        &ApplyEditRequest {
            workspace_id: WorkspaceId(WS).into(),
            plan_id: EditPlanId(PLAN).into(),
        },
    );
    check(
        "anchor_create.request",
        &CreateAnchorRequest {
            workspace_id: WorkspaceId(WS).into(),
            target: WireAnchorTarget::Symbol {
                qualified_name: "Widget.render".into(),
                language: "toy".into(),
                path: Some("src/widget.toy".into()),
                ordinal: None,
            },
        },
    );
    check(
        "anchor_resolve.request",
        &ResolveAnchorsRequest {
            workspace_id: WorkspaceId(WS).into(),
            anchors: toy_anchors().iter().map(WireAnchor::from).collect(),
        },
    );
}

#[test]
fn lifecycle_response_fixtures_map_from_domain_values() {
    check("workspace_open.response", &OpenResponse::from(&opened()));
    check(
        "workspace_status.response",
        &StatusResponse::from(&status()),
    );
    check(
        "workspace_release.response",
        &ReleaseResponse { released: true },
    );
    check("workspace_index.response", &IndexResponse::from(&report()));
    check(
        "graph_search_symbols.response",
        &SearchSymbolsResponse::from(&answer()),
    );
    check(
        "graph_file_outline.response",
        &FileOutlineResponse::from(&outline_answer()),
    );
    check(
        "graph_index_coverage.response",
        &IndexCoverageResponse::from(&coverage_answer()),
    );
    check("graph_neighbors.response", &neighbors_response());
    check(
        "graph_symbol_source.response",
        &SymbolSourceResponse::from(&source_answer()),
    );
    check(
        "graph_search_text.response",
        &SearchTextResponse::from(&text_answer()),
    );
    check(
        "graph_rank_symbols.response",
        &RankSymbolsResponse::from(&rank_answer()),
    );
    check("graph_trace_paths.response", &trace_response());
    check("graph_change_impact.response", &impact_response());
    check(
        "graph_architecture.response",
        &ArchitectureResponse::from(&architecture_answer()),
    );
    check("graph_fan.response", &fan_response());
    check("graph_unreferenced.response", &unreferenced_response());
    check(
        "semantic_definition.response",
        &DefinitionResponse::from(&definition_answer()),
    );
    check(
        "semantic_references.response",
        &ReferencesResponse::from(&references_answer()),
    );
    check(
        "semantic_diagnostics.response",
        &DiagnosticsResponse::from(&diagnostics_answer()),
    );
    check(
        "semantic_generated_text.response",
        &GeneratedTextResponse::from(&generated_text_answer()),
    );
    check(
        "semantic_hover.response",
        &HoverResponse::from(&hover_answer()),
    );
    check(
        "semantic_implementations.response",
        &ImplementationsResponse::from(&references_answer()),
    );
    check(
        "semantic_call_hierarchy.response",
        &CallHierarchyResponse::from(&call_hierarchy_answer()),
    );
    check(
        "semantic_prepare_rename.response",
        &PrepareRenameResponse::from(&rename_answer()),
    );
    check(
        "workspace_list.request",
        &WorkspaceListRequest {
            limit: Some(20),
            cursor: workspace_page().next.map(Into::into),
        },
    );
    check(
        "workspace_list.response",
        &WorkspaceListResponse::from(&workspace_page()),
    );
    check(
        "maintenance.response",
        &MaintenanceResponse::from(&maintenance_status()),
    );
    check(
        "semantic_workers.request",
        &WorkersRequest {
            workspace_id: Some(WorkspaceId(WS).into()),
        },
    );
    check(
        "semantic_workers.response",
        &WorkersResponse::from(workers().as_slice()),
    );
    check(
        "semantic_restart_worker.request",
        &RestartWorkerRequest { worker: 1 },
    );
    check(
        "semantic_warm.request",
        &WarmRequest {
            workspace_id: WorkspaceId(WS).into(),
        },
    );
    check(
        "semantic_warm.response",
        &WarmResponse::from(&warm_report()),
    );
    check(
        "edit_apply.response",
        &ApplyEditResponse::from(&apply_outcome()),
    );
    let failed = IndexStatus {
        running: false,
        last: Some(Err(DomainError::Cancelled)),
        revision: None,
        counts: None,
        unwatched: Some("the checkout is on a remote volume".into()),
        progress: None,
    };
    check(
        "workspace_status.index_failed",
        &WireIndexStatus::from(&failed),
    );
    check(
        "anchor_create.response",
        &CreateAnchorResponse::from(&Answer {
            revision: revision(),
            provenance: toy_provenance(),
            coverage: Coverage::Complete,
            value: CreatedAnchor {
                anchor: toy_anchors().remove(0),
                location: render_location(),
                shared_by: 1,
            },
        }),
    );
    let mut changed = render_location();
    changed.symbol = None;
    // `Widget`'s body, grown by a line since the commit.
    changed.range = Some(ByteRange::new(114, 170).unwrap());
    changed.lines = Some(LineSpan {
        first: 12,
        last: 16,
    });
    check(
        "anchor_resolve.response",
        &ResolveAnchorsResponse::from(&Answer {
            revision: revision(),
            provenance: toy_provenance(),
            coverage: Coverage::Partial(vec![CoverageGap {
                reason: GapReason::Other,
                path: Some(WorkspacePath::new("src/draft.toy").unwrap()),
                detail: "anchor 2 (`src/draft.toy`): its text was never committed and is \
                         nowhere in its file now, so nothing says where it went"
                    .into(),
            }]),
            value: vec![
                AnchorStatus::Live(render_location()),
                AnchorStatus::Changed(changed),
                AnchorStatus::Unlocated,
                AnchorStatus::Gone,
            ],
        }),
    );
}

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// A symbol, a committed range, an uncommitted range and a file, as `anchor.create` made them.
fn toy_anchors() -> Vec<Anchor> {
    let anchor = |path: &str, target| Anchor {
        repository: RepositoryId(REPO),
        commit: CommitId(COMMIT.into()),
        path: WorkspacePath::new(path).unwrap(),
        target,
    };
    vec![
        anchor(
            "src/widget.toy",
            AnchorTarget::Symbol {
                name: "render".into(),
                qualified_name: "Widget.render".into(),
                language: LanguageId("toy".into()),
                ordinal: 0,
                hash: TextHash([0x5a; 32]),
            },
        ),
        anchor(
            "src/widget.toy",
            AnchorTarget::Range {
                range: ByteRange::new(114, 160).unwrap(),
                uncommitted: None,
                hash: TextHash([0x3c; 32]),
            },
        ),
        anchor(
            "src/draft.toy",
            AnchorTarget::Range {
                range: ByteRange::new(8, 20).unwrap(),
                uncommitted: Some(RangeShape {
                    column: 8,
                    lines: 0,
                    end_column: Some(20),
                }),
                hash: TextHash([0x7e; 32]),
            },
        ),
        anchor("README.md", AnchorTarget::File),
    ]
}

/// Where `Widget.render` is: its whole definition, with the symbol and its handle.
fn render_location() -> AnchorLocation {
    let render = symbol(
        "src/widget.toy",
        &["Widget"],
        "render",
        SymbolKind::Method,
        160,
    );
    AnchorLocation {
        path: WorkspacePath::new("src/widget.toy").unwrap(),
        range: Some(render.body),
        lines: Some(render.body_lines),
        symbol: Some(render),
    }
}

#[test]
fn status_lists_every_operation_with_reasons_only_when_unavailable() {
    let response = StatusResponse::from(&status());
    let caps = &response.languages[0].capabilities;
    assert_eq!(caps.len(), Operation::ALL.len());
    for cap in caps {
        assert_eq!(cap.available, cap.reason.is_none());
    }
}

/// One domain error per wire `data.code`, named by the code it maps to.
fn error_cases() -> Vec<(&'static str, DomainError)> {
    let ws = |n| WorkspaceId(n);
    vec![
        ("unknown_workspace", DomainError::UnknownWorkspace(ws(WS))),
        (
            "workspace_replaced",
            DomainError::WorkspaceReplaced {
                requested: ws(WS),
                current: Some(ws(0x4444)),
            },
        ),
        ("workspace_gone", DomainError::WorkspaceGone(ws(WS))),
        (
            "revision_expired",
            DomainError::RevisionExpired {
                requested: WorkspaceRevision {
                    workspace_id: ws(WS),
                    sequence: 7,
                },
                current: WorkspaceRevision {
                    workspace_id: ws(WS),
                    sequence: u64::MAX,
                },
            },
        ),
        (
            "wrong_scope",
            DomainError::WrongScope {
                expected: ws(WS),
                actual: ws(0x4444),
            },
        ),
        ("unknown_plan", DomainError::UnknownPlan(EditPlanId(PLAN))),
        (
            "plan_stale",
            DomainError::PlanStale {
                paths: vec![WorkspacePath::new("src/widget.toy").unwrap()],
                detail: "src/widget.toy changed since the plan was prepared".into(),
            },
        ),
        (
            "unavailable",
            DomainError::Unavailable {
                operation: Operation::References,
                reason: "toy backend not installed".into(),
            },
        ),
        (
            "ambiguous",
            DomainError::Ambiguous {
                alternatives: vec![
                    ProjectCandidate {
                        source_files: None,
                        key: "app".into(),
                        kind_label: "toy project".into(),
                        display_name: "App".into(),
                        anchor: Some(WorkspacePath::new("app/toy.proj").unwrap()),
                    },
                    ProjectCandidate {
                        source_files: None,
                        key: "lib".into(),
                        kind_label: "toy project".into(),
                        display_name: "Lib".into(),
                        anchor: None,
                    },
                ],
            },
        ),
        (
            "invalid_root",
            DomainError::InvalidRoot(ProbeError::NoCheckout {
                worktrees: vec![PathBuf::from(r"F:\work\toy-main")],
            }),
        ),
        (
            "invalid_argument",
            DomainError::InvalidArgument("limit must be positive".into()),
        ),
        (
            "no_symbol_at",
            DomainError::NoSymbolAt {
                path: WorkspacePath::new("src/widget.toy").unwrap(),
                line: 14,
                name: None,
                nearest: vec![
                    symbol(
                        "src/widget.toy",
                        &["Widget"],
                        "render",
                        SymbolKind::Method,
                        160,
                    ),
                    symbol("src/widget.toy", &[], "Widget", SymbolKind::Type, 120),
                ],
            },
        ),
        ("cancelled", DomainError::Cancelled),
        ("deadline_exceeded", DomainError::DeadlineExceeded),
        ("busy", DomainError::Busy("a queue is full".into())),
        (
            "over_budget",
            DomainError::OverBudget {
                requested_bytes: 64 * 1024 * 1024 * 1024,
                total_bytes: 8 * 1024 * 1024 * 1024,
            },
        ),
        (
            "store",
            DomainError::Store(StoreError::Corrupt(
                "workspace row 7 has unknown checkout kind 9".into(),
            )),
        ),
        (
            "io",
            DomainError::Io(r"access denied reading F:\work\toy-feature".into()),
        ),
        (
            "internal",
            DomainError::Internal("invariant violated".into()),
        ),
    ]
}

/// The JSON-RPC integer each `data.code` must travel with, written out independently of the
/// crate's mapping so the test can catch a wrong class.
fn expected_rpc_code(code: &str) -> i64 {
    match code {
        "parse_error" => -32700,
        "invalid_request" => -32600,
        "unknown_method" => -32601,
        "invalid_argument" => -32602,
        _ => -32000,
    }
}

fn to_json(wire: &WireError) -> Value {
    serde_json::to_value(wire).unwrap()
}

/// The `data.code` string of a serialized error.
fn code_of(wire: &WireError) -> String {
    to_json(wire)["data"]["code"].as_str().unwrap().to_owned()
}

/// The serialized `data` object.
fn data_of(wire: &WireError) -> Value {
    to_json(wire)["data"].clone()
}

#[test]
fn every_error_code_has_a_fixture() {
    let mut covered = BTreeSet::new();
    for (name, domain) in &error_cases() {
        let wire = WireError::from(domain);
        assert_eq!(code_of(&wire), *name, "data.code for {name}");
        check(&format!("error_{name}"), &wire);
        covered.insert(name.to_string());
    }
    let unknown_method = WireError::unknown_method("workspace.nope");
    check("error_unknown_method", &unknown_method);
    covered.insert(code_of(&unknown_method));
    let parse = WireError::parse_error("expected value at line 1 column 1");
    check("error_parse_error", &parse);
    covered.insert(code_of(&parse));
    let request = WireError::invalid_request("missing field `method`");
    check("error_invalid_request", &request);
    covered.insert(code_of(&request));
    check(
        "error_store_incompatible",
        &WireError::from(DomainError::Store(StoreError::Incompatible {
            found: 4,
            supported: 3,
        })),
    );
    check(
        "error_store_internal",
        &WireError::from(DomainError::Store(StoreError::Internal(
            "the write job ended without a result (it panicked)".into(),
        ))),
    );

    let declared: BTreeSet<String> = error_variants().into_iter().map(|(code, _)| code).collect();
    assert_eq!(
        covered, declared,
        "fixture cases versus codes in the schema"
    );

    // Every error fixture on disk is one of the cases above, so none is stale.
    let mut on_disk = BTreeSet::new();
    for entry in std::fs::read_dir(fixture_path("x").parent().unwrap()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if let Some(stem) = name
            .strip_prefix("error_")
            .and_then(|n| n.strip_suffix(".json"))
        {
            on_disk.insert(stem.to_owned());
        }
    }
    let mut expected = covered.clone();
    expected.insert("store_incompatible".into());
    expected.insert("store_internal".into());
    assert_eq!(on_disk, expected, "error fixtures on disk");
}

#[test]
fn every_error_is_a_json_rpc_error_object_with_typed_data_beside_its_code() {
    let mut wires: Vec<WireError> = error_cases()
        .iter()
        .map(|(_, domain)| WireError::from(domain))
        .collect();
    wires.push(WireError::unknown_method("workspace.nope"));
    wires.push(WireError::invalid_params("missing field `root`"));
    wires.push(WireError::parse_error("expected value"));
    wires.push(WireError::invalid_request("missing field `method`"));
    let mut classes = BTreeSet::new();
    for wire in &wires {
        let json = to_json(wire);
        let object = json.as_object().unwrap();
        let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
        assert_eq!(keys, BTreeSet::from(["code", "message", "data"]), "{json}");
        let code = code_of(wire);
        assert_eq!(
            json["code"].as_i64(),
            Some(expected_rpc_code(&code)),
            "integer of {code}"
        );
        assert_eq!(i64::from(wire.code()), expected_rpc_code(&code));
        assert!(json["message"].is_string());
        let data = json["data"].as_object().unwrap();
        assert!(!data.contains_key("data"), "nested data in {code}: {json}");
        // `data` is the standalone typed error, usable as MCP structured content.
        assert_eq!(serde_json::to_value(&wire.data).unwrap(), json["data"]);
        let alone: ErrorData = serde_json::from_value(json["data"].clone()).unwrap();
        assert_eq!(alone, wire.data);
        classes.insert(json["code"].as_i64().unwrap());
    }
    assert_eq!(
        classes,
        BTreeSet::from([
            i64::from(RPC_OPERATION_FAILED),
            i64::from(RPC_INVALID_PARAMS),
            i64::from(RPC_METHOD_NOT_FOUND),
            i64::from(RPC_PARSE_ERROR),
            i64::from(RPC_INVALID_REQUEST)
        ])
    );
    assert_eq!(
        (
            RPC_METHOD_NOT_FOUND,
            RPC_INVALID_PARAMS,
            RPC_OPERATION_FAILED
        ),
        (-32601, -32602, -32000)
    );
}

#[test]
fn error_fields_sit_beside_data_code() {
    let ws = WorkspaceIdStr(WorkspaceId(WS));
    let cases = [
        (
            DomainError::WorkspaceGone(WorkspaceId(WS)),
            json!({ "code": "workspace_gone", "workspace_id": ws }),
        ),
        (
            DomainError::InvalidRoot(ProbeError::NotFound),
            json!({ "code": "invalid_root", "reason": "not_found" }),
        ),
        (
            DomainError::Store(StoreError::BatchTooLarge { items: 1025 }),
            json!({ "code": "store", "kind": "batch_too_large", "items": 1025 }),
        ),
        (
            DomainError::Io("access denied".into()),
            json!({ "code": "io", "detail": "access denied" }),
        ),
        (DomainError::Cancelled, json!({ "code": "cancelled" })),
    ];
    for (domain, data) in cases {
        let wire = WireError::from(&domain);
        assert_eq!(data_of(&wire), data);
        assert_eq!(to_json(&wire)["code"], json!(-32000));
    }
}

#[test]
fn invalid_root_carries_each_sub_reason() {
    let reasons = [
        (ProbeError::NotAbsolute, "not_absolute"),
        (ProbeError::NotFound, "not_found"),
        (ProbeError::NotADirectory, "not_a_directory"),
        (ProbeError::NoCheckout { worktrees: vec![] }, "no_checkout"),
        (ProbeError::Io("denied".into()), "io"),
        (ProbeError::Git("bad".into()), "git"),
    ];
    for (probe, reason) in reasons {
        let wire = WireError::from(DomainError::InvalidRoot(probe));
        assert_eq!(code_of(&wire), "invalid_root");
        assert_eq!(data_of(&wire)["reason"], json!(reason));
        assert_eq!(wire.code(), RPC_OPERATION_FAILED);
        let back: WireError = serde_json::from_value(to_json(&wire)).unwrap();
        assert_eq!(back, wire);
    }
}

#[test]
fn an_interruption_has_one_wire_form_wherever_it_was_observed() {
    for (why, code) in [
        (Interruption::Cancelled, "cancelled"),
        (Interruption::DeadlineExceeded, "deadline_exceeded"),
    ] {
        let direct = WireError::from(DomainError::from(why));
        assert_eq!(code_of(&direct), code);
        assert_eq!(data_of(&direct), json!({ "code": code }));
        // Built directly, bypassing the contract's `From`, as a careless caller could.
        for observed in [
            DomainError::InvalidRoot(ProbeError::Interrupted(why)),
            DomainError::Store(StoreError::Interrupted(why)),
        ] {
            assert_eq!(WireError::from(&observed), direct, "{observed:?}");
        }
    }
    let busy = WireError::from(DomainError::Busy(
        crosscut_contracts::error::STORE_BUSY.into(),
    ));
    assert_eq!(
        data_of(&busy),
        json!({ "code": "busy", "detail": crosscut_contracts::error::STORE_BUSY })
    );
    assert_eq!(
        WireError::from(DomainError::Store(StoreError::Busy)),
        busy,
        "a full store queue is the service being busy"
    );
}

#[test]
fn store_failures_carry_each_kind_with_its_detail() {
    let kinds = [
        (
            StoreError::Constraint("missing repository".into()),
            json!({ "code": "store", "kind": "constraint", "detail": "missing repository" }),
        ),
        (
            StoreError::Corrupt("bad row".into()),
            json!({ "code": "store", "kind": "corrupt", "detail": "bad row" }),
        ),
        (
            StoreError::Incompatible {
                found: 9,
                supported: 2,
            },
            json!({ "code": "store", "kind": "incompatible", "found": 9, "supported": 2 }),
        ),
        (
            StoreError::Unrepresentable("unpaired surrogate".into()),
            json!({ "code": "store", "kind": "unrepresentable", "detail": "unpaired surrogate" }),
        ),
        (
            StoreError::BatchTooLarge { items: 4096 },
            json!({ "code": "store", "kind": "batch_too_large", "items": 4096 }),
        ),
        (
            StoreError::Io("disk full".into()),
            json!({ "code": "store", "kind": "io", "detail": "disk full" }),
        ),
        (
            StoreError::Internal("2 values for 1 parameter".into()),
            json!({ "code": "store", "kind": "internal", "detail": "2 values for 1 parameter" }),
        ),
    ];
    let declared: BTreeSet<String> = store_kinds();
    let mut seen = BTreeSet::new();
    for (error, data) in kinds {
        let wire = WireError::from(DomainError::Store(error));
        assert_eq!(code_of(&wire), "store");
        assert_eq!(data_of(&wire), data);
        assert_eq!(wire.code(), RPC_OPERATION_FAILED);
        let back: WireError = serde_json::from_value(to_json(&wire)).unwrap();
        assert_eq!(back, wire);
        seen.insert(data["kind"].as_str().unwrap().to_owned());
    }
    assert_eq!(seen, declared, "store kinds tested versus the schema");
}

#[test]
fn replaced_without_a_current_workspace_omits_it() {
    let wire = WireError::from(DomainError::WorkspaceReplaced {
        requested: WorkspaceId(WS),
        current: None,
    });
    assert_eq!(
        data_of(&wire),
        json!({ "code": "workspace_replaced", "workspace_id": WorkspaceIdStr(WorkspaceId(WS)) })
    );
}

#[test]
fn deserialization_rejects_a_mismatched_integer_or_data_for_another_code() {
    let ws = WorkspaceIdStr(WorkspaceId(WS));
    let valid = json!({
        "code": -32000,
        "message": "m",
        "data": { "code": "workspace_gone", "workspace_id": ws },
    });
    // Positive control: each rejection below differs from this in one place.
    assert!(serde_json::from_value::<WireError>(valid.clone()).is_ok());
    let with = |pointer: &str, value: Value| {
        let mut changed = valid.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        changed
    };
    let rejected = [
        ("integer of another class", with("/code", json!(-32601))),
        ("integer of the third class", with("/code", json!(-32602))),
        ("unlisted integer", with("/code", json!(-32603))),
        (
            "string code at the top",
            with("/code", json!("workspace_gone")),
        ),
        (
            "fields of another code",
            with(
                "/data",
                json!({ "code": "workspace_gone", "expected": ws, "actual": ws }),
            ),
        ),
        (
            "store data without a kind",
            with("/data", json!({ "code": "store", "reason": "not_found" })),
        ),
        (
            "invalid root data with a store kind",
            with(
                "/data",
                json!({ "code": "invalid_root", "kind": "corrupt", "detail": "x" }),
            ),
        ),
        (
            "the old interrupted reason",
            with(
                "/data",
                json!({ "code": "invalid_root", "reason": "interrupted" }),
            ),
        ),
        (
            "the old busy store kind",
            with("/data", json!({ "code": "store", "kind": "busy" })),
        ),
        (
            "nested data",
            with(
                "/data",
                json!({ "code": "workspace_gone", "data": { "workspace_id": ws } }),
            ),
        ),
        (
            "unknown code",
            with("/data", json!({ "code": "no_such_code" })),
        ),
        (
            "over budget without a field",
            with(
                "/data",
                json!({ "code": "over_budget", "requested_bytes": 5 }),
            ),
        ),
        (
            "over budget with a negative number",
            with(
                "/data",
                json!({ "code": "over_budget", "requested_bytes": -1, "total_bytes": 5 }),
            ),
        ),
        ("missing data", {
            let mut changed = valid.clone();
            changed.as_object_mut().unwrap().remove("data");
            changed
        }),
    ];
    for (label, value) in rejected {
        assert!(
            serde_json::from_value::<WireError>(value.clone()).is_err(),
            "{label} was accepted: {value}"
        );
    }
    // Each class rejects an integer of another class, in both directions.
    let method = to_json(&WireError::unknown_method("x"));
    let params = to_json(&WireError::invalid_params("x"));
    for (mut value, wrong) in [(method, -32000), (params, -32000)] {
        assert!(serde_json::from_value::<WireError>(value.clone()).is_ok());
        value["code"] = json!(wrong);
        assert!(serde_json::from_value::<WireError>(value).is_err());
    }
}

/// Every client's generated types state the hash of the schema they came from, so a schema
/// blessed without regenerating them fails here, in the ordinary check, not only in a client's
/// own toolchain. Files are found by their stamp, so a client in any language is held to it.
#[test]
fn the_direct_clients_generated_types_match_the_schema() {
    const STAMP: &str = "// Schema fnv1a64: ";
    fn visit(dir: &Path, found: &mut Vec<(std::path::PathBuf, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some("node_modules") {
                    visit(&path, found);
                }
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                // A stamp is 16 hex digits; the generator's own template for it is not one.
                let stamp = text.lines().find_map(|line| {
                    let stated = line.strip_prefix(STAMP)?.trim();
                    (stated.len() == 16 && stated.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| stated.to_owned())
                });
                if let Some(stated) = stamp {
                    found.push((path.clone(), stated));
                }
            }
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema = std::fs::read_to_string(manifest.join("contract/wire.schema.json")).unwrap();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in schema.replace("\r\n", "\n").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut found = Vec::new();
    visit(&manifest.join("../../clients"), &mut found);
    assert!(!found.is_empty(), "no client states a schema hash");
    for (file, stated) in found {
        assert_eq!(
            stated,
            format!("{hash:016x}"),
            "{} is stale; run its client's generate script",
            file.display()
        );
    }
}

/// State directories other clients must resolve identically from the same environment.
#[test]
fn state_dirs_match_the_shared_fixture() {
    // (CROSSCUT_HOME, LOCALAPPDATA)
    let cases: [(Option<&str>, Option<&str>); 13] = [
        (Some(r"D:\cc"), Some(r"C:\Users\a\AppData\Local")),
        (Some("D:/cc/"), None),
        (Some(r"\\server\share\cc"), None),
        (Some(r"\\?\D:\cc"), None),
        (Some(r"\temp\cc"), None),
        (Some("relative"), None),
        (Some("C:relative"), None),
        (Some(""), Some(r"C:\Users\a\AppData\Local")),
        (None, Some(r"C:\Users\a\..\b\AppData\Local")),
        (None, Some(r"C:\Users\a\AppData\Local\")),
        (None, Some(r"C:\x\\y")),
        (None, Some("C:/Users/a/AppData/Local")),
        (None, None),
    ];
    let actual: Vec<Value> = cases
        .iter()
        .map(|(home, local)| {
            let resolved = endpoint::state_dir_from(home.map(Into::into), local.map(Into::into));
            json!({
                "crosscut_home": home,
                "local_app_data": local,
                "state_dir": resolved.ok().map(|dir| dir.to_string_lossy().into_owned()),
            })
        })
        .collect();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/state_dirs.json");
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        let text = serde_json::to_string_pretty(&actual).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
    }
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(Value::from(actual), expected);
}

/// Pipe names other clients must derive identically from the same state directories.
#[test]
fn pipe_names_match_the_shared_fixture() {
    let dirs = [
        r"C:\Users\Toy\AppData\Local\crosscut",
        r"c:/users/toy/appdata/local/CROSSCUT/",
        r"C:\Users\Zoë Åström\AppData\Local\crosscut",
        r"\\server\share\crosscut\\",
        r"D:\x",
        // A final sigma and a dotted capital I, where lowercasing rules differ most.
        r"C:\Users\ΟΔΟΣ x\crosscut",
        r"C:\Users\İstanbul\crosscut",
    ];
    let actual: Vec<Value> = dirs
        .iter()
        .map(|dir| json!({"state_dir": dir, "pipe": endpoint::pipe_name(Path::new(dir))}))
        .collect();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/pipe_names.json");
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        let text = serde_json::to_string_pretty(&actual).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
    }
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(Value::from(actual), expected);
    // Case and separator style do not change the name; the first two name one directory.
    assert_eq!(expected[0]["pipe"], expected[1]["pipe"]);
    assert_ne!(expected[0]["pipe"], expected[2]["pipe"]);
}

/// The schema other clients generate their types from, checked in under `contract/`.
#[test]
fn the_checked_in_wire_schema_is_current_and_lists_every_operation() {
    let actual = wire_schema();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/wire.schema.json");
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&actual).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
    }
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing {}: {e}; run with CROSSCUT_BLESS=1", path.display()));
    let expected: Value = serde_json::from_str(&text).unwrap();
    assert!(
        actual == expected,
        "{} is stale; rerun with CROSSCUT_BLESS=1 and regenerate the direct client's types",
        path.display()
    );
    let methods: Vec<_> = actual["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|operation| operation["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            METHOD_OPEN,
            METHOD_STATUS,
            METHOD_RELEASE,
            METHOD_INDEX,
            METHOD_SEARCH_SYMBOLS,
            METHOD_FILE_OUTLINE,
            METHOD_INDEX_COVERAGE,
            METHOD_NEIGHBORS,
            METHOD_TRACE_PATHS,
            METHOD_CHANGE_IMPACT,
            METHOD_ARCHITECTURE,
            METHOD_FAN,
            METHOD_UNREFERENCED,
            METHOD_SYMBOL_SOURCE,
            METHOD_SEARCH_TEXT,
            METHOD_RANK_SYMBOLS,
            METHOD_DEFINITION,
            METHOD_REFERENCES,
            METHOD_DIAGNOSTICS,
            METHOD_GENERATED_TEXT,
            METHOD_HOVER,
            METHOD_IMPLEMENTATIONS,
            METHOD_CALL_HIERARCHY,
            METHOD_PREPARE_RENAME,
            METHOD_APPLY_EDIT,
            METHOD_CREATE_ANCHOR,
            METHOD_RESOLVE_ANCHORS,
        ]
    );
    assert_eq!(actual["protocol"], json!(PROTOCOL_VERSION));
    // Every reference resolves inside the one document.
    let text = actual.to_string();
    for reference in text.split("\"$ref\":\"#/$defs/").skip(1) {
        let name = &reference[..reference.find('"').unwrap()];
        assert!(
            actual["$defs"].get(name).is_some(),
            "dangling reference {name}"
        );
    }
}

#[test]
fn schemas_generate_for_every_wire_type() {
    let schemas = [
        serde_json::to_value(schema_for!(Preamble)).unwrap(),
        serde_json::to_value(schema_for!(OpenRequest)).unwrap(),
        serde_json::to_value(schema_for!(OpenResponse)).unwrap(),
        serde_json::to_value(schema_for!(StatusRequest)).unwrap(),
        serde_json::to_value(schema_for!(StatusResponse)).unwrap(),
        serde_json::to_value(schema_for!(ReleaseRequest)).unwrap(),
        serde_json::to_value(schema_for!(ReleaseResponse)).unwrap(),
        serde_json::to_value(schema_for!(WireError)).unwrap(),
        serde_json::to_value(schema_for!(ErrorData)).unwrap(),
    ];
    let open = &schemas[2];
    let text = open.to_string();
    assert!(
        text.contains("^ws_[0-9a-f]{32}$"),
        "id pattern missing: {text}"
    );
    assert!(text.contains("attachment_id"));
    let error = &schemas[7];
    assert_eq!(error["properties"]["code"]["type"], json!("integer"));
    assert_eq!(
        error["properties"]["data"]["$ref"],
        json!("#/$defs/ErrorData")
    );
    assert_eq!(error["additionalProperties"], json!(false));
}

/// Each `code` the `ErrorData` schema declares, with that variant's schema.
fn error_variants() -> Vec<(String, Value)> {
    let root = serde_json::to_value(schema_for!(ErrorData)).unwrap();
    let variants = root["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("error data schema has no oneOf over codes: {root:#}"));
    variants
        .iter()
        .map(|variant| {
            let code = variant["properties"]["code"]["const"]
                .as_str()
                .unwrap_or_else(|| panic!("variant without a constant code: {variant:#}"))
                .to_owned();
            assert!(
                variant["required"]
                    .as_array()
                    .is_some_and(|r| r.contains(&json!("code"))),
                "code of {code} is optional"
            );
            (code, variant.clone())
        })
        .collect()
}

/// The `kind` values the `store` variant declares.
fn store_kinds() -> BTreeSet<String> {
    let (_, store) = error_variants()
        .into_iter()
        .find(|(code, _)| code == "store")
        .unwrap();
    store["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| {
            kind["properties"]["kind"]["const"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

/// Follows a local `$ref` into `$defs`.
fn resolve(root: &Value, schema: &Value) -> Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            let name = reference
                .strip_prefix("#/$defs/")
                .unwrap_or_else(|| panic!("non-local reference {reference}"));
            resolve(root, &root["$defs"][name])
        }
        None => schema.clone(),
    }
}

/// Records each path inside `schema` that accepts any JSON value, or any object or array.
fn unconstrained(root: &Value, schema: &Value, at: &str, found: &mut Vec<String>) {
    let schema = resolve(root, schema);
    let Some(object) = schema.as_object() else {
        // `true` accepts anything; `false` accepts nothing.
        if schema != json!(false) {
            found.push(at.to_owned());
        }
        return;
    };
    let mut constrained = object.contains_key("const") || object.contains_key("enum");
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = object.get(key).and_then(Value::as_array) {
            constrained = true;
            for (i, branch) in branches.iter().enumerate() {
                unconstrained(root, branch, &format!("{at}/{key}/{i}"), found);
            }
        }
    }
    // `type` is one name, or a list such as `["string", "null"]` for an optional scalar.
    if object.get("type").is_some_and(Value::is_array) {
        constrained = true;
    }
    match object.get("type").and_then(Value::as_str) {
        Some("object") => {
            let properties = object.get("properties").and_then(Value::as_object);
            if properties.is_none_or(|p| p.is_empty()) && !constrained {
                found.push(at.to_owned());
            }
            for (name, property) in properties.into_iter().flatten() {
                unconstrained(root, property, &format!("{at}/{name}"), found);
            }
            if let Some(extra) = object.get("additionalProperties")
                && extra != &json!(false)
            {
                unconstrained(root, extra, &format!("{at}/additionalProperties"), found);
            }
        }
        Some("array") => match object.get("items") {
            Some(items) => unconstrained(root, items, &format!("{at}/items"), found),
            None => found.push(format!("{at}/items")),
        },
        Some(_) => {}
        None if constrained => {}
        None => found.push(at.to_owned()),
    }
}

#[test]
fn every_error_code_with_data_has_a_fully_typed_data_schema() {
    let root = serde_json::to_value(schema_for!(WireError)).unwrap();
    let mut found = Vec::new();
    // The whole error object, `data` and every variant beneath it included.
    unconstrained(&root, &root, "error", &mut found);
    assert!(found.is_empty(), "untyped error schema at {found:?}");

    // The standalone `data` schema, variant by variant.
    let data_root = serde_json::to_value(schema_for!(ErrorData)).unwrap();
    let variants = error_variants();
    for (code, variant) in &variants {
        unconstrained(&data_root, variant, code, &mut found);
    }
    assert!(found.is_empty(), "untyped error data at {found:?}");
    // The walk reached every variant: there is one per code.
    assert_eq!(variants.len(), error_cases().len() + 3);
}

#[test]
fn the_untyped_data_check_rejects_free_form_schemas() {
    let root = json!({ "$defs": { "Loose": true } });
    for (schema, label) in [
        (json!(true), "anything"),
        (json!({}), "empty schema"),
        (
            json!({ "description": "free form" }),
            "described but untyped",
        ),
        (json!({ "type": "object" }), "any object"),
        (
            json!({ "type": "object", "additionalProperties": true }),
            "open map",
        ),
        (json!({ "type": "array" }), "untyped items"),
        (
            json!({ "type": "object", "properties": { "x": { "$ref": "#/$defs/Loose" } } }),
            "untyped field behind a reference",
        ),
        (
            json!({ "oneOf": [
                { "type": "object", "properties": { "code": { "const": "a" } } },
                { "type": "object", "properties": { "code": { "const": "b" }, "data": {} } }
            ] }),
            "untyped field in one variant of a tagged union",
        ),
    ] {
        let mut found = Vec::new();
        unconstrained(&root, &schema, label, &mut found);
        assert!(!found.is_empty(), "{label} passed the check");
    }
}

// --- the generated schema accepts exactly what serde writes ---

fn json_type_matches(name: &str, value: &Value) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        other => panic!("unknown JSON type {other}"),
    }
}

/// Validates `value` against the subset of JSON Schema that `schemars` emits for this crate.
/// An unknown keyword panics, so a schema feature it does not check cannot pass silently.
/// `pattern` and `format` are annotations here; the ID codecs' own tests cover the patterns.
fn validate(root: &Value, schema: &Value, value: &Value, at: &str, errors: &mut Vec<String>) {
    let object = match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => return errors.push(format!("{at}: schema false")),
        Value::Object(object) => object,
        other => panic!("not a schema at {at}: {other}"),
    };
    for (keyword, rule) in object {
        match keyword.as_str() {
            // `default` annotates; a value it fills in is checked as given.
            "$schema" | "$defs" | "title" | "description" | "pattern" | "format" | "default" => {}
            "$ref" => validate(root, &resolve(root, schema), value, at, errors),
            "type" => {
                let ok = match rule {
                    Value::String(name) => json_type_matches(name, value),
                    Value::Array(names) => names
                        .iter()
                        .any(|n| json_type_matches(n.as_str().unwrap(), value)),
                    other => panic!("bad type {other}"),
                };
                if !ok {
                    errors.push(format!("{at}: expected type {rule}, got {value}"));
                }
            }
            "const" if value != rule => errors.push(format!("{at}: expected {rule}, got {value}")),
            "const" => {}
            "enum" if !rule.as_array().unwrap().contains(value) => {
                errors.push(format!("{at}: {value} not in {rule}"))
            }
            "enum" => {}
            "minimum" => {
                if let Some(n) = value.as_f64()
                    && n < rule.as_f64().unwrap()
                {
                    errors.push(format!("{at}: {n} below {rule}"));
                }
            }
            "properties" => {
                if let Some(fields) = value.as_object() {
                    for (name, property) in rule.as_object().unwrap() {
                        if let Some(field) = fields.get(name) {
                            validate(root, property, field, &format!("{at}/{name}"), errors);
                        }
                    }
                }
            }
            "required" => {
                if let Some(fields) = value.as_object() {
                    for name in rule.as_array().unwrap() {
                        if !fields.contains_key(name.as_str().unwrap()) {
                            errors.push(format!("{at}: missing {name}"));
                        }
                    }
                }
            }
            "additionalProperties" => {
                if let Some(fields) = value.as_object() {
                    let declared = object.get("properties").and_then(Value::as_object);
                    for (name, field) in fields {
                        if !declared.is_some_and(|d| d.contains_key(name)) {
                            validate(root, rule, field, &format!("{at}/{name}"), errors);
                        }
                    }
                }
            }
            "items" => {
                if let Some(items) = value.as_array() {
                    for (i, item) in items.iter().enumerate() {
                        validate(root, rule, item, &format!("{at}/{i}"), errors);
                    }
                }
            }
            "oneOf" | "anyOf" | "allOf" => {
                let branches = rule.as_array().unwrap();
                let passing = branches
                    .iter()
                    .filter(|branch| {
                        let mut inner = Vec::new();
                        validate(root, branch, value, at, &mut inner);
                        inner.is_empty()
                    })
                    .count();
                let ok = match keyword.as_str() {
                    "oneOf" => passing == 1,
                    "anyOf" => passing >= 1,
                    _ => passing == branches.len(),
                };
                if !ok {
                    errors.push(format!(
                        "{at}: {passing} of {} {keyword} branches match {value}",
                        branches.len()
                    ));
                }
            }
            other => panic!("validator does not know keyword {other} at {at}"),
        }
    }
}

fn schema_errors(schema: &Value, value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate(schema, schema, value, "", &mut errors);
    errors
}

#[test]
fn every_fixture_validates_against_its_generated_schema() {
    let error = serde_json::to_value(schema_for!(WireError)).unwrap();
    let data = serde_json::to_value(schema_for!(ErrorData)).unwrap();
    let typed = [
        (
            "preamble",
            serde_json::to_value(schema_for!(Preamble)).unwrap(),
        ),
        (
            "preamble_reply.refused",
            serde_json::to_value(schema_for!(PreambleReply)).unwrap(),
        ),
        (
            "daemon_status.response",
            serde_json::to_value(schema_for!(DaemonStatus)).unwrap(),
        ),
        (
            "daemon_usage.response",
            serde_json::to_value(schema_for!(DaemonUsage)).unwrap(),
        ),
        (
            "workspace_open.request",
            serde_json::to_value(schema_for!(OpenRequest)).unwrap(),
        ),
        (
            "workspace_open.response",
            serde_json::to_value(schema_for!(OpenResponse)).unwrap(),
        ),
        (
            "workspace_status.request",
            serde_json::to_value(schema_for!(StatusRequest)).unwrap(),
        ),
        (
            "workspace_status.response",
            serde_json::to_value(schema_for!(StatusResponse)).unwrap(),
        ),
        (
            "workspace_release.request",
            serde_json::to_value(schema_for!(ReleaseRequest)).unwrap(),
        ),
        (
            "workspace_release.response",
            serde_json::to_value(schema_for!(ReleaseResponse)).unwrap(),
        ),
        (
            "workspace_index.request",
            serde_json::to_value(schema_for!(IndexRequest)).unwrap(),
        ),
        (
            "workspace_index.response",
            serde_json::to_value(schema_for!(IndexResponse)).unwrap(),
        ),
        (
            "workspace_status.index_failed",
            serde_json::to_value(schema_for!(WireIndexStatus)).unwrap(),
        ),
        (
            "graph_search_symbols.request",
            serde_json::to_value(schema_for!(SearchSymbolsRequest)).unwrap(),
        ),
        (
            "graph_search_symbols.response",
            serde_json::to_value(schema_for!(SearchSymbolsResponse)).unwrap(),
        ),
        (
            "graph_file_outline.request",
            serde_json::to_value(schema_for!(FileOutlineRequest)).unwrap(),
        ),
        (
            "graph_symbol_source.request",
            serde_json::to_value(schema_for!(SymbolSourceRequest)).unwrap(),
        ),
        (
            "graph_symbol_source.response",
            serde_json::to_value(schema_for!(SymbolSourceResponse)).unwrap(),
        ),
        (
            "graph_search_text.request",
            serde_json::to_value(schema_for!(SearchTextRequest)).unwrap(),
        ),
        (
            "graph_search_text.response",
            serde_json::to_value(schema_for!(SearchTextResponse)).unwrap(),
        ),
        (
            "graph_rank_symbols.request",
            serde_json::to_value(schema_for!(RankSymbolsRequest)).unwrap(),
        ),
        (
            "graph_rank_symbols.response",
            serde_json::to_value(schema_for!(RankSymbolsResponse)).unwrap(),
        ),
        (
            "graph_file_outline.response",
            serde_json::to_value(schema_for!(FileOutlineResponse)).unwrap(),
        ),
        (
            "graph_index_coverage.request",
            serde_json::to_value(schema_for!(IndexCoverageRequest)).unwrap(),
        ),
        (
            "graph_index_coverage.response",
            serde_json::to_value(schema_for!(IndexCoverageResponse)).unwrap(),
        ),
        (
            "graph_neighbors.request",
            serde_json::to_value(schema_for!(NeighborsRequest)).unwrap(),
        ),
        (
            "graph_neighbors.response",
            serde_json::to_value(schema_for!(NeighborsResponse)).unwrap(),
        ),
        (
            "graph_trace_paths.request",
            serde_json::to_value(schema_for!(TracePathsRequest)).unwrap(),
        ),
        (
            "graph_trace_paths.response",
            serde_json::to_value(schema_for!(TracePathsResponse)).unwrap(),
        ),
        (
            "graph_change_impact.request",
            serde_json::to_value(schema_for!(ChangeImpactRequest)).unwrap(),
        ),
        (
            "graph_change_impact.response",
            serde_json::to_value(schema_for!(ChangeImpactResponse)).unwrap(),
        ),
        (
            "graph_architecture.request",
            serde_json::to_value(schema_for!(ArchitectureRequest)).unwrap(),
        ),
        (
            "graph_architecture.response",
            serde_json::to_value(schema_for!(ArchitectureResponse)).unwrap(),
        ),
        (
            "graph_fan.request",
            serde_json::to_value(schema_for!(FanRequest)).unwrap(),
        ),
        (
            "graph_fan.response",
            serde_json::to_value(schema_for!(FanResponse)).unwrap(),
        ),
        (
            "graph_unreferenced.request",
            serde_json::to_value(schema_for!(UnreferencedRequest)).unwrap(),
        ),
        (
            "graph_unreferenced.response",
            serde_json::to_value(schema_for!(UnreferencedResponse)).unwrap(),
        ),
        (
            "semantic_definition.request",
            serde_json::to_value(schema_for!(DefinitionRequest)).unwrap(),
        ),
        (
            "semantic_definition.response",
            serde_json::to_value(schema_for!(DefinitionResponse)).unwrap(),
        ),
        (
            "semantic_references.request",
            serde_json::to_value(schema_for!(ReferencesRequest)).unwrap(),
        ),
        (
            "semantic_references.response",
            serde_json::to_value(schema_for!(ReferencesResponse)).unwrap(),
        ),
        (
            "semantic_diagnostics.request",
            serde_json::to_value(schema_for!(DiagnosticsRequest)).unwrap(),
        ),
        (
            "semantic_diagnostics.response",
            serde_json::to_value(schema_for!(DiagnosticsResponse)).unwrap(),
        ),
        (
            "semantic_generated_text.request",
            serde_json::to_value(schema_for!(GeneratedTextRequest)).unwrap(),
        ),
        (
            "semantic_generated_text.response",
            serde_json::to_value(schema_for!(GeneratedTextResponse)).unwrap(),
        ),
        (
            "semantic_hover.request",
            serde_json::to_value(schema_for!(HoverRequest)).unwrap(),
        ),
        (
            "semantic_hover.response",
            serde_json::to_value(schema_for!(HoverResponse)).unwrap(),
        ),
        (
            "semantic_implementations.request",
            serde_json::to_value(schema_for!(ImplementationsRequest)).unwrap(),
        ),
        (
            "semantic_implementations.response",
            serde_json::to_value(schema_for!(ImplementationsResponse)).unwrap(),
        ),
        (
            "semantic_call_hierarchy.request",
            serde_json::to_value(schema_for!(CallHierarchyRequest)).unwrap(),
        ),
        (
            "semantic_call_hierarchy.response",
            serde_json::to_value(schema_for!(CallHierarchyResponse)).unwrap(),
        ),
        (
            "semantic_prepare_rename.request",
            serde_json::to_value(schema_for!(PrepareRenameRequest)).unwrap(),
        ),
        (
            "semantic_prepare_rename.response",
            serde_json::to_value(schema_for!(PrepareRenameResponse)).unwrap(),
        ),
        (
            "edit_apply.request",
            serde_json::to_value(schema_for!(ApplyEditRequest)).unwrap(),
        ),
        (
            "edit_apply.response",
            serde_json::to_value(schema_for!(ApplyEditResponse)).unwrap(),
        ),
        (
            "workspace_list.request",
            serde_json::to_value(schema_for!(WorkspaceListRequest)).unwrap(),
        ),
        (
            "workspace_list.response",
            serde_json::to_value(schema_for!(WorkspaceListResponse)).unwrap(),
        ),
        (
            "preamble.replace",
            serde_json::to_value(schema_for!(Preamble)).unwrap(),
        ),
        (
            "preamble_reply.replaced",
            serde_json::to_value(schema_for!(PreambleReply)).unwrap(),
        ),
        (
            "daemon_connections.response",
            serde_json::to_value(schema_for!(DaemonConnections)).unwrap(),
        ),
        (
            "daemon_log.request",
            serde_json::to_value(schema_for!(DaemonLogRequest)).unwrap(),
        ),
        (
            "daemon_log.response",
            serde_json::to_value(schema_for!(DaemonLog)).unwrap(),
        ),
        (
            "daemon_config.response",
            serde_json::to_value(schema_for!(DaemonConfig)).unwrap(),
        ),
        (
            "notification_changed.index",
            serde_json::to_value(schema_for!(WireChange)).unwrap(),
        ),
        (
            "notification_changed.lagged",
            serde_json::to_value(schema_for!(WireChange)).unwrap(),
        ),
        (
            "maintenance.response",
            serde_json::to_value(schema_for!(MaintenanceResponse)).unwrap(),
        ),
        (
            "semantic_workers.request",
            serde_json::to_value(schema_for!(WorkersRequest)).unwrap(),
        ),
        (
            "semantic_workers.response",
            serde_json::to_value(schema_for!(WorkersResponse)).unwrap(),
        ),
        (
            "semantic_restart_worker.request",
            serde_json::to_value(schema_for!(RestartWorkerRequest)).unwrap(),
        ),
        (
            "semantic_warm.request",
            serde_json::to_value(schema_for!(WarmRequest)).unwrap(),
        ),
        (
            "semantic_warm.response",
            serde_json::to_value(schema_for!(WarmResponse)).unwrap(),
        ),
        (
            "anchor_create.request",
            serde_json::to_value(schema_for!(CreateAnchorRequest)).unwrap(),
        ),
        (
            "anchor_create.response",
            serde_json::to_value(schema_for!(CreateAnchorResponse)).unwrap(),
        ),
        (
            "anchor_resolve.request",
            serde_json::to_value(schema_for!(ResolveAnchorsRequest)).unwrap(),
        ),
        (
            "anchor_resolve.response",
            serde_json::to_value(schema_for!(ResolveAnchorsResponse)).unwrap(),
        ),
    ];
    let mut checked = 0;
    for entry in std::fs::read_dir(fixture_path("x").parent().unwrap()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if name.starts_with("error_") {
            assert_eq!(
                schema_errors(&error, &value),
                Vec::<String>::new(),
                "{name}"
            );
            assert_eq!(
                schema_errors(&data, &value["data"]),
                Vec::<String>::new(),
                "data of {name}"
            );
        } else {
            let (_, schema) = typed
                .iter()
                .find(|(fixture, _)| *fixture == name)
                .unwrap_or_else(|| panic!("no schema for fixture {name}"));
            assert_eq!(
                schema_errors(schema, &value),
                Vec::<String>::new(),
                "{name}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, typed.len() + error_cases().len() + 5);
}

#[test]
fn the_schema_validator_rejects_values_the_schema_forbids() {
    let error = serde_json::to_value(schema_for!(WireError)).unwrap();
    let ws = WorkspaceIdStr(WorkspaceId(WS));
    let valid = to_json(&WireError::from(DomainError::WorkspaceGone(WorkspaceId(
        WS,
    ))));
    assert!(schema_errors(&error, &valid).is_empty());
    let with = |pointer: &str, value: Value| {
        let mut changed = valid.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        changed
    };
    for (label, value) in [
        ("string code", with("/code", json!("workspace_gone"))),
        ("unlisted integer", with("/code", json!(-32603))),
        (
            "missing field",
            with("/data", json!({ "code": "workspace_gone" })),
        ),
        (
            "extra field",
            with(
                "/data",
                json!({ "code": "workspace_gone", "workspace_id": ws, "x": 1 }),
            ),
        ),
        (
            "nested data",
            with(
                "/data",
                json!({ "code": "workspace_gone", "data": { "workspace_id": ws } }),
            ),
        ),
        (
            "store data without a kind",
            with("/data", json!({ "code": "store", "reason": "not_found" })),
        ),
        (
            "over budget without a field",
            with(
                "/data",
                json!({ "code": "over_budget", "requested_bytes": 5 }),
            ),
        ),
        (
            "over budget with a negative number",
            with(
                "/data",
                json!({ "code": "over_budget", "requested_bytes": -1, "total_bytes": 5 }),
            ),
        ),
        (
            "negative batch size",
            with(
                "/data",
                json!({ "code": "store", "kind": "batch_too_large", "items": -1 }),
            ),
        ),
        (
            "unknown code",
            with("/data", json!({ "code": "no_such_code" })),
        ),
        ("extra top-level field", {
            let mut changed = valid.clone();
            changed["extra"] = json!(1);
            changed
        }),
    ] {
        assert!(
            !schema_errors(&error, &value).is_empty(),
            "{label} passed the schema: {value}"
        );
    }
}

// --- dispatch against a lifecycle double ---

/// What dispatch answers for each graph answer holding inferred items, where the `toy`
/// language has a compiler-backed provider.
fn neighbors_response() -> NeighborsResponse {
    NeighborsResponse {
        resolve_with: vec![WireResolver::Definition],
        ..NeighborsResponse::from(&neighbors_answer())
    }
}

fn trace_response() -> TracePathsResponse {
    TracePathsResponse {
        resolve_with: vec![WireResolver::Definition],
        ..TracePathsResponse::from(&trace_answer())
    }
}

fn impact_response() -> ChangeImpactResponse {
    ChangeImpactResponse {
        resolve_with: vec![WireResolver::References],
        ..ChangeImpactResponse::from(&impact_answer())
    }
}

fn fan_response() -> FanResponse {
    FanResponse {
        resolve_with: vec![WireResolver::References, WireResolver::Definition],
        ..FanResponse::from(&fan_answer())
    }
}

fn unreferenced_response() -> UnreferencedResponse {
    UnreferencedResponse {
        resolve_with: vec![WireResolver::References],
        ..UnreferencedResponse::from(&unreferenced_answer())
    }
}

/// Follows the [`WorkspaceLifecycle`] contract for one registered workspace, `WS`, with one
/// live attachment, `ATT`.
#[derive(Default)]
struct Fake {
    /// Whether no compiler-backed provider serves the `toy` language.
    no_compiler: bool,
    /// Connection, path and request deadline of each `open`.
    calls: Mutex<Vec<(ConnectionId, String, Option<Instant>)>>,
    /// Request deadline of each `status`.
    status_deadlines: Mutex<Vec<Option<Instant>>>,
    /// Request deadline of each `index`.
    index_deadlines: Mutex<Vec<Option<Instant>>>,
    /// Calls of `connect`, `disconnect` and `maintain`, none of which a client may reach.
    transport_calls: Mutex<Vec<&'static str>>,
    /// Cursor and limit of each `workspaces`.
    listings: Mutex<Vec<(Option<WorkspaceCursor>, u32)>>,
    /// Workspace and query of each `search_symbols`.
    searches: Mutex<Vec<(WorkspaceId, SymbolQuery)>>,
    neighbors: Mutex<Vec<(WorkspaceId, NeighborQuery)>>,
    traces: Mutex<Vec<(WorkspaceId, TraceQuery)>>,
    impacts: Mutex<Vec<(WorkspaceId, ImpactQuery)>>,
    architectures: Mutex<Vec<(WorkspaceId, ArchitectureQuery)>>,
    fans: Mutex<Vec<(WorkspaceId, FanQuery)>>,
    unreferenced: Mutex<Vec<(WorkspaceId, UnreferencedQuery)>>,
    /// Workspace, path and page of each `file_outline`.
    outlines: Mutex<Vec<(WorkspaceId, WorkspacePath, PageRequest)>>,
    /// Workspace, directory and page of each `coverage`.
    coverages: Mutex<Vec<(WorkspaceId, Option<WorkspacePath>, PageRequest)>>,
    sources: Mutex<Vec<(WorkspaceId, SymbolRef)>>,
    /// Each source call's `full`.
    source_full: Mutex<Vec<bool>>,
    texts: Mutex<Vec<(WorkspaceId, TextQuery)>>,
    ranks: Mutex<Vec<(WorkspaceId, RankQuery)>>,
    /// Workspace and query of each `definition`.
    definitions: Mutex<Vec<(WorkspaceId, DefinitionQuery)>>,
    references: Mutex<Vec<(WorkspaceId, ReferencesQuery)>>,
    diagnostics: Mutex<Vec<(WorkspaceId, DiagnosticsQuery)>>,
    generated: Mutex<Vec<(WorkspaceId, GeneratedTextQuery)>>,
    hovers: Mutex<Vec<(WorkspaceId, HoverQuery)>>,
    implementations: Mutex<Vec<(WorkspaceId, ImplementationsQuery)>>,
    calls_asked: Mutex<Vec<(WorkspaceId, CallHierarchyQuery)>>,
    renames: Mutex<Vec<(WorkspaceId, RenameQuery)>>,
    applies: Mutex<Vec<(WorkspaceId, EditPlanId)>>,
}

impl EditOperations for Fake {
    fn prepare_rename(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: RenameQuery,
    ) -> Result<Answer<PreparedEdit>, DomainError> {
        self.renames.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| rename_answer())
    }

    fn apply_edit(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        plan: EditPlanId,
    ) -> Result<EditOutcome, DomainError> {
        self.applies.lock().unwrap().push((workspace, plan));
        self.describe(workspace).map(|_| apply_outcome())
    }
}

impl SemanticQueries for Fake {
    fn compiler_backed(&self, workspace: WorkspaceId, language: &LanguageId, _: Operation) -> bool {
        !self.no_compiler && workspace == WorkspaceId(WS) && language.0 == "toy"
    }

    fn definition(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: DefinitionQuery,
    ) -> SemanticResult<Vec<AnsweredLocation>> {
        self.definitions.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| definition_answer())
    }

    fn references(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: ReferencesQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        self.references.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| references_answer())
    }

    fn diagnostics(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: DiagnosticsQuery,
    ) -> SemanticResult<AnsweredDiagnostics> {
        self.diagnostics.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| diagnostics_answer())
    }

    fn hover(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: HoverQuery,
    ) -> SemanticResult<Option<AnsweredHover>> {
        self.hovers.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| hover_answer())
    }

    fn implementations(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: ImplementationsQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        self.implementations
            .lock()
            .unwrap()
            .push((workspace, query));
        self.describe(workspace).map(|_| references_answer())
    }

    fn call_hierarchy(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: CallHierarchyQuery,
    ) -> SemanticResult<AnsweredCallHierarchy> {
        self.calls_asked.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| call_hierarchy_answer())
    }

    fn generated_text(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: GeneratedTextQuery,
    ) -> SemanticResult<String> {
        self.generated.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| generated_text_answer())
    }
}

impl StructuralQueries for Fake {
    fn search_symbols(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: SymbolQuery,
    ) -> GraphResult<Page<Symbol>> {
        self.searches.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| answer())
    }

    fn neighbors(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: NeighborQuery,
    ) -> GraphResult<Neighbors> {
        self.neighbors.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| neighbors_answer())
    }

    fn trace_paths(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: TraceQuery,
    ) -> GraphResult<Traces> {
        self.traces.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| trace_answer())
    }

    fn file_outline(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        path: WorkspacePath,
        page: PageRequest,
    ) -> GraphResult<Page<Symbol>> {
        self.outlines.lock().unwrap().push((workspace, path, page));
        self.describe(workspace).map(|_| outline_answer())
    }

    fn coverage(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        under: Option<WorkspacePath>,
        gaps: PageRequest,
    ) -> GraphResult<CoverageReport> {
        self.coverages
            .lock()
            .unwrap()
            .push((workspace, under, gaps));
        self.describe(workspace).map(|_| coverage_answer())
    }

    fn symbol_source(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        symbol: SymbolRef,
        full: bool,
    ) -> GraphResult<Sources> {
        self.sources.lock().unwrap().push((workspace, symbol));
        self.source_full.lock().unwrap().push(full);
        self.describe(workspace).map(|_| source_answer())
    }

    fn search_text(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: TextQuery,
    ) -> GraphResult<Page<TextMatch>> {
        self.texts.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| text_answer())
    }

    fn rank_symbols(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: RankQuery,
    ) -> GraphResult<Page<RankedSymbol>> {
        self.ranks.lock().unwrap().push((workspace, query));
        self.describe(workspace).map(|_| rank_answer())
    }
}

/// The analyses are proven through dispatch on the daemon's real parts by the scenarios;
/// this stand-in only completes the operations a transport dispatches to.
impl AnalysisQueries for Fake {
    fn change_impact(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: ImpactQuery,
    ) -> GraphResult<ChangeImpact> {
        self.describe(workspace)?;
        self.impacts.lock().unwrap().push((workspace, query));
        Ok(impact_answer())
    }

    fn architecture(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: ArchitectureQuery,
    ) -> GraphResult<Architecture> {
        self.describe(workspace)?;
        self.architectures.lock().unwrap().push((workspace, query));
        Ok(architecture_answer())
    }

    fn fan(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: FanQuery,
    ) -> GraphResult<Vec<Ranked>> {
        self.describe(workspace)?;
        self.fans.lock().unwrap().push((workspace, query));
        Ok(fan_answer())
    }

    fn unreferenced(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        query: UnreferencedQuery,
    ) -> GraphResult<Page<Symbol>> {
        self.describe(workspace)?;
        self.unreferenced.lock().unwrap().push((workspace, query));
        Ok(unreferenced_answer())
    }
}

/// Anchors are proven through dispatch on the daemon's real parts by the scenarios; this
/// stand-in only completes the operations a transport dispatches to.
impl crosscut_contracts::anchor::AnchorQueries for Fake {
    fn create_anchor(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        _: crosscut_contracts::anchor::AnchorRequest,
    ) -> GraphResult<crosscut_contracts::anchor::CreatedAnchor> {
        self.describe(workspace)?;
        Err(DomainError::InvalidArgument("anchors are not faked".into()))
    }

    fn resolve_anchors(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
        _: Vec<crosscut_contracts::anchor::Anchor>,
    ) -> GraphResult<Vec<crosscut_contracts::anchor::AnchorStatus>> {
        self.describe(workspace)?;
        Err(DomainError::InvalidArgument("anchors are not faked".into()))
    }
}

impl Fake {
    fn describe(&self, workspace: WorkspaceId) -> Result<WorkspaceStatus, DomainError> {
        if workspace == WorkspaceId(WS) {
            Ok(status())
        } else {
            Err(DomainError::UnknownWorkspace(workspace))
        }
    }
}

impl Management for Fake {
    fn workspaces(
        &self,
        _: &RequestContext,
        after: Option<WorkspaceCursor>,
        limit: u32,
    ) -> Result<WorkspacePage, DomainError> {
        self.listings.lock().unwrap().push((after, limit));
        Ok(workspace_page())
    }

    fn maintenance(&self, _: &RequestContext) -> Result<MaintenanceStatus, DomainError> {
        Ok(maintenance_status())
    }

    fn run_maintenance(&self, _: &RequestContext) -> Result<MaintenanceStatus, DomainError> {
        self.transport_calls.lock().unwrap().push("run_maintenance");
        Ok(maintenance_status())
    }

    fn workers(
        &self,
        _: &RequestContext,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<WorkerState>, DomainError> {
        match workspace {
            None => Ok(workers()),
            Some(workspace) if workspace == WorkspaceId(WS) => Ok(workers()),
            Some(workspace) => Err(DomainError::UnknownWorkspace(workspace)),
        }
    }

    fn restart_worker(
        &self,
        _: &RequestContext,
        worker: WorkerNumber,
    ) -> Result<WorkerState, DomainError> {
        workers()
            .into_iter()
            .find(|state| state.number == worker)
            .ok_or_else(|| DomainError::InvalidArgument(format!("no worker {}", worker.0)))
    }

    fn warm(&self, _: &RequestContext, workspace: WorkspaceId) -> Result<WarmReport, DomainError> {
        if workspace == WorkspaceId(WS) {
            Ok(warm_report())
        } else {
            Err(DomainError::UnknownWorkspace(workspace))
        }
    }
}

impl WorkspaceLifecycle for Fake {
    fn connect(&self, _: ConnectionId, _: &str) {
        self.transport_calls.lock().unwrap().push("connect");
    }

    fn share_of_root(&self, _: &Path) -> Option<Share> {
        None
    }

    fn share_of_workspace(&self, _: WorkspaceId) -> Option<Share> {
        None
    }

    fn open(
        &self,
        cx: &RequestContext,
        connection: ConnectionId,
        path: &Path,
    ) -> Result<OpenedWorkspace, DomainError> {
        self.calls.lock().unwrap().push((
            connection,
            path.to_string_lossy().into_owned(),
            cx.deadline,
        ));
        if !path.is_absolute() {
            return Err(DomainError::InvalidRoot(ProbeError::NotAbsolute));
        }
        Ok(opened())
    }

    fn status(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceStatus, DomainError> {
        self.status_deadlines.lock().unwrap().push(cx.deadline);
        self.describe(workspace)
    }

    fn index(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<IndexReport, DomainError> {
        self.index_deadlines.lock().unwrap().push(cx.deadline);
        self.describe(workspace).map(|_| report())
    }

    /// An unknown workspace or attachment releases nothing and is not an error.
    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError> {
        Ok(workspace == WorkspaceId(WS) && attachment == AttachmentId(ATT))
    }

    fn disconnect(&self, _: ConnectionId) -> u32 {
        self.transport_calls.lock().unwrap().push("disconnect");
        0
    }

    fn resolve(
        &self,
        _: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceDescription, DomainError> {
        self.describe(workspace).map(|s| s.description)
    }

    fn maintain(&self, _: &RequestContext) -> Result<MaintenanceReport, DomainError> {
        self.transport_calls.lock().unwrap().push("maintain");
        Ok(MaintenanceReport::default())
    }
}

#[cfg(windows)]
const ABSOLUTE: &str = r"F:\work\toy-feature";
#[cfg(not(windows))]
const ABSOLUTE: &str = "/work/toy-feature";

#[test]
fn dispatch_runs_open_status_release_end_to_end() {
    let lifecycle = Fake::default();
    let deadline = Instant::now() + Duration::from_secs(600);
    let cx = RequestContext {
        deadline: Some(deadline),
        ..RequestContext::interactive()
    };
    let conn = ConnectionId(9);

    let opened_json = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_OPEN,
        json!({ "root": ABSOLUTE }),
    )
    .unwrap();
    let opened: OpenResponse = serde_json::from_value(opened_json).unwrap();
    assert_eq!(opened.description.workspace_id, WorkspaceId(WS).into());
    assert_eq!(
        lifecycle.calls.lock().unwrap()[0],
        (conn, ABSOLUTE.to_owned(), Some(deadline)),
        "open receives the caller's connection, path and context"
    );

    let status_json = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": opened.description.workspace_id }),
    )
    .unwrap();
    let status: StatusResponse = serde_json::from_value(status_json).unwrap();
    assert_eq!(status.attachments, 2);
    assert_eq!(status.languages[0].id, "toy");
    assert_eq!(
        *lifecycle.status_deadlines.lock().unwrap(),
        vec![Some(deadline)],
        "status receives the caller's context"
    );

    let index_json = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_INDEX,
        json!({ "workspace_id": opened.description.workspace_id }),
    )
    .unwrap();
    let index: IndexResponse = serde_json::from_value(index_json).unwrap();
    assert_eq!(index, IndexResponse::from(&report()));
    assert_eq!(
        *lifecycle.index_deadlines.lock().unwrap(),
        vec![Some(deadline)],
        "index receives the caller's context"
    );

    let release = |workspace: &WorkspaceIdStr, attachment: &AttachmentIdStr| {
        dispatch(
            &lifecycle,
            &cx,
            conn,
            METHOD_RELEASE,
            json!({ "workspace_id": workspace, "attachment_id": attachment }),
        )
        .unwrap()
    };
    let workspace = &opened.description.workspace_id;
    assert_eq!(
        release(workspace, &opened.attachment_id),
        json!({ "released": true })
    );
    assert_eq!(
        release(workspace, &AttachmentId(0x9999).into()),
        json!({ "released": false })
    );
    assert_eq!(
        release(&WorkspaceId(0xdead).into(), &opened.attachment_id),
        json!({ "released": false }),
        "releasing in an unknown workspace is not an error"
    );
}

/// Each management method parses its params, absent ones included, reaches its operation
/// and answers in its wire shape; none is an MCP tool.
#[test]
fn dispatch_runs_each_management_method() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);
    assert_eq!(
        call(METHOD_WORKSPACE_LIST, Value::Null).unwrap(),
        serde_json::to_value(WorkspaceListResponse::from(&workspace_page())).unwrap()
    );
    let cursor = WireWorkspaceCursor::from(workspace_page().next.unwrap());
    call(
        METHOD_WORKSPACE_LIST,
        json!({ "limit": 7, "cursor": cursor }),
    )
    .unwrap();
    assert_eq!(
        *operations.listings.lock().unwrap(),
        [(None, 50), (workspace_page().next, 7)]
    );
    for limit in [0, 257] {
        assert!(matches!(
            call(METHOD_WORKSPACE_LIST, json!({ "limit": limit }))
                .unwrap_err()
                .data,
            ErrorData::InvalidArgument(_)
        ));
    }
    assert_eq!(
        call(METHOD_MAINTENANCE_STATUS, json!({})).unwrap(),
        serde_json::to_value(MaintenanceResponse::from(&maintenance_status())).unwrap()
    );
    call(METHOD_MAINTENANCE_RUN, Value::Null).unwrap();
    assert_eq!(
        *operations.transport_calls.lock().unwrap(),
        vec!["run_maintenance"]
    );
    let all: WorkersResponse =
        serde_json::from_value(call(METHOD_WORKERS, Value::Null).unwrap()).unwrap();
    assert_eq!(all.workers.len(), 2);
    let unknown = call(
        METHOD_WORKERS,
        json!({ "workspace_id": WorkspaceIdStr::from(WorkspaceId(0xdead)) }),
    )
    .unwrap_err();
    assert!(matches!(unknown.data, ErrorData::UnknownWorkspace(_)));
    let restarted: RestartWorkerResponse =
        serde_json::from_value(call(METHOD_RESTART_WORKER, json!({ "worker": 2 })).unwrap())
            .unwrap();
    assert_eq!(restarted.worker.state, WireWorkerRun::GivenUp);
    assert!(matches!(
        call(METHOD_RESTART_WORKER, Value::Null).unwrap_err().data,
        ErrorData::InvalidArgument(_)
    ));
    let warmed: WarmResponse = serde_json::from_value(
        call(
            METHOD_WARM,
            json!({ "workspace_id": WorkspaceIdStr::from(WorkspaceId(WS)) }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(warmed.views[1].outcome, WireWarmOutcome::Failed);
    assert_eq!(
        scope_of(
            METHOD_WARM,
            &json!({ "workspace_id": WorkspaceIdStr::from(WorkspaceId(WS)) })
        ),
        Some(CallScope::Workspace(WorkspaceId(WS)))
    );
}

/// A search's parameters reach the operation as the query they spell, and its answer comes
/// back with revision, provenance, coverage and a cursor that names the revision again.
#[test]
fn dispatch_runs_a_symbol_search_with_every_parameter() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let params = serde_json::to_value(SearchSymbolsRequest {
        workspace_id: WorkspaceId(WS).into(),
        name: "Wid".into(),
        matching: WireNameMatch::Prefix,
        kinds: vec!["type".into(), "rule".into()],
        under: Some("src".into()),
        limit: Some(2),
        cursor: Some(cursor_text()),
    })
    .unwrap();
    let response = dispatch(
        &operations,
        &cx,
        ConnectionId(1),
        METHOD_SEARCH_SYMBOLS,
        params,
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(SearchSymbolsResponse::from(&answer())).unwrap()
    );
    assert_eq!(response["next_cursor"], json!(cursor_text()));
    assert_eq!(response["coverage"]["complete"], json!(false));
    assert_eq!(
        *operations.searches.lock().unwrap(),
        vec![(
            WorkspaceId(WS),
            SymbolQuery {
                name: NameMatch::Prefix("Wid".into()),
                kinds: vec![SymbolKind::Type, SymbolKind::Other("rule".into())],
                under: Some(WorkspacePath::new("src").unwrap()),
                page: PageRequest {
                    limit: 2,
                    after: Some(Cursor {
                        revision: revision(),
                        token: "0a0b".into(),
                    }),
                },
            }
        )]
    );

    // Defaults: an exact match of every kind, a page of 100, from the start.
    dispatch(
        &operations,
        &cx,
        ConnectionId(1),
        METHOD_SEARCH_SYMBOLS,
        json!({"workspace_id": WorkspaceIdStr(WorkspaceId(WS)), "name": "Widget"}),
    )
    .unwrap();
    assert_eq!(
        operations.searches.lock().unwrap()[1].1,
        SymbolQuery {
            name: NameMatch::Exact("Widget".into()),
            kinds: Vec::new(),
            under: None,
            page: PageRequest {
                limit: DEFAULT_SYMBOL_LIMIT,
                after: None,
            },
        }
    );
}

fn outline_cursor_text() -> String {
    format!(
        "{}.1763600000000.outline.0a0b.2",
        WorkspaceIdStr(WorkspaceId(WS))
    )
}

fn gaps_cursor_text() -> String {
    format!(
        "{}.1763600000000.gaps.0a0b",
        WorkspaceIdStr(WorkspaceId(WS))
    )
}

/// Every parameter of an outline and of a coverage report reaches the operation, and the
/// answers come back with revision, provenance, coverage and a cursor naming the revision
/// again. Absent parameters take their defaults.
#[test]
fn dispatch_runs_a_file_outline_and_an_index_coverage_with_every_parameter() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call = |method, params| dispatch(&operations, &cx, ConnectionId(1), method, params);

    let params = serde_json::to_value(FileOutlineRequest {
        workspace_id: workspace,
        path: Some("src/widget.toy".into()),
        paths: None,
        limit: Some(2),
        cursor: Some(outline_cursor_text()),
    })
    .unwrap();
    let response = call(METHOD_FILE_OUTLINE, params).unwrap();
    assert_eq!(
        response,
        serde_json::to_value(FileOutlineResponse::from(&outline_answer())).unwrap()
    );
    assert_eq!(response["next_cursor"], json!(outline_cursor_text()));
    assert_eq!(response["coverage"]["complete"], json!(false));
    call(
        METHOD_FILE_OUTLINE,
        json!({"workspace_id": workspace, "path": "src/widget.toy"}),
    )
    .unwrap();
    let path = WorkspacePath::new("src/widget.toy").unwrap();
    assert_eq!(
        *operations.outlines.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                path.clone(),
                PageRequest {
                    limit: 2,
                    after: Some(Cursor {
                        revision: revision(),
                        token: "outline.0a0b.2".into(),
                    }),
                },
            ),
            (
                WorkspaceId(WS),
                path,
                PageRequest {
                    limit: DEFAULT_SYMBOL_LIMIT,
                    after: None,
                },
            ),
        ]
    );

    let params = serde_json::to_value(IndexCoverageRequest {
        workspace_id: workspace,
        under: Some("src".into()),
        limit: Some(2),
        cursor: Some(gaps_cursor_text()),
    })
    .unwrap();
    let response = call(METHOD_INDEX_COVERAGE, params).unwrap();
    assert_eq!(
        response,
        serde_json::to_value(IndexCoverageResponse::from(&coverage_answer())).unwrap()
    );
    assert_eq!(response["next_cursor"], json!(gaps_cursor_text()));
    assert_eq!(response["files_indexed"], json!(98));
    call(METHOD_INDEX_COVERAGE, json!({"workspace_id": workspace})).unwrap();
    assert_eq!(
        *operations.coverages.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                Some(WorkspacePath::new("src").unwrap()),
                PageRequest {
                    limit: 2,
                    after: Some(Cursor {
                        revision: revision(),
                        token: "gaps.0a0b".into(),
                    }),
                },
            ),
            (
                WorkspaceId(WS),
                None,
                PageRequest {
                    limit: DEFAULT_GAP_LIMIT,
                    after: None,
                },
            ),
        ]
    );
}

#[test]
fn dispatch_runs_a_symbol_source_a_text_search_and_a_ranked_search_with_every_parameter() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call = |method, params| dispatch(&operations, &cx, ConnectionId(1), method, params);
    let widget = symbol("src/widget.toy", &[], "Widget", SymbolKind::Type, 120);

    let response = call(
        METHOD_SYMBOL_SOURCE,
        json!({"workspace_id": workspace, "symbol": handle_text(&widget)}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(SymbolSourceResponse::from(&source_answer())).unwrap()
    );
    // The other two forms of a symbol: a location from a row's `at`, numbered from 1, and a
    // name. Each reaches the operation as its own form; a malformed one never does.
    call(
        METHOD_SYMBOL_SOURCE,
        json!({"workspace_id": workspace, "symbol": {"path": "src/widget.toy", "line": 13}}),
    )
    .unwrap();
    call(
        METHOD_SYMBOL_SOURCE,
        json!({"workspace_id": workspace, "symbol": {"path": "src/widget.toy", "line": 13,
            "name": "Widget"}}),
    )
    .unwrap();
    call(
        METHOD_SYMBOL_SOURCE,
        json!({"workspace_id": workspace, "symbol": {"name": "Widget.render"}, "full": true}),
    )
    .unwrap();
    // `full` reaches the operation, false when absent.
    assert_eq!(
        *operations.source_full.lock().unwrap(),
        vec![false, false, false, true]
    );
    let path = WorkspacePath::new("src/widget.toy").unwrap();
    assert_eq!(
        *operations.sources.lock().unwrap(),
        vec![
            (WorkspaceId(WS), SymbolRef::Handle(widget.handle.clone())),
            (
                WorkspaceId(WS),
                SymbolRef::At {
                    path: path.clone(),
                    line: 12,
                    name: None
                }
            ),
            (
                WorkspaceId(WS),
                SymbolRef::At {
                    path,
                    line: 12,
                    name: Some("Widget".into())
                }
            ),
            (WorkspaceId(WS), SymbolRef::Named("Widget.render".into())),
        ]
    );
    for symbol in [
        json!({"path": "src/widget.toy", "line": 0}),
        json!({"path": "src/widget.toy"}),
        json!({"line": 3}),
        json!({"path": "../widget.toy", "line": 3}),
        json!({"path": "src/widget.toy", "line": 3, "name": ""}),
        json!({"path": "src/widget.toy", "line": 3, "column": 1}),
        json!({"name": ""}),
        json!({"name": "Widget", "kind": "type"}),
        json!({}),
        json!(7),
        json!(""),
    ] {
        let error = call(
            METHOD_SYMBOL_SOURCE,
            json!({"workspace_id": workspace, "symbol": symbol.clone()}),
        )
        .unwrap_err();
        assert_eq!(error.code(), RPC_INVALID_PARAMS, "{symbol}");
    }
    assert_eq!(
        operations.sources.lock().unwrap().len(),
        4,
        "no malformed call ran"
    );

    let response = call(
        METHOD_SEARCH_TEXT,
        json!({"workspace_id": workspace, "pattern": "a.b", "regex": true,
            "case_sensitive": false, "under": "src", "limit": 2, "cursor": text_cursor_text()}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(SearchTextResponse::from(&text_answer())).unwrap()
    );
    assert_eq!(response["matches"][0]["preview_column"], json!(1));
    call(
        METHOD_SEARCH_TEXT,
        json!({"workspace_id": workspace, "pattern": "a.b"}),
    )
    .unwrap();
    let text =
        |pattern: &str, regex, case_sensitive, under: Option<&str>, limit, after| TextQuery {
            pattern: pattern.into(),
            regex,
            case_sensitive,
            under: under.map(|under| WorkspacePath::new(under).unwrap()),
            page: PageRequest { limit, after },
        };
    assert_eq!(
        *operations.texts.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                text(
                    "a.b",
                    true,
                    false,
                    Some("src"),
                    2,
                    Some(Cursor {
                        revision: revision(),
                        token: "text.0123456789abcdef.7372632f7769646765742e746f79.42".into(),
                    })
                )
            ),
            // Literal text, case sensitive, 100 matches, when absent.
            (
                WorkspaceId(WS),
                text("a.b", false, true, None, DEFAULT_MATCH_LIMIT, None)
            ),
        ]
    );

    let response = call(
        METHOD_RANK_SYMBOLS,
        json!({"workspace_id": workspace, "name": "Widgte", "kinds": ["type", "rule"],
            "under": "src", "limit": 2, "cursor": rank_cursor_text()}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(RankSymbolsResponse::from(&rank_answer())).unwrap()
    );
    assert_eq!(response["symbols"][1]["basis"], json!("misspelling"));
    assert_eq!(response["symbols"][1]["edits"], json!(2));
    assert_eq!(response["symbols"][0].get("edits"), None);
    call(
        METHOD_RANK_SYMBOLS,
        json!({"workspace_id": workspace, "name": "wdg"}),
    )
    .unwrap();
    assert_eq!(
        *operations.ranks.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                RankQuery {
                    name: "Widgte".into(),
                    kinds: vec![SymbolKind::Type, SymbolKind::Other("rule".into())],
                    under: Some(WorkspacePath::new("src").unwrap()),
                    page: PageRequest {
                        limit: 2,
                        after: Some(Cursor {
                            revision: revision(),
                            token: "rank.0123456789abcdef.576964676574.".into(),
                        }),
                    },
                }
            ),
            (
                WorkspaceId(WS),
                RankQuery {
                    name: "wdg".into(),
                    kinds: Vec::new(),
                    under: None,
                    page: PageRequest {
                        limit: DEFAULT_SYMBOL_LIMIT,
                        after: None,
                    },
                }
            ),
        ]
    );

    // Refused before reaching the operation.
    for (method, params) in [
        (
            METHOD_SYMBOL_SOURCE,
            json!({"workspace_id": workspace, "symbol": ""}),
        ),
        (
            METHOD_SEARCH_TEXT,
            json!({"workspace_id": workspace, "pattern": ""}),
        ),
        (
            METHOD_SEARCH_TEXT,
            json!({"workspace_id": workspace, "pattern": "a", "limit": 0}),
        ),
        (
            METHOD_SEARCH_TEXT,
            json!({"workspace_id": workspace, "pattern": "a", "under": "/x"}),
        ),
        (
            METHOD_RANK_SYMBOLS,
            json!({"workspace_id": workspace, "name": ""}),
        ),
        (
            METHOD_RANK_SYMBOLS,
            json!({"workspace_id": workspace, "name": "a", "cursor": "x"}),
        ),
    ] {
        let error = call(method, params.clone()).unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{params}: {error:?}"
        );
    }
    assert_eq!(operations.sources.lock().unwrap().len(), 4);
    assert_eq!(operations.texts.lock().unwrap().len(), 2);
    assert_eq!(operations.ranks.lock().unwrap().len(), 2);
}

#[test]
fn a_malformed_outline_or_coverage_is_refused_before_it_reaches_the_operation() {
    let operations = Fake::default();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    for (label, method, params) in [
        (
            "no path",
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace}),
        ),
        (
            "absolute path",
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace, "path": "/src/a.toy"}),
        ),
        (
            "path past the root",
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace, "path": "../a.toy"}),
        ),
        (
            "zero limit",
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace, "path": "a.toy", "limit": 0}),
        ),
        (
            "outline cursor without a revision",
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace, "path": "a.toy", "cursor": "outline.0a.1"}),
        ),
        (
            "absolute under",
            METHOD_INDEX_COVERAGE,
            json!({"workspace_id": workspace, "under": "/src"}),
        ),
        (
            "limit past a page",
            METHOD_INDEX_COVERAGE,
            json!({"workspace_id": workspace, "limit": 1025}),
        ),
        (
            "coverage cursor without a revision",
            METHOD_INDEX_COVERAGE,
            json!({"workspace_id": workspace, "cursor": "gaps.0a"}),
        ),
    ] {
        let error = dispatch(
            &operations,
            &RequestContext::interactive(),
            ConnectionId(1),
            method,
            params,
        )
        .unwrap_err();
        assert_eq!(error.code(), RPC_INVALID_PARAMS, "{label}: {error:?}");
    }
    assert!(operations.outlines.lock().unwrap().is_empty());
    assert!(operations.coverages.lock().unwrap().is_empty());
}

/// A neighbors call and a trace reach the operations as the queries they spell, handles
/// decoded to the symbols they name, and their answers come back as the fixtures hold them.
/// Defaults apply, and a malformed handle or bound is refused before the operation.
#[test]
fn dispatch_runs_each_graph_analysis_with_every_parameter_and_its_defaults() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);

    let response = call(
        METHOD_CHANGE_IMPACT,
        json!({
            "workspace_id": workspace,
            "base": "commit",
            "commit": "main",
            "depth": 4,
            "max_callers": 7,
        }),
    )
    .unwrap();
    assert_eq!(response, serde_json::to_value(impact_response()).unwrap());
    assert_eq!(response["callers"][1]["edge"]["candidates"], json!(0));
    call(METHOD_CHANGE_IMPACT, json!({"workspace_id": workspace})).unwrap();
    call(
        METHOD_CHANGE_IMPACT,
        json!({"workspace_id": workspace, "base": "staged"}),
    )
    .unwrap();
    call(
        METHOD_CHANGE_IMPACT,
        json!({"workspace_id": workspace, "base": "merge_base", "commit": "main"}),
    )
    .unwrap();
    for wrong in [
        json!({"workspace_id": workspace, "base": "merge_base"}),
        json!({"workspace_id": workspace, "base": "merge_base", "commit": ""}),
        json!({"workspace_id": workspace, "base": "commit"}),
        json!({"workspace_id": workspace, "base": "commit", "commit": ""}),
        json!({"workspace_id": workspace, "commit": "main"}),
        json!({"workspace_id": workspace, "depth": 5}),
        json!({"workspace_id": workspace, "depth": 0}),
        json!({"workspace_id": workspace, "max_callers": 1025}),
    ] {
        let error = call(METHOD_CHANGE_IMPACT, wrong.clone()).unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{wrong}: {error:?}"
        );
    }
    let impact = |base: ChangeBase, depth: u32, max_callers: u32| {
        (
            WorkspaceId(WS),
            ImpactQuery {
                base,
                depth,
                max_callers,
            },
        )
    };
    assert_eq!(
        *operations.impacts.lock().unwrap(),
        vec![
            impact(ChangeBase::Commit("main".into()), 4, 7),
            impact(
                ChangeBase::Unstaged,
                DEFAULT_IMPACT_DEPTH,
                DEFAULT_IMPACT_CALLERS
            ),
            impact(
                ChangeBase::Staged,
                DEFAULT_IMPACT_DEPTH,
                DEFAULT_IMPACT_CALLERS
            ),
            impact(
                ChangeBase::MergeBase("main".into()),
                DEFAULT_IMPACT_DEPTH,
                DEFAULT_IMPACT_CALLERS
            ),
        ]
    );

    let response = call(
        METHOD_ARCHITECTURE,
        json!({
            "workspace_id": workspace,
            "max_packages": 2,
            "max_dependencies": 5,
            "max_entry_points": 1,
            "max_symbols": 3,
        }),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(ArchitectureResponse::from(&architecture_answer())).unwrap()
    );
    call(METHOD_ARCHITECTURE, json!({"workspace_id": workspace})).unwrap();
    assert_eq!(
        *operations.architectures.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                ArchitectureQuery {
                    max_packages: 2,
                    max_dependencies: 5,
                    max_entry_points: 1,
                    max_symbols: 3,
                }
            ),
            (
                WorkspaceId(WS),
                ArchitectureQuery {
                    max_packages: DEFAULT_ARCHITECTURE_PACKAGES,
                    max_dependencies: DEFAULT_ARCHITECTURE_DEPENDENCIES,
                    max_entry_points: DEFAULT_ARCHITECTURE_ENTRY_POINTS,
                    max_symbols: DEFAULT_ARCHITECTURE_SYMBOLS,
                }
            ),
        ]
    );

    let response = call(
        METHOD_FAN,
        json!({
            "workspace_id": workspace,
            "by": "fan_out",
            "kinds": ["function", "method"],
            "limit": 2,
        }),
    )
    .unwrap();
    assert_eq!(response, serde_json::to_value(fan_response()).unwrap());
    call(
        METHOD_FAN,
        json!({"workspace_id": workspace, "by": "fan_in"}),
    )
    .unwrap();
    call(METHOD_FAN, json!({"workspace_id": workspace})).unwrap();
    let fan = |order: FanOrder, kinds: Vec<SymbolKind>, limit: u32| {
        (
            WorkspaceId(WS),
            FanQuery {
                order,
                kinds,
                limit,
            },
        )
    };
    assert_eq!(
        *operations.fans.lock().unwrap(),
        vec![
            fan(
                FanOrder::Out,
                vec![SymbolKind::Function, SymbolKind::Method],
                2
            ),
            fan(FanOrder::In, Vec::new(), DEFAULT_FAN_LIMIT),
            fan(FanOrder::Total, Vec::new(), DEFAULT_FAN_LIMIT),
        ]
    );

    let response = call(
        METHOD_UNREFERENCED,
        json!({
            "workspace_id": workspace,
            "kinds": ["function"],
            "under": "lib",
            "limit": 1,
            "cursor": unreferenced_cursor_text(),
        }),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(unreferenced_response()).unwrap()
    );
    assert_eq!(response["next_cursor"], json!(unreferenced_cursor_text()));
    call(METHOD_UNREFERENCED, json!({"workspace_id": workspace})).unwrap();
    assert_eq!(
        *operations.unreferenced.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                UnreferencedQuery {
                    kinds: vec![SymbolKind::Function],
                    under: Some(WorkspacePath::new("lib").unwrap()),
                    page: PageRequest {
                        limit: 1,
                        after: Some(Cursor {
                            revision: revision(),
                            token: "unref.0a0b.0.1".into(),
                        }),
                    },
                }
            ),
            (
                WorkspaceId(WS),
                UnreferencedQuery {
                    kinds: Vec::new(),
                    under: None,
                    page: PageRequest {
                        limit: DEFAULT_UNREFERENCED_LIMIT,
                        after: None,
                    },
                }
            ),
        ]
    );
}

#[test]
fn dispatch_runs_neighbors_and_a_trace_with_every_parameter() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let render = symbol(
        "src/widget.toy",
        &["Widget"],
        "render",
        SymbolKind::Method,
        160,
    );
    let main = symbol("src/main.toy", &[], "main", SymbolKind::Function, 10);
    let draw = symbol("src/canvas.toy", &[], "draw", SymbolKind::Function, 40);
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);

    let response = call(
        METHOD_NEIGHBORS,
        json!({
            "workspace_id": workspace,
            "symbol": handle_text(&render),
            "direction": "outgoing",
            "kinds": ["calls", "contains"],
            "limit": 4,
            "cursor": cursor_text(),
        }),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(neighbors_response()).unwrap()
    );
    assert_eq!(
        response["answers"][0]["edges"][1]["confidence"],
        json!("candidate")
    );
    assert_eq!(response["answers"][0]["edges"][1]["candidates"], json!(2));
    // Incoming candidates resolve as the references to the symbol, outgoing ones at a site.
    let incoming = call(
        METHOD_NEIGHBORS,
        json!({"workspace_id": workspace, "symbol": handle_text(&render), "direction": "incoming"}),
    )
    .unwrap();
    assert_eq!(incoming["resolve_with"], json!(["semantic.references"]));
    assert_eq!(
        *operations.neighbors.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                NeighborQuery {
                    symbol: SymbolRef::Handle(render.handle.clone()),
                    direction: Direction::Outgoing,
                    kinds: vec![EdgeKind::Calls, EdgeKind::Contains],
                    page: PageRequest {
                        limit: 4,
                        after: Some(Cursor {
                            revision: revision(),
                            token: "0a0b".into(),
                        }),
                    },
                }
            ),
            (
                WorkspaceId(WS),
                NeighborQuery {
                    symbol: SymbolRef::Handle(render.handle.clone()),
                    direction: Direction::Incoming,
                    kinds: Vec::new(),
                    page: PageRequest {
                        limit: DEFAULT_EDGE_LIMIT,
                        after: None,
                    },
                }
            ),
        ]
    );

    let response = call(
        METHOD_TRACE_PATHS,
        json!({
            "workspace_id": workspace,
            "from": handle_text(&main),
            "to": handle_text(&draw),
            "max_depth": 2,
            "max_paths": 3,
        }),
    )
    .unwrap();
    assert_eq!(response, serde_json::to_value(trace_response()).unwrap());
    assert_eq!(response["coverage"]["complete"], json!(false));
    call(
        METHOD_TRACE_PATHS,
        json!({"workspace_id": workspace, "from": handle_text(&main), "to": {"name": "draw"}}),
    )
    .unwrap();
    assert_eq!(
        *operations.traces.lock().unwrap(),
        vec![
            (
                WorkspaceId(WS),
                TraceQuery {
                    from: SymbolRef::Handle(main.handle.clone()),
                    to: SymbolRef::Handle(draw.handle.clone()),
                    max_depth: 2,
                    max_paths: 3,
                }
            ),
            (
                WorkspaceId(WS),
                TraceQuery {
                    from: SymbolRef::Handle(main.handle.clone()),
                    to: SymbolRef::Named("draw".into()),
                    max_depth: DEFAULT_TRACE_DEPTH,
                    max_paths: DEFAULT_TRACE_PATHS,
                }
            ),
        ]
    );

    for (method, params) in [
        (
            METHOD_NEIGHBORS,
            json!({"workspace_id": workspace, "symbol": "", "direction": "incoming"}),
        ),
        (
            METHOD_NEIGHBORS,
            json!({"workspace_id": workspace, "symbol": handle_text(&render), "direction": "sideways"}),
        ),
        (
            METHOD_NEIGHBORS,
            json!({"workspace_id": workspace, "symbol": handle_text(&render), "direction": "incoming", "limit": 0}),
        ),
        (
            METHOD_TRACE_PATHS,
            json!({"workspace_id": workspace, "from": handle_text(&main), "to": handle_text(&draw), "max_depth": 17}),
        ),
        (
            METHOD_TRACE_PATHS,
            json!({"workspace_id": workspace, "from": handle_text(&main), "to": handle_text(&draw), "max_paths": 0}),
        ),
        (
            METHOD_TRACE_PATHS,
            json!({"workspace_id": workspace, "from": handle_text(&main), "to": ""}),
        ),
    ] {
        let error = call(method, params.clone()).unwrap_err();
        assert_eq!(error.code(), RPC_INVALID_PARAMS, "{params}");
    }
    assert_eq!(
        operations.neighbors.lock().unwrap().len(),
        2,
        "no malformed call ran"
    );
    assert_eq!(
        operations.traces.lock().unwrap().len(),
        2,
        "no malformed call ran"
    );
}

/// A line and column numbered from 1 reach the operation numbered from 0, an offset as it
/// is, and the answer's three kinds of location and its unsearched gap come back as the
/// fixture holds them. A position named twice, not at all, or from 0 is refused before the
/// operation.
#[test]
fn dispatch_runs_a_definition_by_line_or_by_offset() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let response = dispatch(
        &operations,
        &cx,
        ConnectionId(1),
        METHOD_DEFINITION,
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 4, "column": 9}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(DefinitionResponse::from(&definition_answer())).unwrap()
    );
    assert_eq!(
        response["coverage"]["gaps"][0]["reason"],
        json!("not_searched")
    );
    assert_eq!(response["definitions"][2]["kind"], json!("generated"));
    for (params, at) in [
        (
            json!({"workspace_id": workspace, "path": "src/main.toy", "line": 1}),
            QueryPosition::Named { line: 0 },
        ),
        (
            json!({"workspace_id": workspace, "path": "src/main.toy", "offset": 17}),
            QueryPosition::Offset(17),
        ),
    ] {
        dispatch(&operations, &cx, ConnectionId(1), METHOD_DEFINITION, params).unwrap();
        assert_eq!(
            operations.definitions.lock().unwrap().last().unwrap().1.at,
            at
        );
    }
    assert_eq!(
        operations.definitions.lock().unwrap()[0],
        (
            WorkspaceId(WS),
            DefinitionQuery {
                path: WorkspacePath::new("src/main.toy").unwrap(),
                at: QueryPosition::Line { line: 3, column: 8 },
            }
        )
    );
    let calls = operations.definitions.lock().unwrap().len();
    for params in [
        json!({"workspace_id": workspace, "path": "src/main.toy"}),
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 1, "offset": 3}),
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 0}),
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 2, "column": 0}),
        json!({"workspace_id": workspace, "path": "../main.toy", "line": 2}),
    ] {
        let error = dispatch(
            &operations,
            &cx,
            ConnectionId(1),
            METHOD_DEFINITION,
            params.clone(),
        )
        .unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{params}: {error:?}"
        );
    }
    assert_eq!(operations.definitions.lock().unwrap().len(), calls);
}

/// References, diagnostics and generated text reach their operations with every field, and
/// answer as their fixtures; a malformed position, limit, cursor or scope reaches nothing.
#[test]
fn dispatch_runs_references_diagnostics_and_generated_text() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);
    let response = call(
        METHOD_REFERENCES,
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 4, "column": 9,
            "limit": 3, "cursor": cursor_text()}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(ReferencesResponse::from(&references_answer())).unwrap()
    );
    assert_eq!(response["next_cursor"], json!(cursor_text()));
    assert_eq!(
        operations.references.lock().unwrap()[0],
        (
            WorkspaceId(WS),
            ReferencesQuery {
                path: WorkspacePath::new("src/main.toy").unwrap(),
                at: QueryPosition::Line { line: 3, column: 8 },
                include_declaration: true,
                page: PageRequest {
                    limit: 3,
                    after: Some(Cursor {
                        revision: revision(),
                        token: "0a0b".into(),
                    }),
                },
            }
        )
    );
    call(
        METHOD_REFERENCES,
        json!({"workspace_id": workspace, "path": "src/main.toy", "offset": 7,
            "include_declaration": false}),
    )
    .unwrap();
    let asked = operations.references.lock().unwrap()[1].1.clone();
    assert_eq!(
        (asked.at, asked.include_declaration, asked.page.limit),
        (QueryPosition::Offset(7), false, 100)
    );

    let response = call(
        METHOD_DIAGNOSTICS,
        json!({"workspace_id": workspace, "path": "src/widget.toy"}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(DiagnosticsResponse::from(&diagnostics_answer())).unwrap()
    );
    assert_eq!(response["diagnostics"][0]["severity"], json!("error"));
    assert_eq!(response["analyzed"]["kind"], json!("file"));
    call(
        METHOD_DIAGNOSTICS,
        json!({"workspace_id": workspace, "path": "src/widget.toy", "scope": "project",
            "limit": 5}),
    )
    .unwrap();
    let asked: Vec<(bool, u32)> = operations
        .diagnostics
        .lock()
        .unwrap()
        .iter()
        .map(|(_, query)| (query.whole_project, query.page.limit))
        .collect();
    assert_eq!(asked, [(false, 100), (true, 5)]);

    let response = call(
        METHOD_GENERATED_TEXT,
        json!({"workspace_id": workspace, "path": "src/main.toy",
            "project": "src/app.toyproj", "generator": "ToyGen.Widgets",
            "hint_name": "Widget.g.toy", "revision": WireWorkspaceRevision::from(revision())}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(GeneratedTextResponse::from(&generated_text_answer())).unwrap()
    );
    assert_eq!(
        operations.generated.lock().unwrap()[0],
        (
            WorkspaceId(WS),
            GeneratedTextQuery {
                path: WorkspacePath::new("src/main.toy").unwrap(),
                document: GeneratedDocument {
                    project: WorkspacePath::new("src/app.toyproj").unwrap(),
                    generator: "ToyGen.Widgets".into(),
                    hint_name: "Widget.g.toy".into(),
                },
                revision: revision(),
            }
        )
    );

    for (method, params) in [
        (
            METHOD_REFERENCES,
            json!({"workspace_id": workspace, "path": "src/main.toy"}),
        ),
        (
            METHOD_REFERENCES,
            json!({"workspace_id": workspace, "path": "src/main.toy", "line": 1, "limit": 0}),
        ),
        (
            METHOD_REFERENCES,
            json!({"workspace_id": workspace, "path": "src/main.toy", "line": 1,
                "cursor": "not-a-cursor"}),
        ),
        (
            METHOD_DIAGNOSTICS,
            json!({"workspace_id": workspace, "path": "src/main.toy", "limit": 1025}),
        ),
        (
            METHOD_DIAGNOSTICS,
            json!({"workspace_id": workspace, "path": "src/main.toy", "scope": "folder"}),
        ),
        (
            METHOD_GENERATED_TEXT,
            json!({"workspace_id": workspace, "path": "src/main.toy",
                "project": "../app.toyproj", "generator": "g", "hint_name": "h",
                "revision": WireWorkspaceRevision::from(revision())}),
        ),
    ] {
        let error = call(method, params.clone()).unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{params}: {error:?}"
        );
    }
    assert_eq!(operations.references.lock().unwrap().len(), 2);
    assert_eq!(operations.diagnostics.lock().unwrap().len(), 2);
    assert_eq!(operations.generated.lock().unwrap().len(), 1);
}

/// A rename is prepared by line or offset with its new name, and a plan is applied by its
/// ID; an empty name, a missing position or a malformed plan ID never reaches the operation.
#[test]
fn dispatch_prepares_a_rename_and_applies_a_plan() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);
    let response = call(
        METHOD_PREPARE_RENAME,
        json!({"workspace_id": workspace, "path": "src/widget.toy", "line": 1, "column": 13,
            "new_name": "Extent"}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(PrepareRenameResponse::from(&rename_answer())).unwrap()
    );
    assert_eq!(
        response["plan_id"],
        json!("plan_00000000000000000000000000005555")
    );
    assert_eq!(response["files"][1]["edits"][1]["lines"]["first"], json!(7));
    assert_eq!(
        operations.renames.lock().unwrap()[0],
        (
            WorkspaceId(WS),
            RenameQuery {
                path: WorkspacePath::new("src/widget.toy").unwrap(),
                at: QueryPosition::Line {
                    line: 0,
                    column: 12
                },
                new_name: "Extent".into(),
            }
        )
    );
    let response = call(
        METHOD_APPLY_EDIT,
        json!({"workspace_id": workspace, "plan_id": "plan_00000000000000000000000000005555"}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(ApplyEditResponse::from(&apply_outcome())).unwrap()
    );
    assert_eq!(
        operations.applies.lock().unwrap()[0],
        (WorkspaceId(WS), EditPlanId(PLAN))
    );
    for (method, params) in [
        (
            METHOD_PREPARE_RENAME,
            json!({"workspace_id": workspace, "path": "src/widget.toy", "line": 1,
                "new_name": ""}),
        ),
        (
            METHOD_PREPARE_RENAME,
            json!({"workspace_id": workspace, "path": "src/widget.toy", "new_name": "X"}),
        ),
        (
            METHOD_APPLY_EDIT,
            json!({"workspace_id": workspace, "plan_id": "ws_00000000000000000000000000005555"}),
        ),
    ] {
        let error = call(method, params.clone()).unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{params}: {error:?}"
        );
    }
    assert_eq!(operations.renames.lock().unwrap().len(), 1);
    assert_eq!(operations.applies.lock().unwrap().len(), 1);
}

#[test]
fn a_malformed_search_is_refused_before_it_reaches_the_operation() {
    let operations = Fake::default();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    for (label, params) in [
        ("empty name", json!({"workspace_id": workspace, "name": ""})),
        (
            "no such matching",
            json!({"workspace_id": workspace, "name": "a", "matching": "substring"}),
        ),
        (
            "zero limit",
            json!({"workspace_id": workspace, "name": "a", "limit": 0}),
        ),
        (
            "limit past a page",
            json!({"workspace_id": workspace, "name": "a", "limit": 1025}),
        ),
        (
            "absolute under",
            json!({"workspace_id": workspace, "name": "a", "under": "/src"}),
        ),
        (
            "cursor without a revision",
            json!({"workspace_id": workspace, "name": "a", "cursor": "0a0b"}),
        ),
    ] {
        let error = dispatch(
            &operations,
            &RequestContext::interactive(),
            ConnectionId(1),
            METHOD_SEARCH_SYMBOLS,
            params,
        )
        .unwrap_err();
        assert_eq!(error.code(), RPC_INVALID_PARAMS, "{label}: {error:?}");
    }
    assert!(operations.searches.lock().unwrap().is_empty());
}

#[test]
fn dispatch_maps_domain_failures_to_wire_errors() {
    let lifecycle = Fake::default();
    let cx = RequestContext::interactive();
    let conn = ConnectionId(1);

    let unknown = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": WorkspaceIdStr(WorkspaceId(0xdead)) }),
    )
    .unwrap_err();
    assert_eq!(
        unknown.data,
        ErrorData::UnknownWorkspace(WorkspaceData {
            workspace_id: WorkspaceIdStr(WorkspaceId(0xdead)),
        })
    );
    assert_eq!(to_json(&unknown)["code"], json!(-32000));

    let relative = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_OPEN,
        json!({ "root": "rel/path" }),
    )
    .unwrap_err();
    assert_eq!(
        relative.data,
        ErrorData::InvalidRoot(InvalidRootData::NotAbsolute)
    );
    assert_eq!(to_json(&relative)["code"], json!(-32000));
}

#[test]
fn dispatch_rejects_unknown_methods_and_malformed_params() {
    let lifecycle = Fake::default();
    let cx = RequestContext::interactive();
    let conn = ConnectionId(1);

    let unknown = dispatch(&lifecycle, &cx, conn, "workspace.nope", Value::Null).unwrap_err();
    assert_eq!(
        unknown.data,
        ErrorData::UnknownMethod(UnknownMethodData {
            method: "workspace.nope".into(),
        })
    );
    assert_eq!(to_json(&unknown)["code"], json!(-32601));

    let wrong_kind = dispatch(
        &lifecycle,
        &cx,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": AttachmentIdStr(AttachmentId(WS)) }),
    )
    .unwrap_err();
    let ErrorData::InvalidArgument(DetailData { detail }) = &wrong_kind.data else {
        panic!("{wrong_kind:?}");
    };
    assert!(detail.contains("workspace ID"), "{detail}");
    assert!(
        wrong_kind.message.contains("workspace ID"),
        "{}",
        wrong_kind.message
    );
    assert_eq!(to_json(&wrong_kind)["code"], json!(-32602));

    let missing = dispatch(&lifecycle, &cx, conn, METHOD_OPEN, json!({})).unwrap_err();
    assert!(matches!(missing.data, ErrorData::InvalidArgument(_)));
    assert_eq!(missing.code(), RPC_INVALID_PARAMS);
    let null = dispatch(&lifecycle, &cx, conn, METHOD_RELEASE, Value::Null).unwrap_err();
    assert!(matches!(null.data, ErrorData::InvalidArgument(_)));
    assert!(lifecycle.calls.lock().unwrap().is_empty());
    assert!(lifecycle.status_deadlines.lock().unwrap().is_empty());
}

/// Every operation the transports list is one `dispatch` serves. The reverse holds by
/// construction: `dispatch` refuses a method that is not listed. Summaries are prose a model
/// reads, so a line break in the source must not leave a run of spaces in them.
#[test]
fn the_operation_list_and_dispatch_name_the_same_methods() {
    struct Methods(Vec<&'static str>);
    impl OperationVisitor for Methods {
        fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
        where
            Request: schemars::JsonSchema + 'static,
            Response: schemars::JsonSchema + 'static,
        {
            assert!(!summary.is_empty(), "{method} has no summary");
            assert!(!summary.contains("  "), "{method}: {summary}");
            self.0.push(method);
        }
    }
    let mut listed = Methods(Vec::new());
    visit_operations(&mut listed);
    assert_eq!(
        listed.0,
        [
            METHOD_OPEN,
            METHOD_STATUS,
            METHOD_RELEASE,
            METHOD_INDEX,
            METHOD_SEARCH_SYMBOLS,
            METHOD_FILE_OUTLINE,
            METHOD_INDEX_COVERAGE,
            METHOD_NEIGHBORS,
            METHOD_TRACE_PATHS,
            METHOD_CHANGE_IMPACT,
            METHOD_ARCHITECTURE,
            METHOD_FAN,
            METHOD_UNREFERENCED,
            METHOD_SYMBOL_SOURCE,
            METHOD_SEARCH_TEXT,
            METHOD_RANK_SYMBOLS,
            METHOD_DEFINITION,
            METHOD_REFERENCES,
            METHOD_DIAGNOSTICS,
            METHOD_GENERATED_TEXT,
            METHOD_HOVER,
            METHOD_IMPLEMENTATIONS,
            METHOD_CALL_HIERARCHY,
            METHOD_PREPARE_RENAME,
            METHOD_APPLY_EDIT,
            METHOD_CREATE_ANCHOR,
            METHOD_RESOLVE_ANCHORS,
        ]
    );
    let lifecycle = Fake::default();
    for method in &listed.0 {
        let error = dispatch(
            &lifecycle,
            &RequestContext::interactive(),
            ConnectionId(1),
            method,
            json!({}),
        )
        .unwrap_err();
        assert!(
            matches!(error.data, ErrorData::InvalidArgument(_)),
            "{method}: {error:?}"
        );
    }
}

#[test]
fn every_listed_operation_names_its_scope_and_malformed_params_name_none() {
    struct Methods(Vec<&'static str>);
    impl OperationVisitor for Methods {
        fn operation<Request, Response>(&mut self, method: &'static str, _summary: &'static str)
        where
            Request: schemars::JsonSchema + 'static,
            Response: schemars::JsonSchema + 'static,
        {
            self.0.push(method);
        }
    }
    let workspace = "ws_000000000000000000000000000000a1";
    let attachment = "att_000000000000000000000000000000b2";
    let named = [
        (
            METHOD_OPEN,
            json!({"root": "C:/src/one"}),
            CallScope::Root("C:/src/one".into()),
        ),
        (
            METHOD_STATUS,
            json!({"workspace_id": workspace}),
            CallScope::Management,
        ),
        (
            METHOD_RELEASE,
            json!({"workspace_id": workspace, "attachment_id": attachment}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_INDEX,
            json!({"workspace_id": workspace}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_SEARCH_SYMBOLS,
            json!({"workspace_id": workspace, "name": "Widget"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_FILE_OUTLINE,
            json!({"workspace_id": workspace, "path": "a.toy"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_INDEX_COVERAGE,
            json!({"workspace_id": workspace}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_NEIGHBORS,
            json!({"workspace_id": workspace, "symbol": "h", "direction": "incoming"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_TRACE_PATHS,
            json!({"workspace_id": workspace, "from": "h", "to": "h"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_CHANGE_IMPACT,
            json!({"workspace_id": workspace, "base": "commit", "commit": "main"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_ARCHITECTURE,
            json!({"workspace_id": workspace}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_FAN,
            json!({"workspace_id": workspace, "by": "fan_in"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_UNREFERENCED,
            json!({"workspace_id": workspace, "kinds": ["function"]}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_SYMBOL_SOURCE,
            json!({"workspace_id": workspace, "symbol": ""}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_SEARCH_TEXT,
            json!({"workspace_id": workspace, "pattern": "Widget"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_RANK_SYMBOLS,
            json!({"workspace_id": workspace, "name": "Widget"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_DEFINITION,
            json!({"workspace_id": workspace, "path": "a.toy", "line": 1}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_REFERENCES,
            json!({"workspace_id": workspace, "path": "a.toy", "line": 1}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_DIAGNOSTICS,
            json!({"workspace_id": workspace, "path": "a.toy"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_GENERATED_TEXT,
            json!({"workspace_id": workspace, "path": "a.toy", "project": "a.toyproj",
                "generator": "g", "hint_name": "h",
                "revision": {"workspace_id": workspace, "sequence": "1"}}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_HOVER,
            json!({"workspace_id": workspace, "path": "a.toy", "line": 1}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_IMPLEMENTATIONS,
            json!({"workspace_id": workspace, "path": "a.toy", "offset": 0}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_CALL_HIERARCHY,
            json!({"workspace_id": workspace, "path": "a.toy", "line": 1, "direction": "outgoing"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_PREPARE_RENAME,
            json!({"workspace_id": workspace, "path": "a.toy", "line": 1, "new_name": "B"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_APPLY_EDIT,
            json!({"workspace_id": workspace,
                "plan_id": "plan_00000000000000000000000000000001"}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_CREATE_ANCHOR,
            json!({"workspace_id": workspace, "target": {"kind": "file", "path": "a.toy"}}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_RESOLVE_ANCHORS,
            json!({"workspace_id": workspace, "anchors": []}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
    ];
    // A new operation must say what it names, or its calls would all share one turn.
    let mut listed = Methods(Vec::new());
    visit_operations(&mut listed);
    let covered: Vec<_> = named.iter().map(|(method, ..)| *method).collect();
    assert_eq!(listed.0, covered);
    for (method, params, scope) in named {
        assert_eq!(scope_of(method, &params), Some(scope), "{method}");
        assert_eq!(scope_of(method, &json!({})), None, "{method}");
    }
    assert_eq!(
        scope_of(METHOD_STATUS, &json!({"workspace_id": attachment})),
        None
    );
    assert_eq!(scope_of("connect", &json!({"root": "C:/src/one"})), None);

    // A management call names its workspace, or is admitted under the management share.
    let managed = [
        (
            METHOD_WORKSPACE_LIST,
            json!({"limit": 5}),
            CallScope::Management,
        ),
        (
            METHOD_MAINTENANCE_STATUS,
            Value::Null,
            CallScope::Management,
        ),
        (METHOD_MAINTENANCE_RUN, json!({}), CallScope::Management),
        (METHOD_WORKERS, json!({}), CallScope::Management),
        (
            METHOD_WORKERS,
            json!({"workspace_id": workspace}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
        (
            METHOD_RESTART_WORKER,
            json!({"worker": 3}),
            CallScope::Management,
        ),
        (
            METHOD_WARM,
            json!({"workspace_id": workspace}),
            CallScope::Workspace(WorkspaceId(0xa1)),
        ),
    ];
    let mut listed = Methods(Vec::new());
    visit_management(&mut listed);
    let mut covered: Vec<_> = managed.iter().map(|(method, ..)| *method).collect();
    covered.dedup();
    assert_eq!(listed.0, covered);
    for (method, params, scope) in managed {
        assert_eq!(scope_of(method, &params), Some(scope), "{method}");
    }
    assert_eq!(
        scope_of(METHOD_WORKSPACE_LIST, &json!({"limit": "x"})),
        None
    );
    assert_eq!(scope_of(METHOD_RESTART_WORKER, &json!({})), None);
}

#[test]
fn dispatch_does_not_expose_connection_or_maintenance_calls() {
    let lifecycle = Fake::default();
    let cx = RequestContext::interactive();
    for method in [
        "connect",
        "disconnect",
        "maintain",
        "workspace.connect",
        "workspace.disconnect",
        "workspace.maintain",
        "workspace.resolve",
    ] {
        let error = dispatch(&lifecycle, &cx, ConnectionId(1), method, json!({})).unwrap_err();
        assert_eq!(
            error.data,
            ErrorData::UnknownMethod(UnknownMethodData {
                method: method.into()
            })
        );
    }
    assert!(lifecycle.transport_calls.lock().unwrap().is_empty());
}

/// Hover, implementations and call hierarchy reach their operations with every field and
/// answer as their fixtures; a call hierarchy without a direction reaches nothing.
#[test]
fn dispatch_runs_hover_implementations_and_call_hierarchy() {
    let operations = Fake::default();
    let cx = RequestContext::interactive();
    let workspace = WorkspaceIdStr(WorkspaceId(WS));
    let call =
        |method: &str, params: Value| dispatch(&operations, &cx, ConnectionId(1), method, params);
    let response = call(
        METHOD_HOVER,
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 4, "column": 9}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(HoverResponse::from(&hover_answer())).unwrap()
    );
    assert_eq!(
        operations.hovers.lock().unwrap()[0],
        (
            WorkspaceId(WS),
            HoverQuery {
                path: WorkspacePath::new("src/main.toy").unwrap(),
                at: QueryPosition::Line { line: 3, column: 8 },
            }
        )
    );
    call(
        METHOD_IMPLEMENTATIONS,
        json!({"workspace_id": workspace, "path": "src/main.toy", "offset": 7,
            "limit": 3, "cursor": cursor_text()}),
    )
    .unwrap();
    let asked = operations.implementations.lock().unwrap()[0].1.clone();
    assert_eq!(
        (
            asked.at,
            asked.page.limit,
            asked.page.after.map(|c| c.token)
        ),
        (QueryPosition::Offset(7), 3, Some("0a0b".to_owned()))
    );
    let response = call(
        METHOD_CALL_HIERARCHY,
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 4,
            "direction": "incoming"}),
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::to_value(CallHierarchyResponse::from(&call_hierarchy_answer())).unwrap()
    );
    let asked = operations.calls_asked.lock().unwrap()[0].1.clone();
    assert_eq!(
        (asked.direction, asked.page.limit),
        (CallDirection::Incoming, 100)
    );
    let error = call(
        METHOD_CALL_HIERARCHY,
        json!({"workspace_id": workspace, "path": "src/main.toy", "line": 4}),
    )
    .unwrap_err();
    assert!(
        matches!(error.data, ErrorData::InvalidArgument(_)),
        "{error:?}"
    );
    assert_eq!(operations.calls_asked.lock().unwrap().len(), 1);
}

/// A graph answer names the compiler-backed operations for its inferred items only where a
/// provider serves their language in the workspace.
#[test]
fn a_graph_answer_points_to_compiler_backed_operations_only_where_a_provider_serves_them() {
    let cx = RequestContext::interactive();
    let params = json!({
        "workspace_id": WorkspaceIdStr(WorkspaceId(WS)),
        "symbol": {"name": "render"},
        "direction": "outgoing",
    });
    let served = Fake::default();
    let response = dispatch(
        &served,
        &cx,
        ConnectionId(1),
        METHOD_NEIGHBORS,
        params.clone(),
    )
    .unwrap();
    assert_eq!(response["resolve_with"], json!(["semantic.definition"]));
    let unserved = Fake {
        no_compiler: true,
        ..Fake::default()
    };
    for (method, params) in [
        (METHOD_NEIGHBORS, params),
        (
            METHOD_FAN,
            json!({"workspace_id": WorkspaceIdStr(WorkspaceId(WS))}),
        ),
        (
            METHOD_UNREFERENCED,
            json!({"workspace_id": WorkspaceIdStr(WorkspaceId(WS))}),
        ),
    ] {
        let response = dispatch(&unserved, &cx, ConnectionId(1), method, params).unwrap();
        assert_eq!(response.get("resolve_with"), None, "{method}");
    }
}
