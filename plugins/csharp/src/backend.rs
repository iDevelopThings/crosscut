//! Placement and workers (ADR 0005 §2, §4, §10): a view on a shared base goes to the C#
//! worker process of its base solution; a view whose inputs changed, or that has no base,
//! goes to a dedicated `roslyn-language-server` on its own checkout.

use std::path::PathBuf;
use std::sync::Arc;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::resource::{ProcessHost, RequestContext};
use crosscut_contracts::semantic::{
    BaseCheckoutSpec, CheckoutChoice, Placement, PrepareStep, SemanticBackend, SemanticWorker,
    SharingKey, StepFiles, ViewSpec,
};
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::WorkspacePath;
use crosscut_lsp::settings::SERVER_KEY;
use crosscut_lsp::{LspServer, LspWorker, WorkerConfig};

use crate::server::RoslynLanguageServer;
use crate::settings::{Table, is_pattern};
use crate::worker::CSharpWorker;

const FORK: &str = "fork:";
const OWN: &str = "own:";

/// GameEngine's 68-project solution held 1.6 GiB loaded, warmed and after its first answers.
const FIRST_VIEW_BYTES: u64 = 1792 << 20;
/// Gate A's forks cost 83 to 249 MiB.
const LATER_VIEW_BYTES: u64 = 256 << 20;
const BUILD_BYTES: u64 = 2 << 30;
const RESTORE_BYTES: u64 = 512 << 20;

/// So no build node or compiler server outlives a step in its job (ADR 0005 §4).
const STEP_ENVIRONMENT: &[(&str, &str)] = &[
    ("MSBUILDDISABLENODEREUSE", "1"),
    ("UseSharedCompilation", "false"),
];

pub(crate) struct Backend {
    logs: PathBuf,
}

impl Backend {
    pub fn new(logs: PathBuf) -> Self {
        Self { logs }
    }
}

/// The sharing key of a view on a shared base: its repository, tree, conversion settings,
/// the solution it loads and its table without what is answered per session
/// (`server.settings` and `server.unset`). Everything else in the table acts on the
/// process: what the base builds and restores, which files are inputs, the process's
/// arguments and environment.
pub(crate) fn fork_key(view: &ViewSpec) -> Option<SharingKey> {
    let base = view.base.as_ref().filter(|base| !base.inputs_changed)?;
    let anchor = view.project.anchor.as_ref()?;
    let mut hasher = blake3::Hasher::new();
    let mut put = |bytes: &[u8]| {
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    process_table(&view.settings).hash_into(&mut put);
    Some(SharingKey(format!(
        "{FORK}{}:{}:{}:{}:{}",
        view.repository.0,
        base.tree.0,
        hex(&base.conversion),
        anchor.as_str(),
        hex(hasher.finalize().as_bytes()),
    )))
}

/// The table without the parts of its `server` block a session answers.
fn process_table(table: &SettingValue) -> SettingValue {
    let mut table = table.clone();
    if let SettingValue::Table(entries) = &mut table
        && let Some(SettingValue::Table(server)) = entries.get_mut(SERVER_KEY)
    {
        server.remove("settings");
        server.remove("unset");
        // A block left empty acts on nothing, as no block does.
        if server.is_empty() {
            entries.remove(SERVER_KEY);
        }
    }
    table
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// How a base checkout is made: the whole tree and the untracked files `copy` names from the
/// requesting checkout, then the solution the view loads restored,
/// each `build` entry built and each `restore` entry restored, in that order (ADR 0005 §4).
/// The solution's restore comes first so that it restores only what no entry covers: an
/// entry restores its projects in its own solution's graph, and a solution holding them too
/// would otherwise restore them again in its graph, which differs.
pub(crate) fn base_spec(view: &ViewSpec, anchor: &WorkspacePath) -> BaseCheckoutSpec {
    let table = Table::of(&view.settings);
    let threads = crosscut_lsp::settings::ServerBlock::of(&view.settings)
        .environment
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("DOTNET_PROCESSOR_COUNT"))
        .and_then(|(_, value)| value.parse::<u32>().ok())
        .filter(|&n| n > 0);
    let parallel = threads.map_or_else(|| "-m".to_owned(), |n| format!("-m:{n}"));
    let mut prepare = vec![step(
        "restore",
        anchor.as_str(),
        &["-nologo"],
        RESTORE_BYTES,
    )];
    for entry in &table.build {
        prepare.push(step(
            "build",
            entry,
            &["-c", "Debug", &parallel, "-nologo"],
            BUILD_BYTES,
        ));
    }
    for entry in &table.restore {
        prepare.push(step("restore", entry, &["-nologo"], RESTORE_BYTES));
    }
    BaseCheckoutSpec {
        include: vec!["/*".into()],
        copy: table.copy,
        copied: Vec::new(),
        prepare,
    }
}

/// `dotnet <verb> <entry> <rest>`, once, or for each file a pattern entry matches.
fn step(verb: &str, entry: &str, rest: &[&str], expected_bytes: u64) -> PrepareStep {
    let entry =
        WorkspacePath::new(entry).map_or_else(|_| entry.to_owned(), |p| p.as_str().to_owned());
    let pattern = is_pattern(&entry);
    let mut args = vec![verb.to_owned()];
    if !pattern {
        args.push(entry.clone());
    }
    args.extend(rest.iter().map(|&arg| arg.to_owned()));
    PrepareStep {
        label: if pattern {
            format!("dotnet {verb}")
        } else {
            format!("dotnet {verb} {entry}")
        },
        program: PathBuf::from("dotnet"),
        args,
        directory: None,
        environment: STEP_ENVIRONMENT
            .iter()
            .chain(crate::CLEARED_BUILD_ENVIRONMENT)
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        expected_bytes,
        each: pattern.then_some(StepFiles {
            pattern: entry,
            at: 1,
        }),
    }
}

impl SemanticBackend for Backend {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "crosscut-csharp-worker".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn place(&self, view: &ViewSpec) -> Placement {
        if let (Some(key), Some(anchor)) = (fork_key(view), view.project.anchor.as_ref()) {
            return Placement {
                sharing_key: key,
                checkout: CheckoutChoice::SharedBase(base_spec(view, anchor)),
                first_view_bytes: FIRST_VIEW_BYTES,
                later_view_bytes: LATER_VIEW_BYTES,
            };
        }
        // A process per view: the key is the view's own.
        Placement {
            sharing_key: SharingKey(format!("{OWN}{}:{}", view.workspace.0, view.project_id.0)),
            checkout: CheckoutChoice::Own,
            first_view_bytes: FIRST_VIEW_BYTES,
            later_view_bytes: FIRST_VIEW_BYTES,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        Box::pin(async move {
            let server: Arc<dyn LspServer> = if key.0.starts_with(FORK) {
                Arc::new(CSharpWorker)
            } else if key.0.starts_with(OWN) {
                Arc::new(RoslynLanguageServer)
            } else {
                return Err(DomainError::Internal(format!(
                    "the C# backend placed no view under the key {}",
                    key.0
                )));
            };
            Ok(
                LspWorker::new(server, host, WorkerConfig::new(self.logs.clone()))
                    as Arc<dyn SemanticWorker>,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::revision::TreeId;
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::ViewBase;

    fn value(text: &str) -> SettingValue {
        SettingValue::String(text.into())
    }

    fn strings(items: &[&str]) -> SettingValue {
        SettingValue::Array(items.iter().map(|s| value(s)).collect())
    }

    fn table(entries: Vec<(&str, SettingValue)>) -> SettingValue {
        SettingValue::Table(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    fn view(workspace: u64, settings: SettingValue, inputs_changed: bool) -> ViewSpec {
        ViewSpec {
            repository: RepositoryId(3),
            workspace: WorkspaceId(workspace.into()),
            root: PathBuf::from(format!(r"F:\worktrees\{workspace}")),
            project_id: ProjectContextId(u128::from(workspace) + 100),
            project: ProjectCandidate {
                source_files: None,
                key: ".lsp/Kiln.All.slnx".into(),
                kind_label: "solution".into(),
                display_name: "Kiln.All".into(),
                anchor: Some(WorkspacePath::new(".lsp/Kiln.All.slnx").unwrap()),
            },
            inputs: InputFingerprint([0; 32]),
            settings,
            base: Some(ViewBase {
                tree: TreeId("abc123".into()),
                conversion: [7; 32],
                inputs_changed,
            }),
        }
    }

    fn server(entries: Vec<(&str, SettingValue)>) -> SettingValue {
        table(vec![("server", table(entries))])
    }

    /// Views on one base share a process only when everything that acts on the process is
    /// equal: per-session `server.settings` and `server.unset` may differ, `server.args`,
    /// `server.environment`, `build` and the solution may not. A view whose inputs changed,
    /// or that has no base, gets a key of its own and its own checkout.
    #[test]
    fn views_share_a_process_only_when_their_table_agrees_on_what_acts_on_it() {
        let backend = Backend::new(PathBuf::new());
        let key = |v: &ViewSpec| backend.place(v).sharing_key;
        let plain = view(1, SettingValue::empty_table(), false);
        let settings = view(
            2,
            server(vec![("settings", table(vec![("a|b", value("openFiles"))]))]),
            false,
        );
        let unset = view(3, server(vec![("unset", strings(&["a|b"]))]), false);
        assert_eq!(key(&plain), key(&settings));
        assert_eq!(key(&plain), key(&unset));
        for (case, other) in [
            (
                "args",
                view(4, server(vec![("args", strings(&["--x"]))]), false),
            ),
            (
                "environment",
                view(
                    5,
                    server(vec![(
                        "environment",
                        table(vec![("DOTNET_PROCESSOR_COUNT", value("4"))]),
                    )]),
                    false,
                ),
            ),
            (
                "build",
                view(6, table(vec![("build", strings(&["A.slnx"]))]), false),
            ),
            (
                "inputs",
                view(7, table(vec![("inputs", strings(&["*.json"]))]), false),
            ),
        ] {
            assert_ne!(key(&plain), key(&other), "{case}");
        }
        let mut other_solution = view(8, SettingValue::empty_table(), false);
        other_solution.project.anchor = Some(WorkspacePath::new("Other.sln").unwrap());
        assert_ne!(key(&plain), key(&other_solution), "solution");
        let mut other_tree = view(9, SettingValue::empty_table(), false);
        other_tree.base.as_mut().unwrap().tree = TreeId("def456".into());
        assert_ne!(key(&plain), key(&other_tree), "tree");

        assert!(matches!(
            backend.place(&plain).checkout,
            CheckoutChoice::SharedBase(_)
        ));
        let changed = view(1, SettingValue::empty_table(), true);
        let mut no_base = view(10, SettingValue::empty_table(), false);
        no_base.base = None;
        for own in [&changed, &no_base] {
            let placed = backend.place(own);
            assert_eq!(placed.checkout, CheckoutChoice::Own);
            assert!(placed.sharing_key.0.starts_with(OWN));
        }
        assert_ne!(key(&changed), key(&plain));
        assert_ne!(
            key(&changed),
            key(&view(11, SettingValue::empty_table(), true))
        );
    }

    /// The base restores the solution the view loads, then builds each `build` entry and
    /// restores each `restore` entry, in that order; a pattern runs for each file it matches,
    /// and the project's thread cap reaches the build.
    #[test]
    fn the_base_restores_its_solution_then_builds_and_restores_each_entry_expanding_patterns() {
        let settings = table(vec![
            ("solution", value(".lsp/Kiln.All.slnx")),
            ("build", strings(&["GameEngine.slnx"])),
            ("restore", strings(&["samples/*/*.slnx"])),
            (
                "server",
                table(vec![(
                    "environment",
                    table(vec![("DOTNET_PROCESSOR_COUNT", value("4"))]),
                )]),
            ),
        ]);
        let CheckoutChoice::SharedBase(spec) = Backend::new(PathBuf::new())
            .place(&view(1, settings, false))
            .checkout
        else {
            panic!("a view on an unchanged base shares it");
        };
        assert_eq!(spec.include, ["/*"]);
        let shown: Vec<(Vec<String>, Option<StepFiles>)> = spec
            .prepare
            .iter()
            .map(|s| (s.args.clone(), s.each.clone()))
            .collect();
        let args = |a: &[&str]| a.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        assert_eq!(
            shown,
            [
                (args(&["restore", ".lsp/Kiln.All.slnx", "-nologo"]), None),
                (
                    args(&["build", "GameEngine.slnx", "-c", "Debug", "-m:4", "-nologo"]),
                    None
                ),
                (
                    args(&["restore", "-nologo"]),
                    Some(StepFiles {
                        pattern: "samples/*/*.slnx".into(),
                        at: 1
                    })
                ),
            ]
        );
        for step in &spec.prepare {
            assert_eq!(step.program, PathBuf::from("dotnet"));
            assert!(
                step.environment
                    .contains(&("MSBUILDDISABLENODEREUSE".into(), "1".into()))
            );
            assert!(
                step.environment
                    .contains(&("UseSharedCompilation".into(), "false".into()))
            );
            assert!(
                step.environment
                    .contains(&("Platform".into(), String::new()))
            );
        }
    }

    /// A host that starts nothing: starting a worker launches no process until a view opens.
    struct NoSpawns;

    impl ProcessHost for NoSpawns {
        fn spawn<'a>(
            &'a self,
            _: &'a RequestContext,
            spec: crosscut_contracts::resource::ProcessSpec,
        ) -> BoxFuture<'a, Result<Arc<dyn crosscut_contracts::resource::ManagedProcess>, DomainError>>
        {
            panic!("start_worker spawned {:?}", spec.program)
        }

        fn bundled_program(&self, _: &std::path::Path) -> Option<PathBuf> {
            None
        }
    }

    /// `start_worker` awaits nothing, so one poll finishes it.
    fn started(key: &str) -> Result<Arc<dyn SemanticWorker>, DomainError> {
        let backend = Backend::new(std::env::temp_dir().join("crosscut-csharp-test-logs"));
        let cx = RequestContext::background();
        let mut future = backend.start_worker(&cx, SharingKey(key.into()), Arc::new(NoSpawns));
        match future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => panic!("start_worker waited"),
        }
    }

    /// ADR 0005 §2: a view on a shared base is served by the C# worker, many views to a
    /// process, and a view on its own checkout by the dedicated roslyn-language-server, one
    /// view to a process; a key the backend never gave is a defect.
    #[test]
    fn a_fork_key_starts_the_csharp_worker_and_an_own_key_the_dedicated_server() {
        let (worker, dedicated) = (CSharpWorker.policy(), RoslynLanguageServer.policy());
        assert_ne!(
            worker, dedicated,
            "the servers are told apart by their policy"
        );
        let fork = started(&format!("{FORK}3:tree:00:App.slnx:hash")).unwrap();
        assert_eq!(fork.policy(), worker);
        let own = started(&format!("{OWN}7:9")).unwrap();
        assert_eq!(own.policy(), dedicated);
        assert!(matches!(started("other:1"), Err(DomainError::Internal(_))));
    }
}
