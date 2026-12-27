//! The shipped C# plugin over the daemon's real parts, and the parts the scenario runner
//! (`scenario_tests.rs`) and the other daemon tests compose their plugins with: Git
//! checkouts, the walk, the indexer, the SQLite store, the directory watch, the base checkout
//! store and semantic routing.
//! Like `plugins.rs`, this file names the plugins it composes, which is why the language
//! scan exempts it.
//!
//! Two parts are test doubles, and say so: `spawned::Spawned` records every process around the
//! real host, and `Recording` wraps the real plugin to record every
//! view it placed. With `starts: false` it also strips the prepare steps from what it returns
//! and starts no server, so placement is observed without running `dotnet`; with `starts:
//! true` it returns the real placement and starts the real worker, which `scripts/check.ps1`
//! publishes beside the test binaries' directory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::{CapabilitySet, Operation};
use crosscut_contracts::edit::SourceWriter;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, GapReason, PageRequest, ProviderInfo};
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::{
    ProcessHost, ProcessUsage, RequestContext, UsageMeter, UsageSample,
};
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::semantic::{
    AnsweredLocation, CheckoutChoice, DefinitionQuery, DiagnosticsQuery, GeneratedTextQuery,
    Placement, QueryPosition, ReferencesQuery, ResolvedFile, SemanticBackend, SemanticQueries,
    SemanticResult, SemanticWorker, Severity, SharingKey, ViewSpec, WorkerPolicy,
};
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_contracts::store::BATCH_LIMIT;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{
    BaseCheckoutOptions, BaseCheckoutStore, CheckoutWalker, FileWriter, GitCheckoutProbe,
    GitSourceReader, JobProcessHost, ProcessTreeMeter, RandomIds, SystemClock,
};
use crosscut_lang_csharp::CSharpPlugin;
use crosscut_lang_csharp::server::RoslynLanguageServer;
use crosscut_lsp::{
    DeletedFile, Diagnostics, Extensions, Launch, LspServer, LspWorker, Notification, ReadyWhen,
    Sessions, ViewContext, WorkerConfig,
};
use crosscut_service::edit::{EditParts, Edits};
use crosscut_service::graph::StoredGraph;
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_service::semantic::{Semantic, SemanticOptions, SemanticParts};
use crosscut_sqlite::SqliteStore;

use crate::indexing_tests::git_scratch::{Scratch, git};
use crate::indexing_tests::{cx, path, patient_watcher};
use crate::spawned::Spawned;

pub(crate) const CONNECTION: ConnectionId = ConnectionId(1);

/// A real plugin, the C# one unless a test names another, recording each placement. See the
/// module documentation.
pub(crate) struct Recording {
    inner: Arc<dyn LanguagePlugin>,
    starts_servers: bool,
    /// Set by the GameEngine acceptance: a view on a shared base is served by
    /// [`DedicatedOnBase`] under a key of its own workspace, the oracle the worker's answers
    /// are compared with.
    oracle: AtomicBool,
    /// Oracle workers started, one per workspace.
    oracles: AtomicUsize,
    logs: PathBuf,
    pub(crate) starts: AtomicUsize,
    /// The sharing key of every worker started, in order.
    pub(crate) started: Mutex<Vec<SharingKey>>,
    pub(crate) placed: Mutex<Vec<(ViewSpec, Placement)>>,
}

impl LanguagePlugin for Recording {
    fn id(&self) -> LanguageId {
        self.inner.id()
    }
    fn display_name(&self) -> String {
        self.inner.display_name()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        self.inner.recognizes(path)
    }
    fn capabilities(&self) -> CapabilitySet {
        self.inner.capabilities()
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        self.inner.structural_rules()
    }
    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        self.inner.walk_exclusions()
    }
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        self.inner.check_settings(table)
    }
    fn links(
        &self,
        root: &std::path::Path,
        known: Option<&crosscut_contracts::plugin::BuildLinks>,
    ) -> crosscut_contracts::plugin::BuildLinks {
        self.inner.links(root, known)
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        self.inner.projects()
    }
    fn architecture(&self) -> crosscut_contracts::analysis::ArchitectureRules {
        self.inner.architecture()
    }
    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        Some(self)
    }
}

impl SemanticBackend for Recording {
    fn provider(&self) -> ProviderInfo {
        self.inner.semantic().unwrap().provider()
    }

    fn place(&self, view: &ViewSpec) -> Placement {
        let placed = self.inner.semantic().unwrap().place(view);
        self.placed
            .lock()
            .unwrap()
            .push((view.clone(), placed.clone()));
        let mut returned = placed;
        if self.oracle.load(Ordering::SeqCst)
            && let CheckoutChoice::SharedBase(_) = &returned.checkout
        {
            returned.sharing_key = SharingKey(format!(
                "{ORACLE}{}:{}",
                view.workspace.0, returned.sharing_key.0
            ));
        }
        if !self.starts_servers
            && let CheckoutChoice::SharedBase(spec) = &mut returned.checkout
        {
            spec.prepare.clear();
        }
        returned
    }

    fn start_worker<'a>(
        &'a self,
        cx: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.started.lock().unwrap().push(key.clone());
        if !self.starts_servers {
            return Box::pin(async {
                Err(DomainError::Unavailable {
                    operation: Operation::Definition,
                    reason: "this test starts no server".into(),
                })
            });
        }
        if key.0.starts_with(ORACLE) {
            self.oracles.fetch_add(1, Ordering::SeqCst);
            let worker = LspWorker::new(
                Arc::new(DedicatedOnBase),
                host,
                WorkerConfig::new(self.logs.clone()),
            );
            return Box::pin(async move { Ok(worker as Arc<dyn SemanticWorker>) });
        }
        self.inner.semantic().unwrap().start_worker(cx, key, host)
    }
}

/// The sharing-key prefix of the oracle's views.
const ORACLE: &str = "oracle:";

pub(crate) struct World {
    // Dropped last: the registry and router hold handles onto it.
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) registry: Arc<Registry>,
    indexer: Arc<Indexer>,
    semantic: Arc<Semantic>,
    pub(crate) bases: Arc<BaseCheckoutStore>,
    pub(crate) plugin: Arc<Recording>,
    /// Every process the workers started, recorded around the real host.
    pub(crate) spawned: Arc<Spawned>,
}

/// Where `scripts/check.ps1` publishes the worker for the daemon it built: beside
/// `crosscutd.exe`, in a directory above the test binary.
fn bundle() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .skip(1)
        .find(|dir| dir.join("crosscutd.exe").is_file())
        .unwrap_or_else(|| panic!("no crosscutd.exe above {}", exe.display()))
        .to_path_buf()
}

impl World {
    /// Every file the daemon keeps goes beneath `state`. Base checkouts are in `_b`: a short
    /// name, since a native build beneath one is held to `cmd`'s 8191-character line, and
    /// not one a test gives a worktree beside it, or the bases would be inside that worktree.
    pub(crate) fn new(state: &Path, starts_servers: bool) -> Self {
        Self::with_plugins(state, starts_servers, Vec::new())
    }

    /// With `others` beside the recorded C# plugin, and the stored graph that answers
    /// `graph.search_symbols`, as the daemon composes it.
    pub(crate) fn with_plugins(
        state: &Path,
        starts_servers: bool,
        others: Vec<Arc<dyn LanguagePlugin>>,
    ) -> Self {
        Self::with_writer(state, starts_servers, others, Arc::new(FileWriter))
    }

    /// With `writer` as the edit service's: the real one, or one that stops part way
    /// through an application (`edit_tests`).
    pub(crate) fn with_writer(
        state: &Path,
        starts_servers: bool,
        others: Vec<Arc<dyn LanguagePlugin>>,
        writer: Arc<dyn SourceWriter>,
    ) -> Self {
        let csharp = Arc::new(CSharpPlugin::new(state.join("logs")));
        Self::compose(state, starts_servers, csharp, others, writer)
    }

    /// With `primary` recorded instead of the C# plugin, and `others` beside it.
    pub(crate) fn with_primary(
        state: &Path,
        starts_servers: bool,
        primary: Arc<dyn LanguagePlugin>,
        others: Vec<Arc<dyn LanguagePlugin>>,
    ) -> Self {
        Self::compose(state, starts_servers, primary, others, Arc::new(FileWriter))
    }

    fn compose(
        state: &Path,
        starts_servers: bool,
        primary: Arc<dyn LanguagePlugin>,
        others: Vec<Arc<dyn LanguagePlugin>>,
        writer: Arc<dyn SourceWriter>,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let plugin = Arc::new(Recording {
            inner: primary,
            starts_servers,
            oracle: AtomicBool::new(false),
            oracles: AtomicUsize::new(0),
            logs: state.join("logs"),
            starts: AtomicUsize::new(0),
            started: Mutex::default(),
            placed: Mutex::default(),
        });
        let mut plugins: Vec<Arc<dyn LanguagePlugin>> = vec![plugin.clone()];
        plugins.extend(others);
        let store = Arc::new(SqliteStore::open(&state.join("crosscut.db")).unwrap());
        let graph = Arc::new(StoredGraph::new(
            store.clone(),
            store.clone(),
            ProviderInfo {
                name: "tree-sitter".into(),
                version: "test".into(),
            },
            &plugins,
        ));
        let indexer = Indexer::new(
            IndexerParts {
                walker: Arc::new(CheckoutWalker::new()),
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
                watcher: patient_watcher(),
            },
            IndexerOptions::default(),
        );
        let spawned = Spawned::new(Arc::new(JobProcessHost::bundled_from(bundle())));
        let host: Arc<dyn ProcessHost> = spawned.clone();
        let bases = Arc::new(
            BaseCheckoutStore::open(
                state.join("_b"),
                host.clone(),
                plugins.clone(),
                runtime.handle().clone(),
                BaseCheckoutOptions::default(),
            )
            .unwrap(),
        );
        let semantic = Semantic::new(
            SemanticParts {
                indexer: indexer.clone(),
                plugins: plugins.clone(),
                settings: Arc::new(crosscut_host::FileSettings),
                bases: bases.clone(),
                host,
                runtime: runtime.handle().clone(),
            },
            SemanticOptions::default(),
        );
        let edits = Edits::new(EditParts {
            indexer: indexer.clone(),
            semantic: semantic.clone(),
            reader: Arc::new(GitSourceReader::new()),
            writer,
            journal: store.clone(),
            ids: Arc::new(RandomIds),
        });
        let registry = Arc::new(
            Registry::new(
                Arc::new(GitCheckoutProbe::new()),
                store,
                Arc::new(RandomIds),
                Arc::new(SystemClock),
                plugins,
                RegistryOptions::default(),
            )
            .with_indexer(indexer.clone())
            .with_graph(graph.clone())
            .with_analysis(graph)
            .with_semantic(semantic.clone())
            .with_edits(edits),
        );
        registry.connect(CONNECTION, "test");
        Self {
            runtime,
            registry,
            indexer,
            semantic,
            bases,
            plugin,
            spawned,
        }
    }

    pub(crate) fn open(&self, root: &Path) -> WorkspaceId {
        let workspace = self
            .registry
            .open(&cx(), CONNECTION, root)
            .unwrap()
            .description
            .workspace;
        self.registry.index(&cx(), workspace).unwrap();
        workspace
    }

    pub(crate) fn definition(
        &self,
        workspace: WorkspaceId,
        file: &str,
        line: u32,
        column: u32,
    ) -> Result<Answer<Vec<AnsweredLocation>>, DomainError> {
        self.registry.definition(
            &cx(),
            workspace,
            DefinitionQuery {
                path: path(file),
                at: QueryPosition::Line { line, column },
            },
        )
    }

    /// The last view placed for `workspace`, with its placement.
    pub(crate) fn placed(&self, workspace: WorkspaceId) -> (ViewSpec, Placement) {
        self.plugin
            .placed
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(spec, _)| spec.workspace == workspace)
            .cloned()
            .unwrap_or_else(|| panic!("no view of {workspace:?} was placed"))
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.indexer.stop();
    }
}

pub(crate) fn write(root: &Path, relative: &str, text: &str) {
    let file = root.join(relative);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// Copies every file beneath `from` into `to`, keeping relative paths.
pub(crate) fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::create_dir_all(to).unwrap();
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

pub(crate) fn overload_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/overload")
}

/// The definition of `Pick` in `Caller.cs`, once complete, retried while the worker loads.
pub(crate) fn pick(world: &World, workspace: WorkspaceId) -> Answer<Vec<AnsweredLocation>> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let answer = world
            .definition(workspace, "Caller.cs", 0, 37)
            .unwrap_or_else(|e| panic!("definition in {workspace:?}: {e}"));
        if answer.coverage == Coverage::Complete || Instant::now() > deadline {
            return answer;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The load warnings gate A's hand-built GameEngine base showed: a plugin or the architecture
/// project referencing a project without its built output, which MSBuildWorkspace reports
/// as a warning and loads anyway.
const GATE_A_WARNINGS: &[&str] = &["Kiln.FloatingText", "Kiln.Architecture"];

/// The state directory of a GameEngine run: `CROSSCUT_GAMEENGINE_SCRATCH` itself, emptied
/// first, since a run whose worker was still exiting when it ended could not remove it, and
/// removed afterwards. It is used as given, with nothing added beneath it but `b` for the
/// base checkouts, to keep a base's paths short (see [`World::new`]).
fn gameengine_state() -> Scratch {
    let path = PathBuf::from(
        std::env::var_os("CROSSCUT_GAMEENGINE_SCRATCH")
            .expect("CROSSCUT_GAMEENGINE_SCRATCH names a short directory"),
    );
    if path.exists() {
        std::fs::remove_dir_all(&path)
            .unwrap_or_else(|e| panic!("emptying {}: {e}", path.display()));
    }
    std::fs::create_dir_all(&path).unwrap();
    Scratch {
        path: dunce::canonicalize(&path).unwrap(),
    }
}

/// The plan's C# plugin step, on GameEngine: a base prepared from the repository's
/// `crosscut.toml` alone loads with no declaration errors and no load warnings beyond gate A's.
/// Run by hand on a disposable clone of GameEngine whose committed `crosscut.toml` holds the
/// table ADR 0005 §4 shows and the server environment of its `cclsp.json`:
/// `CROSSCUT_GAMEENGINE=<clone> CROSSCUT_GAMEENGINE_SCRATCH=<short directory> cargo test -p
/// crosscutd --bin crosscutd gameengine -- --ignored --nocapture`.
/// The base build takes minutes; the worker's log is printed for the record.
#[test]
#[ignore = "needs a GameEngine clone (CROSSCUT_GAMEENGINE) and minutes of build"]
fn a_gameengine_base_prepared_from_its_crosscut_toml_loads_without_errors() {
    let root = PathBuf::from(
        std::env::var_os("CROSSCUT_GAMEENGINE").expect("CROSSCUT_GAMEENGINE names a clone"),
    );
    // Short: GameEngine's native Box3D build passes every source's full path to `cmd`, whose
    // command line is limited to 8191 characters, so a base deep in the temp directory fails
    // to build where the daemon's own (`%LOCALAPPDATA%/crosscut/base-checkouts`) does not.
    let scratch = gameengine_state();
    let world = World::new(&scratch.path, true);
    let workspace = world.open(&root);
    let started = Instant::now();
    let deadline = started + BASE_LOAD;
    let answer = loop {
        let answer = world
            .definition(workspace, "src/Kiln.Foundation/StableId.cs", 12, 20)
            .unwrap_or_else(|e| panic!("definition: {e}"));
        if answer.coverage == Coverage::Complete || Instant::now() > deadline {
            break answer;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    eprintln!("answered after {:?}: {answer:?}", started.elapsed());
    let (spec, placed) = world.placed(workspace);
    assert_eq!(spec.project.anchor, Some(path(".lsp/Kiln.All.slnx")));
    assert!(
        matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
        "{placed:?}"
    );
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    assert_eq!(
        answer.value.iter().map(|l| &l.file).collect::<Vec<_>>(),
        [&ResolvedFile::Workspace(path(
            "src/Kiln.Foundation/StableId.cs"
        ))]
    );
    // Warming logs each project once it ends; wait for the summary line.
    let log = || -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(scratch.join("logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(found) = std::fs::read_to_string(entry.path().join("worker.log")) {
                text.push_str(&found);
            }
        }
        text
    };
    let warmed = |text: &str| {
        text.lines()
            .any(|l| l.contains(" warmed ") && l.contains(" projects in "))
    };
    while !warmed(&log()) {
        assert!(Instant::now() < deadline, "warming did not end:\n{}", log());
        std::thread::sleep(Duration::from_secs(1));
    }
    let log = log();
    eprintln!("{log}");
    let loaded = log
        .lines()
        .find(|l| l.contains(" loaded "))
        .unwrap_or_default();
    eprintln!("{loaded}");
    let errors: Vec<&str> = log
        .lines()
        .filter(|l| {
            l.contains("warmed ")
                && !l.contains(" 0 declaration errors")
                && l.contains("declaration errors")
        })
        .collect();
    assert_eq!(
        errors,
        Vec::<&str>::new(),
        "projects with declaration errors"
    );
    // A load message is `<time> load <severity>: <text>`.
    let warnings: Vec<&str> = log
        .lines()
        .filter(|l| {
            l.split_once(' ')
                .is_some_and(|(_, rest)| rest.starts_with("load "))
        })
        .collect();
    let beyond: Vec<&&str> = warnings
        .iter()
        .filter(|l| !l.contains("load Warning") || !GATE_A_WARNINGS.iter().any(|p| l.contains(p)))
        .collect();
    assert_eq!(beyond, Vec::<&&str>::new(), "load messages beyond gate A's");
    assert!(warnings.len() <= 4, "{warnings:#?}");
}

// --- ADR 0005's acceptance on GameEngine ---

/// A dedicated `roslyn-language-server` that reads the base checkout, each view's differing
/// files sent as open documents: gate A's oracle. The plugin's own description refuses a base
/// checkout because a file added as a document would land in Roslyn's miscellaneous files;
/// the acceptance edits only files the base has, so that cannot happen here.
struct DedicatedOnBase;

impl LspServer for DedicatedOnBase {
    fn language(&self) -> LanguageId {
        RoslynLanguageServer.language()
    }
    fn launch(&self) -> Launch {
        RoslynLanguageServer.launch()
    }
    fn sessions(&self) -> Sessions {
        RoslynLanguageServer.sessions()
    }
    fn policy(&self) -> WorkerPolicy {
        RoslynLanguageServer.policy()
    }
    fn position_encoding(&self) -> PositionEncoding {
        RoslynLanguageServer.position_encoding()
    }
    fn initialization_options(&self, view: &ViewContext<'_>) -> serde_json::Value {
        RoslynLanguageServer.initialization_options(view)
    }
    fn after_initialized(&self, view: &ViewContext<'_>) -> Vec<Notification> {
        RoslynLanguageServer.after_initialized(view)
    }
    fn configuration(&self, view: &ViewContext<'_>, section: &str) -> Option<serde_json::Value> {
        RoslynLanguageServer.configuration(view, section)
    }
    fn ready_when(&self) -> ReadyWhen {
        RoslynLanguageServer.ready_when()
    }
    fn diagnostics(&self) -> Diagnostics {
        RoslynLanguageServer.diagnostics()
    }
    fn deleted_file(&self) -> DeletedFile {
        RoslynLanguageServer.deleted_file()
    }
    fn language_id(
        &self,
        settings: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        RoslynLanguageServer.language_id(settings, path)
    }
    fn accepts_base_checkout(&self) -> bool {
        true
    }
    fn extensions(&self) -> Extensions {
        RoslynLanguageServer.extensions()
    }
}

/// Where the probe and the edits are.
const OPERATION: &str = "src/Kiln.Editor.Contracts/Operations/Operation.cs";
const PROBE: &str = "    public new static OperationException InvalidParams(string message)\n        => new(InvalidParamsCode, message);\n";

/// Worktree 1 adds a use of the probe and a method with a call to it.
const ADDED: &str = "    public new static OperationException InvalidParams(string message)\n        => new(InvalidParamsCode, message);\n\n    /// <summary>A probe failure.</summary>\n    public static OperationException ProbeFailure()\n        => InvalidParams(\"probe\");\n\n    /// <summary>The probe failure, through its factory.</summary>\n    public static OperationException ProbeTwice()\n        => ProbeFailure();\n";

/// Worktree 2 makes the probe return what cannot be thrown, so each of `Kiln.Editor`'s
/// `throw OperationException.InvalidParams(...)` is an error. The signature is unchanged, so
/// it still hides `KilnException.InvalidParams` and its references stay its own.
const BROKEN: &str =
    "    public new static string InvalidParams(string message)\n        => message;\n";

/// The 0-based line and column of `needle`'s first occurrence in `file`, plus `offset`.
fn position_of(root: &Path, file: &str, needle: &str, offset: u32) -> (u32, u32) {
    let text = std::fs::read_to_string(root.join(file)).unwrap();
    for (line, content) in text.lines().enumerate() {
        if let Some(column) = content.find(needle) {
            return (line as u32, column as u32 + offset);
        }
    }
    panic!("{needle} is not in {file}");
}

/// A location as both servers name it.
pub(crate) fn place(location: &AnsweredLocation) -> String {
    let file = match &location.file {
        ResolvedFile::Workspace(path) => path.as_str().to_owned(),
        ResolvedFile::External(path) => format!("external:{}", path.display()),
        ResolvedFile::Generated(document) => format!("generated:{}", document.hint_name),
    };
    format!("{file}@{}..{}", location.range.start, location.range.end)
}

fn loading(coverage: &Coverage) -> bool {
    matches!(coverage, Coverage::Partial(gaps) if gaps.iter().any(|g| g.reason == GapReason::BackendLoading))
}

/// How long a call that builds and loads a GameEngine base may stay loading: three minutes
/// here, so a stuck run fails soon after.
const BASE_LOAD: Duration = Duration::from_secs(6 * 60);
/// How long a call on a running worker, or one that starts a server on a prepared base or on
/// its own checkout, may stay loading.
const SERVER_LOAD: Duration = Duration::from_secs(3 * 60);

/// Retries `call` while its worker is loading, for at most `limit`.
pub(crate) fn settled<T>(
    what: &str,
    limit: Duration,
    call: impl Fn() -> SemanticResult<T>,
) -> Answer<T>
where
    T: std::fmt::Debug,
{
    let deadline = Instant::now() + limit;
    loop {
        let answer = call().unwrap_or_else(|e| panic!("{what}: {e}"));
        if !loading(&answer.coverage) || Instant::now() > deadline {
            return answer;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

impl World {
    /// Every reference of the symbol at `line`, `column`, all pages, sorted, with the first
    /// page's coverage.
    pub(crate) fn all_references(
        &self,
        workspace: WorkspaceId,
        file: &str,
        (line, column): (u32, u32),
    ) -> (Vec<String>, Coverage) {
        let query = |after| {
            self.registry.references(
                &cx(),
                workspace,
                ReferencesQuery {
                    path: path(file),
                    at: QueryPosition::Line { line, column },
                    include_declaration: true,
                    page: PageRequest { limit: 1024, after },
                },
            )
        };
        let first = settled("references", SERVER_LOAD, || query(None));
        let coverage = first.coverage.clone();
        let mut found: Vec<String> = first.value.items.iter().map(place).collect();
        let mut next = first.value.next;
        while let Some(cursor) = next {
            let page = query(Some(cursor)).unwrap_or_else(|e| panic!("references: {e}"));
            found.extend(page.value.items.iter().map(place));
            next = page.value.next;
        }
        found.sort();
        (found, coverage)
    }

    /// The distinct diagnostics of `file` above hidden severity, as `code@range`, sorted.
    pub(crate) fn file_diagnostics(&self, workspace: WorkspaceId, file: &str) -> Vec<String> {
        let answer = settled("diagnostics", SERVER_LOAD, || {
            self.registry.diagnostics(
                &cx(),
                workspace,
                DiagnosticsQuery {
                    path: path(file),
                    whole_project: false,
                    page: PageRequest {
                        limit: 1024,
                        after: None,
                    },
                },
            )
        });
        assert!(
            answer.value.diagnostics.next.is_none(),
            "{file}: more than a page"
        );
        let mut found: Vec<String> = answer
            .value
            .diagnostics
            .items
            .iter()
            .filter(|d| d.severity != Severity::Hint)
            .map(|d| {
                format!(
                    "{}@{}..{}",
                    d.code.as_deref().unwrap_or("-"),
                    d.location.range.start,
                    d.location.range.end
                )
            })
            .collect();
        // As sets, as gate A compared them: a dedicated server reports a diagnostic once per
        // source that computes it.
        found.sort();
        found.dedup();
        found
    }

    /// The probe's references and the chosen files' diagnostics in `workspace`.
    fn probe(&self, workspace: WorkspaceId, root: &Path, files: &[String]) -> Probe {
        let at = position_of(root, OPERATION, "InvalidParams(string message)", 0);
        let (references, _) = self.all_references(workspace, OPERATION, at);
        let diagnostics = files
            .iter()
            .map(|file| (file.clone(), self.file_diagnostics(workspace, file)))
            .collect();
        Probe {
            references,
            diagnostics,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Probe {
    references: Vec<String>,
    diagnostics: Vec<(String, Vec<String>)>,
}

/// The processes of `sample` started by `root`, directly or not.
fn tree_of(sample: &UsageSample, root: u32) -> Vec<&ProcessUsage> {
    let mut found: Vec<&ProcessUsage> = sample.processes.iter().filter(|p| p.pid == root).collect();
    let mut at = 0;
    while at < found.len() {
        let parent = found[at].pid;
        found.extend(sample.processes.iter().filter(|p| p.parent == Some(parent)));
        at += 1;
    }
    found
}

/// A measured process's executable, or for `dotnet.exe` the assembly it runs: the BuildHost
/// runs as `dotnet <BuildHost>.dll`.
fn program_of(process: &ProcessUsage) -> String {
    if !process.name.eq_ignore_ascii_case("dotnet.exe") {
        return process.name.clone();
    }
    let pid = sysinfo::Pid::from_u32(process.pid);
    let mut system = sysinfo::System::new().unwrap();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
    );
    let assembly = system.process(pid).and_then(|found| {
        found
            .cmd()
            .iter()
            .map(|arg| arg.to_string_lossy())
            .find(|arg| arg.ends_with(".dll"))
            .map(|arg| {
                std::path::Path::new(arg.as_ref())
                    .file_name()
                    .map_or(arg.to_string(), |f| f.to_string_lossy().into_owned())
            })
    });
    format!("dotnet.exe {}", assembly.unwrap_or_default())
}

/// On a failed run, copies the servers' logs beside the state directory, which is removed:
/// `<state>-logs`.
struct KeepLogsOnFailure(PathBuf);

impl Drop for KeepLogsOnFailure {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let kept = self.0.with_file_name(format!(
            "{}-logs",
            self.0.file_name().unwrap().to_string_lossy()
        ));
        for entry in std::fs::read_dir(self.0.join("logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let into = kept.join(entry.file_name());
            let _ = std::fs::create_dir_all(&into);
            for file in std::fs::read_dir(entry.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let _ = std::fs::copy(file.path(), into.join(file.file_name()));
            }
        }
        eprintln!("the servers' logs are in {}", kept.display());
    }
}

fn workers(sample: &UsageSample) -> Vec<&ProcessUsage> {
    sample
        .processes
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("crosscut-csharp-worker.exe"))
        .collect()
}

/// ADR 0005's acceptance on GameEngine, through the composed daemon, on a base prepared from
/// the repository's `crosscut.toml`. One run, since each base is minutes of build:
///
/// - a definition on a method added to a worktree just before the call resolves to it;
/// - references of an engine symbol a sample uses reach the sample, whose built-file reference is linked;
/// - a generated location's text is readable at the answer's revision;
/// - the worker's tree, with the BuildHost its load runs, is in the daemon's measured tree;
/// - a `.csproj` edit is served by the dedicated server on its own checkout;
/// - worktrees on two trees get two worker processes, measured within the 4 GiB claim;
/// - references and diagnostics of the probe equal a dedicated `roslyn-language-server`'s
///   on the same base, in the base and in two edited worktrees, one breaking `Kiln.Editor`.
///
/// Run by hand as the base test is, with `gameengine_acceptance` as the filter.
#[test]
#[ignore = "needs a GameEngine clone (CROSSCUT_GAMEENGINE) and many minutes of build"]
fn gameengine_acceptance_through_the_daemon() {
    // Before anything starts a process: the test process's tree is the daemon's.
    let meter = ProcessTreeMeter::join().expect("join a job");
    let root = PathBuf::from(
        std::env::var_os("CROSSCUT_GAMEENGINE").expect("CROSSCUT_GAMEENGINE names a clone"),
    );
    let scratch = gameengine_state();
    let _logs = KeepLogsOnFailure(scratch.path.clone());
    let world = World::new(&scratch.path, true);
    let worktree = |name: &str| -> PathBuf {
        let at = scratch.join(name);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                at.to_str().unwrap(),
                "HEAD",
            ],
        );
        at
    };
    let (w1, w2, w3, w4) = (
        worktree("w1"),
        worktree("w2"),
        worktree("w3"),
        worktree("w4"),
    );
    let a = world.open(&root);
    let b1 = world.open(&w1);
    let b2 = world.open(&w2);

    // The base loads.
    let started = Instant::now();
    let stable = position_of(&root, "src/Kiln.Foundation/StableId.cs", "StableId", 0);
    // The worker's tree is measured while it loads, when MSBuildWorkspace's BuildHost runs.
    let loaded = AtomicBool::new(false);
    let (first, seen) = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let mut seen: Vec<String> = Vec::new();
            while !loaded.load(Ordering::SeqCst) {
                let sample = meter.sample();
                for worker in workers(&sample) {
                    for process in tree_of(&sample, worker.pid) {
                        let name = program_of(process);
                        if !seen.contains(&name) {
                            seen.push(name);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            seen
        });
        let first = settled("definition", BASE_LOAD, || {
            world.definition(a, "src/Kiln.Foundation/StableId.cs", stable.0, stable.1)
        });
        loaded.store(true, Ordering::SeqCst);
        (first, watcher.join().unwrap())
    });
    eprintln!(
        "base answered after {:?}; the worker's tree held {seen:?}",
        started.elapsed()
    );
    assert!(
        seen.iter()
            .any(|name| name.contains("Microsoft.CodeAnalysis.Workspaces.MSBuild.BuildHost")),
        "{seen:?}"
    );
    assert_eq!(first.coverage, Coverage::Complete, "{first:?}");
    // Each worktree's session is open before its edits, so the edit is all that is new.
    for workspace in [b1, b2] {
        let opened = settled("definition", SERVER_LOAD, || {
            world.definition(
                workspace,
                "src/Kiln.Foundation/StableId.cs",
                stable.0,
                stable.1,
            )
        });
        assert_eq!(opened.coverage, Coverage::Complete, "{opened:?}");
    }

    // ADR 0006: an edit just before the call is in its answer.
    let text = std::fs::read_to_string(root.join(OPERATION)).unwrap();
    assert_eq!(text.matches(PROBE).count(), 1);
    std::fs::write(w1.join(OPERATION), text.replace(PROBE, ADDED)).unwrap();
    let call = position_of(&w1, OPERATION, "=> ProbeFailure();", 3);
    let declared = position_of(&w1, OPERATION, "ProbeFailure()", 0);
    let added = world.definition(b1, OPERATION, call.0, call.1).unwrap();
    assert_eq!(added.coverage, Coverage::Complete, "{added:?}");
    assert_eq!(
        added
            .value
            .iter()
            .map(|l| (&l.file, l.lines.map(|s| s.first)))
            .collect::<Vec<_>>(),
        [(&ResolvedFile::Workspace(path(OPERATION)), Some(declared.0))],
        "{added:?}"
    );
    std::fs::write(w2.join(OPERATION), text.replace(PROBE, BROKEN)).unwrap();

    // ADR 0005 §8: a sample uses `StableId` through a copy of Kiln.Foundation's built file in
    // the editor's output, linked to the project, so its references reach the sample.
    let (found, coverage) = world.all_references(a, "src/Kiln.Foundation/StableId.cs", stable);
    let not_searched: Vec<&str> = match &coverage {
        Coverage::Partial(gaps) => gaps
            .iter()
            .filter(|g| g.reason == GapReason::NotSearched)
            .filter_map(|g| g.path.as_ref().map(WorkspacePath::as_str))
            .collect(),
        Coverage::Complete => Vec::new(),
    };
    assert!(
        !not_searched
            .iter()
            .any(|p| p.starts_with("samples/HueCry/")),
        "{coverage:?}"
    );
    assert!(
        found.iter().any(|f| f.starts_with("samples/HueCry/")),
        "{found:?}"
    );

    // A generated location: `FixedList4<T>.Count` is written by Kiln.Generators.
    let reports = "src/Kiln.Runtime/Networking/Compensation/CompensationReports.cs";
    let count = position_of(&root, reports, "IdLow.Count;", 6);
    let generated = world.definition(a, reports, count.0, count.1).unwrap();
    assert_eq!(generated.coverage, Coverage::Complete, "{generated:?}");
    let [location] = generated.value.as_slice() else {
        panic!("{generated:?}");
    };
    let ResolvedFile::Generated(document) = &location.file else {
        panic!("{generated:?}");
    };
    assert_eq!(document.hint_name, "FixedList4.g.cs", "{document:?}");
    let read = world
        .registry
        .generated_text(
            &cx(),
            a,
            GeneratedTextQuery {
                path: path(reports),
                document: document.clone(),
                revision: generated.revision,
            },
        )
        .unwrap();
    assert_eq!(read.revision, generated.revision);
    assert_eq!(
        &read.value[location.range.start as usize..location.range.end as usize],
        "Count"
    );

    // The worker's tree in the daemon's measurement.
    let sample = meter.sample();
    let running = workers(&sample);
    let [worker] = running.as_slice() else {
        panic!("one worker: {:#?}", sample.processes);
    };
    let tree = tree_of(&sample, worker.pid);
    eprintln!(
        "worker tree once loaded: {:?}; {} processes started in the daemon's tree",
        tree.iter()
            .map(|p| (&p.name, p.committed_bytes >> 20))
            .collect::<Vec<_>>(),
        sample.lifetime.processes_started
    );

    // ADR 0005 §3: a `.csproj` edit moves the view to the dedicated server.
    let foundation = "src/Kiln.Foundation/Kiln.Foundation.csproj";
    let project = std::fs::read_to_string(w3.join(foundation)).unwrap();
    std::fs::write(w3.join(foundation), format!("{project}<!-- edited -->\n")).unwrap();
    let b3 = world.open(&w3);
    let own = settled("definition", SERVER_LOAD, || {
        world.definition(b3, "src/Kiln.Foundation/StableId.cs", stable.0, stable.1)
    });
    let (_, placed) = world.placed(b3);
    assert!(matches!(placed.checkout, CheckoutChoice::Own), "{placed:?}");
    assert!(placed.sharing_key.0.starts_with("own:"), "{placed:?}");
    assert_eq!(own.coverage, Coverage::Complete, "{own:?}");
    assert_eq!(
        own.value.iter().map(|l| &l.file).collect::<Vec<_>>(),
        [&ResolvedFile::Workspace(path(
            "src/Kiln.Foundation/StableId.cs"
        ))]
    );
    world.semantic.release(b3);

    // Two trees, two bases and two processes. A tree a few files from a base the repository
    // already has is served as an overlay on it; one more than an overlay's bound away gets
    // a base of its own tree.
    let listed = std::process::Command::new("git")
        .args(["ls-files", "src/*.cs"])
        .current_dir(&w4)
        .output()
        .unwrap();
    let mut sources: Vec<PathBuf> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .map(|file| w4.join(file))
        .collect();
    sources.sort();
    assert!(sources.len() > BATCH_LIMIT + 50, "{}", sources.len());
    for file in &sources[..BATCH_LIMIT + 50] {
        let source = std::fs::read_to_string(file).unwrap();
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        std::fs::write(file, format!("{source}// another tree{newline}")).unwrap();
    }
    git(&w4, &["commit", "-q", "-am", "another tree"]);
    let b4 = world.open(&w4);
    let other = settled("definition", BASE_LOAD, || {
        world.definition(b4, "src/Kiln.Foundation/StableId.cs", stable.0, stable.1)
    });
    assert_eq!(other.coverage, Coverage::Complete, "{other:?}");
    let (_, first_placed) = world.placed(a);
    let (_, other_placed) = world.placed(b4);
    assert_ne!(first_placed.sharing_key, other_placed.sharing_key);
    let (other_spec, _) = world.placed(b4);
    let head_tree = std::process::Command::new("git")
        .args(["rev-parse", "HEAD^{tree}"])
        .current_dir(&w4)
        .output()
        .unwrap();
    assert_eq!(
        other_spec.base.as_ref().map(|base| base.tree.0.as_str()),
        Some(String::from_utf8_lossy(&head_tree.stdout).trim()),
        "the second view is on its own tree"
    );
    let sample = meter.sample();
    let running = workers(&sample);
    assert_eq!(running.len(), 2, "{:#?}", sample.processes);
    let committed: u64 = running
        .iter()
        .flat_map(|w| tree_of(&sample, w.pid))
        .map(|p| p.committed_bytes)
        .sum();
    eprintln!("two workers commit {} MiB", committed >> 20);
    assert!(committed <= 4 << 30, "{committed}");
    world.semantic.release(b4);

    // The probe, by the worker and then by the oracle on the same base.
    let in_base = world.probe(a, &root, &[]);
    let mut files: Vec<String> = in_base
        .references
        .iter()
        .filter(|r| r.starts_with("src/Kiln.Editor/"))
        .map(|r| r.split('@').next().unwrap().to_owned())
        .collect();
    files.dedup();
    files.truncate(6);
    files.insert(0, OPERATION.to_owned());
    let workspaces = [(a, &root), (b1, &w1), (b2, &w2)];
    let forked: Vec<Probe> = workspaces
        .iter()
        .map(|(workspace, at)| world.probe(*workspace, at, &files))
        .collect();
    world.plugin.oracle.store(true, Ordering::SeqCst);
    for (served, ((workspace, at), forked)) in workspaces.iter().zip(&forked).enumerate() {
        let dedicated = world.probe(*workspace, at, &files);
        assert_eq!(
            world.plugin.oracles.load(Ordering::SeqCst),
            served + 1,
            "the oracle answered {}",
            at.display()
        );
        eprintln!(
            "{}: {} references, diagnostics {:?}",
            at.display(),
            forked.references.len(),
            forked
                .diagnostics
                .iter()
                .map(|(f, d)| (f, d.len()))
                .collect::<Vec<_>>()
        );
        assert_eq!(forked, &dedicated, "in {}", at.display());
        world.semantic.release(*workspace);
    }
    let broken = &forked[2].diagnostics;
    assert!(
        broken
            .iter()
            .any(|(file, found)| file.starts_with("src/Kiln.Editor/") && !found.is_empty()),
        "worktree 2 breaks Kiln.Editor: {broken:?}"
    );
    assert_eq!(forked[1].references.len(), forked[0].references.len() + 1);
    for at in [&w1, &w2, &w3, &w4] {
        git(
            &root,
            &["worktree", "remove", "--force", at.to_str().unwrap()],
        );
    }
}
