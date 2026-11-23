//! The real daemon binary on its real pipe, with the real registry, store, plugins and Git.
//! Each test starts a disposable daemon with its own `CROSSCUT_HOME`, so tests run in
//! parallel without sharing a pipe or a database. One input is replaced in some scenarios:
//! `CROSSCUT_GIT` names a wrapper script that holds the real Git for one repository until the
//! test opens a gate file, then runs the real Git with the same arguments. It decides only
//! when Git runs, never what it answers. The bridge's own tests are in the root package.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the submodule fixture.
mod git_scratch;

#[path = "../../../tests/support/mcp_json.rs"]
mod mcp_json;

#[path = "support/daemon.rs"]
mod daemon;

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crosscut_protocol::endpoint;
use git_scratch::{Scratch, add_worktree, for_each_root, init_repository, on_one_root};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::windows::named_pipe::NamedPipeClient;

use daemon::*;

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

/// A `git` wrapper that holds every run naming `held` until the gate file exists. Once the gate
/// is open a run goes straight to the real Git, so a released queue drains at Git's own pace.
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
                 if exist \"%~dp0gate\" goto run\r\n\
                 echo %* | findstr /C:\"{held}\" >nul\r\n\
                 if not errorlevel 1 (\r\n\
                 echo started>\"%~dp0started.txt\"\r\n\
                 powershell.exe -NoProfile -NonInteractive -Command \
                 \"New-Item -ItemType File -Path ('%~dp0held\\' + [guid]::NewGuid()) | Out-Null; \
                 while (-not (Test-Path -LiteralPath '%~dp0gate')) {{ Start-Sleep -Milliseconds 20 }}\"\r\n\
                 )\r\n\
                 :run\r\n\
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

    /// Waits long enough for a run past a limit to be held too, then checks that exactly
    /// `count` are.
    async fn stays_held(&self, count: usize) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let held = std::fs::read_dir(self.dir.join("held")).unwrap().count();
        assert_eq!(held, count, "a run past a share's limit was started");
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
    /// A held run left behind would keep the scratch directory busy. After a failed assertion
    /// whatever is left of the wrapper is ended too: a leftover outlived the test binary once
    /// and stalled the run that started it.
    fn drop(&mut self) {
        self.open_gate();
        if std::thread::panicking() {
            let query = format!(
                "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and \
                 $_.CommandLine -and $_.CommandLine.Contains('{}') }} | \
                 ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}",
                self.dir.display()
            );
            let _ = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &query])
                .output();
        }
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

/// A bridge of an older build reconnects after a newer daemon replaced its own: what follows
/// its preamble is MCP, which negotiates its own version, so it is served.
#[test]
fn an_mcp_preamble_of_another_version_is_served() {
    on_one_root("mcp-other-version", |scratch| {
        let daemon = Daemon::start(scratch, 600);
        block_on(async {
            let mut client = Client::raw(&daemon).await;
            client
                .send(&json!({"crosscut": 0, "mode": "mcp", "client": "older-bridge"}))
                .await;
            assert_eq!(client.next().await, Some(json!({"crosscut": 1})));
            let init = client
                .request(
                    0,
                    "initialize",
                    json!({"protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": {"name": "older-bridge", "version": "1"}}),
                )
                .await;
            assert_eq!(init["result"]["serverInfo"]["name"], "crosscut", "{init}");
            // Direct mode still needs this protocol.
            let mut direct = Client::raw(&daemon).await;
            direct
                .send(&json!({"crosscut": 0, "mode": "direct", "client": "older"}))
                .await;
            let reply = direct.next().await.expect("a refusal");
            assert!(reply["refused"].is_string(), "{reply}");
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
            // An agent anchors through its tools on the same connection, and the anchor it keeps
            // resolves live.
            let target = json!({"kind": "range", "path": "README.txt",
                "range": {"start": 0, "end": 7}});
            client
                .call_tool(
                    10,
                    "anchor_create",
                    json!({"workspace_id": second["workspace_id"], "target": target}),
                )
                .await;
            let created = client.response(10).await;
            let created = &created["result"]["structuredContent"];
            let anchor = &created["anchor"];
            assert_eq!(anchor["kind"], "range", "{created}");
            assert_eq!(anchor["path"], "README.txt", "{created}");
            assert_eq!(
                anchor["commit"].as_str().map(str::len),
                Some(40),
                "{created}"
            );
            assert!(
                anchor["hash"]
                    .as_str()
                    .is_some_and(|hash| hash.starts_with("blake3:") && hash.len() == 71),
                "{created}"
            );
            client
                .call_tool(
                    11,
                    "anchor_resolve",
                    json!({"workspace_id": second["workspace_id"], "anchors": [anchor]}),
                )
                .await;
            let resolved = client.response(11).await;
            let resolved = &resolved["result"]["structuredContent"]["anchors"][0];
            assert_eq!(resolved["status"], "live", "{resolved}");
            assert_eq!(
                resolved["location"]["lines"],
                json!({"first": 1, "last": 1}),
                "{resolved}"
            );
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
        // As many busy repositories as it takes to hold every thread.
        let held: Vec<PathBuf> = (0..RUNNING / SHARE_RUNNING)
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

            // Every thread of the daemon taken: the first busy repository fills its share,
            // running and waiting, and each other one runs its share.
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
            for _ in 0..SHARE_RUNNING + SHARE_WAITING {
                open(&mut manager, &held[0]).await;
            }
            for root in &held[1..] {
                for _ in 0..SHARE_RUNNING {
                    open(&mut manager, root).await;
                }
            }
            git.wait_held(RUNNING as usize).await;

            // The status is answered at once, and counts the calls and the second connection.
            let status = manager.request(2, "daemon.status", json!(null)).await;
            assert_eq!(status["result"]["connections"], 2, "{status}");
            assert_eq!(status["result"]["calls_running"], RUNNING, "{status}");
            assert_eq!(status["result"]["calls_waiting"], SHARE_WAITING, "{status}");
            // Released, the counts return to zero once every call's work has stopped. A hundred
            // and more opens are queued, so the bound is wider than one call's.
            git.open_gate();
            let deadline = Instant::now() + 3 * WAIT;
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
            // The base checkouts' disk use, against the budget the daemon was configured
            // with; no semantic view has asked for one yet.
            assert_eq!(
                usage["base_checkouts"],
                json!({"checkouts": 0, "held": 0, "preparing": 0, "bytes": 0,
                    "budget_bytes": BASE_DISK_GIB << 30}),
                "{usage}"
            );
            assert!(scratch.join("home").join("base-checkouts").is_dir());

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

/// The daemon's admission limits (`apps/daemon/src/admission.rs`), restated so a change to
/// one is a deliberate change to these tests too.
const RUNNING: i64 = 32;
const SHARE_RUNNING: i64 = 8;
const SHARE_WAITING: i64 = 120;
const CONNECTION_CALLS: i64 = 256;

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

/// A `workspace.open` request line.
fn open_call(id: i64, root: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "workspace.open", "params": {"root": root}})
}

/// Reads `count` answers from `client`, each a result.
async fn answered(client: &mut Client, count: usize) -> Vec<Value> {
    let mut answers = Vec::new();
    while answers.len() < count {
        let answer = client
            .next()
            .await
            .expect("an answer for every admitted call");
        assert!(answer.get("result").is_some(), "{answer}");
        answers.push(answer);
    }
    answers
}

#[test]
fn a_burst_from_one_repository_fills_its_own_queue_while_another_repositorys_calls_succeed() {
    for_each_root("burst", |scratch| {
        let free = init_repository(&scratch.join("free-repo"));
        let burst = text(&init_repository(&scratch.join("held-repo-burst")));
        let other = text(&init_repository(&scratch.join("held-repo-other")));
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut quiet = Client::connect(&daemon, "direct").await;
            let opened = quiet
                .request(1, "workspace.open", json!({"root": text(&free)}))
                .await;
            let status = json!({"workspace_id": opened["result"]["workspace_id"]});

            // One repository's share, running and waiting, sent over three connections, each
            // far below its own limit...
            let share = (SHARE_RUNNING + SHARE_WAITING) as usize;
            let mut flood = Vec::new();
            for _ in 0..3 {
                flood.push(Client::connect(&daemon, "direct").await);
            }
            for n in 0..share {
                flood[n % 3].send(&open_call(1000 + n as i64, &burst)).await;
            }
            // ...runs only that share's threads, whichever connections sent it.
            git.wait_held(SHARE_RUNNING as usize).await;
            git.stays_held(SHARE_RUNNING as usize).await;

            // Its next call is refused at once, on a connection of its own...
            let mut late = Client::connect(&daemon, "direct").await;
            late.send(&open_call(9998, &burst)).await;
            let refused = late
                .next_within(Duration::from_secs(5))
                .await
                .expect("one repository's burst was admitted past its share");
            assert_eq!(refused["id"], 9998, "{refused}");
            assert_eq!(data_code(&refused), "busy", "{refused}");

            // ...while another repository's calls are admitted and run beside it, from a
            // flooding connection and from another.
            let answer = flood[0]
                .request(2, "workspace.status", status.clone())
                .await;
            assert_eq!(answer["result"]["attachments"], 1, "{answer}");
            quiet.send(&open_call(3, &other)).await;
            git.wait_held(SHARE_RUNNING as usize + 1).await;
            let answer = late.request(4, "workspace.status", status).await;
            assert_eq!(answer["result"]["attachments"], 1, "{answer}");

            // Released, every call that was admitted is answered.
            git.open_gate();
            let mut answers = answered(&mut quiet, 1).await;
            for (n, client) in flood.iter_mut().enumerate() {
                answers.extend(answered(client, share / 3 + usize::from(n < share % 3)).await);
            }
            assert_eq!(answers.len(), share + 1);
        });
    });
}

#[test]
fn two_worktrees_and_two_spellings_of_one_repository_share_its_share() {
    for_each_root("one-share", |scratch| {
        let main = init_repository(&scratch.join("held-repo-main"));
        let worktree = scratch.join("held-repo-linked");
        add_worktree(&main, &worktree, "linked");
        let spellings = [
            text(&main),
            text(&worktree),
            // Another spelling of a path in the main checkout: a subdirectory, with
            // backslashes and other casing.
            format!("{}\\SRC", text(&main).replace('/', "\\")),
        ];
        let git = GatedGit::new(scratch, "held-repo");
        let daemon = Daemon::start_with(scratch, 600, Some(&git.script()));
        block_on(async {
            let mut client = Client::connect(&daemon, "direct").await;
            // Each spelling takes no more than the one repository's threads together...
            let share = (SHARE_RUNNING + SHARE_WAITING) as usize;
            for n in 0..share {
                client
                    .send(&open_call(1000 + n as i64, &spellings[n % spellings.len()]))
                    .await;
            }
            git.wait_held(SHARE_RUNNING as usize).await;
            git.stays_held(SHARE_RUNNING as usize).await;
            // ...and its waiting calls together: past them, any spelling is refused.
            for (n, spelling) in spellings.iter().enumerate() {
                client.send(&open_call(9000 + n as i64, spelling)).await;
                let refused = client
                    .next_within(Duration::from_secs(5))
                    .await
                    .expect("a spelling was admitted past its repository's share");
                assert_eq!(refused["id"], 9000 + n as i64, "{refused}");
                assert_eq!(data_code(&refused), "busy", "{refused}");
            }

            git.open_gate();
            let answers = answered(&mut client, share).await;
            // The main checkout's spellings open one workspace; the worktree is another
            // workspace of the same repository.
            let workspace = |n: usize| {
                answers
                    .iter()
                    .find(|answer| answer["id"] == 1000 + n as i64)
                    .unwrap()["result"]
                    .clone()
            };
            let (main_ws, linked_ws, sub_ws) = (workspace(0), workspace(1), workspace(2));
            assert_eq!(main_ws["workspace_id"], sub_ws["workspace_id"]);
            assert_ne!(main_ws["workspace_id"], linked_ws["workspace_id"]);
            assert_eq!(main_ws["repository_id"], linked_ws["repository_id"]);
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
            // Two repositories' full shares fill the connection, then one call in a third.
            let mut id = 0;
            for root in &held[..2] {
                for _ in 0..SHARE_RUNNING + SHARE_WAITING {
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
            for _ in 0..CONNECTION_CALLS {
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
