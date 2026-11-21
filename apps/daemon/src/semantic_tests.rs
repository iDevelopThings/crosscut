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
use crosscut_contracts::evidence::{Coverage, ProviderInfo};
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::{ProjectCandidate, ProjectDiscovery, SemanticInputs};
use crosscut_contracts::resource::{ManagedProcess, ProcessHost, ProcessSpec, RequestContext};
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::semantic::{
    BaseCheckoutSpec, CheckoutChoice, DefinitionQuery, Placement, QueryPosition, Readiness,
    ResolvedFile, SemanticBackend, SemanticQueries, SemanticWorker, SharingKey, ViewSpec,
    WorkerPolicy,
};
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_contracts::workspace::{Operations, WorkspaceLifecycle};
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

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git};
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
    fn language_id(&self, path: &WorkspacePath) -> Option<String> {
        self.toy.language_id(path)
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
}

impl ToyLanguage {
    fn new(server: Server, logs: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::new(server),
            logs,
            starts: AtomicUsize::new(0),
            placed: Mutex::default(),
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
        let mut set = CapabilitySet::all_unavailable("the toy server answers definition only");
        set.set(Operation::Definition, Availability::Available);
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
                include: vec!["*".into()],
                prepare: Vec::new(),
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
        if method != "textDocument/definition" {
            return Reply::Result(Value::Null);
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
                watcher: patient_watcher(),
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
        let host = if crash {
            Arc::new(Crashing(fake.host())) as Arc<dyn ProcessHost>
        } else {
            fake.host()
        };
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
        registry.connect(CONNECTION);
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
    for_each_root("semantic-sixteen", |scratch| {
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
    for_each_root("semantic-placement", |scratch| {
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
    for_each_root("semantic-reopen", |scratch| {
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
    for_each_root("semantic-sync", |scratch| {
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
    for_each_root("semantic-fair", |scratch| {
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
    for_each_root("semantic-crash", |scratch| {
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
        let Readiness::Failed { reason: why } = &views[0].readiness else {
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

/// A server that exits after answering is started again and its view reopened without a
/// call; the next call is answered by the restarted server.
#[test]
fn a_server_that_stops_is_restarted_and_its_views_reopened() {
    for_each_root("semantic-restart", |scratch| {
        let options = SemanticOptions {
            restart_backoff: Duration::from_millis(20),
            ..SemanticOptions::default()
        };
        let world = World::new(scratch, per_view(), options, false);
        let main = toy_repository(&scratch.join("repo"));
        let workspace = world.open(&main);
        let answer = world.definition(workspace, "p1/main.toy", 1, 4).unwrap();
        assert_alpha(&answer, workspace, "p1/main.toy", 0);
        world.fake.process(0).exit(9);
        let deadline = Instant::now() + fake::WAIT;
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

/// A worker idle for its `idle_stop` is shut down and its base checkout stays prepared, held
/// by nothing, past the store's own grace: the grace was raised to the idle stop as the
/// worker started, so the next call's worker finds it and the store prepares nothing new.
#[test]
fn a_worker_restarted_after_its_idle_stop_finds_its_base_checkout_prepared() {
    for_each_root("semantic-idle", |scratch| {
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

// --- through the MCP connection ---

/// A raw pipe client speaking MCP, after the preamble and the `initialize` handshake.
struct Mcp {
    lines: tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>>,
    >,
    write: tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
    next_id: i64,
}

impl Mcp {
    async fn connect(name: &str) -> Self {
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

    async fn send(&mut self, value: &Value) {
        use tokio::io::AsyncWriteExt;
        self.write
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(fake::WAIT, self.lines.next_line())
            .await
            .expect("a line within the wait")
            .unwrap()
            .expect("the daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let message = self.next().await;
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// A tool's structured result, failing the test on an error result.
    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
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
    for_each_root("semantic-mcp", |scratch| {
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
        let operations: Arc<dyn Operations> = world.registry.clone();
        let bases = world.bases.clone();
        let served = {
            let _entered = world.runtime.enter();
            let (first, security) = match crate::server::claim(&name) {
                Ok(claimed) => claimed,
                Err(_) => panic!("cannot claim {name}"),
            };
            world.runtime.spawn(crate::server::run(
                Box::leak(name.clone().into_boxed_str()),
                first,
                security,
                operations,
                crate::server::About {
                    state_dir: home.display().to_string(),
                    idle: Duration::from_secs(600),
                    started: Instant::now(),
                },
                Err("not measured in this test".into()),
                bases,
            ))
        };
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let file = worktree.join("p1").join("main.toy");
        let (first, second, workspace) = world.runtime.block_on(async {
            let mut client = Mcp::connect(&name).await;
            let opened = client
                .tool("workspace_open", json!({"root": worktree.display().to_string()}))
                .await;
            let workspace = opened["workspace_id"].as_str().unwrap().to_owned();
            client
                .tool("workspace_index", json!({"workspace_id": workspace}))
                .await;
            let ask = json!({"workspace_id": workspace, "path": "p1/main.toy", "line": 2, "column": 5});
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
                        "params": {"name": "semantic_definition", "arguments": ask}}))
                    .await;
                id
            };
            tokio::task::spawn_blocking(move || arrived.recv().unwrap())
                .await
                .unwrap();
            std::fs::write(&file, source(2)).unwrap();
            let revision = warm["revision"].clone();
            let id: WorkspaceId = workspace.parse::<crosscut_protocol::WorkspaceIdStr>().unwrap().0;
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
            let second = client.tool("semantic_definition", json!({"workspace_id": workspace,
                "path": "p1/main.toy", "line": 4, "column": 5})).await;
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
