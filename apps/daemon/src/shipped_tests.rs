//! The shipped C# plugin over the daemon's real parts: Git checkouts, the walk, the indexer,
//! the SQLite store, the directory watch, the base checkout store and semantic routing.
//! Like `plugins.rs`, this file names the plugins it composes, which is why the language
//! scan exempts it.
//!
//! One part is a test double, and says so: `Recording` wraps the real plugin to record every
//! view it placed. With `starts: false` it also strips the prepare steps from what it returns
//! and starts no server, so placement is observed without running `dotnet`; with `starts:
//! true` it returns the real placement and starts the real worker, which `scripts/check.ps1`
//! publishes beside the test binaries' directory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::{CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, ProviderInfo};
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::{ProcessHost, RequestContext};
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::semantic::{
    AnsweredLocation, CheckoutChoice, DefinitionQuery, Placement, QueryPosition, ResolvedFile,
    SemanticBackend, SemanticQueries, SemanticWorker, SharingKey, ViewSpec,
};
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_graph_tree_sitter::TreeSitterExtractor;
use crosscut_host::{
    BaseCheckoutOptions, BaseCheckoutStore, CheckoutWalker, GitCheckoutProbe, GitSourceReader,
    JobProcessHost, RandomIds, SystemClock,
};
use crosscut_lang_csharp::CSharpPlugin;
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_service::semantic::{Semantic, SemanticOptions, SemanticParts};
use crosscut_sqlite::SqliteStore;

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git};
use crate::indexing_tests::{cx, path, patient_watcher};

const CONNECTION: ConnectionId = ConnectionId(1);

/// The real C# plugin, recording each placement. See the module documentation.
struct Recording {
    inner: CSharpPlugin,
    starts_servers: bool,
    starts: AtomicUsize,
    placed: Mutex<Vec<(ViewSpec, Placement)>>,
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
    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        self.inner.projects()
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
        if !self.starts_servers {
            return Box::pin(async {
                Err(DomainError::Unavailable {
                    operation: Operation::Definition,
                    reason: "this test starts no server".into(),
                })
            });
        }
        self.inner.semantic().unwrap().start_worker(cx, key, host)
    }
}

struct World {
    // Dropped last: the registry and router hold handles onto it.
    _runtime: tokio::runtime::Runtime,
    registry: Arc<Registry>,
    indexer: Arc<Indexer>,
    plugin: Arc<Recording>,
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
    /// Every file the daemon keeps goes beneath `state`. Base checkouts are in `b`: a short
    /// name, since a native build beneath one is held to `cmd`'s 8191-character line.
    fn new(state: &Path, starts_servers: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let plugin = Arc::new(Recording {
            inner: CSharpPlugin::new(state.join("logs")),
            starts_servers,
            starts: AtomicUsize::new(0),
            placed: Mutex::default(),
        });
        let plugins: Vec<Arc<dyn LanguagePlugin>> = vec![plugin.clone()];
        let store = Arc::new(SqliteStore::open(&state.join("crosscut.db")).unwrap());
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
        let host: Arc<dyn ProcessHost> = Arc::new(JobProcessHost::bundled_from(bundle()));
        let bases = Arc::new(
            BaseCheckoutStore::open(
                state.join("b"),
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
                bases,
                host,
                runtime: runtime.handle().clone(),
            },
            SemanticOptions::default(),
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
            .with_semantic(semantic),
        );
        registry.connect(CONNECTION);
        Self {
            _runtime: runtime,
            registry,
            indexer,
            plugin,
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
    fn placed(&self, workspace: WorkspaceId) -> (ViewSpec, Placement) {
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

fn write(root: &Path, relative: &str, text: &str) {
    let file = root.join(relative);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// An edit a worktree makes before it is opened.
type Change = Box<dyn Fn(&Path)>;

/// Each fixed input kind of ADR 0005 §3, as a file of the repository.
const INPUT_KINDS: &[&str] = &[
    "App.sln",
    "App.slnx",
    "App.slnf",
    "src/App/App.csproj",
    "src/Shared/Shared.shproj",
    "src/Shared/Shared.projitems",
    "Directory.Build.props",
    "Directory.Build.targets",
    "src/App/App.ruleset",
    "Directory.Build.rsp",
    "global.json",
    "NuGet.Config",
    "src/App/packages.lock.json",
];

const SETTINGS: &str =
    "[languages.csharp]\nsolution = \"App.slnx\"\ninputs = [\"**/project.kiln.json\"]\n";

/// A repository holding a file of every input kind, a file `inputs` matches, an
/// `.editorconfig` and a source, committed.
fn input_repository(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q"]);
    // The bytes written are the tree's, whatever the user's own Git configuration says.
    git(root, &["config", "core.autocrlf", "false"]);
    for file in INPUT_KINDS {
        write(root, file, "<!-- input -->\n");
    }
    write(root, "crosscut.toml", SETTINGS);
    write(root, "samples/One/project.kiln.json", "{}\n");
    write(root, "src/App/.editorconfig", "root = true\n");
    write(root, "src/App/Program.cs", "class Program {}\n");
    write(root, "README.md", "readme\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "inputs"]);
    root.to_path_buf()
}

/// ADR 0005 §3 and the plan's C# plugin step: an overlay that edits, adds or deletes a file
/// of any fixed input kind, or a file the table's `inputs` match, places the view on its own
/// checkout under a key of its own; one that edits only `.editorconfig`, a source, an added
/// source, a README or `crosscut.toml` outside `[languages.csharp]` (a walk section and a
/// comment, which ADR 0004 §3 keeps out of the fingerprint) stays on the shared base, under
/// the primary checkout's key and fingerprint. Each view loads the solution its checkout's
/// `crosscut.toml` names, not the first discovery would choose (`App.sln`).
#[test]
fn an_overlay_editing_a_load_input_reads_its_own_checkout_and_one_editing_editorconfig_shares_the_base()
 {
    for_each_root("shipped-csharp-inputs", |scratch| {
        let world = World::new(&scratch.path, false);
        let main = input_repository(&scratch.join("main"));
        let primary = world.open(&main);
        let _ = world.definition(primary, "src/App/Program.cs", 0, 6);
        let (spec, placed) = world.placed(primary);
        assert!(
            matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
            "{placed:?} {:?}",
            spec.base
        );
        assert_eq!(spec.project.anchor, Some(path("App.slnx")));
        let shared = placed.sharing_key;
        let primary_spec = spec;

        let mut cases: Vec<(String, Change, bool)> = Vec::new();
        for &file in INPUT_KINDS {
            let edit = move |root: &Path| {
                let old = std::fs::read_to_string(root.join(file)).unwrap();
                write(root, file, &format!("{old}# edited\n"));
            };
            cases.push((format!("edit {file}"), Box::new(edit), true));
        }
        cases.push((
            "edit a file inputs matches".into(),
            Box::new(|root| write(root, "samples/One/project.kiln.json", "{\"x\": 1}\n")),
            true,
        ));
        cases.push((
            "delete Directory.Build.props".into(),
            Box::new(|root| std::fs::remove_file(root.join("Directory.Build.props")).unwrap()),
            true,
        ));
        cases.push((
            "add a targets file".into(),
            Box::new(|root| write(root, "src/App/Extra.targets", "<Project />\n")),
            true,
        ));
        cases.push((
            "edit .editorconfig".into(),
            Box::new(|root| write(root, "src/App/.editorconfig", "root = true\n[*]\nx = 1\n")),
            false,
        ));
        cases.push((
            "edit a source and add one".into(),
            Box::new(|root| {
                write(root, "src/App/Program.cs", "class Program { int x; }\n");
                write(root, "src/App/Added.cs", "class Added {}\n");
            }),
            false,
        ));
        cases.push((
            "edit the README".into(),
            Box::new(|root| write(root, "README.md", "changed\n")),
            false,
        ));
        cases.push((
            "add a walk exclusion and a comment to crosscut.toml".into(),
            Box::new(|root| {
                let walk = "[walk]\nexclude = [\"docs/\"]\n";
                write(
                    root,
                    "crosscut.toml",
                    &format!("# kept out\n{SETTINGS}{walk}"),
                );
            }),
            false,
        ));
        let mut own_keys = Vec::new();
        for (n, (case, change, own)) in cases.iter().enumerate() {
            let worktree = scratch.join(&format!("wt{n}"));
            add_worktree(&main, &worktree, &format!("case-{n}"));
            change(&worktree);
            let workspace = world.open(&worktree);
            let _ = world.definition(workspace, "src/App/Program.cs", 0, 6);
            let (spec, placed) = world.placed(workspace);
            assert_eq!(spec.project.anchor, Some(path("App.slnx")), "{case}");
            if *own {
                assert_eq!(placed.checkout, CheckoutChoice::Own, "{case}");
                assert_ne!(placed.sharing_key, shared, "{case}");
                own_keys.push(placed.sharing_key);
            } else {
                assert!(
                    matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
                    "{case}: {placed:?}"
                );
                assert_eq!(placed.sharing_key, shared, "{case}");
                assert_eq!(spec.inputs, primary_spec.inputs, "{case}");
            }
        }
        let distinct: std::collections::BTreeSet<_> = own_keys.iter().map(|k| &k.0).collect();
        assert_eq!(distinct.len(), own_keys.len(), "a process per own view");
    });
}

/// The plan's follow-up "A plugin's settings reach no view yet": through the daemon, each
/// checkout's `solution` selects the solution its view loads, and a changed table gives the
/// view another `InputFingerprint` than an unchanged one; a solution the checkout lacks is
/// refused with the setting named.
#[test]
fn a_checkouts_solution_selects_what_its_view_loads_and_a_changed_table_a_new_fingerprint() {
    for_each_root("shipped-csharp-settings", |scratch| {
        let world = World::new(&scratch.path, false);
        let main = input_repository(&scratch.join("main"));
        let primary = world.open(&main);
        let _ = world.definition(primary, "src/App/Program.cs", 0, 6);
        let (base, base_placed) = world.placed(primary);
        assert_eq!(base.project.anchor, Some(path("App.slnx")));

        // A table that differs only in what the base builds: the same solution and input
        // files, on the shared base, under another key and fingerprint.
        let built = scratch.join("built");
        add_worktree(&main, &built, "built");
        write(
            &built,
            "crosscut.toml",
            &format!("{SETTINGS}build = [\"App.slnx\"]\n"),
        );
        let workspace = world.open(&built);
        let _ = world.definition(workspace, "src/App/Program.cs", 0, 6);
        let (spec, placed) = world.placed(workspace);
        assert_eq!(spec.project.anchor, base.project.anchor);
        assert!(
            matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
            "{placed:?}"
        );
        assert_ne!(placed.sharing_key, base_placed.sharing_key);
        assert_ne!(spec.inputs, base.inputs);

        let other = scratch.join("other");
        add_worktree(&main, &other, "other");
        write(
            &other,
            "crosscut.toml",
            "[languages.csharp]\nsolution = \"App.sln\"\ninputs = [\"**/project.kiln.json\"]\n",
        );
        let workspace = world.open(&other);
        let _ = world.definition(workspace, "src/App/Program.cs", 0, 6);
        let (spec, placed) = world.placed(workspace);
        assert_eq!(spec.project.anchor, Some(path("App.sln")));
        assert_ne!(placed.sharing_key, base_placed.sharing_key);
        assert_ne!(spec.inputs, base.inputs);
        let solution = spec.settings.as_table().unwrap()["solution"].clone();
        assert_eq!(solution, SettingValue::String("App.sln".into()));

        // The same file read again: an equal table and inputs give an equal fingerprint.
        let again = scratch.join("again");
        add_worktree(&main, &again, "again");
        let workspace = world.open(&again);
        let _ = world.definition(workspace, "src/App/Program.cs", 0, 6);
        assert_eq!(world.placed(workspace).0.inputs, base.inputs);

        let missing = scratch.join("missing");
        add_worktree(&main, &missing, "missing");
        write(
            &missing,
            "crosscut.toml",
            "[languages.csharp]\nsolution = \"Gone.slnx\"\n",
        );
        let workspace = world.open(&missing);
        match world.definition(workspace, "src/App/Program.cs", 0, 6) {
            Err(DomainError::InvalidArgument(message)) => {
                assert!(message.contains("solution names Gone.slnx"), "{message}");
            }
            other => panic!("expected the missing solution refused, got {other:?}"),
        }
    });
}

fn overload_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/overload")
}

/// The definition of `Pick` in `Caller.cs`, once complete, retried while the worker loads.
fn pick(world: &World, workspace: WorkspaceId) -> Answer<Vec<AnsweredLocation>> {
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

/// ADR 0005's first acceptance case, through the real worker: two worktrees of the overload
/// fixture on one tree, one with an untracked `int` overload, ask the same definition at
/// once. Each is answered from its own fork, under its own workspace's revision, by one
/// worker on one prepared base.
#[test]
fn the_overload_fixture_answers_each_worktree_from_its_own_fork_of_one_worker() {
    for_each_root("shipped-csharp-overload", |scratch| {
        let world = World::new(&scratch.path, true);
        let main = scratch.join("a");
        std::fs::create_dir_all(&main).unwrap();
        // The fixture's files only: a checkout that ran the fixture by hand holds its
        // ignored `bin` and `obj` beside them.
        for entry in std::fs::read_dir(overload_fixture().join("baseline")).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), main.join(entry.file_name())).unwrap();
            }
        }
        git(&main, &["init", "-q"]);
        git(&main, &["config", "core.autocrlf", "false"]);
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "baseline"]);
        let changed = scratch.join("b");
        add_worktree(&main, &changed, "b");
        std::fs::copy(
            overload_fixture().join("change").join("IntegerOverload.cs"),
            changed.join("IntegerOverload.cs"),
        )
        .unwrap();
        let a = world.open(&main);
        let b = world.open(&changed);
        let (answer_a, answer_b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| pick(&world, a));
            let second = scope.spawn(|| pick(&world, b));
            (first.join().unwrap(), second.join().unwrap())
        });
        for (answer, workspace, file) in [
            (&answer_a, a, "Overloads.cs"),
            (&answer_b, b, "IntegerOverload.cs"),
        ] {
            assert_eq!(answer.revision.workspace_id, workspace, "{answer:?}");
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            let files: Vec<&ResolvedFile> = answer.value.iter().map(|l| &l.file).collect();
            assert_eq!(files, [&ResolvedFile::Workspace(path(file))], "{answer:?}");
        }
        assert_eq!(world.plugin.starts.load(Ordering::SeqCst), 1, "one worker");
        let placed = world.plugin.placed.lock().unwrap();
        assert!(
            placed
                .iter()
                .all(|(_, p)| matches!(p.checkout, CheckoutChoice::SharedBase(_))),
            "both views on the base"
        );
    });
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
    let deadline = started + Duration::from_secs(30 * 60);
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
