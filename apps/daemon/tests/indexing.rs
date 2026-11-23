//! The public multi-worktree, multi-repository case through the real daemon binary on its
//! real pipe, as an MCP client: two worktrees of one repository and a second repository,
//! opened, indexed and searched by concurrent tool calls on one connection. Nothing is a test
//! double. After the daemon stops, its database is opened to count what each lookup examined,
//! which no public operation reports.
//!
//! The sources are data in `tests/fixtures/indexing`.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
mod git_scratch;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::store::{NameMatch, PAGE_LIMIT};
use crosscut_protocol::{WorkspaceIdStr, endpoint};
use crosscut_sqlite::SqliteStore;
use git_scratch::{Scratch, add_worktree, for_each_root, git};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

const WAIT: Duration = Duration::from_secs(60);
const ERROR_PIPE_BUSY: i32 = 231;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/indexing")
}

/// A value of `cases.json`, which names the files the tests edit and what they find.
fn case(name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(fixtures().join("cases.json")).unwrap();
    let cases: serde_json::Value = serde_json::from_str(&text).unwrap();
    cases[name].clone()
}

/// The path a case names.
fn named(name: &str) -> String {
    case(name).as_str().unwrap().to_owned()
}

/// The bytes of the fixture file a case names.
fn bytes_of(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(named(name))).unwrap()
}

/// The paths of the `Widget` definitions a scenario finds.
fn widgets_in(scenario: &str) -> Vec<String> {
    case("widgets")[scenario]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect()
}

fn committed(name: &str, to: &Path) -> PathBuf {
    let from = fixtures().join(name);
    copy(&from, to);
    git(to, &["init", "-q"]);
    // Fixed line endings: the tree's checkout bytes are the copied bytes on any machine.
    git(to, &["config", "core.autocrlf", "false"]);
    git(to, &["add", "-A"]);
    git(to, &["commit", "-q", "-m", "fixture"]);
    to.to_path_buf()
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Daemon {
    home: PathBuf,
    child: Child,
}

impl Daemon {
    fn start(scratch: &Scratch) -> Self {
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let log = std::fs::File::create(home.join("test-daemon.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_crosscutd"))
            .env("CROSSCUT_HOME", &home)
            .env("CROSSCUT_IDLE_EXIT_SECS", "600")
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        Self { home, child }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("test-daemon.log")).unwrap_or_default()
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Client {
    lines: Lines<BufReader<ReadHalf<NamedPipeClient>>>,
    write: WriteHalf<NamedPipeClient>,
}

impl Client {
    async fn connect(daemon: &Daemon) -> Self {
        let name = endpoint::pipe_name(&daemon.home);
        let deadline = Instant::now() + WAIT;
        let pipe = loop {
            match ClientOptions::new().open(&name) {
                Ok(pipe) => break pipe,
                Err(e) if Instant::now() < deadline => {
                    let _ = e.raw_os_error() == Some(ERROR_PIPE_BUSY);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("cannot open {name}: {e}\n{}", daemon.log()),
            }
        };
        let (read, write) = tokio::io::split(pipe);
        let mut client = Self {
            lines: BufReader::new(read).lines(),
            write,
        };
        client
            .send(&json!({"crosscut": 1, "mode": "mcp", "client": "indexing-test"}))
            .await;
        assert_eq!(client.next().await, json!({"crosscut": 1}));
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": "init", "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "indexing-test", "version": "1"}}}),
            )
            .await;
        let init = client.next().await;
        assert_eq!(init["result"]["serverInfo"]["name"], "crosscut", "{init}");
        client
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn send(&mut self, value: &Value) {
        self.write
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("a line within the wait")
            .unwrap()
            .expect("the daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    /// Calls the tools of the protocol methods named, sending every call before reading any
    /// answer, so they run at once on the connection. Each answer is the tool result's
    /// structured content.
    async fn concurrently(&mut self, calls: &[(&str, Value)]) -> Vec<Value> {
        for (id, (method, arguments)) in calls.iter().enumerate() {
            let mut arguments = arguments.clone();
            arguments["format"] = json!("json");
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": method.replace('.', "_"), "arguments": arguments}}))
                .await;
        }
        let mut answers = vec![Value::Null; calls.len()];
        for _ in calls {
            let answer = self.next().await;
            let id = answer["id"].as_u64().unwrap() as usize;
            let result = &answer["result"];
            assert_ne!(result["isError"], true, "{answer}");
            assert!(result.get("structuredContent").is_some(), "{answer}");
            answers[id] = result["structuredContent"].clone();
        }
        answers
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn two_worktrees_and_a_second_repository_index_and_search_through_one_mcp_connection() {
    for_each_root("index-daemon", |scratch| {
        let a = committed("repo-a", &scratch.join("a"));
        add_worktree(&a, &scratch.join("a-feature"), "feature");
        std::fs::write(
            scratch.join("a-feature").join(named("extra_source")),
            bytes_of("extra_source_bytes"),
        )
        .unwrap();
        let b = committed("repo-b", &scratch.join("b"));
        let roots = [a, scratch.join("a-feature"), b];
        let mut daemon = Daemon::start(scratch);

        let (ids, reports, searches) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut client = Client::connect(&daemon).await;
                let opens: Vec<_> = roots
                    .iter()
                    .map(|root| ("workspace.open", json!({"root": text(root)})))
                    .collect();
                let opened = client.concurrently(&opens).await;
                let ids: Vec<Value> = opened.iter().map(|o| o["workspace_id"].clone()).collect();

                // Opening started a pass of each; status reports it once it ends.
                let deadline = Instant::now() + WAIT;
                for id in &ids {
                    loop {
                        let status = client
                            .concurrently(&[("workspace.status", json!({"workspace_id": id}))])
                            .await
                            .remove(0);
                        let index = &status["index"];
                        assert!(index.get("last_error").is_none(), "{status}");
                        if index.get("last_pass").is_some() && index["running"] == false {
                            assert_eq!(index["revision"], index["last_pass"]["revision"]);
                            assert!(index["counts"]["indexed"].as_u64() >= Some(2), "{status}");
                            break;
                        }
                        assert!(Instant::now() < deadline, "{status}\n{}", daemon.log());
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }

                // An edit, then workspace.index of all three at once: only the edited
                // worktree publishes, and it parses only the edited file.
                std::fs::write(
                    roots[1].join(named("second_source")),
                    bytes_of("second_source_edit"),
                )
                .unwrap();
                let indexes: Vec<_> = ids
                    .iter()
                    .map(|id| ("workspace.index", json!({"workspace_id": id})))
                    .collect();
                let reports = client.concurrently(&indexes).await;

                // One search of each workspace at once, on the same connection, and one
                // more of the first for its members.
                let mut searches: Vec<_> = ids
                    .iter()
                    .map(|id| {
                        let search = json!({"workspace_id": id, "name": "Widget"});
                        ("graph.search_symbols", search)
                    })
                    .collect();
                let members = json!({
                    "workspace_id": ids[0],
                    "name": named("members_prefix"),
                    "matching": "prefix",
                });
                searches.push(("graph.search_symbols", members));
                (ids, reports, client.concurrently(&searches).await)
            });

        let [a, feature, b] = [&reports[0], &reports[1], &reports[2]];
        assert_eq!(a["published"], false, "{a}");
        assert_eq!(b["published"], false, "{b}");
        assert_eq!(feature["published"], true, "{feature}");
        assert_eq!(feature["extracted"], 1, "{feature}");
        assert_eq!(feature["overlay_len"], 2, "{feature}");
        assert_eq!(a["base"], feature["base"], "the worktrees share a base");
        assert_ne!(a["base"], b["base"], "the repositories do not");

        // Each answer holds only its own workspace's symbols, at the revision its pass
        // published, from the Tree-sitter facts, with every file covered.
        let expected = [widgets_in("a"), widgets_in("a_with_extra"), widgets_in("b")];
        for (((id, report), search), expected) in
            ids.iter().zip(&reports).zip(&searches).zip(&expected)
        {
            assert_eq!(search["revision"]["workspace_id"], *id, "{search}");
            assert_eq!(
                search["revision"]["sequence"], report["revision"],
                "{search}"
            );
            assert_eq!(search["provenance"]["provider"], "tree-sitter", "{search}");
            assert_eq!(
                search["coverage"],
                json!({"complete": true, "gaps": []}),
                "{search}"
            );
            assert!(search.get("next_cursor").is_none(), "{search}");
            let mut found: Vec<&str> = search["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|symbol| symbol["path"].as_str().unwrap())
                .collect();
            found.sort();
            assert_eq!(found, *expected, "{search}");
        }
        // A symbol names its containers and its lines, numbered from 1.
        let mut members: Vec<serde_json::Value> = searches[3]["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|symbol| {
                json!({
                    "path": symbol["path"],
                    "qualified_name": symbol["qualified_name"],
                    "line": symbol["line"],
                    "body_lines": [symbol["body_lines"]["first"], symbol["body_lines"]["last"]],
                })
            })
            .collect();
        members.sort_by_key(|member| member["path"].as_str().unwrap().to_owned());
        assert_eq!(serde_json::Value::Array(members), case("members"));

        daemon.stop();
        let store = SqliteStore::open(&daemon.home.join("crosscut.db")).unwrap();
        let cx = RequestContext::interactive();
        // What each search may examine is its own view's candidates: its base's, then its
        // overlay's, including a base hit the overlay replaces. The edited worktree's base
        // holds two, its overlay two (the new file and the edited one). The other
        // repository's two would make any count larger.
        let expected = [
            (widgets_in("a"), 2),
            (widgets_in("a_with_extra"), 2 + 2),
            (widgets_in("b"), 2),
        ];
        for ((id, report), (expected, own)) in ids.iter().zip(&reports).zip(expected) {
            let workspace: WorkspaceIdStr = serde_json::from_value(id.clone()).unwrap();
            let revision = WorkspaceRevision {
                workspace_id: workspace.0,
                sequence: report["revision"].as_str().unwrap().parse().unwrap(),
            };
            let (page, examined) = store
                .find_definitions(
                    &cx,
                    revision,
                    &NameMatch::Exact("Widget".into()),
                    &[],
                    None,
                    None,
                    PAGE_LIMIT,
                )
                .unwrap();
            let mut found: Vec<&str> = page.hits.iter().map(|h| h.path.as_str()).collect();
            found.sort();
            assert_eq!(found, expected, "{id}");
            assert_eq!(examined, own, "{id} examined another view's candidates");
        }
    });
}
