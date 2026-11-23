//! The real daemon binary on its real pipe, as a test starts it: a disposable daemon with
//! its own `CROSSCUT_HOME`, and raw, direct and MCP clients of its pipe. Shared by the
//! daemon's integration tests through `#[path = "support/daemon.rs"] mod daemon;`, each of
//! which also includes `tests/support/mcp_json.rs` as `mcp_json`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crosscut_protocol::endpoint;
use git_scratch::Scratch;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

use crate::git_scratch;
use crate::mcp_json::json_call;

pub const WAIT: Duration = Duration::from_secs(20);
pub const ERROR_PIPE_BUSY: i32 = 231;

pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub struct Daemon {
    pub home: PathBuf,
    pub child: Child,
}

impl Daemon {
    pub fn start(scratch: &Scratch, idle_secs: u64) -> Self {
        Self::start_with(scratch, idle_secs, None)
    }

    pub fn start_with(scratch: &Scratch, idle_secs: u64, git: Option<&Path>) -> Self {
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let child = spawn_daemon(&home, idle_secs, git);
        let daemon = Self { home, child };
        daemon.wait_listening();
        daemon
    }

    pub fn pipe(&self) -> String {
        endpoint::pipe_name(&self.home)
    }

    /// Listening means the name exists: a busy pipe exists too.
    pub fn wait_listening(&self) {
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

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("test-daemon.log")).unwrap_or_default()
    }

    /// Waits for the daemon to exit by itself.
    pub fn wait_exit(&mut self, within: Duration) -> Option<ExitStatus> {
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

/// The base-checkout disk budget every test daemon runs with.
pub const BASE_DISK_GIB: u64 = 5;

pub fn spawn_daemon(home: &Path, idle_secs: u64, git: Option<&Path>) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("test-daemon.log"))
        .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_crosscutd"));
    command
        .env("CROSSCUT_HOME", home)
        .env("CROSSCUT_IDLE_EXIT_SECS", idle_secs.to_string())
        .env("CROSSCUT_BASE_CHECKOUT_DISK_GIB", BASE_DISK_GIB.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    if let Some(git) = git {
        command.env("CROSSCUT_GIT", git);
    }
    command.spawn().unwrap()
}

pub enum PipeState {
    Missing,
    Busy,
    Open,
}

/// Opened synchronously, so a test thread outside a runtime can ask.
pub fn pipe_state(name: &str) -> PipeState {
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
pub async fn open_pipe(name: &str) -> NamedPipeClient {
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
pub struct Client {
    pub lines: Lines<BufReader<ReadHalf<NamedPipeClient>>>,
    pub write: WriteHalf<NamedPipeClient>,
}

impl Client {
    pub async fn raw(daemon: &Daemon) -> Self {
        let pipe = open_pipe(&daemon.pipe()).await;
        let (read, write) = tokio::io::split(pipe);
        Self {
            lines: BufReader::new(read).lines(),
            write,
        }
    }

    /// A client whose preamble the daemon accepted.
    pub async fn connect(daemon: &Daemon, mode: &str) -> Self {
        let mut client = Self::raw(daemon).await;
        client
            .send(&json!({"crosscut": 1, "mode": mode, "client": "transport-test"}))
            .await;
        assert_eq!(client.next().await, Some(json!({"crosscut": 1})));
        client
    }

    /// An MCP client after the `initialize` handshake.
    pub async fn mcp(daemon: &Daemon) -> Self {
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

    pub async fn send(&mut self, value: &Value) {
        self.send_text(&value.to_string()).await;
    }

    pub async fn send_text(&mut self, text: &str) {
        self.write
            .write_all(format!("{text}\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line if one arrives within `wait`.
    pub async fn next_within(&mut self, wait: Duration) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.lines.next_line())
            .await
            .ok()?
            .ok()
            .flatten()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// The next line, or `None` at end of stream.
    pub async fn next(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("a line within the wait")
            .ok()
            .flatten()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    pub async fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.response(id).await
    }

    /// A tool call in the json form, since these tests read the structured answer.
    pub async fn call_tool(&mut self, id: i64, tool: &str, arguments: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": json_call(tool, arguments)}))
            .await;
    }

    pub async fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.next().await.expect("the daemon closed the connection");
            if message["id"] == json!(id) {
                return message;
            }
        }
    }
}

pub fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
