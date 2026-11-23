//! Milestone 4's provider restart, cancellation and stale diagnostics, with the real C#
//! worker, gopls and typescript-language-server over the daemon's parts
//! (`shipped_tests::World`), on the small fixtures `tests/fixtures/overload`, `go-module` and
//! `typescript-project`. Like `plugins.rs`, this file names the plugins it composes, which is
//! why the language scan exempts it.
//!
//! The test doubles are `shipped_tests::Recording`, which records each placement, and
//! `spawned::Spawned`, which records each process around the real host so a test can kill a
//! real server from outside, read what the worker wrote to it and hold back what it writes.
//! Every answer still comes from the real server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crosscut_contracts::evidence::{Answer, Coverage, PageRequest};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::{
    AnsweredDiagnostic, AnsweredLocation, DiagnosticsQuery, ResolvedFile, SemanticQueries,
};
use crosscut_lang_go::GoPlugin;
use crosscut_lang_typescript::TypeScriptPlugin;
use serde_json::{Value, json};

use crate::indexing_tests::git_scratch::{Scratch, add_worktree, git, on_one_root};
use crate::indexing_tests::{cx, path};
use crate::semantic_tests::{Mcp, serve};
use crate::shipped_tests::{World, copy_tree, pick, settled, write};
use crate::spawned::Started;

/// A first load on a cold machine; a warm one answers in seconds.
const LOAD: Duration = Duration::from_secs(120);

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// A repository of the fixture's `baseline/`, committed, with a worktree beside it holding
/// its `change/` unstaged.
fn repository_and_changed_worktree(scratch: &Scratch, name: &str) -> (PathBuf, PathBuf) {
    let main = scratch.join("a");
    copy_tree(&fixture(name).join("baseline"), &main);
    commit(&main);
    let changed = scratch.join("b");
    add_worktree(&main, &changed, "b");
    copy_tree(&fixture(name).join("change"), &changed);
    (main, changed)
}

/// The 0-based line and character column of `needle` in `file`, plus `offset` characters.
fn position_of(root: &Path, file: &str, needle: &str, offset: u32) -> (u32, u32) {
    let text = std::fs::read_to_string(root.join(file)).unwrap();
    for (line, content) in text.lines().enumerate() {
        if let Some(byte) = content.find(needle) {
            return (line as u32, content[..byte].chars().count() as u32 + offset);
        }
    }
    panic!("{needle} is not in {file}");
}

/// A workspace location as `path:first line`, 0-based.
fn at_line(location: &AnsweredLocation) -> String {
    let file = match &location.file {
        ResolvedFile::Workspace(path) => path.as_str().to_owned(),
        other => format!("{other:?}"),
    };
    format!(
        "{file}:{}",
        location.lines.map_or(u32::MAX, |lines| lines.first)
    )
}

impl World {
    fn definition_at(
        &self,
        workspace: WorkspaceId,
        file: &str,
        (line, column): (u32, u32),
    ) -> Answer<Vec<AnsweredLocation>> {
        settled("definition", LOAD, || {
            self.definition(workspace, file, line, column)
        })
    }

    fn diagnostics_of(
        &self,
        workspace: WorkspaceId,
        file: &str,
    ) -> Answer<Vec<AnsweredDiagnostic>> {
        let answer = settled("diagnostics", LOAD, || {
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
        Answer {
            revision: answer.revision,
            provenance: answer.provenance,
            coverage: answer.coverage,
            value: answer.value.diagnostics.items,
        }
    }
}

fn messages(diagnostics: &[AnsweredDiagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|d| {
            format!(
                "{}:{} {}",
                at_line(&d.location),
                d.code.as_deref().unwrap_or("-"),
                d.message
            )
        })
        .collect()
}

fn go_world(scratch: &Scratch) -> World {
    let plugin = Arc::new(GoPlugin::new(scratch.path.join("logs")));
    World::with_primary(&scratch.path, true, plugin, Vec::new())
}

fn typescript_world(scratch: &Scratch) -> World {
    let plugin = Arc::new(TypeScriptPlugin::new(scratch.path.join("logs")));
    World::with_primary(&scratch.path, true, plugin, Vec::new())
}

/// What an install puts in a checkout: the fixture's `node_modules`.
fn install(root: &Path) {
    copy_tree(
        &fixture("typescript-project").join("node_modules"),
        &root.join("node_modules"),
    );
}

/// A second repository of the fixture's `baseline/`, committed, at `c`: a view of it shares
/// nothing with `a` and `b` but, for Go, the daemon.
fn other_repository(scratch: &Scratch, name: &str) -> PathBuf {
    let root = scratch.join("c");
    copy_tree(&fixture(name).join("baseline"), &root);
    commit(&root);
    root
}

fn commit(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "baseline"]);
}

fn sequence<T>(answer: &Answer<T>) -> u64 {
    answer.revision.sequence
}

/// The one process started so far whose program contains `name` and that is still running.
fn live(world: &World, name: &str) -> Vec<Started> {
    world
        .spawned
        .named(name)
        .into_iter()
        .filter(Started::alive)
        .collect()
}

fn replace_in(root: &Path, file: &str, from: &str, to: &str) {
    let text = std::fs::read_to_string(root.join(file)).unwrap();
    assert!(text.contains(from), "{from} is not in {file}");
    write(root, file, &text.replacen(from, to, 1));
}

/// Go (ADR 0003 §3–4): one gopls daemon serves a worktree with the fixture's change, its
/// repository's primary checkout and a second repository. An unstaged edit that breaks a
/// call and the edit that mends it are each reported as they stand, never the previous
/// revision's error. Then the call is broken again, the daemon is killed, and while it is
/// down the worktree mends the call and moves `Unit` down a line. The next calls start a new
/// daemon and answer at each workspace's current revision: the moved definition, no error,
/// and the other checkouts' own answers.
#[test]
fn a_killed_gopls_daemon_restarts_and_answers_each_view_at_its_current_revision() {
    on_one_root("restart-go", |scratch| {
        let world = go_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "go-module");
        let other = other_repository(scratch, "go-module");
        let (a, b, c) = (world.open(&main), world.open(&changed), world.open(&other));
        let unit = position_of(&main, "app/main.go", "shapes.Unit()", 7);
        for (workspace, expected) in [
            (a, "shapes/shapes.go:3"),
            (b, "shapes/unit.go:3"),
            (c, "shapes/shapes.go:3"),
        ] {
            let answer = world.definition_at(workspace, "app/main.go", unit);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(lines(&answer.value), [expected], "{answer:?}");
        }

        // Stale diagnostics after an unstaged edit: broken, then mended.
        let call = "shapes.Scale(shapes.Unit(), 2)";
        let broken = "shapes.Scale(shapes.Unit())";
        replace_in(&changed, "app/main.go", call, broken);
        assert_go_error(&world, b);
        replace_in(&changed, "app/main.go", broken, call);
        assert_clean(&world, b, "app/main.go");

        replace_in(&changed, "app/main.go", call, broken);
        assert_go_error(&world, b);
        let before = world.definition_at(b, "app/main.go", unit);
        let daemons = live(&world, "gopls");
        assert_eq!(daemons.len(), 1, "one daemon for every view");
        daemons[0].kill_tree();
        replace_in(&changed, "app/main.go", broken, call);
        replace_in(&changed, "shapes/unit.go", "// Unit", "\n// Unit");

        let after = world.definition_at(b, "app/main.go", unit);
        assert_eq!(after.coverage, Coverage::Complete, "{after:?}");
        assert_eq!(lines(&after.value), ["shapes/unit.go:4"], "{after:?}");
        assert!(
            sequence(&after) > sequence(&before),
            "{before:?} then {after:?}"
        );
        assert_clean(&world, b, "app/main.go");
        for workspace in [a, c] {
            let answer = world.definition_at(workspace, "app/main.go", unit);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(answer.revision.workspace_id, workspace);
            assert_eq!(lines(&answer.value), ["shapes/shapes.go:3"], "{answer:?}");
            assert_clean(&world, workspace, "app/main.go");
        }
        let restarted = live(&world, "gopls");
        let started: Vec<(u32, bool)> = world
            .spawned
            .named("gopls")
            .iter()
            .map(|s| (s.pid, s.alive()))
            .collect();
        assert_eq!(restarted.len(), 1, "one daemon again: {started:?}");
        assert_ne!(restarted[0].pid, daemons[0].pid);
        assert_eq!(world.spawned.named("gopls").len(), 2, "started once more");
    });
}

fn assert_go_error(world: &World, workspace: WorkspaceId) {
    let answer = world.diagnostics_of(workspace, "app/main.go");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    let found = messages(&answer.value);
    assert!(
        found.len() == 1 && found[0].contains("not enough arguments in call to shapes.Scale"),
        "{found:?}"
    );
}

fn assert_clean(world: &World, workspace: WorkspaceId, file: &str) {
    let answer = world.diagnostics_of(workspace, file);
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    assert_eq!(messages(&answer.value), Vec::<String>::new(), "{file}");
}

fn lines(locations: &[AnsweredLocation]) -> Vec<String> {
    locations.iter().map(at_line).collect()
}

/// TypeScript (ADR 0003 §2): each view is a process of its own. A worktree with the fixture's
/// change, its repository's primary checkout and a second repository each get one. In the
/// worktree an unstaged edit that breaks a call, then mends it, is reported as it stands.
/// Broken again, its process is killed, and while it is down the call is mended and `add`
/// moved down two lines. The next calls start that view's process again and answer at the
/// current revision; the other two processes are the same ones, never restarted.
#[test]
fn a_killed_typescript_server_restarts_its_view_alone_at_the_current_revision() {
    on_one_root("restart-typescript", |scratch| {
        let world = typescript_world(scratch);
        let (main, changed) = repository_and_changed_worktree(scratch, "typescript-project");
        let other = other_repository(scratch, "typescript-project");
        for root in [&main, &changed, &other] {
            install(root);
        }
        let (a, b, c) = (world.open(&main), world.open(&changed), world.open(&other));
        let add = position_of(&main, "src/main.ts", "add(data", 0);
        for (workspace, expected) in [
            (a, "src/math.ts:0"),
            (b, "src/math.ts:1"),
            (c, "src/math.ts:0"),
        ] {
            let answer = world.definition_at(workspace, "src/main.ts", add);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(lines(&answer.value), [expected], "{answer:?}");
        }
        let processes = world.spawned.named("");
        let process_of = |root: &Path| -> Started {
            let found: Vec<&Started> = processes
                .iter()
                .filter(|s| s.working_directory.as_deref() == Some(root))
                .collect();
            assert_eq!(found.len(), 1, "{root:?}: {:?}", processes.len());
            found[0].clone()
        };
        let (process_a, process_b, process_c) =
            (process_of(&main), process_of(&changed), process_of(&other));

        let call = "add(data.count, 1)";
        let broken = "add(data.count)";
        replace_in(&changed, "src/main.ts", call, broken);
        assert_typescript_error(&world, b);
        replace_in(&changed, "src/main.ts", broken, call);
        assert_clean(&world, b, "src/main.ts");

        replace_in(&changed, "src/main.ts", call, broken);
        assert_typescript_error(&world, b);
        let before = world.definition_at(b, "src/main.ts", add);
        process_b.kill_tree();
        replace_in(&changed, "src/main.ts", broken, call);
        replace_in(
            &changed,
            "src/math.ts",
            "export function add",
            "\n\nexport function add",
        );

        let after = world.definition_at(b, "src/main.ts", add);
        assert_eq!(after.coverage, Coverage::Complete, "{after:?}");
        assert_eq!(lines(&after.value), ["src/math.ts:3"], "{after:?}");
        assert!(
            sequence(&after) > sequence(&before),
            "{before:?} then {after:?}"
        );
        assert_clean(&world, b, "src/main.ts");
        for workspace in [a, c] {
            let answer = world.definition_at(workspace, "src/main.ts", add);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(lines(&answer.value), ["src/math.ts:0"], "{answer:?}");
        }
        assert!(
            process_a.alive() && process_c.alive(),
            "the other views' processes"
        );

        // A call made the moment its server dies, before anything has noticed, is answered by
        // the restarted server, not failed with the dead connection. Another column of the
        // same name: the worker keeps an answer for later identical calls on its state, so the
        // same call would be answered without reaching the dead server.
        process_c.kill_tree();
        let at_once = world
            .definition(c, "src/main.ts", add.0, add.1 + 1)
            .unwrap_or_else(|e| panic!("the call after the kill: {e}"));
        assert_eq!(lines(&at_once.value), ["src/math.ts:0"], "{at_once:?}");
        assert!(process_a.alive(), "the primary checkout's process");
        assert_eq!(
            world.plugin.starts.load(Ordering::SeqCst),
            5,
            "one worker per view, and one more for each kill"
        );
        let restarted: Vec<Started> = world
            .spawned
            .named("")
            .into_iter()
            .filter(|s| s.working_directory.as_deref() == Some(changed.as_path()))
            .collect();
        assert_eq!(
            restarted.len(),
            2,
            "the killed view's process started again"
        );
        let all = world.spawned.named("");
        assert_eq!(
            all.iter()
                .filter(|s| s.working_directory.as_deref() == Some(main.as_path())
                    || s.working_directory.as_deref() == Some(other.as_path()))
                .count(),
            3,
            "the primary checkout's process started once, the second repository's twice"
        );
    });
}

fn assert_typescript_error(world: &World, workspace: WorkspaceId) {
    let answer = world.diagnostics_of(workspace, "src/main.ts");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    let found = messages(&answer.value);
    assert!(
        found.len() == 1 && found[0].starts_with("src/main.ts:4:2554 Expected 2 arguments"),
        "{found:?}"
    );
}

/// The overload fixture's repository with its untracked `int` overload in a worktree, and a
/// second repository.
fn overload_checkouts(scratch: &Scratch) -> (PathBuf, PathBuf, PathBuf) {
    let baseline = crate::shipped_tests::overload_fixture().join("baseline");
    let copy = |root: &Path| {
        std::fs::create_dir_all(root).unwrap();
        // The fixture's files only: a checkout that ran the fixture by hand holds its
        // ignored `bin` and `obj` beside them.
        for entry in std::fs::read_dir(&baseline).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), root.join(entry.file_name())).unwrap();
            }
        }
        commit(root);
    };
    let main = scratch.join("a");
    copy(&main);
    let changed = scratch.join("b");
    add_worktree(&main, &changed, "b");
    std::fs::copy(
        crate::shipped_tests::overload_fixture()
            .join("change")
            .join("IntegerOverload.cs"),
        changed.join("IntegerOverload.cs"),
    )
    .unwrap();
    let other = scratch.join("c");
    copy(&other);
    (main, changed, other)
}

fn pick_file(answer: &Answer<Vec<AnsweredLocation>>) -> Vec<ResolvedFile> {
    answer.value.iter().map(|l| l.file.clone()).collect()
}

/// C# (ADR 0005 §2): the worker forks one base per repository and tree, so the primary
/// checkout and the worktree with an untracked `int` overload share one worker process and a
/// second repository has its own. In the worktree a call broken by an unstaged edit, then
/// mended, is reported as it stands. Broken again, the shared worker is killed, and while it
/// is down the worktree mends the call and deletes its overload. The next calls start the
/// worker again and answer at the current revision: `Pick(long)`, no error, the primary
/// checkout's own answer. The second repository's worker is the same process throughout.
#[test]
fn a_killed_csharp_worker_restarts_and_answers_its_views_at_the_current_revision() {
    on_one_root("restart-csharp", |scratch| {
        let world = World::new(&scratch.path, true);
        let (main, changed, other) = overload_checkouts(scratch);
        let (a, b, c) = (world.open(&main), world.open(&changed), world.open(&other));
        let long = vec![ResolvedFile::Workspace(path("Overloads.cs"))];
        let int = vec![ResolvedFile::Workspace(path("IntegerOverload.cs"))];
        for (workspace, expected) in [(a, &long), (b, &int), (c, &long)] {
            let answer = pick(&world, workspace);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(&pick_file(&answer), expected, "{answer:?}");
        }
        let workers = live(&world, "crosscut-csharp-worker");
        assert_eq!(workers.len(), 2, "one per repository");
        let (shared, apart) = (workers[0].clone(), workers[1].clone());

        let call = "Overloads.Pick(42)";
        let broken = "Overloads.Pick(42, 1)";
        replace_in(&changed, "Caller.cs", call, broken);
        assert_csharp_error(&world, b);
        replace_in(&changed, "Caller.cs", broken, call);
        assert_clean(&world, b, "Caller.cs");

        replace_in(&changed, "Caller.cs", call, broken);
        assert_csharp_error(&world, b);
        let before = pick(&world, b);
        shared.kill_tree();
        replace_in(&changed, "Caller.cs", broken, call);
        std::fs::remove_file(changed.join("IntegerOverload.cs")).unwrap();

        let after = pick(&world, b);
        assert_eq!(after.coverage, Coverage::Complete, "{after:?}");
        assert_eq!(pick_file(&after), long, "{after:?}");
        assert!(
            sequence(&after) > sequence(&before),
            "{before:?} then {after:?}"
        );
        assert_clean(&world, b, "Caller.cs");
        for workspace in [a, c] {
            let answer = pick(&world, workspace);
            assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
            assert_eq!(pick_file(&answer), long, "{answer:?}");
        }
        assert!(apart.alive(), "the second repository's worker");
        let now = live(&world, "crosscut-csharp-worker");
        assert_eq!(
            now.len(),
            2,
            "{:?}",
            now.iter().map(|s| s.pid).collect::<Vec<_>>()
        );
        assert!(now.iter().any(|s| s.pid == apart.pid));
        let started: Vec<(u32, Vec<String>)> = world
            .spawned
            .named("crosscut-csharp-worker")
            .into_iter()
            .map(|s| (s.pid, s.args))
            .collect();
        assert_eq!(
            started.len(),
            3,
            "{started:?} before {} apart {}",
            shared.pid,
            apart.pid
        );
    });
}

fn assert_csharp_error(world: &World, workspace: WorkspaceId) {
    let answer = world.diagnostics_of(workspace, "Caller.cs");
    assert_eq!(answer.coverage, Coverage::Complete, "{answer:?}");
    let found = messages(&answer.value);
    assert!(
        found.len() == 1 && found[0].starts_with("Caller.cs:0:CS1501"),
        "{found:?}"
    );
}

/// The messages a worker wrote to a server, from their `Content-Length` framing.
fn framed(input: &str) -> Vec<serde_json::Value> {
    let mut messages = Vec::new();
    let mut rest = input;
    while let Some(header_end) = rest.find("\r\n\r\n") {
        let header = &rest[..header_end];
        let Some(length) = header
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .and_then(|n| n.trim().parse::<usize>().ok())
        else {
            break;
        };
        let body_start = header_end + 4;
        if rest.len() < body_start + length {
            break;
        }
        messages.push(serde_json::from_str(&rest[body_start..body_start + length]).unwrap());
        rest = &rest[body_start + length..];
    }
    messages
}

/// The `textDocument/definition` requests a worker sent a server, in order.
fn definitions_sent(process: &Started) -> Vec<serde_json::Value> {
    framed(&process.input())
        .into_iter()
        .filter(|m| m["method"] == "textDocument/definition")
        .collect()
}

/// Waits up to thirty seconds for `done`.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A `tools/call` of `semantic_definition` in the json form with the client's next ID, unsent.
fn definition_call(client: &mut Mcp, mut arguments: Value) -> (i64, Value) {
    arguments["format"] = json!("json");
    let id = client.next_id;
    client.next_id += 1;
    let message = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "semantic_definition", "arguments": arguments}});
    (id, message)
}

/// ADR 0003 §3–4's cancellation and coalescing, through MCP with the real
/// typescript-language-server: two agents ask the same definition on one connection, so they
/// share one server request, while the server's output is held. The first agent cancels its
/// call (`notifications/cancelled`). The worker sends `$/cancelRequest` for that request, the
/// other agent's call asks again, and the cancelled call's slot is free at once: a third call
/// reaches the server while the second still holds the other of the server's two slots. Once
/// the output flows the second and third calls are answered, and so is a later one.
#[test]
fn a_cancelled_call_cancels_its_server_request_and_frees_its_slot_while_its_sharer_is_answered() {
    on_one_root("cancel-typescript", |scratch| {
        let world = typescript_world(scratch);
        let (main, _) = repository_and_changed_worktree(scratch, "typescript-project");
        install(&main);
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
        let add = position_of(&main, "src/main.ts", "add(data", 0);
        let greet = position_of(&main, "src/main.ts", "greet(\"fixture\")", 0);
        let count = position_of(&main, "src/main.ts", "count, 1", 0);
        world.runtime.block_on(async {
            let mut client = Mcp::connect(&name, LOAD).await;
            let opened = client
                .tool(
                    "workspace_open",
                    json!({"root": main.display().to_string()}),
                )
                .await;
            let workspace = opened["workspace_id"].as_str().unwrap().to_owned();
            client
                .tool("workspace_index", json!({"workspace_id": workspace}))
                .await;
            // The tools count lines and columns from one.
            let ask = |(line, column): (u32, u32)| {
                json!({"workspace_id": workspace, "path": "src/main.ts",
                    "line": line + 1, "column": column + 1})
            };
            // Loaded and answering: the view is open and the server ready.
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let warm = client.tool("semantic_definition", ask(add)).await;
                if warm["coverage"]["complete"] == json!(true) {
                    assert_eq!(
                        warm["definitions"][0]["path"],
                        json!("src/math.ts"),
                        "{warm}"
                    );
                    break;
                }
                assert!(Instant::now() < deadline, "never loaded: {warm}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let process = {
                let found: Vec<Started> = world
                    .spawned
                    .named("")
                    .into_iter()
                    .filter(|s| s.working_directory.as_deref() == Some(main.as_path()))
                    .collect();
                assert_eq!(found.len(), 1);
                found.into_iter().next().unwrap()
            };
            let before = definitions_sent(&process).len();

            world.spawned.hold();
            let (first, message) = definition_call(&mut client, ask(greet));
            client.send(&message).await;
            until("the first call reached the server", || {
                definitions_sent(&process).len() == before + 1
            })
            .await;
            // The second, identical call shares the first's request instead of sending one. It
            // is sent once the first's request is out, so the first owns it.
            let (second, message) = definition_call(&mut client, ask(greet));
            client.send(&message).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let sent = definitions_sent(&process);
            assert_eq!(sent.len(), before + 1, "{sent:?}");
            let shared_id = sent[before]["id"].clone();

            client
                .send(
                    &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": first, "reason": "the agent moved on"}}),
                )
                .await;
            until("the worker told the server to cancel", || {
                framed(&process.input())
                    .iter()
                    .any(|m| m["method"] == "$/cancelRequest" && m["params"]["id"] == shared_id)
            })
            .await;
            until("the sharer asked again", || {
                definitions_sent(&process).len() == before + 2
            })
            .await;
            // The cancelled call's slot is free: a third call reaches the server while the
            // sharer holds the other slot and the output is still held.
            let (third, message) = definition_call(&mut client, ask(count));
            client.send(&message).await;
            until("a third call reached the server", || {
                definitions_sent(&process).len() == before + 3
            })
            .await;

            world.spawned.release();
            let mut answers = std::collections::HashMap::new();
            while !(answers.contains_key(&second) && answers.contains_key(&third)) {
                let message = client.next().await;
                if let Some(id) = message["id"].as_i64() {
                    answers.insert(id, message);
                }
            }
            for id in [second, third] {
                let result = &answers[&id]["result"];
                assert_eq!(result["isError"], json!(false), "{result}");
            }
            // The package's declaration, partial only because `node_modules` is not indexed.
            let greeted = &answers[&second]["result"]["structuredContent"];
            assert_eq!(
                greeted["definitions"][0]["path"],
                json!("node_modules/greet/index.d.ts"),
                "{greeted}"
            );
            let gaps = greeted["coverage"]["gaps"].as_array().unwrap();
            assert!(
                gaps.iter()
                    .all(|g| g["path"] == json!("node_modules/greet/index.d.ts")),
                "{greeted}"
            );
            let counted = &answers[&third]["result"]["structuredContent"];
            assert_eq!(counted["coverage"]["complete"], json!(true), "{counted}");
            if let Some(cancelled) = answers.get(&first) {
                assert!(cancelled.get("error").is_some(), "{cancelled}");
            }
            let later = client.tool("semantic_definition", ask(add)).await;
            assert_eq!(later["coverage"]["complete"], json!(true), "{later}");
            assert_eq!(
                later["definitions"][0]["path"],
                json!("src/math.ts"),
                "{later}"
            );
        });
        served.abort();
    });
}
