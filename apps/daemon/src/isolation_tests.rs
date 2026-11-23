//! Milestone 2's cross-repository isolation cases, through the daemon's real pipe and MCP
//! server over the shipped C# plugin, its real worker and the Go plugin with gopls (section 5 of the
//! plan: "Different sessions, different repositories", "Same language across repositories"
//! and "Independent lifetimes"). The repositories are small: GameEngine and Tracker stand
//! for any two. Each connection stands for one agent: a repository's lead, a subagent or a
//! reviewer.
//!
//! The one test double is `shipped_tests::Recording`, which wraps the real C# plugin to
//! count the workers it starts and record the views it placed. Like `shipped_tests.rs`, this
//! file names the plugins it composes, which is why the language scan exempts it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::semantic::CheckoutChoice;
use serde_json::{Value, json};

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, for_each_root, git, on_one_root};
use crate::semantic_tests::{Mcp, serve};
use crate::shipped_tests::{World, overload_fixture};

/// How long a definition is retried while the worker loads its solution, and how long any one
/// call may take: a view's first call prepares its base checkout (`dotnet restore`) and starts
/// the worker before it answers.
const LOAD: Duration = Duration::from_secs(120);

/// `Pick` in `Caller.cs` (`System.Console.WriteLine(Overloads.Pick(42));`), numbered from 1.
const CALLER_PICK: (u32, u32) = (1, 38);

/// The daemon over the shipped plugins, served on its own pipe beneath `scratch`.
struct Daemon {
    world: World,
    name: String,
    served: tokio::task::JoinHandle<
        std::io::Result<(
            crate::server::Exit,
            tokio::net::windows::named_pipe::NamedPipeServer,
        )>,
    >,
}

impl Daemon {
    fn start(scratch: &Scratch) -> Self {
        let others: Vec<Arc<dyn LanguagePlugin>> = vec![Arc::new(crosscut_lang_go::GoPlugin::new(
            scratch.join("logs"),
        ))];
        let world = World::with_plugins(&scratch.path, true, others);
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
        Self {
            world,
            name,
            served,
        }
    }

    fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        self.world.runtime.block_on(future)
    }

    /// The workers the C# plugin started.
    fn starts(&self) -> usize {
        self.world.plugin.starts.load(Ordering::SeqCst)
    }

    /// The distinct sharing keys of every view placed for these workspaces.
    fn keys(&self, workspace: &str) -> Vec<String> {
        let id = workspace_id(workspace);
        let mut keys: Vec<String> = self
            .world
            .plugin
            .placed
            .lock()
            .unwrap()
            .iter()
            .filter(|(spec, _)| spec.workspace == id)
            .map(|(_, placed)| {
                assert!(
                    matches!(placed.checkout, CheckoutChoice::SharedBase(_)),
                    "a view of {workspace} off its base: {placed:?}"
                );
                placed.sharing_key.0.clone()
            })
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.served.abort();
    }
}

fn workspace_id(text: &str) -> crosscut_contracts::scope::WorkspaceId {
    text.parse::<crosscut_protocol::WorkspaceIdStr>().unwrap().0
}

/// A repository of the overload fixture's files, committed.
fn csharp_repository(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    // The fixture's files only: a checkout that ran the fixture by hand holds its ignored
    // `bin` and `obj` beside them.
    for entry in std::fs::read_dir(overload_fixture().join("baseline")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), root.join(entry.file_name())).unwrap();
        }
    }
    commit(root);
    root.to_path_buf()
}

/// A Go module with the C# repository's symbol, `Pick`, in files of the same names.
fn go_repository(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("go.mod"), "module tracker\n\ngo 1.22\n").unwrap();
    std::fs::write(
        root.join("Overloads.go"),
        "package main\n\nfunc Pick(value int64) string { return \"long\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Caller.go"),
        "package main\n\nfunc main() { println(Pick(42)) }\n",
    )
    .unwrap();
    commit(root);
    root.to_path_buf()
}

fn commit(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "baseline"]);
}

/// The untracked overload that makes `Pick(42)` resolve to `IntegerOverload.cs`.
fn add_integer_overload(root: &Path) {
    std::fs::copy(
        overload_fixture().join("change").join("IntegerOverload.cs"),
        root.join("IntegerOverload.cs"),
    )
    .unwrap();
}

/// A tool call's outcome in the json form: its structured content, and whether it is an
/// error result.
async fn call(client: &mut Mcp, name: &str, mut arguments: Value) -> (bool, Value) {
    arguments["format"] = json!("json");
    let response = client
        .request("tools/call", json!({"name": name, "arguments": arguments}))
        .await;
    let result = &response["result"];
    assert!(result.is_object(), "{name}: {response}");
    (
        result["isError"] == json!(true),
        result["structuredContent"].clone(),
    )
}

/// Opens and indexes `root` on this connection, returning its workspace.
async fn open(client: &mut Mcp, root: &Path) -> String {
    let opened = client
        .tool(
            "workspace_open",
            json!({"root": root.display().to_string()}),
        )
        .await;
    let workspace = opened["workspace_id"].as_str().unwrap().to_owned();
    client
        .tool("workspace_index", json!({"workspace_id": workspace}))
        .await;
    workspace
}

/// `Pick`'s definition from `Caller.cs`, retried until complete while the worker loads.
async fn definition(client: &mut Mcp, workspace: &str) -> Value {
    let deadline = Instant::now() + LOAD;
    loop {
        let answer = client
            .tool(
                "semantic_definition",
                json!({"workspace_id": workspace, "path": "Caller.cs",
                    "line": CALLER_PICK.0, "column": CALLER_PICK.1}),
            )
            .await;
        if answer["coverage"]["complete"] == json!(true) || Instant::now() > deadline {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn search(client: &mut Mcp, workspace: &str) -> Value {
    client
        .tool(
            "graph_search_symbols",
            json!({"workspace_id": workspace, "name": "Pick"}),
        )
        .await
}

async fn diagnostics(client: &mut Mcp, workspace: &str, file: &str) -> (bool, Value) {
    call(
        client,
        "semantic_diagnostics",
        json!({"workspace_id": workspace, "path": file}),
    )
    .await
}

/// The answer is at a revision of `workspace`.
fn of(answer: &Value, workspace: &str) {
    assert_eq!(
        answer["revision"]["workspace_id"],
        json!(workspace),
        "{answer}"
    );
}

/// The sorted paths of a list of symbols or locations.
fn paths(items: &Value) -> Vec<String> {
    let mut paths: Vec<String> = items
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {items}"))
        .iter()
        .map(|item| {
            item["path"]
                .as_str()
                .or_else(|| item["location"]["path"].as_str())
                .unwrap_or_else(|| panic!("no path in {item}"))
                .to_owned()
        })
        .collect();
    paths.sort();
    paths
}

/// What one C# agent sees, each answer at its own workspace's revision: its workspace's
/// symbols, `Pick` defined in `defined`, and that file's diagnostics.
async fn csharp_agent(client: &mut Mcp, workspace: &str, symbols: &[&str], defined: &str) {
    for _ in 0..2 {
        let found = search(client, workspace).await;
        of(&found, workspace);
        assert_eq!(paths(&found["symbols"]), symbols, "{found}");
        let answer = definition(client, workspace).await;
        of(&answer, workspace);
        assert_eq!(answer["coverage"]["complete"], json!(true), "{answer}");
        assert_eq!(paths(&answer["definitions"]), [defined], "{answer}");
        // The unused `value` of the file that defines `Pick` here, and nothing else.
        let (failed, checked) = diagnostics(client, workspace, defined).await;
        assert!(!failed, "{checked}");
        of(&checked, workspace);
        assert_eq!(paths(&checked["diagnostics"]), [defined], "{checked}");
        assert_eq!(
            checked["diagnostics"][0]["code"],
            json!("IDE0060"),
            "{checked}"
        );
    }
}

/// `Pick`'s definition from `Caller.go`, retried until complete while gopls loads.
async fn go_definition(client: &mut Mcp, workspace: &str) -> Value {
    let deadline = Instant::now() + LOAD;
    loop {
        let answer = client
            .tool(
                "semantic_definition",
                json!({"workspace_id": workspace, "path": "Caller.go", "line": 3, "column": 24}),
            )
            .await;
        if answer["coverage"]["complete"] == json!(true) || Instant::now() > deadline {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// What one Go agent sees, each answer at its own workspace's revision: its workspace's
/// symbols, `Pick` defined in its own `Overloads.go` by gopls, and that file clean; never
/// the C# workspace's answer.
async fn go_agent(client: &mut Mcp, workspace: &str) {
    for _ in 0..2 {
        let found = search(client, workspace).await;
        of(&found, workspace);
        assert_eq!(paths(&found["symbols"]), ["Overloads.go"], "{found}");
        let answer = go_definition(client, workspace).await;
        of(&answer, workspace);
        assert_eq!(answer["coverage"]["complete"], json!(true), "{answer}");
        assert_eq!(paths(&answer["definitions"]), ["Overloads.go"], "{answer}");
        let (failed, checked) = diagnostics(client, workspace, "Overloads.go").await;
        assert!(!failed, "{checked}");
        of(&checked, workspace);
        assert_eq!(checked["coverage"]["complete"], json!(true), "{checked}");
        assert_eq!(checked["diagnostics"], json!([]), "{checked}");
    }
}

/// "Different sessions, different repositories": a C# repository and a Go one, each with
/// `Pick` in `Overloads` and a caller in `Caller`, each served to a lead and a subagent on
/// connections of their own. Their searches, definitions and diagnostics interleave, and
/// every answer is at its own workspace's revision with its own files only. Rename previews
/// and edit plans are not built, so that half of the scenario stays open.
#[test]
fn two_repositories_sharing_a_symbol_and_its_files_answer_each_session_from_its_own_workspace() {
    on_one_root("isolation-languages", |scratch| {
        let daemon = Daemon::start(scratch);
        let engine = csharp_repository(&scratch.join("engine"));
        let tracker = go_repository(&scratch.join("tracker"));
        daemon.block_on(async {
            let mut engine_lead = Mcp::connect(&daemon.name, LOAD).await;
            let mut engine_subagent = Mcp::connect(&daemon.name, LOAD).await;
            let mut tracker_lead = Mcp::connect(&daemon.name, LOAD).await;
            let mut tracker_subagent = Mcp::connect(&daemon.name, LOAD).await;
            let e = open(&mut engine_lead, &engine).await;
            assert_eq!(open(&mut engine_subagent, &engine).await, e);
            let t = open(&mut tracker_lead, &tracker).await;
            assert_eq!(open(&mut tracker_subagent, &tracker).await, t);
            assert_ne!(e, t);
            tokio::join!(
                csharp_agent(&mut engine_lead, &e, &["Overloads.cs"], "Overloads.cs"),
                csharp_agent(&mut engine_subagent, &e, &["Overloads.cs"], "Overloads.cs"),
                go_agent(&mut tracker_lead, &t),
                go_agent(&mut tracker_subagent, &t),
            );
        });
        assert_eq!(daemon.starts(), 1, "one C# worker");
    });
}

/// "Same language across repositories": two C# repositories on the same tree, so that only
/// the repository tells their views apart, and the second with an untracked `int` overload.
/// A lead and a subagent of each interleave their calls, each answer is its own
/// workspace's, and each repository gets a worker of its own, never one shared by language.
#[test]
fn two_csharp_repositories_on_one_tree_each_get_their_own_worker_and_answers() {
    on_one_root("isolation-csharp", |scratch| {
        let daemon = Daemon::start(scratch);
        let first = csharp_repository(&scratch.join("engine"));
        let second = csharp_repository(&scratch.join("tracker"));
        assert_eq!(
            git(&first, &["rev-parse", "HEAD^{tree}"]),
            git(&second, &["rev-parse", "HEAD^{tree}"]),
            "one tree"
        );
        add_integer_overload(&second);
        let (a, b) = daemon.block_on(async {
            let mut first_lead = Mcp::connect(&daemon.name, LOAD).await;
            let mut first_subagent = Mcp::connect(&daemon.name, LOAD).await;
            let mut second_lead = Mcp::connect(&daemon.name, LOAD).await;
            let mut second_subagent = Mcp::connect(&daemon.name, LOAD).await;
            let a = open(&mut first_lead, &first).await;
            assert_eq!(open(&mut first_subagent, &first).await, a);
            let b = open(&mut second_lead, &second).await;
            assert_eq!(open(&mut second_subagent, &second).await, b);
            let both = ["IntegerOverload.cs", "Overloads.cs"];
            tokio::join!(
                csharp_agent(&mut first_lead, &a, &["Overloads.cs"], "Overloads.cs"),
                csharp_agent(&mut second_lead, &b, &both, "IntegerOverload.cs"),
                csharp_agent(&mut first_subagent, &a, &["Overloads.cs"], "Overloads.cs"),
                csharp_agent(&mut second_subagent, &b, &both, "IntegerOverload.cs"),
            );
            (a, b)
        });
        let (keys_a, keys_b) = (daemon.keys(&a), daemon.keys(&b));
        assert_eq!(keys_a.len(), 1, "{keys_a:?}");
        assert_eq!(keys_b.len(), 1, "{keys_b:?}");
        assert_ne!(keys_a, keys_b, "a sharing key per repository");
        assert_eq!(daemon.starts(), 2, "a worker per repository");
    });
}

/// "Independent lifetimes", the disconnect: a repository's lead closes its connection while
/// its first definition is starting the worker. Its reviewer, attached to the same
/// workspace and asking the same definition, and the other repository's session both get
/// their answers, and the reviewer goes on being served.
#[test]
fn a_lead_disconnected_during_a_call_leaves_its_reviewer_and_the_other_repository_served() {
    on_one_root("isolation-disconnect", |scratch| {
        let daemon = Daemon::start(scratch);
        let engine = csharp_repository(&scratch.join("engine"));
        let tracker = go_repository(&scratch.join("tracker"));
        daemon.block_on(async {
            let mut lead = Mcp::connect(&daemon.name, LOAD).await;
            let mut reviewer = Mcp::connect(&daemon.name, LOAD).await;
            let mut other = Mcp::connect(&daemon.name, LOAD).await;
            let e = open(&mut lead, &engine).await;
            assert_eq!(open(&mut reviewer, &engine).await, e);
            let t = open(&mut other, &tracker).await;
            let ask = json!({"workspace_id": e, "path": "Caller.cs",
                "line": CALLER_PICK.0, "column": CALLER_PICK.1, "format": "json"});
            lead.send(&json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
                "params": {"name": "semantic_definition", "arguments": ask}}))
                .await;
            // The lead's call is starting the worker when its connection closes.
            let deadline = Instant::now() + LOAD;
            while daemon.starts() == 0 {
                assert!(
                    Instant::now() < deadline,
                    "the lead's call never reached the worker"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let reviewing = async {
                let answer = definition(&mut reviewer, &e).await;
                of(&answer, &e);
                assert_eq!(answer["coverage"]["complete"], json!(true), "{answer}");
                assert_eq!(paths(&answer["definitions"]), ["Overloads.cs"], "{answer}");
            };
            let disconnecting = async {
                drop(lead);
            };
            tokio::join!(reviewing, disconnecting, go_agent(&mut other, &t));
            csharp_agent(&mut reviewer, &e, &["Overloads.cs"], "Overloads.cs").await;
            go_agent(&mut other, &t).await;
        });
    });
}

/// "Independent lifetimes", the replacement: a worktree deleted and added again at the same
/// path is a new workspace, and the old workspace's handle, its search and references
/// cursors and its revision are each refused against the replacement, which is served.
#[test]
fn a_worktree_recreated_at_its_path_refuses_the_old_workspaces_handle_cursors_and_revision() {
    for_each_root("isolation-recreate", |scratch| {
        let daemon = Daemon::start(scratch);
        let main = csharp_repository(&scratch.join("engine"));
        let tree = scratch.join("wt");
        add_worktree(&main, &tree, "wt");
        add_integer_overload(&tree);
        daemon.block_on(async {
            let mut client = Mcp::connect(&daemon.name, LOAD).await;
            let old = open(&mut client, &tree).await;
            let answer = definition(&mut client, &old).await;
            assert_eq!(
                paths(&answer["definitions"]),
                ["IntegerOverload.cs"],
                "{answer}"
            );
            let revision = answer["revision"].clone();
            let found = client
                .tool(
                    "graph_search_symbols",
                    json!({"workspace_id": old, "name": "Pick", "limit": 1}),
                )
                .await;
            let search_cursor = found["next_cursor"]
                .as_str()
                .expect("a second page")
                .to_owned();
            let referenced = client
                .tool(
                    "semantic_references",
                    json!({"workspace_id": old, "path": "Caller.cs", "line": CALLER_PICK.0,
                        "column": CALLER_PICK.1, "limit": 1}),
                )
                .await;
            let references_cursor = referenced["next_cursor"]
                .as_str()
                .unwrap_or_else(|| panic!("a second page: {referenced}"))
                .to_owned();

            git(
                &main,
                &["worktree", "remove", "--force", &tree.display().to_string()],
            );
            assert!(!tree.exists());
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-f",
                    &tree.display().to_string(),
                    "wt",
                ],
            );
            add_integer_overload(&tree);
            let new = open(&mut client, &tree).await;
            assert_ne!(new, old, "the replacement is a new workspace");

            let (failed, refused) = call(
                &mut client,
                "semantic_definition",
                json!({"workspace_id": old, "path": "Caller.cs",
                    "line": CALLER_PICK.0, "column": CALLER_PICK.1}),
            )
            .await;
            assert!(failed, "the old handle: {refused}");
            assert_eq!(
                refused,
                json!({"code": "workspace_replaced", "workspace_id": old,
                    "current_workspace_id": new})
            );
            let (failed, refused) = call(
                &mut client,
                "graph_search_symbols",
                json!({"workspace_id": new, "name": "Pick", "limit": 1, "cursor": search_cursor}),
            )
            .await;
            assert!(failed, "the old search cursor: {refused}");
            assert_eq!(
                refused,
                json!({"code": "wrong_scope", "expected": new, "actual": old})
            );
            let (failed, refused) = call(
                &mut client,
                "semantic_references",
                json!({"workspace_id": new, "path": "Caller.cs", "line": CALLER_PICK.0,
                    "column": CALLER_PICK.1, "limit": 1, "cursor": references_cursor}),
            )
            .await;
            assert!(failed, "the old references cursor: {refused}");
            assert_eq!(refused["code"], json!("invalid_argument"), "{refused}");
            assert!(
                refused["detail"]
                    .as_str()
                    .unwrap()
                    .contains("another workspace"),
                "{refused}"
            );
            let (failed, refused) = call(
                &mut client,
                "semantic_generated_text",
                json!({"workspace_id": new, "path": "Caller.cs", "project": "Probe",
                    "generator": "none", "hint_name": "none.g.cs", "revision": revision}),
            )
            .await;
            assert!(failed, "the old revision: {refused}");
            assert_eq!(refused["code"], json!("invalid_argument"), "{refused}");
            assert!(
                refused["detail"]
                    .as_str()
                    .unwrap()
                    .contains("another workspace"),
                "{refused}"
            );

            let answer = definition(&mut client, &new).await;
            of(&answer, &new);
            assert_eq!(
                paths(&answer["definitions"]),
                ["IntegerOverload.cs"],
                "{answer}"
            );
        });
    });
}
