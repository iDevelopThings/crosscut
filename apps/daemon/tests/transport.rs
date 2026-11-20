//! The real daemon binary on its real pipe, with the real registry, store, plugins and Git.
//! Each test starts a disposable daemon with its own `CROSSCUT_HOME`, so tests run in
//! parallel without sharing a pipe or a database. One input is replaced in some scenarios:
//! `CROSSCUT_GIT` names a wrapper script that holds the real Git for one repository until the
//! test opens a gate file, then runs the real Git with the same arguments. It decides only
//! when Git runs, never what it answers. The bridge's own tests are in the root package.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
mod git_scratch;

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crosscut_protocol::endpoint;
use git_scratch::{Scratch, for_each_root, init_repository};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

const WAIT: Duration = Duration::from_secs(20);
const ERROR_PIPE_BUSY: i32 = 231;

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

struct Daemon {
    home: PathBuf,
    child: Child,
}

impl Daemon {
    fn start(scratch: &Scratch, idle_secs: u64) -> Self {
        Self::start_with(scratch, idle_secs, None)
    }

    fn start_with(scratch: &Scratch, idle_secs: u64, git: Option<&Path>) -> Self {
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let child = spawn_daemon(&home, idle_secs, git);
        let daemon = Self { home, child };
        daemon.wait_listening();
        daemon
    }

    fn pipe(&self) -> String {
        endpoint::pipe_name(&self.home)
    }

    /// Listening means the name exists: a busy pipe exists too.
    fn wait_listening(&self) {
        let deadline = Instant::now() + WAIT;
        while matches!(pipe_state(&self.pipe()), PipeState::Missing) {
            assert!(
                Instant::now() < deadline,
                "the daemon never listened: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("test-daemon.log")).unwrap_or_default()
    }

    /// Waits for the daemon to exit by itself.
    fn wait_exit(&mut self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_daemon(home: &Path, idle_secs: u64, git: Option<&Path>) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("test-daemon.log"))
        .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_crosscutd"));
    command
        .env("CROSSCUT_HOME", home)
        .env("CROSSCUT_IDLE_EXIT_SECS", idle_secs.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    if let Some(git) = git {
        command.env("CROSSCUT_GIT", git);
    }
    command.spawn().unwrap()
}

enum PipeState {
    Missing,
    Busy,
    Open,
}

/// Opened synchronously, so a test thread outside a runtime can ask.
fn pipe_state(name: &str) -> PipeState {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(name)
    {
        Ok(_) => PipeState::Open,
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => PipeState::Busy,
        Err(_) => PipeState::Missing,
    }
}

/// Opens the pipe, retrying while every instance is busy, as every client must: between
/// handing off one instance and creating the next, the daemon has none listening.
async fn open_pipe(name: &str) -> NamedPipeClient {
    let deadline = Instant::now() + WAIT;
    loop {
        match ClientOptions::new().open(name) {
            Ok(pipe) => return pipe,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(e) => panic!("cannot open {name}: {e}"),
        }
    }
}

/// A raw client: the preamble is whatever the test writes.
struct Client {
    lines: Lines<BufReader<ReadHalf<NamedPipeClient>>>,
    write: WriteHalf<NamedPipeClient>,
}

impl Client {
    async fn raw(daemon: &Daemon) -> Self {
        let pipe = open_pipe(&daemon.pipe()).await;
        let (read, write) = tokio::io::split(pipe);
        Self {
            lines: BufReader::new(read).lines(),
            write,
        }
    }

    /// A client whose preamble the daemon accepted.
    async fn connect(daemon: &Daemon, mode: &str) -> Self {
        let mut client = Self::raw(daemon).await;
        client
            .send(&json!({"crosscut": 1, "mode": mode, "client": "transport-test"}))
            .await;
        assert_eq!(client.next().await, Some(json!({"crosscut": 1})));
        client
    }

    /// An MCP client after the `initialize` handshake.
    async fn mcp(daemon: &Daemon) -> Self {
        let mut client = Self::connect(daemon, "mcp").await;
        let init = client
            .request(
                0,
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "transport-test", "version": "1"}}),
            )
            .await;
        assert_eq!(init["result"]["serverInfo"]["name"], "crosscut", "{init}");
        client
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn send(&mut self, value: &Value) {
        self.send_text(&value.to_string()).await;
    }

    async fn send_text(&mut self, text: &str) {
        self.write
            .write_all(format!("{text}\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line if one arrives within `wait`.
    async fn next_within(&mut self, wait: Duration) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.lines.next_line())
            .await
            .ok()?
            .ok()
            .flatten()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// The next line, or `None` at end of stream.
    async fn next(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("a line within the wait")
            .ok()
            .flatten()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    async fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.response(id).await
    }

    async fn call_tool(&mut self, id: i64, tool: &str, arguments: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}}))
            .await;
    }

    async fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.next().await.expect("the daemon closed the connection");
            if message["id"] == json!(id) {
                return message;
            }
        }
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn data_code(response: &Value) -> &str {
    response["error"]["data"]["code"].as_str().unwrap_or("")
}

fn real_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join("git.exe"))
        .find(|candidate| candidate.is_file())
        .expect("git.exe on PATH")
}

/// A `git` wrapper that holds every run naming `held` until the gate file exists.
struct GatedGit {
    dir: PathBuf,
}

impl GatedGit {
    fn new(scratch: &Scratch, held: &str) -> Self {
        let dir = scratch.join("gated-git");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("git.cmd"),
            format!(
                "@echo off\r\n\
                 echo %* | findstr /C:\"{held}\" >nul\r\n\
                 if not errorlevel 1 if not exist \"%~dp0gate\" (\r\n\
                 echo started>\"%~dp0started.txt\"\r\n\
                 powershell.exe -NoProfile -NonInteractive -Command \
                 \"New-Item -ItemType File -Path ('%~dp0held\\' + [guid]::NewGuid()) | Out-Null; \
                 while (-not (Test-Path -LiteralPath '%~dp0gate')) {{ Start-Sleep -Milliseconds 20 }}\"\r\n\
                 )\r\n\
                 \"{}\" %*\r\n\
                 exit /b %ERRORLEVEL%\r\n",
                real_git().display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("held")).unwrap();
        Self { dir }
    }

    fn script(&self) -> PathBuf {
        self.dir.join("git.cmd")
    }

    /// Waits until `count` runs are held at once behind the gate.
    async fn wait_held(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        loop {
            let held = std::fs::read_dir(self.dir.join("held")).unwrap().count();
            if held >= count {
                assert_eq!(held, count, "more runs held than expected");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{held} of {count} held Git runs started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_started(&self) {
        let deadline = Instant::now() + WAIT;
        while !self.dir.join("started.txt").exists() {
            assert!(Instant::now() < deadline, "the held Git never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn open_gate(&self) {
        std::fs::write(self.dir.join("gate"), "").unwrap();
    }
}

impl Drop for GatedGit {
    /// A held run left behind would keep the scratch directory busy.
    fn drop(&mut self) {
        self.open_gate();
    }
}

#[test]
fn direct_mode_serves_the_lifecycle_and_answers_each_malformed_line_with_its_json_rpc_error() {
    for_each_root("direct-lifecycle", |scratch| {
        let repo = init_repository(&scratch.join("repo"));
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            let opened = client
                .request(
                    1,
                    "workspace.open",
                    json!({"root": text(&repo.join("src"))}),
                )
                .await;
            let result = &opened["result"];
            assert_eq!(result["root"], text(&repo), "{opened}\n{}", daemon.log());
            assert_eq!(result["checkout_kind"], "primary");
            let workspace = result["workspace_id"].clone();
            let attachment = result["attachment_id"].clone();

            let status = client
                .request(2, "workspace.status", json!({"workspace_id": workspace}))
                .await;
            assert_eq!(status["result"]["attachments"], 1, "{status}");
            assert!(
                !status["result"]["languages"].as_array().unwrap().is_empty(),
                "the daemon composes the plugins: {status}"
            );

            let release = json!({"workspace_id": workspace, "attachment_id": attachment});
            let released = client
                .request(3, "workspace.release", release.clone())
                .await;
            assert_eq!(released["result"], json!({"released": true}));
            let again = client.request(4, "workspace.release", release).await;
            assert_eq!(again["result"], json!({"released": false}));

            let unknown = client.request(5, "workspace.delete", json!({})).await;
            assert_eq!(unknown["error"]["code"], -32601);
            assert_eq!(data_code(&unknown), "unknown_method");
            let malformed = client
                .request(6, "workspace.open", json!({"rot": "x"}))
                .await;
            assert_eq!(malformed["error"]["code"], -32602);
            assert_eq!(data_code(&malformed), "invalid_argument");
            let relative = client
                .request(7, "workspace.open", json!({"root": "relative"}))
                .await;
            assert_eq!(relative["error"]["code"], -32000);
            assert_eq!(data_code(&relative), "invalid_root");
            assert_eq!(relative["error"]["data"]["reason"], "not_absolute");

            // A notification gets no answer; the next answer is the next line's.
            client
                .send(&json!({"jsonrpc": "2.0", "method": "workspace.status", "params": {}}))
                .await;
            client.send_text("{not json").await;
            let parse = client.next().await.unwrap();
            assert_eq!(parse["id"], Value::Null, "{parse}");
            assert_eq!(parse["error"]["code"], -32700);
            assert_eq!(data_code(&parse), "parse_error");
            client.send_text(r#"{"jsonrpc":"2.0","id":8}"#).await;
            let invalid = client.next().await.unwrap();
            assert_eq!(invalid["id"], 8, "{invalid}");
            assert_eq!(invalid["error"]["code"], -32600);
            assert_eq!(data_code(&invalid), "invalid_request");

            // The connection still serves after every malformed line.
            let status = client
                .request(9, "workspace.status", json!({"workspace_id": workspace}))
                .await;
            assert_eq!(status["result"]["attachments"], 0, "{status}");
        });
    });
}

#[test]
fn a_preamble_of_another_version_or_shape_is_refused_with_a_plain_message_and_closed() {
    for_each_root("preamble", |scratch| {
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let lines: [&str; 4] = [
                // Another version, in a shape this daemon does not know.
                r#"{"crosscut": 2, "mode": "telepathy", "client": "future", "extra": true}"#,
                // This version, with a mode that does not exist.
                r#"{"crosscut": 1, "mode": "telepathy", "client": "x"}"#,
                // No version.
                r#"{"mode": "mcp", "client": "x"}"#,
                // An MCP client that skipped the bridge.
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#,
            ];
            for (n, line) in lines.iter().enumerate() {
                let mut client = Client::raw(&daemon).await;
                client.send_text(line).await;
                let reply = client.next().await.expect("a refusal");
                assert_eq!(reply["crosscut"], 1, "{reply}");
                let refused = reply["refused"].as_str().expect("a refusal message");
                if n == 0 {
                    assert!(
                        refused.contains("protocol 2") && refused.contains("crosscut daemon stop"),
                        "{refused}"
                    );
                }
                assert_eq!(client.next().await, None, "the connection closes: {line}");
            }
            // The daemon still serves a well-formed client.
            Client::connect(&daemon, "direct").await;
        });
    });
}

#[test]
fn only_one_of_several_concurrent_daemons_claims_the_pipe() {
    for_each_root("single-instance", |scratch| {
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut children = Children((0..4).map(|_| spawn_daemon(&home, 600, None)).collect());
        let deadline = Instant::now() + WAIT;
        let mut exited = Vec::new();
        while exited.len() < 3 && Instant::now() < deadline {
            exited = children
                .0
                .iter_mut()
                .filter_map(|child| child.try_wait().unwrap())
                .collect();
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = std::fs::read_to_string(home.join("test-daemon.log")).unwrap();
        let codes: Vec<Option<i32>> = exited.iter().map(ExitStatus::code).collect();
        assert_eq!(codes, [Some(3); 3], "{log}");
        let listening = log
            .lines()
            .filter(|line| line.starts_with("crosscutd ") && line.contains(": listening on"))
            .count();
        assert_eq!(listening, 1, "{log}");
        assert!(!matches!(
            pipe_state(&endpoint::pipe_name(&home)),
            PipeState::Missing
        ));
    });
}

/// Daemons a test started itself, killed even when an assertion fails.
struct Children(Vec<Child>);

impl Drop for Children {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn closing_a_connection_releases_only_its_own_attachments() {
    for_each_root("disconnect", |scratch| {
        let repo = init_repository(&scratch.join("repo"));
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut lead = Client::mcp(&daemon).await;
            let mut reviewer = Client::connect(&daemon, "direct").await;
            lead.call_tool(1, "workspace_open", json!({"root": text(&repo)}))
                .await;
            let opened = lead.response(1).await;
            let workspace = opened["result"]["structuredContent"]["workspace_id"].clone();
            assert!(workspace.is_string(), "{opened}");
            let mine = reviewer
                .request(1, "workspace.open", json!({"root": text(&repo)}))
                .await;
            assert_eq!(mine["result"]["workspace_id"], workspace);
            let status = json!({"workspace_id": workspace});
            let both = reviewer
                .request(2, "workspace.status", status.clone())
                .await;
            assert_eq!(both["result"]["attachments"], 2, "{both}");

            drop(lead);
            let deadline = Instant::now() + WAIT;
            let mut id = 3;
            loop {
                let now = reviewer
                    .request(id, "workspace.status", status.clone())
                    .await;
                if now["result"]["attachments"] == 1 {
                    break;
                }
                assert_eq!(now["result"]["attachments"], 2, "{now}");
                assert!(
                    Instant::now() < deadline,
                    "the lead's attachment outlived it"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
                id += 1;
            }
        });
    });
}

#[test]
fn one_mcp_connection_serves_two_repositories_at_once_each_with_its_own_answer() {
    for_each_root("mcp-concurrent", |scratch| {
        let held = init_repository(&scratch.join("held-repo"));
        let free = init_repository(&scratch.join("free-repo"));
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut client = Client::mcp(&daemon).await;
            client
                .call_tool(1, "workspace_open", json!({"root": text(&held)}))
                .await;
            git.wait_started().await;
            // The held registration does not hold up another repository's on the same
            // connection.
            client
                .call_tool(2, "workspace_open", json!({"root": text(&free)}))
                .await;
            let second = client.response(2).await;
            let second = &second["result"]["structuredContent"];
            assert_eq!(second["root"], text(&free), "{second}\n{}", daemon.log());
            git.open_gate();
            let first = client.response(1).await;
            let first = &first["result"]["structuredContent"];
            assert_eq!(first["root"], text(&held), "{first}");
            assert_ne!(first["workspace_id"], second["workspace_id"]);
            assert_ne!(first["repository_id"], second["repository_id"]);
        });
    });
}

#[test]
fn a_cancelled_direct_request_answers_cancelled_while_its_git_is_still_held() {
    for_each_root("direct-cancel", |scratch| {
        let held = init_repository(&scratch.join("held-repo"));
        let free = init_repository(&scratch.join("free-repo"));
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            client
                .send(
                    &json!({"jsonrpc": "2.0", "id": "slow", "method": "workspace.open",
                    "params": {"root": text(&held)}}),
                )
                .await;
            git.wait_started().await;
            client
                .send(&json!({"jsonrpc": "2.0", "method": "$/cancelRequest",
                    "params": {"id": "slow"}}))
                .await;
            let answer = client.next().await.unwrap();
            assert_eq!(answer["id"], "slow", "{answer}");
            assert_eq!(data_code(&answer), "cancelled", "{answer}");
            assert!(
                !scratch.join("gated-git").join("gate").exists(),
                "answered before the gate opened"
            );
            // The connection's other work carries on.
            let other = client
                .request(1, "workspace.open", json!({"root": text(&free)}))
                .await;
            assert_eq!(other["result"]["root"], text(&free), "{other}");
            // The cancelled open acquired nothing, even once its Git could finish.
            git.open_gate();
            let again = client
                .request(2, "workspace.open", json!({"root": text(&held)}))
                .await;
            let status = client
                .request(
                    3,
                    "workspace.status",
                    json!({"workspace_id": again["result"]["workspace_id"]}),
                )
                .await;
            assert_eq!(status["result"]["attachments"], 1, "{status}");
        });
    });
}

/// A connection closes with one call held in Git. Its attachments are released at once,
/// while Git is still held, and the held call acquires nothing when Git finishes.
fn closing_with_a_call_in_flight(scenario: &str, mode: &str) {
    for_each_root(scenario, |scratch| {
        let held = init_repository(&scratch.join("held-repo"));
        let free = init_repository(&scratch.join("free-repo"));
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut leaving = if mode == "mcp" {
                Client::mcp(&daemon).await
            } else {
                Client::connect(&daemon, mode).await
            };
            let open = |root: &Path| json!({"root": text(root)});
            let workspace = if mode == "mcp" {
                leaving.call_tool(1, "workspace_open", open(&free)).await;
                leaving.response(1).await["result"]["structuredContent"]["workspace_id"].clone()
            } else {
                leaving.request(1, "workspace.open", open(&free)).await["result"]["workspace_id"]
                    .clone()
            };
            assert!(workspace.is_string());
            if mode == "mcp" {
                leaving.call_tool(2, "workspace_open", open(&held)).await;
            } else {
                leaving
                    .send(
                        &json!({"jsonrpc": "2.0", "id": 2, "method": "workspace.open",
                        "params": open(&held)}),
                    )
                    .await;
            }
            git.wait_started().await;
            drop(leaving);

            let mut observer = Client::connect(&daemon, "direct").await;
            let status = json!({"workspace_id": workspace});
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut id = 10;
            loop {
                let now = observer
                    .request(id, "workspace.status", status.clone())
                    .await;
                if now["result"]["attachments"] == 0 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the closed connection still holds its attachment: {now}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
                id += 1;
            }
            assert!(!scratch.join("gated-git").join("gate").exists());

            git.open_gate();
            let mine = observer.request(1, "workspace.open", open(&held)).await;
            let held_status = observer
                .request(
                    2,
                    "workspace.status",
                    json!({"workspace_id": mine["result"]["workspace_id"]}),
                )
                .await;
            assert_eq!(held_status["result"]["attachments"], 1, "{held_status}");
        });
    });
}

#[test]
fn closing_a_direct_connection_with_a_call_in_flight_releases_at_once() {
    closing_with_a_call_in_flight("direct-close-busy", "direct");
}

#[test]
fn closing_an_mcp_connection_with_a_call_in_flight_releases_at_once() {
    closing_with_a_call_in_flight("mcp-close-busy", "mcp");
}

#[test]
fn the_daemon_exits_after_its_idle_period_and_never_while_a_client_is_connected() {
    for_each_root("idle", |scratch| {
        let mut daemon = Daemon::start(scratch, 1);
        block_on(async {
            let client = Client::connect(&daemon, "direct").await;
            tokio::time::sleep(Duration::from_millis(2500)).await;
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "exited with a client connected"
            );
            drop(client);
        });
        let status = daemon.wait_exit(Duration::from_secs(10));
        assert!(
            status.is_some_and(|s| s.success()),
            "{status:?}\n{}",
            daemon.log()
        );
        assert!(daemon.log().contains("idle"), "{}", daemon.log());
        assert!(matches!(pipe_state(&daemon.pipe()), PipeState::Missing));
    });
}

#[test]
fn daemon_status_reports_the_daemon_and_is_answered_while_every_thread_is_held() {
    for_each_root("status", |scratch| {
        // Two busy repositories and one more per reserved thread, to hold every thread.
        let held: Vec<PathBuf> = (0..2 + RESERVED_RUNNING)
            .map(|n| init_repository(&scratch.join(&format!("held-repo-{n}"))))
            .collect();
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut manager = Client::connect(&daemon, "direct").await;
            let status = manager.request(1, "daemon.status", json!(null)).await;
            let status = &status["result"];
            assert_eq!(status["protocol"], 1, "{status}");
            assert_eq!(status["pid"], daemon.child.id(), "{status}");
            assert_eq!(status["state_dir"], text(&daemon.home), "{status}");
            assert_eq!(status["idle_exit_secs"], 600, "{status}");
            assert_eq!(status["connections"], 1, "{status}");
            assert_eq!(status["calls_running"], 0, "{status}");
            assert_eq!(status["calls_waiting"], 0, "{status}");
            assert!(status["version"].as_str().is_some_and(|v| !v.is_empty()));

            // Every thread and every place of the connection taken: the first busy repository
            // fills its places, the second fills the rest but one per reserved thread, and one
            // call in each further repository spends the reserve.
            let _other = Client::connect(&daemon, "direct").await;
            let mut id = 100;
            let mut open = async |client: &mut Client, root: &Path| {
                id += 1;
                client
                    .send(
                        &json!({"jsonrpc": "2.0", "id": id, "method": "workspace.open",
                        "params": {"root": text(root)}}),
                    )
                    .await;
            };
            for _ in 0..SCOPE_IN_FLIGHT {
                open(&mut manager, &held[0]).await;
            }
            git.wait_held(SCOPE_RUNNING as usize).await;
            for _ in 0..CALLS_IN_FLIGHT - SCOPE_IN_FLIGHT - RESERVED_RUNNING {
                open(&mut manager, &held[1]).await;
            }
            git.wait_held((CALLS_RUNNING - RESERVED_RUNNING) as usize)
                .await;
            for root in &held[2..] {
                open(&mut manager, root).await;
            }
            git.wait_held(CALLS_RUNNING as usize).await;

            // The status is answered at once, and counts the calls and the second connection.
            let status = manager.request(2, "daemon.status", json!(null)).await;
            assert_eq!(status["result"]["connections"], 2, "{status}");
            assert_eq!(status["result"]["calls_running"], CALLS_RUNNING, "{status}");
            assert_eq!(
                status["result"]["calls_waiting"],
                CALLS_IN_FLIGHT - CALLS_RUNNING,
                "{status}"
            );
            // The places really are full: any other call is refused.
            manager
                .send(
                    &json!({"jsonrpc": "2.0", "id": 3, "method": "workspace.open",
                    "params": {"root": text(&held[5])}}),
                )
                .await;
            let refused = manager.response(3).await;
            assert_eq!(data_code(&refused), "busy", "{refused}");
            let status = manager.request(4, "daemon.status", json!(null)).await;
            assert_eq!(status["result"]["calls_running"], CALLS_RUNNING, "{status}");
            // So is the usage, which counts every held Git run under the daemon.
            let usage = manager.request(6, "daemon.usage", json!(null)).await;
            let helpers = usage["result"]["processes"]
                .as_array()
                .unwrap_or_else(|| panic!("{usage}"))
                .iter()
                .filter(|p| p["parent_pid"] == daemon.child.id())
                .count();
            assert!(helpers >= CALLS_RUNNING as usize, "{usage}");

            // Released, the counts return to zero once every call's work has stopped.
            git.open_gate();
            let deadline = Instant::now() + WAIT;
            loop {
                let status = manager.request(5, "daemon.status", json!(null)).await;
                if status["result"]["calls_running"] == 0 && status["result"]["calls_waiting"] == 0
                {
                    break;
                }
                assert!(Instant::now() < deadline, "calls never stopped: {status}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    });
}

#[test]
fn daemon_usage_counts_the_daemon_and_every_helper_it_started() {
    for_each_root("usage", |scratch| {
        let held: Vec<PathBuf> = (0..3)
            .map(|n| init_repository(&scratch.join(&format!("held-repo-{n}"))))
            .collect();
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        let pid = daemon.child.id();
        block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            let usage = client.request(1, "daemon.usage", json!(null)).await;
            let usage = &usage["result"];
            let processes = usage["processes"].as_array().unwrap();
            assert_eq!(processes.len(), 1, "only the daemon runs: {usage}");
            assert_eq!(processes[0]["pid"], pid, "{usage}");
            assert_eq!(processes[0]["parent_pid"], Value::Null, "{usage}");
            assert!(processes[0]["resident_bytes"].as_u64() > Some(0), "{usage}");
            assert!(usage["cpu_count"].as_u64() >= Some(1), "{usage}");

            // Three Git runs held, each a launcher with its own children: all are counted,
            // each under a parent already listed, and the totals are their sums.
            for (n, root) in held.iter().enumerate() {
                client
                    .send(
                        &json!({"jsonrpc": "2.0", "id": 10 + n, "method": "workspace.open",
                        "params": {"root": text(root)}}),
                    )
                    .await;
            }
            git.wait_held(held.len()).await;
            let usage = client.request(2, "daemon.usage", json!(null)).await;
            let usage = &usage["result"];
            let processes = usage["processes"].as_array().unwrap();
            let direct = processes.iter().filter(|p| p["parent_pid"] == pid).count();
            assert!(direct >= held.len(), "every held run is counted: {usage}");
            assert!(
                processes.len() > direct + 1,
                "the runs' own children are counted: {usage}"
            );
            for (i, process) in processes.iter().enumerate().skip(1) {
                assert!(
                    processes[..i]
                        .iter()
                        .any(|p| p["pid"] == process["parent_pid"]),
                    "{process} follows its parent: {usage}"
                );
            }
            for field in [
                "cpu_time_ms",
                "resident_bytes",
                "committed_bytes",
                "io_read_bytes",
                "io_written_bytes",
            ] {
                let sum: u64 = processes.iter().map(|p| p[field].as_u64().unwrap()).sum();
                assert_eq!(usage["total"][field], sum, "{field}: {usage}");
            }
            assert_eq!(usage["total"]["processes"], processes.len(), "{usage}");

            let live = processes.len() as u64;

            // Released, the helpers leave the tree once they have exited, and stay in the
            // lifetime totals.
            git.open_gate();
            let deadline = Instant::now() + WAIT;
            let usage = loop {
                let usage = client.request(3, "daemon.usage", json!(null)).await;
                if usage["result"]["processes"].as_array().map(Vec::len) == Some(1) {
                    break usage;
                }
                assert!(Instant::now() < deadline, "helpers never left: {usage}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let lifetime = &usage["result"]["lifetime"];
            assert!(
                lifetime["processes_started"].as_u64() >= Some(live),
                "exited helpers are still counted: {usage}"
            );
            assert!(lifetime["cpu_time_ms"].as_u64() > Some(0), "{usage}");
        });
    });
}

#[test]
fn daemon_stop_answers_then_ends_the_daemon_and_every_connection() {
    for_each_root("stop", |scratch| {
        let mut daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut other = Client::mcp(&daemon).await;
            let mut stopper = Client::connect(&daemon, "direct").await;
            let answer = stopper.request(1, "daemon.stop", Value::Null).await;
            assert_eq!(answer["result"], json!({}), "{answer}");
            assert_eq!(other.next().await, None, "the MCP connection ends");
        });
        let status = daemon.wait_exit(Duration::from_secs(10));
        assert!(
            status.is_some_and(|s| s.success()),
            "{status:?}\n{}",
            daemon.log()
        );
        assert!(matches!(pipe_state(&daemon.pipe()), PipeState::Missing));
    });
}

/// The string SID of the user running the test, read independently of the daemon's code.
fn current_user_sid() -> String {
    let output = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let line = String::from_utf8_lossy(&output.stdout);
    line.trim()
        .rsplit(',')
        .next()
        .unwrap()
        .trim_matches('"')
        .to_owned()
}

/// The DACL of the pipe a client handle is connected to, in SDDL.
fn dacl_of(pipe: &NamedPipeClient) -> String {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: the handle is live for the call; both buffers are freed with LocalFree.
    unsafe {
        let status = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        assert_eq!(status, 0, "GetSecurityInfo");
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            std::ptr::null_mut(),
        );
        assert_ne!(
            ok, 0,
            "ConvertSecurityDescriptorToStringSecurityDescriptorW"
        );
        let mut end = 0;
        while *text.add(end) != 0 {
            end += 1;
        }
        let sddl = String::from_utf16_lossy(std::slice::from_raw_parts(text, end));
        LocalFree(text.cast());
        LocalFree(descriptor);
        sddl
    }
}

#[test]
fn the_pipe_grants_access_to_the_current_user_alone() {
    for_each_root("dacl", |scratch| {
        let daemon = Daemon::start(scratch, 600);
        let sddl = block_on(async {
            let pipe = open_pipe(&daemon.pipe()).await;
            dacl_of(&pipe)
        });
        // One protected entry: full access for this user. No administrators, no SYSTEM, no
        // Everyone, nothing inherited.
        assert_eq!(sddl, format!("D:P(A;;FA;;;{})", current_user_sid()));
    });
}

/// The daemon's limits per connection and per scope, restated so a change to one is a
/// deliberate change to this test too.
const CALLS_RUNNING: i64 = 16;
const CALLS_IN_FLIGHT: i64 = 256;
const SCOPE_RUNNING: i64 = 8;
const RESERVED_RUNNING: i64 = 4;
const SCOPE_IN_FLIGHT: i64 = 128;

#[test]
fn a_direct_client_that_never_reads_is_no_longer_read_and_others_are_still_served() {
    for_each_root("no-read", |scratch| {
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut deaf = Client::connect(&daemon, "direct").await;
            // Cheap calls that fail at once: only the unread answers can pile up.
            let line = json!({"jsonrpc": "2.0", "id": 1, "method": "workspace.release",
                "params": {"workspace_id": "x", "attachment_id": "y"}})
            .to_string();
            let mut written = 0;
            let stalled = loop {
                let bytes = format!("{line}\n");
                let write = deaf.write.write_all(bytes.as_bytes());
                match tokio::time::timeout(Duration::from_secs(2), write).await {
                    Ok(result) => result.unwrap(),
                    Err(_) => break true,
                }
                written += 1;
                if written == 200_000 {
                    break false;
                }
            };
            // The bound is the in-flight limit plus the response queue, plus whatever the
            // pipe's buffers hold on both sides.
            assert!(
                stalled,
                "the daemon kept reading {written} requests nobody read"
            );
            assert!(
                written < 20_000,
                "{written} requests read before reading stopped"
            );
            let mut other = Client::connect(&daemon, "direct").await;
            let answer = other
                .request(1, "workspace.status", json!({"workspace_id": "x"}))
                .await;
            assert_eq!(answer["error"]["code"], -32602, "{answer}");
        });
    });
}

#[test]
fn one_connection_shares_its_calls_fairly_across_repositories_within_its_limits() {
    for_each_root("fair", |scratch| {
        let free = init_repository(&scratch.join("free-repo"));
        let held: Vec<PathBuf> = (0..2 + RESERVED_RUNNING)
            .map(|n| init_repository(&scratch.join(&format!("held-repo-{n}"))))
            .collect();
        let (held_a, held_b) = (&held[0], &held[1]);
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut flood = Client::connect(&daemon, "direct").await;
            let opened = flood
                .request(1, "workspace.open", json!({"root": text(&free)}))
                .await;
            let status = json!({"workspace_id": opened["result"]["workspace_id"]});
            let status_call = |id: i64| {
                json!({"jsonrpc": "2.0", "id": id, "method": "workspace.status",
                    "params": status})
            };
            let open = |id: i64, root: &Path| {
                json!({"jsonrpc": "2.0", "id": id, "method": "workspace.open",
                    "params": {"root": text(root)}})
            };
            let answered_now = async |client: &mut Client, id: i64, why: &str| {
                let answer = client
                    .next_within(Duration::from_secs(5))
                    .await
                    .unwrap_or_else(|| panic!("{why}"));
                assert_eq!(answer["id"], id, "{answer}");
                assert_eq!(answer["result"]["attachments"], 1, "{answer}");
            };

            // As many slow calls in one repository as the connection has threads...
            for id in 0..CALLS_RUNNING {
                flood.send(&open(1000 + id, held_a)).await;
            }
            git.wait_held(SCOPE_RUNNING as usize).await;
            // ...leave room for another repository's call on the same connection.
            flood.send(&status_call(2)).await;
            answered_now(
                &mut flood,
                2,
                "a call in another repository waited behind one repository's calls",
            )
            .await;

            // A second busy repository takes what busy repositories may share...
            for id in 0..CALLS_RUNNING - SCOPE_RUNNING {
                flood.send(&open(3000 + id, held_b)).await;
            }
            git.wait_held((CALLS_RUNNING - RESERVED_RUNNING) as usize)
                .await;
            // ...and a third repository's call still runs at once.
            flood.send(&status_call(3)).await;
            answered_now(
                &mut flood,
                3,
                "a call in a third repository waited behind two busy repositories",
            )
            .await;

            // One slow call in each of as many more repositories spends the reserve; now
            // every thread is held and the next call waits...
            for (n, root) in held[2..].iter().enumerate() {
                flood.send(&open(4000 + n as i64, root)).await;
            }
            git.wait_held(CALLS_RUNNING as usize).await;
            flood.send(&status_call(4)).await;
            assert_eq!(
                flood.next_within(Duration::from_millis(500)).await,
                None,
                "a call past the connection's running limit was answered while it was held"
            );
            // ...while another connection is served.
            let mut other = Client::connect(&daemon, "direct").await;
            let theirs = other.request(1, "workspace.status", status.clone()).await;
            assert_eq!(theirs["result"]["attachments"], 1, "{theirs}");

            // One repository's burst fills its own places and is refused past them...
            for id in CALLS_RUNNING..SCOPE_IN_FLIGHT {
                flood.send(&open(1000 + id, held_a)).await;
            }
            flood.send(&open(9998, held_a)).await;
            let refused = flood
                .next_within(Duration::from_secs(5))
                .await
                .expect("one repository took more than its share of the connection's places");
            assert_eq!(refused["id"], 9998, "{refused}");
            assert_eq!(data_code(&refused), "busy", "{refused}");
            // ...while another repository's calls are still admitted, up to the connection's
            // places, and past those any call is refused.
            let placed = SCOPE_IN_FLIGHT + (CALLS_RUNNING - SCOPE_RUNNING) + RESERVED_RUNNING + 1;
            for id in 0..CALLS_IN_FLIGHT - placed {
                flood.send(&open(5000 + id, held_b)).await;
            }
            flood.send(&status_call(9999)).await;
            let refused = flood.next().await.unwrap();
            assert_eq!(refused["id"], 9999, "{refused}");
            assert_eq!(data_code(&refused), "busy", "{refused}");

            // Released, every call that was admitted is answered.
            git.open_gate();
            let mut answered = 0;
            while answered < CALLS_IN_FLIGHT {
                let answer = flood
                    .next()
                    .await
                    .expect("an answer for every admitted call");
                assert!(answer.get("result").is_some(), "{answer}");
                answered += 1;
            }
        });
    });
}

/// The `busy` refusal of a tool call: an error result whose structured content is the data.
fn tool_busy(answer: &Value) -> bool {
    answer["result"]["isError"] == json!(true)
        && answer["result"]["structuredContent"]["code"] == json!("busy")
}

#[test]
fn an_mcp_connection_refuses_a_call_past_its_places() {
    // Direct mode also bounds a connection's calls with its reader's own places, so only MCP
    // shows the scheduler's connection-wide refusal through the pipe. Its handlers start in
    // no fixed order, so which call is refused is not fixed either: exactly one is.
    for_each_root("mcp-places", |scratch| {
        let held: Vec<PathBuf> = (0..3)
            .map(|n| init_repository(&scratch.join(&format!("held-repo-{n}"))))
            .collect();
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut client = Client::mcp(&daemon).await;
            // Two repositories' full shares, then one call in a third.
            let mut id = 0;
            for root in &held[..2] {
                for _ in 0..SCOPE_IN_FLIGHT {
                    id += 1;
                    client
                        .call_tool(id, "workspace_open", json!({"root": text(root)}))
                        .await;
                }
            }
            id += 1;
            client
                .call_tool(id, "workspace_open", json!({"root": text(&held[2])}))
                .await;
            let refused = client
                .next_within(Duration::from_secs(5))
                .await
                .expect("every call was admitted past the connection's places");
            assert!(tool_busy(&refused), "{refused}");
            git.open_gate();
            for _ in 0..CALLS_IN_FLIGHT {
                let answer = client
                    .next()
                    .await
                    .expect("an answer for every admitted call");
                assert_ne!(answer["id"], refused["id"], "{answer}");
                assert!(!tool_busy(&answer), "a second call was refused: {answer}");
                assert!(
                    answer["result"]["structuredContent"]["workspace_id"].is_string(),
                    "{answer}"
                );
            }
        });
    });
}
