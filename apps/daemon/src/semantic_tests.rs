//! Semantic routing (ADR 0003 §1, §3, §4) over the daemon's real parts: Git checkouts, the
//! walk, the indexer, the SQLite store, the directory watch, the base checkout store and
//! `LspWorker`. Two parts are test doubles, and say so:
//!
//! - **The toy language** below: a plugin defined only here, whose projects are its
//!   `*.toyproj` files, whose semantic inputs are a project's file and its `*.data` files,
//!   and whose backend runs `LspWorker` for one shared key.
//! - **The scripted fake server** of `crates/lsp/tests/support`, run in-process by its fake
//!   process host. It answers a definition by finding `def <word>` in the document the
//!   worker opened, so each worktree's answer shows the bytes that worktree holds.
//!
//! The case through the MCP connection is `an_edit_made_while_a_definition_runs_*`.

#[path = "../../../crates/lsp/tests/support/mod.rs"]
mod fake;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Coverage, Cursor, GapReason, Page, PageRequest, ProviderInfo};
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::manage::{Management, ViewCheckout, WarmOutcome, WorkerRun, WorkerState};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::{ProjectCandidate, ProjectDiscovery, SemanticInputs};
use crosscut_contracts::resource::{ManagedProcess, ProcessHost, ProcessSpec, RequestContext};
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::semantic::{
    AnsweredDiagnostics, AnsweredLocation, BaseCheckoutSpec, CheckoutChoice, DefinitionQuery,
    DiagnosticScope, DiagnosticsQuery, GeneratedDocument, GeneratedTextQuery, Placement,
    PrepareStep, QueryPosition, Readiness, ReferencesQuery, ResolvedFile, SemanticBackend,
    SemanticQueries, SemanticResult, SemanticWorker, Severity, SharingKey, ViewSpec, WorkerPolicy,
};
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_contracts::workspace::{Operations, ViewPhase, WorkspaceLifecycle};
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{
    BaseCheckoutOptions, BaseCheckoutStore, CheckoutWalker, GitCheckoutProbe, GitSourceReader,
    JobProcessHost, RandomIds, SystemClock,
};
use crosscut_lsp::{
    DeletedFile, Diagnostics, Extensions, Launch, LspServer, LspWorker, Notification, ReadyWhen,
    Sessions, ViewContext, WorkerConfig,
};
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_service::semantic::{Semantic, SemanticOptions, SemanticParts};
use crosscut_sqlite::SqliteStore;
use serde_json::{Value, json};

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, git, on_one_root};
use crate::indexing_tests::{cx, path, patient_watcher};
use fake::{Fake, FakeSession, Reply, Toy};

const CONNECTION: ConnectionId = ConnectionId(1);

// --- the toy language ---

/// The fake's toy server with the policy a test chooses.
struct Server {
    toy: Toy,
    policy: WorkerPolicy,
}

impl LspServer for Server {
    fn language(&self) -> LanguageId {
        self.toy.language()
    }
    fn launch(&self) -> Launch {
        self.toy.launch()
    }
    fn sessions(&self) -> Sessions {
        self.toy.sessions()
    }
    fn policy(&self) -> WorkerPolicy {
        self.policy
    }
    fn position_encoding(&self) -> PositionEncoding {
        self.toy.position_encoding()
    }
    fn initialization_options(&self, view: &ViewContext<'_>) -> Value {
        self.toy.initialization_options(view)
    }
    fn after_initialized(&self, view: &ViewContext<'_>) -> Vec<Notification> {
        self.toy.after_initialized(view)
    }
    fn configuration(&self, view: &ViewContext<'_>, section: &str) -> Option<Value> {
        self.toy.configuration(view, section)
    }
    fn ready_when(&self) -> ReadyWhen {
        self.toy.ready_when()
    }
    fn diagnostics(&self) -> Diagnostics {
        self.toy.diagnostics()
    }
    fn deleted_file(&self) -> DeletedFile {
        self.toy.deleted_file()
    }
    fn language_id(
        &self,
        settings: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        self.toy.language_id(settings, path)
    }
    fn accepts_base_checkout(&self) -> bool {
        self.toy.accepts_base_checkout()
    }
    fn extensions(&self) -> Extensions {
        self.toy.extensions()
    }
    fn shutdown_grace(&self) -> Duration {
        self.toy.shutdown_grace()
    }
}

/// A language defined only by this plugin. See the module documentation.
struct ToyLanguage {
    server: Arc<dyn LspServer>,
    logs: PathBuf,
    /// Workers its backend started.
    starts: AtomicUsize,
    /// Every view it placed, with where it placed it.
    placed: Mutex<Vec<(ViewSpec, CheckoutChoice)>>,
    /// The prepare steps of its shared base.
    prepare: Mutex<Vec<PrepareStep>>,
}

impl ToyLanguage {
    fn new(server: Server, logs: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::new(server),
            logs,
            starts: AtomicUsize::new(0),
            placed: Mutex::default(),
            prepare: Mutex::default(),
        })
    }

    fn projects(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        let mut found = Vec::new();
        let mut after: Option<WorkspacePath> = None;
        loop {
            let page = snapshot
                .entries(cx, None, after.as_ref(), 512)
                .map_err(|e| DomainError::Internal(format!("{e:?}")))?;
            for entry in &page {
                if entry.path.as_str().ends_with(".toyproj") {
                    found.push(ProjectCandidate {
                        source_files: None,
                        key: entry.path.as_str().to_owned(),
                        kind_label: "toy project".into(),
                        display_name: entry.path.as_str().to_owned(),
                        anchor: Some(entry.path.clone()),
                    });
                }
            }
            match page.last() {
                Some(last) if page.len() == 512 => after = Some(last.path.clone()),
                _ => return Ok(found),
            }
        }
    }
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

impl LanguagePlugin for ToyLanguage {
    fn id(&self) -> LanguageId {
        LanguageId("toy".into())
    }
    fn display_name(&self) -> String {
        "Toy".into()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        [".toy", ".toyproj", ".data"]
            .iter()
            .any(|ext| path.as_str().ends_with(ext))
    }
    fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable(
            "the toy server answers definition, references and diagnostics only",
        );
        for operation in [
            Operation::Definition,
            Operation::References,
            Operation::Diagnostics,
        ] {
            set.set(operation, Availability::Available);
        }
        set
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }
    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        Vec::new()
    }
    fn check_settings(&self, _: &SettingValue) -> Vec<SettingsProblem> {
        Vec::new()
    }
    fn architecture(&self) -> crosscut_contracts::analysis::ArchitectureRules {
        crosscut_contracts::analysis::ArchitectureRules::default()
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        Some(self)
    }
    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        Some(self)
    }
}

impl ProjectDiscovery for ToyLanguage {
    fn discover(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        Ok(self
            .projects(cx, snapshot)?
            .into_iter()
            .filter(|p| after.is_none_or(|a| p.key.as_str() > a))
            .take(limit as usize)
            .collect())
    }

    /// The projects whose directory holds the file, nearest first.
    fn contexts_for(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        file: &WorkspacePath,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        let mut holding: Vec<ProjectCandidate> = self
            .projects(cx, snapshot)?
            .into_iter()
            .filter(|p| {
                let dir = directory(&p.key);
                dir.is_empty() || file.as_str().starts_with(&format!("{dir}/"))
            })
            .collect();
        holding.sort_by_key(|p| std::cmp::Reverse(directory(&p.key).len()));
        Ok(holding)
    }

    fn inputs(
        &self,
        _: &RequestContext,
        _: &dyn Snapshot,
        _: &SettingValue,
        project: &ProjectCandidate,
    ) -> Result<SemanticInputs, DomainError> {
        Ok(SemanticInputs {
            files: project.anchor.iter().cloned().collect(),
            read_from_disk: vec!["*.data".into()],
            ..SemanticInputs::default()
        })
    }
}

impl SemanticBackend for ToyLanguage {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "toy-server".into(),
            version: "1".into(),
        }
    }

    /// A shared base checkout whenever the contract allows one, under one key.
    fn place(&self, view: &ViewSpec) -> Placement {
        let checkout = if view.base.as_ref().is_some_and(|base| !base.inputs_changed) {
            CheckoutChoice::SharedBase(BaseCheckoutSpec {
                copy: Vec::new(),
                copied: Vec::new(),
                include: vec!["*".into()],
                prepare: self.prepare.lock().unwrap().clone(),
            })
        } else {
            CheckoutChoice::Own
        };
        self.placed
            .lock()
            .unwrap()
            .push((view.clone(), checkout.clone()));
        Placement {
            sharing_key: SharingKey("toy".into()),
            checkout,
            first_view_bytes: 0,
            later_view_bytes: 0,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        _: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let worker = LspWorker::new(
            self.server.clone(),
            host,
            WorkerConfig::new(self.logs.clone()),
        );
        Box::pin(async move { Ok(worker as Arc<dyn SemanticWorker>) })
    }
}

// --- the scripted server ---

/// What the script saw, and how the test steers it.
#[derive(Default)]
struct Script {
    fake: OnceLock<Weak<Fake>>,
    in_flight: AtomicUsize,
    in_flight_peak: AtomicUsize,
    open_peak: AtomicUsize,
    delay: Mutex<Duration>,
    /// The character of each definition request's position, in the order they arrived.
    arrivals: Mutex<Vec<u64>>,
    /// While set, a definition reports on the first channel and waits on the second.
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl Script {
    /// Sessions the client initialized and has not ended.
    fn open_sessions(&self) -> usize {
        let Some(fake) = self.fake.get().and_then(Weak::upgrade) else {
            return 0;
        };
        (0..fake.session_count())
            .filter(|&n| {
                let methods = fake.session(n).methods();
                methods.iter().any(|m| m == "initialized") && !methods.iter().any(|m| m == "exit")
            })
            .count()
    }

    fn answer(&self, session: &FakeSession, method: &str, params: &Value) -> Reply {
        match method {
            "textDocument/definition" => {}
            "textDocument/references" => return Reply::Result(references(session, params)),
            "textDocument/diagnostic" => return Reply::Result(diagnostics(session, params)),
            "crosscut/generatedText" => return Reply::Result(json!({"text": GENERATED})),
            _ => return Reply::Result(Value::Null),
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.in_flight_peak.fetch_max(now, Ordering::SeqCst);
        self.open_peak
            .fetch_max(self.open_sessions(), Ordering::SeqCst);
        self.arrivals
            .lock()
            .unwrap()
            .push(params["position"]["character"].as_u64().unwrap_or_default());
        let gate = self.gate.lock().unwrap().take();
        if let Some((arrived, release)) = gate {
            arrived.send(()).unwrap();
            release.recv().unwrap();
        }
        std::thread::sleep(*self.delay.lock().unwrap());
        let uri = params["textDocument"]["uri"].as_str().unwrap().to_owned();
        let line = params["position"]["line"].as_u64().unwrap() as usize;
        let character = params["position"]["character"].as_u64().unwrap() as usize;
        // An open document's text, else the file on disk, as a server reads it.
        let docs = session.docs();
        let text = docs
            .get(&uri)
            .map(|(_, text)| text.clone())
            .or_else(|| std::fs::read_to_string(crosscut_lsp::uri_path(&uri)?).ok());
        let reply = text.as_ref().and_then(|text| {
            let at: Vec<char> = text.lines().nth(line)?.chars().collect();
            let word_char = |c: &char| c.is_alphanumeric() || *c == '_';
            let mut start = character.min(at.len());
            while start > 0 && word_char(&at[start - 1]) {
                start -= 1;
            }
            let word: String = at[start..].iter().take_while(|c| word_char(c)).collect();
            if word == "made" {
                return Some(json!([{
                    "uri": generated_uri(&uri),
                    "range": fake::range(0, 6, 0, 10),
                }]));
            }
            let wanted = format!("def {word}");
            let found = text.lines().position(|l| l == wanted)? as u32;
            Some(json!([{
                "uri": uri,
                "range": fake::range(found, 4, found, 4 + word.chars().count() as u32),
            }]))
        });
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Reply::Result(reply.unwrap_or(json!([])))
    }
}

/// The text of every generated document: `made` is at line 0, characters 6 to 10.
const GENERATED: &str = "class made {}\n";

/// The generated document `made.g.toy` of the project beside the document at `uri`.
fn generated_uri(uri: &str) -> String {
    let project = crosscut_lsp::uri_path(uri)
        .unwrap()
        .with_file_name("app.toyproj");
    let file = crosscut_lsp::file_uri(&project);
    format!(
        "crosscut-generated:{}?generator=Toy.Gen&hint=made.g.toy",
        file.strip_prefix("file://").unwrap()
    )
}

/// An open document's text, else the file on disk, as a server reads it.
fn document(session: &FakeSession, uri: &str) -> Option<String> {
    session
        .docs()
        .get(uri)
        .map(|(_, text)| text.clone())
        .or_else(|| std::fs::read_to_string(crosscut_lsp::uri_path(uri)?).ok())
}

/// Every `def <word>` and `use <word>` line of the document for the word at the position,
/// the `def` lines only when declarations are asked for.
fn references(session: &FakeSession, params: &Value) -> Value {
    let uri = params["textDocument"]["uri"].as_str().unwrap();
    let line = params["position"]["line"].as_u64().unwrap() as usize;
    let declarations = params["context"]["includeDeclaration"]
        .as_bool()
        .unwrap_or(true);
    let Some(text) = document(session, uri) else {
        return json!([]);
    };
    let Some(word) = text
        .lines()
        .nth(line)
        .and_then(|l| l.split_once(' '))
        .map(|(_, w)| w)
    else {
        return json!([]);
    };
    let found: Vec<Value> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| {
            *l == format!("use {word}") || (declarations && *l == format!("def {word}"))
        })
        .map(|(n, _)| {
            let n = n as u32;
            json!({"uri": uri, "range": fake::range(n, 4, n, 4 + word.chars().count() as u32)})
        })
        .collect();
    json!(found)
}

/// An error, code `T1`, on every line of the document that starts with `bad`.
fn diagnostics(session: &FakeSession, params: &Value) -> Value {
    let uri = params["textDocument"]["uri"].as_str().unwrap();
    let text = document(session, uri).unwrap_or_default();
    let items: Vec<Value> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.starts_with("bad"))
        .map(|(n, l)| {
            let n = n as u32;
            json!({"range": fake::range(n, 0, n, l.chars().count() as u32), "severity": 1,
                "code": "T1", "message": "bad line"})
        })
        .collect();
    json!({"kind": "full", "items": items})
}

/// Each spawn's process exits as it starts, as a server that crashes on every start does.
struct Crashing(Arc<dyn ProcessHost>);

impl ProcessHost for Crashing {
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            let process = self.0.spawn(cx, spec).await?;
            process.kill();
            Ok(process)
        })
    }
    fn bundled_program(&self, relative: &Path) -> Option<PathBuf> {
        self.0.bundled_program(relative)
    }
}

/// A server not installed until the test installs it: until then each spawn is the real
/// host's, of a program on no `PATH`, and fails as starting a missing server does.
struct Uninstalled {
    fake: Arc<dyn ProcessHost>,
    installed: std::sync::atomic::AtomicBool,
    attempts: AtomicUsize,
}

impl ProcessHost for Uninstalled {
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.installed.load(Ordering::SeqCst) {
                return self.fake.spawn(cx, spec).await;
            }
            let missing = ProcessSpec {
                program: PathBuf::from("crosscut-no-such-language-server"),
                ..spec
            };
            JobProcessHost::new().spawn(cx, missing).await
        })
    }
    fn bundled_program(&self, relative: &Path) -> Option<PathBuf> {
        self.fake.bundled_program(relative)
    }
}

// --- the composed daemon ---

struct World {
    runtime: tokio::runtime::Runtime,
    registry: Arc<Registry>,
    indexer: Arc<Indexer>,
    semantic: Arc<Semantic>,
    bases: Arc<BaseCheckoutStore>,
    language: Arc<ToyLanguage>,
    fake: Arc<Fake>,
    script: Arc<Script>,
}

impl World {
    fn new(scratch: &Scratch, server: Server, options: SemanticOptions, crash: bool) -> Self {
        Self::with_grace(
            scratch,
            server,
            options,
            crash,
            BaseCheckoutOptions::default().grace,
        )
    }

    /// `grace` is the base checkout store's own, before any worker raises it.
    fn with_grace(
        scratch: &Scratch,
        server: Server,
        options: SemanticOptions,
        crash: bool,
        grace: Duration,
    ) -> Self {
        Self::with_host(scratch, server, options, grace, |fake| {
            if crash {
                Arc::new(Crashing(fake))
            } else {
                fake
            }
        })
    }

    /// With the fake's host as `host` makes it.
    fn with_host(
        scratch: &Scratch,
        server: Server,
        options: SemanticOptions,
        grace: Duration,
        host: impl FnOnce(Arc<dyn ProcessHost>) -> Arc<dyn ProcessHost>,
    ) -> Self {
        Self::with_watcher(scratch, server, options, grace, host, patient_watcher())
    }

    /// With the indexer's change watcher as `watcher`.
    fn with_watcher(
        scratch: &Scratch,
        server: Server,
        options: SemanticOptions,
        grace: Duration,
        host: impl FnOnce(Arc<dyn ProcessHost>) -> Arc<dyn ProcessHost>,
        watcher: Arc<dyn crosscut_contracts::host::ChangeWatcher>,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let script = Arc::new(Script::default());
        let answering = script.clone();
        let fake =
            Fake::new(move |session, method, params| answering.answer(session, method, params));
        script.fake.set(Arc::downgrade(&fake)).unwrap();
        let logs = scratch.join("logs");
        let language = ToyLanguage::new(server, logs);
        let plugins: Vec<Arc<dyn LanguagePlugin>> = vec![language.clone()];
        let store = Arc::new(SqliteStore::open(&scratch.join("crosscut.db")).unwrap());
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
                watcher,
            },
            IndexerOptions::default(),
        );
        let bases = Arc::new(
            BaseCheckoutStore::open(
                scratch.join("base-checkouts"),
                Arc::new(JobProcessHost::new()),
                plugins.clone(),
                runtime.handle().clone(),
                BaseCheckoutOptions {
                    grace,
                    ..BaseCheckoutOptions::default()
                },
            )
            .unwrap(),
        );
        let host = host(fake.host());
        let semantic = Semantic::new(
            SemanticParts {
                indexer: indexer.clone(),
                plugins: plugins.clone(),
                settings: Arc::new(crosscut_host::FileSettings),
                bases: bases.clone(),
                host,
                runtime: runtime.handle().clone(),
            },
            options,
        );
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
            .with_semantic(semantic.clone()),
        );
        registry.connect(CONNECTION, "test");
        Self {
            runtime,
            registry,
            indexer,
            semantic,
            bases,
            language,
            fake,
            script,
        }
    }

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

    fn definition(
        &self,
        workspace: WorkspaceId,
        file: &str,
        line: u32,
        column: u32,
    ) -> crosscut_contracts::semantic::SemanticResult<
        Vec<crosscut_contracts::semantic::AnsweredLocation>,
    > {
        self.registry.definition(
            &cx(),
            workspace,
            DefinitionQuery {
                path: path(file),
                at: QueryPosition::Line { line, column },
            },
        )
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.indexer.stop();
    }
}

fn per_view() -> Server {
    Server {
        toy: Toy::per_view(),
        policy: WorkerPolicy {
            max_views: 1,
            max_concurrent_requests: 4,
            idle_stop: None,
        },
    }
}

fn shared(max_views: u32, max_concurrent_requests: u32, idle_stop: Option<Duration>) -> Server {
    Server {
        toy: Toy::daemon(),
        policy: WorkerPolicy {
            max_views,
            max_concurrent_requests,
            idle_stop,
        },
    }
}

/// A toy source whose `use alpha` is on the line after `def alpha`, `blank` lines down.
fn source(blank: usize) -> String {
    format!("{}def alpha\nuse alpha\n", "\n".repeat(blank))
}

/// A repository of two toy projects, each a project file and a source, committed.
fn toy_repository(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    for project in ["p1", "p2"] {
        std::fs::create_dir_all(root.join(project)).unwrap();
        std::fs::write(root.join(project).join("app.toyproj"), "project\n").unwrap();
        std::fs::write(root.join(project).join("main.toy"), source(0)).unwrap();
        std::fs::write(root.join(project).join("table.data"), "rows\n").unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "toy"]);
    root.to_path_buf()
}

/// The definition of `alpha` at its use in `file` of a worktree whose sources start with
/// `blank` empty lines: in that file, on that worktree's line, complete.
fn assert_alpha(
    answer: &crosscut_contracts::evidence::Answer<
        Vec<crosscut_contracts::semantic::AnsweredLocation>,
    >,
    workspace: WorkspaceId,
    file: &str,
    blank: u32,
) {
    assert_eq!(answer.revision.workspace_id, workspace, "{answer:?}");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    assert_eq!(answer.value.len(), 1, "{answer:?}");
    let location = &answer.value[0];
    assert_eq!(
        location.file,
        ResolvedFile::Workspace(path(file)),
        "{answer:?}"
    );
    let lines = location.lines.expect("the service read the file's lines");
    assert_eq!((lines.first, lines.last), (blank, blank), "{answer:?}");
    // `alpha` after `def ` on that line.
    assert_eq!(location.range.end - location.range.start, 5);
}

/// Sixteen views (two projects in each of eight worktrees, four in each of two
/// repositories) through one shared worker whose policy holds eight views and four
/// concurrent requests. Every concurrent call answers from its own worktree's bytes at its
/// workspace's revision; the server never held more than eight sessions or four requests at
/// once; one worker started; and the worktrees of each repository read one base checkout.
#[test]
fn sixteen_views_over_eight_worktrees_and_two_repositories_share_a_worker_that_holds_eight() {
    on_one_root("semantic-sixteen", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            false,
        );
        *world.script.delay.lock().unwrap() = Duration::from_millis(15);
        let mut checkouts = Vec::new();
        for repository in ["a", "b"] {
            let main = toy_repository(&scratch.join(repository));
            checkouts.push(main.clone());
            for n in 1..4 {
                let worktree = scratch.join(&format!("{repository}-wt{n}"));
                add_worktree(&main, &worktree, &format!("{repository}-{n}"));
                checkouts.push(worktree);
            }
        }
        // Worktree k's sources start k lines down: an overlay that is not a semantic input.
        let mut opened = Vec::new();
        for (k, root) in checkouts.iter().enumerate() {
            for project in ["p1", "p2"] {
                std::fs::write(root.join(project).join("main.toy"), source(k)).unwrap();
            }
            opened.push((world.open(root), k as u32));
        }
        let calls: Vec<(WorkspaceId, &str, u32)> = opened
            .iter()
            .flat_map(|&(workspace, k)| {
                ["p1/main.toy", "p2/main.toy"].map(|file| (workspace, file, k))
            })
            .collect();
        assert_eq!(calls.len(), 16);
        for _round in 0..3 {
            std::thread::scope(|scope| {
                for &(workspace, file, k) in &calls {
                    let world = &world;
                    scope.spawn(move || {
                        let answer = world
                            .definition(workspace, file, k + 1, 4)
                            .unwrap_or_else(|e| panic!("{file} of {workspace:?}: {e}"));
                        assert_alpha(&answer, workspace, file, k);
                    });
                }
            });
        }
        assert!(
            world.script.open_peak.load(Ordering::SeqCst) <= 8,
            "the server held {} sessions at once",
            world.script.open_peak.load(Ordering::SeqCst)
        );
        assert!(
            world.fake.session_count() > 8,
            "sixteen views through eight places need evictions"
        );
        let peak = world.script.in_flight_peak.load(Ordering::SeqCst);
        assert!((1..=4).contains(&peak), "{peak} requests at once");
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            world.fake.spawns.lock().unwrap().len(),
            1,
            "one listening server"
        );
        let usage = world.bases.usage();
        assert_eq!(
            usage.checkouts, 2,
            "one base checkout per repository: {usage:?}"
        );
    });
}

/// An overlay that edits a project file or a `read_from_disk` file is placed on its own
/// checkout; one that edits only a source shares the base checkout. The server's root for
/// each view is where the service pointed it.
#[test]
fn an_overlay_that_edits_a_semantic_input_reads_its_own_checkout_and_one_that_does_not_shares_the_base()
 {
    on_one_root("semantic-placement", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            false,
        );
        let main = toy_repository(&scratch.join("repo"));
        let edits = [
            ("source", "p1/main.toy", source(1)),
            ("project", "p1/app.toyproj", "project changed\n".to_owned()),
            ("data", "p1/table.data", "other rows\n".to_owned()),
        ];
        let mut roots = Vec::new();
        for (name, file, text) in &edits {
            let worktree = scratch.join(&format!("wt-{name}"));
            add_worktree(&main, &worktree, name);
            std::fs::write(worktree.join(file), text).unwrap();
            let workspace = world.open(&worktree);
            let blank = u32::from(*name == "source");
            let answer = world
                .definition(workspace, "p1/main.toy", blank + 1, 4)
                .unwrap();
            assert_alpha(&answer, workspace, "p1/main.toy", blank);
            roots.push(worktree);
        }
        let placed = world.language.placed.lock().unwrap().clone();
        let choice = |root: &Path| {
            placed
                .iter()
                .find(|(spec, _)| spec.root == root)
                .map(|(spec, choice)| (spec.base.clone().unwrap(), choice.clone()))
                .unwrap()
        };
        let (base, source_choice) = choice(&roots[0]);
        assert!(!base.inputs_changed);
        assert!(matches!(source_choice, CheckoutChoice::SharedBase(_)));
        for root in &roots[1..] {
            let (base, own) = choice(root);
            assert!(base.inputs_changed, "{}", root.display());
            assert_eq!(own, CheckoutChoice::Own, "{}", root.display());
        }
        // Where each session's server was pointed, from its initialization options.
        let server_roots: Vec<PathBuf> = (0..world.fake.session_count())
            .map(|n| {
                let initialize = world.fake.session(n).wait_method("initialize");
                PathBuf::from(
                    initialize["params"]["initializationOptions"]["root"]
                        .as_str()
                        .unwrap(),
                )
            })
            .collect();
        let bases = scratch.join("base-checkouts");
        assert_eq!(server_roots.len(), 3, "{server_roots:?}");
        assert_eq!(
            server_roots
                .iter()
                .filter(|r| r.starts_with(&bases))
                .count(),
            1,
            "{server_roots:?}"
        );
        for root in &roots[1..] {
            assert!(server_roots.contains(root), "{server_roots:?}");
        }
        assert_eq!(world.bases.usage().held, 1);
        // The last client detaching closes every view, which releases the base checkout.
        world.registry.disconnect(CONNECTION);
        let deadline = Instant::now() + fake::WAIT;
        while (0..world.fake.session_count())
            .any(|n| !world.fake.session(n).methods().iter().any(|m| m == "exit"))
            || world.bases.usage().held != 0
        {
            assert!(
                Instant::now() < deadline,
                "the views were not closed on detach"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}

/// Where the server of `session` was pointed, from its initialization options.
fn server_root(world: &World, session: usize) -> PathBuf {
    let initialize = world.fake.session(session).wait_method("initialize");
    PathBuf::from(
        initialize["params"]["initializationOptions"]["root"]
            .as_str()
            .unwrap(),
    )
}

/// A view on the shared base whose worktree then edits a semantic input is closed and
/// opened again on the worktree's own checkout: the base session ends, the new one is rooted
/// at the worktree, and the answer is complete.
#[test]
fn a_view_whose_inputs_change_is_closed_and_reopened_on_its_own_checkout() {
    on_one_root("semantic-reopen", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            false,
        );
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        let workspace = world.open(&worktree);
        let first = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&first, workspace, "p1/main.toy", 0);
        assert_eq!(world.fake.session_count(), 1);
        assert!(server_root(&world, 0).starts_with(scratch.join("base-checkouts")));

        std::fs::write(worktree.join("p1/app.toyproj"), "project changed\n").unwrap();
        let second = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&second, workspace, "p1/main.toy", 0);
        assert!(second.revision.sequence > first.revision.sequence);
        assert_eq!(world.fake.session_count(), 2, "the view was not reopened");
        world.fake.session(0).wait_method("exit");
        assert_eq!(server_root(&world, 1), worktree);
        let placed = world.language.placed.lock().unwrap().clone();
        assert_eq!(placed.last().unwrap().1, CheckoutChoice::Own);
    });
}

/// A view on the shared base whose worktree then edits a source (not an input) keeps its
/// session: the worker is sent the edited document before the next definition, which
/// answers from the edit at the newer revision.
#[test]
fn a_shared_base_view_syncs_to_a_newer_revision_in_the_same_session() {
    on_one_root("semantic-sync", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            false,
        );
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        let workspace = world.open(&worktree);
        let first = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&first, workspace, "p1/main.toy", 0);
        assert!(server_root(&world, 0).starts_with(scratch.join("base-checkouts")));

        std::fs::write(worktree.join("p1/main.toy"), source(1)).unwrap();
        let second = world.definition(workspace, "p1/main.toy", 2, 4).unwrap();
        assert_alpha(&second, workspace, "p1/main.toy", 1);
        assert!(second.revision.sequence > first.revision.sequence);
        assert_eq!(world.fake.session_count(), 1, "the view was reopened");
        let received = world.fake.session(0).received();
        let method = |m: &Value| m["method"].as_str().unwrap_or_default().to_owned();
        assert!(!received.iter().any(|m| method(m) == "exit"));
        let definitions: Vec<usize> = received
            .iter()
            .enumerate()
            .filter(|(_, m)| method(m) == "textDocument/definition")
            .map(|(n, _)| n)
            .collect();
        assert_eq!(definitions.len(), 2, "{received:#?}");
        // The request's document is opened before the first call; the edit follows it.
        let edited = received
            .iter()
            .enumerate()
            .skip(definitions[0])
            .position(|(_, m)| {
                matches!(
                    method(m).as_str(),
                    "textDocument/didOpen" | "textDocument/didChange"
                ) && m["params"]["textDocument"]["uri"]
                    .as_str()
                    .is_some_and(|uri| uri.ends_with("p1/main.toy"))
            })
            .map(|n| n + definitions[0])
            .expect("the edited document reached the server");
        assert!(edited < definitions[1], "{received:#?}");
    });
}

/// A shared worker that serves one request at a time: while one repository has a burst of
/// calls queued, a call from another repository is the next one served, not the last.
#[test]
fn one_repositorys_burst_does_not_hold_up_another_repositorys_call_on_a_shared_worker() {
    on_one_root("semantic-fair", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 1, None),
            SemanticOptions::default(),
            false,
        );
        *world.script.delay.lock().unwrap() = Duration::from_millis(40);
        let busy = world.open(&toy_repository(&scratch.join("busy")));
        let other = world.open(&toy_repository(&scratch.join("other")));
        // Open both views first, so the burst below is only requests.
        for workspace in [busy, other] {
            world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        }
        let before = world.script.arrivals.lock().unwrap().len();
        std::thread::scope(|scope| {
            // Distinct positions, so no two calls share one server request.
            for (file, column) in ["p1/main.toy", "p2/main.toy"]
                .into_iter()
                .flat_map(|file| (5..9).map(move |column| (file, column)))
            {
                let world = &world;
                scope.spawn(move || world.definition(busy, file, 1, column).unwrap());
            }
            let deadline = Instant::now() + fake::WAIT;
            while world.script.arrivals.lock().unwrap().len() < before + 2 {
                assert!(Instant::now() < deadline, "the burst never started");
                std::thread::sleep(Duration::from_millis(2));
            }
            let started = world.script.arrivals.lock().unwrap().len();
            // The burst's columns are 5 to 8; the other repository asks at column 3, which
            // only its call uses after the views were opened.
            world.definition(other, "p1/main.toy", 1, 3).unwrap();
            let arrivals = world.script.arrivals.lock().unwrap().clone();
            let at = arrivals
                .iter()
                .rposition(|&character| character == 3)
                .unwrap();
            // Every arrival from `started` on before the other repository's is the busy one's.
            assert!(
                at <= started + 1,
                "the other repository's call arrived {} requests after it was made: {arrivals:?}",
                at - started
            );
        });
    });
}

/// A server that crashes on every start is opened again after a backoff, a bounded number
/// of times, then given up: the call is `Unavailable` with the reason, the view reads
/// failed with it, status reports definition unavailable with it, and a later call starts
/// nothing.
#[test]
fn a_server_that_crashes_on_every_start_is_given_up_after_a_bounded_number_of_restarts() {
    on_one_root("semantic-crash", |scratch| {
        let options = SemanticOptions {
            restarts: 2,
            restart_backoff: Duration::from_millis(20),
            ..SemanticOptions::default()
        };
        let world = World::new(scratch, per_view(), options, true);
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let error = world
            .definition(workspace, "p1/main.toy", 1, 4)
            .unwrap_err();
        let DomainError::Unavailable { operation, reason } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(*operation, Operation::Definition);
        assert!(reason.contains("given up"), "{reason}");
        assert_eq!(
            world.fake.spawns.lock().unwrap().len(),
            3,
            "the first start and two restarts"
        );
        let views = world.semantic.views(workspace);
        assert_eq!(views.len(), 1, "{views:?}");
        let ViewPhase::Open(Readiness::Failed { reason: why }) = &views[0].1.phase else {
            panic!("{views:?}");
        };
        assert!(reason.contains(why.as_str()), "{why} in {reason}");
        let status = world.registry.status(&cx(), workspace).unwrap();
        let toy = status
            .languages
            .iter()
            .find(|l| l.id == LanguageId("toy".into()))
            .unwrap();
        assert!(
            matches!(toy.capabilities.get(Operation::Definition), Availability::Unavailable { reason } if reason == *why),
            "{:?}",
            toy.capabilities.get(Operation::Definition)
        );
        assert!(world.definition(workspace, "p2/main.toy", 1, 4).is_err());
        assert_eq!(
            world.fake.spawns.lock().unwrap().len(),
            3,
            "a given-up worker starts nothing"
        );
    });
}

/// The follow-up "A worker given up stays given up until the daemon restarts": a server that
/// is not installed is given up after its restarts, and calls answer `Unavailable` without
/// starting anything until the retry wait passes. Installed meanwhile, the next call after
/// the wait starts it and is answered, the view reads ready and status offers definition
/// again, without a daemon restart. A server still missing at the retry is tried once and
/// given up again, with the wait doubled.
#[test]
fn a_given_up_server_is_tried_again_after_a_wait_and_serves_once_installed() {
    on_one_root("semantic-retry", |scratch| {
        let options = SemanticOptions {
            restarts: 1,
            restart_backoff: Duration::from_millis(10),
            retry_given_up: Duration::from_millis(400),
            ..SemanticOptions::default()
        };
        let installable: Arc<OnceLock<Arc<Uninstalled>>> = Arc::default();
        let made = installable.clone();
        let world = World::with_host(
            scratch,
            per_view(),
            options,
            BaseCheckoutOptions::default().grace,
            move |fake| {
                let host = Arc::new(Uninstalled {
                    fake,
                    installed: std::sync::atomic::AtomicBool::new(false),
                    attempts: AtomicUsize::new(0),
                });
                made.set(host.clone()).ok().unwrap();
                host
            },
        );
        let host = installable.get().unwrap().clone();
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let starts = || host.attempts.load(Ordering::SeqCst);
        let given_up = |error: DomainError| {
            let DomainError::Unavailable { reason, .. } = &error else {
                panic!("{error:?}");
            };
            assert!(reason.contains("given up"), "{reason}");
            assert!(
                reason.contains("crosscut-no-such-language-server"),
                "the missing program named: {reason}"
            );
        };
        // The first start and one retry within the call fail, then it is given up.
        given_up(
            world
                .definition(workspace, "p1/main.toy", 1, 4)
                .unwrap_err(),
        );
        let gave_up = Instant::now();
        assert_eq!(starts(), 2);
        given_up(
            world
                .definition(workspace, "p1/main.toy", 1, 4)
                .unwrap_err(),
        );
        assert_eq!(starts(), 2, "nothing is started while given up");

        // Still missing at the retry: one start, given up again for twice the wait.
        std::thread::sleep(Duration::from_millis(450).saturating_sub(gave_up.elapsed()));
        given_up(
            world
                .definition(workspace, "p1/main.toy", 1, 4)
                .unwrap_err(),
        );
        assert_eq!(starts(), 3, "one start at the retry");
        let again = Instant::now();
        host.installed.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(500));
        given_up(
            world
                .definition(workspace, "p1/main.toy", 1, 4)
                .unwrap_err(),
        );
        assert_eq!(starts(), 3, "the second wait is twice the first");

        std::thread::sleep(Duration::from_millis(850).saturating_sub(again.elapsed()));
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        assert_eq!(starts(), 4);
        let views = world.semantic.views(workspace);
        assert!(
            views
                .iter()
                .all(|(_, v)| !matches!(v.phase, ViewPhase::Open(Readiness::Failed { .. }))),
            "{views:?}"
        );
        let status = world.registry.status(&cx(), workspace).unwrap();
        let toy = status
            .languages
            .iter()
            .find(|l| l.id == LanguageId("toy".into()))
            .unwrap();
        assert!(
            !matches!(
                toy.capabilities.get(Operation::Definition),
                Availability::Unavailable { .. }
            ),
            "{:?}",
            toy.capabilities.get(Operation::Definition)
        );
    });
}

/// A server that exits after answering is started again and its view reopened without a
/// call; the next call is answered by the restarted server. Meanwhile `workspace.status`
/// shows the view being opened again.
#[test]
fn a_server_that_stops_is_restarted_and_its_views_reopened() {
    on_one_root("semantic-restart", |scratch| {
        let options = SemanticOptions {
            // Long enough for status to be read during the restart's backoff.
            restart_backoff: Duration::from_millis(600),
            ..SemanticOptions::default()
        };
        let world = World::new(scratch, per_view(), options, false);
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        world.fake.process(0).exit(9);
        let deadline = Instant::now() + fake::WAIT;
        loop {
            let status = world.registry.status(&cx(), workspace).unwrap();
            let views = &status
                .languages
                .iter()
                .find(|l| l.id == LanguageId("toy".into()))
                .unwrap()
                .views;
            if views.len() == 1 && matches!(views[0].phase, ViewPhase::Opening { .. }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "never shown reopening: {views:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        while world.fake.session_count() < 2 {
            assert!(Instant::now() < deadline, "the view was never reopened");
            std::thread::sleep(Duration::from_millis(5));
        }
        world.fake.session(1).wait_method("initialized");
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        assert_eq!(world.fake.spawns.lock().unwrap().len(), 2);
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 2);
    });
}

/// While a call opens a view, `workspace.status` says so: preparing its base checkout, with
/// the step running and for how long, then the view open and ready on the shared base
/// (KI-5091: references waited on a build no status showed).
#[test]
fn status_shows_a_view_being_opened_with_the_base_step_running_then_ready() {
    on_one_root("semantic-opening", |scratch| {
        let world = World::new(scratch, per_view(), SemanticOptions::default(), false);
        let release = scratch.join("release");
        let script = scratch.join("hold.cmd");
        std::fs::write(
            &script,
            format!(
                ":wait\r\nif exist \"{}\" exit /b 0\r\nping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n",
                release.display()
            ),
        )
        .unwrap();
        *world.language.prepare.lock().unwrap() = vec![PrepareStep {
            label: "toy build".into(),
            program: "cmd.exe".into(),
            args: vec!["/c".into(), script.display().to_string()],
            directory: None,
            environment: Vec::new(),
            expected_bytes: 16 << 20,
            each: None,
        }];
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let toy_views = || {
            let status = world.registry.status(&cx(), workspace).unwrap();
            status
                .languages
                .into_iter()
                .find(|l| l.id == LanguageId("toy".into()))
                .unwrap()
                .views
        };
        assert!(toy_views().is_empty(), "no call has needed a view yet");
        // Releases the held step however the scope ends, so a failed assertion fails the test
        // rather than leaving the call waiting.
        struct Release<'a>(&'a Path);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                let _ = std::fs::write(self.0, "");
            }
        }
        std::thread::scope(|scope| {
            let release = Release(&release);
            let call = scope.spawn(|| world.definition(workspace, "p1/main.toy", 1, 4));
            let deadline = Instant::now() + fake::WAIT;
            let opening = loop {
                let views = toy_views();
                if let Some(view) = views.iter().find(|view| {
                    matches!(&view.phase, ViewPhase::Opening { preparation: Some(p), .. }
                        if p.activity == "running `toy build`")
                }) {
                    break view.clone();
                }
                assert!(
                    Instant::now() < deadline,
                    "never shown preparing: {views:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(opening.checkout, None);
            assert!(
                opening.project.display_name.starts_with("p1"),
                "{opening:?}"
            );
            assert!(!call.is_finished(), "the call waits for the build");
            drop(release);
            let answer = call.join().unwrap().unwrap();
            assert_alpha(&answer, workspace, "p1/main.toy", 0);
        });
        let views = toy_views();
        assert_eq!(views.len(), 1, "{views:?}");
        assert_eq!(views[0].checkout, Some(ViewCheckout::SharedBase));
        assert_eq!(views[0].phase, ViewPhase::Open(Readiness::Ready));
        assert_eq!(views[0].fallback, None);
    });
}

/// A call on a view whose open is held (a base build, KI-7379) does not wait for it past
/// `open_wait`: it answers busy naming the phase and elapsed time, so do later calls, and the
/// open goes on without them. Once it finishes a call answers normally, and only one view was
/// ever opened.
#[test]
fn a_call_on_a_view_still_opening_answers_busy_while_the_open_continues() {
    on_one_root("semantic-open-wait", |scratch| {
        let options = SemanticOptions {
            open_wait: Duration::from_millis(300),
            ..SemanticOptions::default()
        };
        let world = World::new(scratch, per_view(), options, false);
        let release = scratch.join("release");
        let script = scratch.join("hold.cmd");
        std::fs::write(
            &script,
            format!(
                ":wait\r\nif exist \"{}\" exit /b 0\r\nping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n",
                release.display()
            ),
        )
        .unwrap();
        *world.language.prepare.lock().unwrap() = vec![PrepareStep {
            label: "toy build".into(),
            program: "cmd.exe".into(),
            args: vec!["/c".into(), script.display().to_string()],
            directory: None,
            environment: Vec::new(),
            expected_bytes: 16 << 20,
            each: None,
        }];
        // Releases the held step however the test ends.
        struct Release<'a>(&'a Path);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                let _ = std::fs::write(self.0, "");
            }
        }
        let held = Release(&release);
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        // Every call answers within the bound; once the build runs, the answer names it.
        let deadline = Instant::now() + fake::WAIT;
        loop {
            let started = Instant::now();
            let busy = world
                .definition(workspace, "p1/main.toy", 1, 4)
                .expect_err("the view is still opening");
            let DomainError::Busy(reason) = busy else {
                panic!("expected busy, got {busy:?}");
            };
            assert!(started.elapsed() < Duration::from_secs(10), "{reason}");
            assert!(
                reason.contains("still opening") && reason.contains("s so far; retry shortly"),
                "{reason}"
            );
            if reason.contains("preparing the base checkout (running `toy build`") {
                break;
            }
            assert!(Instant::now() < deadline, "never named the build: {reason}");
        }
        assert_eq!(world.fake.session_count(), 0, "nothing opened yet");
        drop(held);
        let deadline = Instant::now() + fake::WAIT;
        let answer = loop {
            match world.definition(workspace, "p1/main.toy", 1, 4) {
                Ok(answer) => break answer,
                Err(DomainError::Busy(_)) if Instant::now() < deadline => {}
                Err(error) => panic!("{error:?}"),
            }
        };
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        assert_eq!(world.fake.session_count(), 1, "one open served every call");
    });
}

/// A worker idle for its `idle_stop` is shut down and its base checkout stays prepared, held
/// by nothing, past the store's own grace: the grace was raised to the idle stop as the
/// worker started, so the next call's worker finds it and the store prepares nothing new.
#[test]
fn a_worker_restarted_after_its_idle_stop_finds_its_base_checkout_prepared() {
    on_one_root("semantic-idle", |scratch| {
        let options = SemanticOptions {
            idle_check: Duration::from_millis(20),
            ..SemanticOptions::default()
        };
        let idle = Duration::from_millis(600);
        let grace = Duration::from_millis(50);
        let world = World::with_grace(scratch, shared(8, 4, Some(idle)), options, false, grace);
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        assert_eq!(world.bases.usage().held, 1);
        let deadline = Instant::now() + fake::WAIT;
        while world.fake.process(0).exit_code().is_none() {
            assert!(
                Instant::now() < deadline,
                "the idle worker was never stopped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Longer than the store's own grace, shorter than the idle stop it was raised to.
        std::thread::sleep(grace * 4);
        let usage = world.bases.usage();
        assert_eq!((usage.checkouts, usage.held), (1, 0), "{usage:?}");
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        let usage = world.bases.usage();
        assert_eq!((usage.checkouts, usage.held), (1, 1), "{usage:?}");
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 2);
    });
}

// --- management: restart and warm ---

/// The one worker serving `workspace`'s views.
fn only_worker(world: &World, workspace: WorkspaceId) -> WorkerState {
    let workers = world.registry.workers(&cx(), Some(workspace)).unwrap();
    assert_eq!(workers.len(), 1, "{workers:?}");
    workers.into_iter().next().unwrap()
}

/// Restarting a worker the service gave up on starts it at once, long before its retry is
/// due, with its failures, give-ups and retry cleared, and the view answers.
#[test]
fn restarting_a_given_up_worker_clears_its_failures_and_serves_at_once() {
    on_one_root("semantic-restart-given-up", |scratch| {
        let options = SemanticOptions {
            restarts: 1,
            restart_backoff: Duration::from_millis(10),
            retry_given_up: Duration::from_secs(600),
            ..SemanticOptions::default()
        };
        let installable: Arc<OnceLock<Arc<Uninstalled>>> = Arc::default();
        let made = installable.clone();
        let world = World::with_host(
            scratch,
            per_view(),
            options,
            BaseCheckoutOptions::default().grace,
            move |fake| {
                let host = Arc::new(Uninstalled {
                    fake,
                    installed: std::sync::atomic::AtomicBool::new(false),
                    attempts: AtomicUsize::new(0),
                });
                made.set(host.clone()).ok().unwrap();
                host
            },
        );
        let host = installable.get().unwrap().clone();
        let workspace = world.open(&toy_repository(&scratch.join("repo")));
        world
            .definition(workspace, "p1/main.toy", 1, 4)
            .unwrap_err();
        let given_up = only_worker(&world, workspace);
        assert!(
            matches!(&given_up.run, WorkerRun::GivenUp { retry_in, .. } if retry_in.is_some()),
            "{given_up:?}"
        );
        assert!(given_up.failures > 0, "{given_up:?}");
        host.installed.store(true, Ordering::SeqCst);

        let restarted = world
            .registry
            .restart_worker(&cx(), given_up.number)
            .unwrap();
        assert_eq!(restarted.number, given_up.number);
        assert_eq!(restarted.run, WorkerRun::Running, "{restarted:?}");
        assert_eq!(restarted.failures, 0, "{restarted:?}");
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        let after = only_worker(&world, workspace);
        assert_eq!(
            (&after.run, after.failures),
            (&WorkerRun::Running, 0),
            "{after:?}"
        );
        assert_eq!(after.views.len(), 1, "{after:?}");
    });
}

/// A definition held in the server while its worker is restarted is answered by the
/// successor: the old worker's session ends under it, and the call goes again.
#[test]
fn a_call_in_flight_when_its_worker_is_restarted_is_answered_by_the_successor() {
    on_one_root("semantic-restart-in-flight", |scratch| {
        let world = World::new(scratch, per_view(), SemanticOptions::default(), false);
        let workspace = world.open(&toy_repository(&scratch.join("repo")));
        let first = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&first, workspace, "p1/main.toy", 0);
        let number = only_worker(&world, workspace).number;
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *world.script.gate.lock().unwrap() = Some((arrived_tx, release_rx));
        std::thread::scope(|threads| {
            // Another column of the same name, so it does not share the first call's answer.
            let held = threads.spawn(|| world.definition(workspace, "p1/main.toy", 1, 6));
            arrived
                .recv_timeout(Duration::from_secs(30))
                .expect("the call reached the server");
            let restart = threads.spawn(|| world.registry.restart_worker(&cx(), number));
            let deadline = Instant::now() + Duration::from_secs(30);
            while world.language.starts.load(Ordering::SeqCst) < 2 && !restart.is_finished() {
                assert!(Instant::now() < deadline, "the worker was never restarted");
                std::thread::sleep(Duration::from_millis(10));
            }
            let restarted = restart.join().unwrap().unwrap();
            assert_eq!(restarted.run, WorkerRun::Running, "{restarted:?}");
            // The old session's held answer now goes nowhere.
            let _ = release.send(());
            let answer = held.join().unwrap().unwrap();
            assert_alpha(&answer, workspace, "p1/main.toy", 0);
        });
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 2);
        let asked: Vec<u64> = world.script.arrivals.lock().unwrap().clone();
        assert_eq!(
            asked.iter().filter(|&&column| column == 6).count(),
            2,
            "the held call went again to the successor: {asked:?}"
        );
    });
}

/// Warming a workspace while its first query opens the same view opens it once, and both
/// are answered.
#[test]
fn warming_while_the_first_query_runs_opens_the_view_once_and_both_are_answered() {
    on_one_root("semantic-warm-race", |scratch| {
        // A server per view, two views to a worker, so warming both projects closes none.
        let server = Server {
            toy: Toy::per_view(),
            policy: WorkerPolicy {
                max_views: 2,
                max_concurrent_requests: 4,
                idle_stop: None,
            },
        };
        let world = World::new(scratch, server, SemanticOptions::default(), false);
        let workspace = world.open(&toy_repository(&scratch.join("repo")));
        let barrier = std::sync::Barrier::new(2);
        let (warmed, answer) = std::thread::scope(|threads| {
            let warm = threads.spawn(|| {
                barrier.wait();
                world.registry.warm(&cx(), workspace)
            });
            let query = threads.spawn(|| {
                barrier.wait();
                world.definition(workspace, "p1/main.toy", 1, 4)
            });
            (
                warm.join().unwrap().unwrap(),
                query.join().unwrap().unwrap(),
            )
        });
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        assert!(warmed.complete, "{warmed:?}");
        // Both projects warmed; p1's view is the query's, opened once between them.
        assert_eq!(warmed.views.len(), 2, "{warmed:?}");
        assert!(
            warmed
                .views
                .iter()
                .all(|v| matches!(v.outcome, WarmOutcome::Opened | WarmOutcome::AlreadyOpen)),
            "{warmed:?}"
        );
        // One worker with a session per view: two sessions ever, both still open.
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 1);
        assert_eq!(world.fake.session_count(), 2, "a view was opened twice");
        assert_eq!(world.script.open_sessions(), 2);
        assert_eq!(only_worker_views(&world, workspace), 2);
    });
}

/// The views of every worker serving `workspace`.
fn only_worker_views(world: &World, workspace: WorkspaceId) -> usize {
    world
        .registry
        .workers(&cx(), Some(workspace))
        .unwrap()
        .iter()
        .map(|worker| worker.views.len())
        .sum()
}

// --- through the MCP connection ---

/// The daemon's real pipe and MCP server over `operations`, on `runtime`, until aborted.
pub(crate) fn serve(
    runtime: &tokio::runtime::Runtime,
    home: &Path,
    name: &str,
    operations: Arc<dyn Operations>,
    bases: Arc<BaseCheckoutStore>,
) -> tokio::task::JoinHandle<
    std::io::Result<(
        crate::server::Exit,
        tokio::net::windows::named_pipe::NamedPipeServer,
    )>,
> {
    let _entered = runtime.enter();
    let (first, security) = match crate::server::claim(name) {
        Ok(claimed) => claimed,
        Err(_) => panic!("cannot claim {name}"),
    };
    runtime.spawn(crate::server::run(
        Box::leak(name.to_owned().into_boxed_str()),
        first,
        security,
        operations,
        crate::server::About::for_test(home, Duration::from_secs(600)),
        Err("not measured in this test".into()),
        bases,
    ))
}

/// A raw pipe client speaking MCP, after the preamble and the `initialize` handshake.
#[path = "../../../tests/support/mcp_json.rs"]
pub(crate) mod mcp_json;
use mcp_json::json_call;

pub(crate) struct Mcp {
    lines: tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>>,
    >,
    write: tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
    pub(crate) next_id: i64,
    /// How long a message may take: the fake answers at once, while a real server's first
    /// call waits for its base checkout to be prepared and its process to start.
    wait: Duration,
}

impl Mcp {
    /// `wait` bounds each message the daemon sends, so a call that never ends fails the
    /// test: [`fake::WAIT`] for the fake server, the test's load budget for a real one.
    pub(crate) async fn connect(name: &str, wait: Duration) -> Self {
        use tokio::io::AsyncBufReadExt;
        let pipe = loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                Ok(pipe) => break pipe,
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        };
        let (read, write) = tokio::io::split(pipe);
        let mut client = Self {
            lines: tokio::io::BufReader::new(read).lines(),
            write,
            next_id: 1,
            wait,
        };
        client
            .send(&json!({"crosscut": 1, "mode": "mcp", "client": "semantic-test"}))
            .await;
        assert_eq!(client.next().await, json!({"crosscut": 1}));
        let init = client
            .request(
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "semantic-test", "version": "1"}}),
            )
            .await;
        assert_eq!(init["result"]["serverInfo"]["name"], "crosscut", "{init}");
        client
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    pub(crate) async fn send(&mut self, value: &Value) {
        use tokio::io::AsyncWriteExt;
        self.write
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    pub(crate) async fn next(&mut self) -> Value {
        self.within("a message").await
    }

    /// The next message, failing the test naming `awaited` if none comes within the wait.
    async fn within(&mut self, awaited: &str) -> Value {
        let line = tokio::time::timeout(self.wait, self.lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("no message within {:?} awaiting {awaited}", self.wait))
            .unwrap()
            .expect("the daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    pub(crate) async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let awaited = format!("the answer to {method} {params}");
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let message = self.within(&awaited).await;
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// A tool's structured result (the json form), failing the test on an error result.
    pub(crate) async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request("tools/call", json_call(name, arguments)).await;
        let result = &response["result"];
        assert_ne!(result["isError"], json!(true), "{response}");
        result["structuredContent"].clone()
    }
}

/// Through the daemon's real pipe and MCP server: a file of a view on its own checkout
/// changes on disk while a definition runs, so the answer is partial with
/// `checkout_changed`; the next definition is complete, at a newer revision the view was
/// synced to, and shows the edit.
#[test]
fn an_edit_made_while_a_definition_runs_makes_it_partial_and_the_next_one_complete_once_the_view_syncs()
 {
    on_one_root("semantic-mcp", |scratch| {
        let world = World::new(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            false,
        );
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        // A changed project file puts the view on the worktree's own checkout.
        std::fs::write(worktree.join("p1").join("app.toyproj"), "project changed\n").unwrap();
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let name = crosscut_protocol::endpoint::pipe_name(&home);
        let served = serve(
            &world.runtime,
            &home,
            &name,
            world.registry.clone(),
            world.bases.clone(),
        );
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let file = worktree.join("p1").join("main.toy");
        let (first, second, workspace) = world.runtime.block_on(async {
            let mut client = Mcp::connect(&name, fake::WAIT).await;
            let opened = client
                .tool(
                    "workspace_open",
                    json!({"root": worktree.display().to_string()}),
                )
                .await;
            let workspace = opened["workspace_id"].as_str().unwrap().to_owned();
            client
                .tool("workspace_index", json!({"workspace_id": workspace}))
                .await;
            let ask =
                json!({"workspace_id": workspace, "path": "p1/main.toy", "line": 2, "column": 5});
            // The first call opens the view; the second is held in the server while the
            // file changes on disk.
            let warm = client.tool("semantic_definition", ask.clone()).await;
            assert_eq!(warm["coverage"]["complete"], json!(true), "{warm}");
            *world.script.gate.lock().unwrap() = Some((arrived_tx, release_rx));
            // Another column of the same name: an identical call would share the first
            // call's answer and never reach the server.
            let held = {
                let ask = json!({"workspace_id": workspace, "path": "p1/main.toy", "line": 2, "column": 7});
                let id = client.next_id;
                client.next_id += 1;
                client
                    .send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                        "params": json_call("semantic_definition", ask)}))
                    .await;
                id
            };
            tokio::task::spawn_blocking(move || arrived.recv().unwrap())
                .await
                .unwrap();
            std::fs::write(&file, source(2)).unwrap();
            let revision = warm["revision"].clone();
            let id: WorkspaceId = workspace
                .parse::<crosscut_protocol::WorkspaceIdStr>()
                .unwrap()
                .0;
            let activity = world.indexer.activity(id).unwrap();
            let sequence: u64 = revision["sequence"].as_str().unwrap().parse().unwrap();
            let deadline = Instant::now() + fake::WAIT;
            while !activity.changed_after(crosscut_contracts::scope::WorkspaceRevision {
                workspace_id: id,
                sequence,
            }) {
                assert!(Instant::now() < deadline, "the watch never saw the edit");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            release.send(()).unwrap();
            let first = loop {
                let message = client.next().await;
                if message["id"] == json!(held) {
                    break message["result"]["structuredContent"].clone();
                }
            };
            let second = client
                .tool(
                    "semantic_definition",
                    json!({"workspace_id": workspace,
                "path": "p1/main.toy", "line": 4, "column": 5}),
                )
                .await;
            (first, second, id)
        });
        assert_eq!(first["coverage"]["complete"], json!(false), "{first}");
        assert_eq!(
            first["coverage"]["gaps"][0]["reason"],
            json!("checkout_changed"),
            "{first}"
        );
        assert_eq!(second["coverage"]["complete"], json!(true), "{second}");
        let sequence = |answer: &Value| -> u64 {
            answer["revision"]["sequence"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        };
        assert!(
            sequence(&second) > sequence(&first),
            "{first} then {second}"
        );
        assert_eq!(
            second["revision"]["workspace_id"],
            json!(crosscut_protocol::WorkspaceIdStr(workspace).to_string())
        );
        assert_eq!(second["definitions"][0]["path"], json!("p1/main.toy"));
        assert_eq!(
            second["definitions"][0]["lines"]["first"],
            json!(3),
            "{second}"
        );
        served.abort();
    });
}

// --- references, diagnostics and generated text ---

/// The toy server with pulled diagnostics and generated documents, as a shipped worker has.
fn answering() -> Server {
    Server {
        toy: Toy {
            diagnostics: Diagnostics::Pull,
            extensions: Extensions {
                generated_documents: true,
                ..Extensions::default()
            },
            ..Toy::daemon()
        },
        policy: WorkerPolicy {
            max_views: 8,
            max_concurrent_requests: 4,
            idle_stop: None,
        },
    }
}

/// A world whose server answers references, pulled diagnostics and generated text.
fn answering_world(scratch: &Scratch) -> World {
    let world = World::new(scratch, answering(), SemanticOptions::default(), false);
    *world.fake.initialize.lock().unwrap() =
        json!({"capabilities": {"diagnosticProvider": {"interFileDependencies": true}}});
    world
}

impl World {
    fn references(
        &self,
        workspace: WorkspaceId,
        file: &str,
        line: u32,
        limit: u32,
        after: Option<Cursor>,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        self.registry.references(
            &cx(),
            workspace,
            ReferencesQuery {
                path: path(file),
                at: QueryPosition::Line { line, column: 5 },
                include_declaration: true,
                page: PageRequest { limit, after },
            },
        )
    }

    fn diagnostics(
        &self,
        workspace: WorkspaceId,
        file: &str,
    ) -> SemanticResult<AnsweredDiagnostics> {
        self.registry.diagnostics(
            &cx(),
            workspace,
            DiagnosticsQuery {
                path: path(file),
                whole_project: false,
                page: PageRequest {
                    limit: 100,
                    after: None,
                },
            },
        )
    }
}

/// The first line of each location.
fn first_lines(locations: &[AnsweredLocation]) -> Vec<u32> {
    locations
        .iter()
        .map(|location| location.lines.expect("the service read the lines").first)
        .collect()
}

/// References and diagnostics through the composed service, as definition is routed: two
/// worktrees of one repository share one worker and one base checkout, and each answer is
/// for its own workspace's bytes as they stood when the call was made, an edit just before
/// it included, with the lines of every location read at the answer's revision. Pages
/// continue with their cursor; one from another workspace is refused, and one from a
/// revision the workspace has moved past is expired.
#[test]
fn references_and_diagnostics_answer_each_worktree_from_its_own_bytes_as_they_stand() {
    on_one_root("semantic-references", |scratch| {
        let world = answering_world(scratch);
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        let a = world.open(&main);
        let b = world.open(&worktree);
        // Not indexed before the calls: the service settles it.
        std::fs::write(
            worktree.join("p1").join("main.toy"),
            "def alpha\nuse alpha\nuse alpha\nbad line\nuse alpha\n",
        )
        .unwrap();

        let in_a = world.references(a, "p1/main.toy", 1, 10, None).unwrap();
        assert_eq!(in_a.revision.workspace_id, a);
        assert_eq!(in_a.coverage, Coverage::Complete, "{in_a:?}");
        assert_eq!(first_lines(&in_a.value.items), [0, 1]);
        let uses = world
            .registry
            .references(
                &cx(),
                a,
                ReferencesQuery {
                    path: path("p1/main.toy"),
                    at: QueryPosition::Line { line: 1, column: 5 },
                    include_declaration: false,
                    page: PageRequest {
                        limit: 10,
                        after: None,
                    },
                },
            )
            .unwrap();
        assert_eq!(
            first_lines(&uses.value.items),
            [1],
            "without the declaration"
        );
        assert!(in_a.value.next.is_none());
        let first = world.references(b, "p1/main.toy", 1, 3, None).unwrap();
        assert_eq!(first.revision.workspace_id, b);
        assert_eq!(first.coverage, Coverage::Complete, "{first:?}");
        assert!(
            first
                .value
                .items
                .iter()
                .all(|l| l.file == ResolvedFile::Workspace(path("p1/main.toy")))
        );
        assert_eq!(first_lines(&first.value.items), [0, 1, 2]);
        let cursor = first.value.next.clone().expect("a fourth reference");
        let rest = world
            .references(b, "p1/main.toy", 1, 3, Some(cursor.clone()))
            .unwrap();
        assert_eq!(first_lines(&rest.value.items), [4]);
        assert!(rest.value.next.is_none());
        assert_eq!(rest.revision, first.revision);

        let foreign = world.references(a, "p1/main.toy", 1, 3, Some(cursor.clone()));
        assert!(
            matches!(foreign, Err(DomainError::InvalidArgument(_))),
            "{foreign:?}"
        );

        let clean = world.diagnostics(a, "p1/main.toy").unwrap();
        assert_eq!(clean.coverage, Coverage::Complete, "{clean:?}");
        assert!(clean.value.diagnostics.items.is_empty(), "{clean:?}");
        let broken = world.diagnostics(b, "p1/main.toy").unwrap();
        assert_eq!(broken.coverage, Coverage::Complete, "{broken:?}");
        assert_eq!(
            broken.value.analyzed,
            DiagnosticScope::File(path("p1/main.toy"))
        );
        let found = &broken.value.diagnostics.items;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[0].code.as_deref(), Some("T1"));
        assert_eq!(found[0].location.lines.map(|l| l.first), Some(3));
        // The project's: what the server reports for the documents it has, and says so.
        let project = world
            .registry
            .diagnostics(
                &cx(),
                b,
                DiagnosticsQuery {
                    path: path("p1/main.toy"),
                    whole_project: true,
                    page: PageRequest {
                        limit: 100,
                        after: None,
                    },
                },
            )
            .unwrap();
        assert_eq!(project.value.analyzed, DiagnosticScope::Project);
        assert!(
            matches!(&project.coverage, Coverage::Partial(gaps) if gaps.iter().any(|g| g.reason == crosscut_contracts::evidence::GapReason::Other)),
            "{project:?}"
        );
        assert_eq!(
            project
                .value
                .diagnostics
                .items
                .iter()
                .map(|d| (&d.location.file, d.location.lines.map(|l| l.first)))
                .collect::<Vec<_>>(),
            [(&ResolvedFile::Workspace(path("p1/main.toy")), Some(3))]
        );

        // The workspace moves on: the cursor's revision is gone.
        std::fs::write(
            worktree.join("p1").join("main.toy"),
            "def alpha\nuse alpha\n",
        )
        .unwrap();
        let expired = world.references(b, "p1/main.toy", 1, 3, Some(cursor));
        assert!(
            matches!(expired, Err(DomainError::RevisionExpired { .. })),
            "{expired:?}"
        );
        let now = world.references(b, "p1/main.toy", 1, 3, None).unwrap();
        assert!(now.revision.sequence > first.revision.sequence);
        assert_eq!(first_lines(&now.value.items), [0, 1]);
        assert_eq!(world.language.starts.load(Ordering::SeqCst), 1);
        assert_eq!(world.bases.usage().checkouts, 1, "one base checkout");
    });
}

/// ADR 0005's generated-document case through the composed service: a definition resolves
/// to a generated document, named by its project, generator and hint name; its text is
/// readable at the answer's revision, and once the workspace has moved past it the text is
/// expired until a new answer names the new revision. A revision of another workspace is
/// refused.
#[test]
fn a_generated_locations_text_is_readable_at_its_revision_and_expires_after_a_sync() {
    on_one_root("semantic-generated", |scratch| {
        let world = answering_world(scratch);
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        std::fs::write(main.join("p1").join("main.toy"), "def alpha\nuse made\n").unwrap();
        let a = world.open(&main);
        let b = world.open(&worktree);
        let answer = world.definition(a, "p1/main.toy", 1, 5).unwrap();
        assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
        let document = GeneratedDocument {
            project: path("p1/app.toyproj"),
            generator: "Toy.Gen".into(),
            hint_name: "made.g.toy".into(),
        };
        assert_eq!(
            answer.value.iter().map(|l| &l.file).collect::<Vec<_>>(),
            [&ResolvedFile::Generated(document.clone())]
        );
        assert_eq!(answer.value[0].lines, None);
        let text = |workspace: WorkspaceId, revision| {
            world.registry.generated_text(
                &cx(),
                workspace,
                GeneratedTextQuery {
                    path: path("p1/main.toy"),
                    document: document.clone(),
                    revision,
                },
            )
        };
        let read = text(a, answer.revision).unwrap();
        assert_eq!(read.value, GENERATED);
        assert_eq!(read.revision, answer.revision);
        let range = answer.value[0].range;
        assert_eq!(
            &read.value[range.start as usize..range.end as usize],
            "made"
        );

        let foreign = text(b, answer.revision);
        assert!(
            matches!(foreign, Err(DomainError::InvalidArgument(_))),
            "{foreign:?}"
        );

        std::fs::write(main.join("p1").join("main.toy"), "def alpha\n\nuse made\n").unwrap();
        let expired = text(a, answer.revision);
        assert!(
            matches!(expired, Err(DomainError::RevisionExpired { .. })),
            "{expired:?}"
        );
        let again = world.definition(a, "p1/main.toy", 2, 5).unwrap();
        assert!(again.revision.sequence > answer.revision.sequence);
        assert_eq!(text(a, again.revision).unwrap().value, GENERATED);
    });
}

/// A watcher that cannot watch any checkout, as one whose barriers timed out three times in
/// a row is left: nothing counts a change, so only an asked-for pass brings the index up.
struct Unwatchable;

impl crosscut_contracts::host::ChangeWatcher for Unwatchable {
    fn watch(
        &self,
        _root: &Path,
        _rules: crosscut_contracts::host::WatchRules,
        _sink: Arc<dyn crosscut_contracts::host::ChangeSink>,
    ) -> Result<
        Box<dyn crosscut_contracts::host::WatchGuard>,
        crosscut_contracts::host::Unwatched,
    > {
        Err(crosscut_contracts::host::Unwatched::Remote)
    }
}

/// KI-7519: a file the index lists that is gone from disk, on a checkout whose index nothing
/// keeps current, answers a call on another file instead of staying busy. The file is a
/// difference of the worktree from its base, so every open of its view reads it.
#[test]
fn a_file_deleted_after_it_was_indexed_leaves_an_unwatched_checkouts_view() {
    on_one_root("semantic-deleted", |scratch| {
        let world = World::with_watcher(
            scratch,
            shared(8, 4, None),
            SemanticOptions::default(),
            BaseCheckoutOptions::default().grace,
            |fake| fake,
            Arc::new(Unwatchable),
        );
        let main = toy_repository(&scratch.join("repo"));
        let worktree = scratch.join("wt");
        add_worktree(&main, &worktree, "wt");
        let probe = worktree.join("p1").join("probe.toy");
        std::fs::write(&probe, source(0)).unwrap();
        // Indexed with the probe, then deleted: the index lists a file that is gone.
        let workspace = world.open(&worktree);
        std::fs::remove_file(&probe).unwrap();
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        // Answered from the revision that no longer lists the probe, as partial for the
        // freshness nothing watches.
        assert_eq!(answer.value.len(), 1, "{answer:?}");
        assert_eq!(
            answer.value[0].file,
            ResolvedFile::Workspace(path("p1/main.toy"))
        );
        assert!(
            matches!(&answer.coverage, Coverage::Partial(gaps)
                if gaps.len() == 1 && gaps[0].reason == GapReason::CheckoutUnwatched),
            "{answer:?}"
        );
        let again = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_eq!(again.value, answer.value);
    });
}
