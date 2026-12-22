//! The `crosscut` executable as a host runs it: stdio in, stdio out, the daemon started on
//! demand from the same directory. Each test uses its own `CROSSCUT_HOME`. The daemon is the
//! real `crosscutd`, which `cargo test --workspace` builds beside this executable.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crosscut_protocol::endpoint;
use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const WAIT: Duration = Duration::from_secs(20);

/// A state directory removed on drop, with its daemon stopped first.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path =
            std::env::temp_dir().join(format!("cc-bridge-{name}-{}-{nanos:x}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_from(Path::new(env!("CARGO_BIN_EXE_crosscut")), args)
    }

    /// `crosscut` of the install at `exe`, which starts the daemon beside it.
    fn command_from(&self, exe: &Path, args: &[&str]) -> Command {
        let daemon = exe.with_file_name("crosscutd.exe");
        assert!(
            daemon.is_file(),
            "{} is missing; build the workspace (`cargo test --workspace` does)",
            daemon.display()
        );
        let mut command = Command::new(exe);
        command
            .args(args)
            .env("CROSSCUT_HOME", &self.0)
            // A daemon a failed test leaves behind ends by itself.
            .env("CROSSCUT_IDLE_EXIT_SECS", "30");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("daemon.log")).unwrap_or_default()
    }

    /// The running daemon's process ID, from its `daemon.status`.
    fn daemon_pid(&self) -> u32 {
        // Every instance can be taken for a moment, while bridges reconnect.
        let deadline = std::time::Instant::now() + WAIT;
        let pipe = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(endpoint::pipe_name(&self.0))
            {
                Ok(pipe) => break pipe,
                Err(e) if e.raw_os_error() == Some(231) && std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("cannot open the daemon's pipe: {e}"),
            }
        };
        let mut writer = &pipe;
        writeln!(
            writer,
            "{}",
            json!({"crosscut": 1, "mode": "direct", "client": "bridge-test"})
        )
        .unwrap();
        writeln!(
            writer,
            "{}",
            json!({"jsonrpc": "2.0", "id": 1, "method": "daemon.status"})
        )
        .unwrap();
        let mut lines = BufReader::new(&pipe).lines();
        let _greeting = lines.next().unwrap().unwrap();
        let status: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        u32::try_from(status["result"]["pid"].as_u64().unwrap()).unwrap()
    }

    fn pipe_exists(&self) -> bool {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint::pipe_name(&self.0))
        {
            Ok(_) => true,
            Err(e) => e.raw_os_error() == Some(231),
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A directory inside the target directory, so scratch stays in the checkout, removed on drop.
/// Declared before the `Home` whose daemon uses it, it is dropped once that daemon has
/// stopped: Windows refuses to remove a running executable.
struct Scratch(PathBuf);

impl Scratch {
    fn new(group: &str, name: &str) -> Self {
        let dir = Path::new(env!("CARGO_BIN_EXE_crosscut"))
            .parent()
            .unwrap()
            .join(group)
            .join(format!("{name}-{}", std::process::id()));
        // A killed run's, whose process ID came round again.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// The `crosscut` of an [`install`].
    fn exe(&self) -> PathBuf {
        self.0.join("crosscut.exe")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Windows can hold an executable for a moment after its process has exited.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Err(e) = std::fs::remove_dir_all(&self.0) {
            if std::time::Instant::now() > deadline {
                // A second panic would abort the run and hide the test's own failure.
                assert!(
                    thread::panicking(),
                    "cannot remove {}: {e}",
                    self.0.display()
                );
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn initialize(id: u32) -> String {
    format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "bridge-test", "version": "1"}}})
    )
}

/// A bridge process with piped stdio, as a host starts it.
struct Bridge {
    child: Child,
    lines: mpsc::Receiver<String>,
    /// Signalled when stdout reaches end of file.
    closed: mpsc::Receiver<()>,
}

impl Bridge {
    fn start(home: &Home) -> Self {
        Self::start_from(home, Path::new(env!("CARGO_BIN_EXE_crosscut")))
    }

    fn start_from(home: &Home, exe: &Path) -> Self {
        let mut child = home
            .command_from(exe, &["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (line_tx, lines) = mpsc::channel();
        let (closed_tx, closed) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        let _ = line_tx.send(line);
                    }
                    Err(_) => break,
                }
            }
            let _ = closed_tx.send(());
        });
        Self {
            child,
            lines,
            closed,
        }
    }

    fn send(&mut self, text: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .expect("a line from the bridge");
        serde_json::from_str(&line).unwrap()
    }

    fn stderr(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn concurrent_first_bridges_start_one_daemon_and_each_gets_its_own_answer() {
    let home = Home::new("race");
    let mut bridges: Vec<Bridge> = (0..4).map(|_| Bridge::start(&home)).collect();
    for (n, bridge) in bridges.iter_mut().enumerate() {
        bridge.send(&initialize(n as u32 + 10));
    }
    for (n, bridge) in bridges.iter().enumerate() {
        let answer = bridge.next();
        assert_eq!(answer["id"], n + 10, "{answer}\n{}", home.log());
        assert_eq!(answer["result"]["serverInfo"]["name"], "crosscut");
    }
    let log = home.log();
    let listening = log
        .lines()
        .filter(|line| line.starts_with("crosscutd ") && line.contains(": listening on"))
        .count();
    assert_eq!(listening, 1, "{log}");
}

#[test]
fn the_host_sees_end_of_file_when_stdin_closes_although_the_daemon_lives_on() {
    let home = Home::new("eof");
    let mut bridge = Bridge::start(&home);
    bridge.send(&initialize(1));
    assert_eq!(bridge.next()["id"], 1);
    // The bridge started the daemon. Closing stdin must end the bridge and close its stdout,
    // which the daemon would keep open if it had inherited the bridge's handles.
    drop(bridge.child.stdin.take());
    bridge
        .closed
        .recv_timeout(Duration::from_secs(10))
        .expect("stdout reaches end of file");
    let status = bridge.child.wait().unwrap();
    assert!(status.success(), "{status:?}: {}", bridge.stderr());
    assert!(home.pipe_exists(), "the daemon outlives the bridge");
}

#[test]
fn daemon_start_and_stop_manage_the_daemon_of_the_state_directory() {
    let home = Home::new("start-stop");
    let none = home.run(&["daemon", "stop"]);
    assert!(none.status.success());
    assert!(String::from_utf8_lossy(&none.stdout).contains("No Crosscut daemon is running"));
    assert!(!home.pipe_exists());

    let started = home.run(&["daemon", "start"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(home.pipe_exists());
    // Starting again finds the running daemon.
    assert!(home.run(&["daemon", "start"]).status.success());

    // Stopping returns once the daemon's process has exited, not only its pipe: only then
    // may its binaries be replaced.
    let pid = home.daemon_pid();
    // SAFETY: plain Win32 calls; the handle is checked, polled with a zero timeout and closed.
    let daemon = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!daemon.is_null(), "cannot watch the daemon's process {pid}");
    let stopped = home.run(&["daemon", "stop"]);
    let exited = unsafe { WaitForSingleObject(daemon, 0) } == WAIT_OBJECT_0;
    unsafe { CloseHandle(daemon) };
    assert!(
        exited,
        "`crosscut daemon stop` returned while the daemon still ran"
    );
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("Stopped"));
    assert!(!home.pipe_exists());
    let log = home.log();
    assert_eq!(log.matches(": listening on").count(), 1, "{log}");
}

#[test]
fn a_refused_preamble_is_the_bridges_plain_error() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let home = Home::new("refused");
    // Multi-threaded, so the stand-in serves while this thread waits for the bridge.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    // A stand-in for a daemon of another version: it answers the preamble with a refusal.
    let mut server = runtime.block_on(async {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create(endpoint::pipe_name(&home.0))
            .unwrap()
    });
    let message = "This client speaks Crosscut protocol 1 but the running daemon speaks 9.";
    let refusal = runtime.spawn(async move {
        server.connect().await.unwrap();
        let mut reader = BufReader::new(&mut server);
        let mut preamble = String::new();
        reader.read_line(&mut preamble).await.unwrap();
        let reply = json!({"crosscut": 9, "refused": message});
        server
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        preamble
    });
    let output = home.run(&["mcp"]);
    let preamble: Value = serde_json::from_str(&runtime.block_on(refusal).unwrap()).unwrap();
    assert_eq!(preamble["mode"], "mcp");
    assert_eq!(preamble["crosscut"], 1);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        format!("crosscut: {message}")
    );
}

#[test]
fn the_bridge_tries_again_when_a_daemon_closes_without_answering() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let home = Home::new("unanswered");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let name = endpoint::pipe_name(&home.0);
    // A stand-in for a daemon that is exiting: it closes the first connection unanswered,
    // as an exiting daemon does, then answers the next with a refusal the test can see.
    let first = runtime.block_on(async {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap()
    });
    let message = "answered on the second attempt";
    let served = runtime.spawn(async move {
        first.connect().await.unwrap();
        let mut second = ServerOptions::new().create(&name).unwrap();
        drop(first);
        second.connect().await.unwrap();
        let mut reader = BufReader::new(&mut second);
        let mut preamble = String::new();
        reader.read_line(&mut preamble).await.unwrap();
        let reply = json!({"crosscut": 1, "refused": message});
        second
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    });
    let output = home.run(&["mcp"]);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        format!("crosscut: {message}")
    );
    runtime
        .block_on(async { tokio::time::timeout(WAIT, served).await })
        .expect("the stand-in served both connections")
        .unwrap();
}

/// A copy of this build's `crosscut` and `crosscutd`, as an install the user runs.
fn install(name: &str) -> Scratch {
    let built = Path::new(env!("CARGO_BIN_EXE_crosscut"));
    let dir = Scratch::new("bridge-installs", name);
    for exe in ["crosscut.exe", "crosscutd.exe"] {
        std::fs::copy(built.with_file_name(exe), dir.0.join(exe)).unwrap();
    }
    dir
}

/// A new build put where the running daemon's file is. Windows refuses to remove or
/// overwrite a running executable but lets it be renamed aside, so that is how it is done.
fn rebuild(exe: &Path) {
    let daemon = exe.with_file_name("crosscutd.exe");
    let fresh = std::fs::read(&daemon).unwrap();
    std::fs::rename(&daemon, daemon.with_extension("old")).unwrap();
    std::fs::write(&daemon, fresh).unwrap();
}

fn exited(pid: u32) -> bool {
    // SAFETY: plain Win32 calls; the handle is checked, polled with a timeout and closed.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return true;
        }
        let done = WaitForSingleObject(process, 5_000) == WAIT_OBJECT_0;
        CloseHandle(process);
        done
    }
}

fn tools_list(bridge: &mut Bridge, id: u32) -> Value {
    bridge.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"})
    ));
    bridge.next()
}

#[test]
fn a_bridge_replaces_a_daemon_of_another_build_and_open_sessions_carry_on() {
    let first_install = install("first");
    let second_install = install("second");
    let home = Home::new("replace");
    let (first, second) = (first_install.exe(), second_install.exe());
    let initialized = format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    );

    let mut old = Bridge::start_from(&home, &first);
    old.send(&initialize(1));
    assert_eq!(old.next()["id"], 1);
    old.send(&initialized);
    let first_daemon = home.daemon_pid();

    // Another install's bridge stops the daemon it did not start and starts its own.
    let mut new = Bridge::start_from(&home, &second);
    new.send(&initialize(1));
    assert_eq!(new.next()["id"], 1, "{}", home.log());
    new.send(&initialized);
    let second_daemon = home.daemon_pid();
    assert_ne!(first_daemon, second_daemon);
    assert!(exited(first_daemon), "the replaced daemon exits");

    // The open session goes on, on the current daemon, without its host doing anything.
    let tools = tools_list(&mut old, 2);
    assert!(
        tools["result"]["tools"].is_array(),
        "{tools}\n{}",
        home.log()
    );
    // Reconnecting never replaces: the older bridge took the daemon it found.
    assert_eq!(home.daemon_pid(), second_daemon);

    // A rebuild in place: the daemon's file is written anew while it runs, and the next
    // bridge started from it replaces the daemon.
    rebuild(&second);
    let mut rebuilt = Bridge::start_from(&home, &second);
    rebuilt.send(&initialize(1));
    assert_eq!(rebuilt.next()["id"], 1, "{}", home.log());
    let third_daemon = home.daemon_pid();
    assert_ne!(third_daemon, second_daemon);
    assert!(exited(second_daemon));
    for (bridge, id) in [(&mut old, 3), (&mut new, 2)] {
        let tools = tools_list(bridge, id);
        assert!(
            tools["result"]["tools"].is_array(),
            "{tools}\n{}",
            home.log()
        );
    }
    // A bridge of the current build leaves its daemon alone.
    let mut same = Bridge::start_from(&home, &second);
    same.send(&initialize(1));
    assert_eq!(same.next()["id"], 1);
    assert_eq!(home.daemon_pid(), third_daemon);

    let log = home.log();
    assert_eq!(log.matches(": listening on").count(), 3, "{log}");
    drop(old.child.stdin.take());
    assert!(old.stderr().contains("reconnected"));
}

/// A `tools/call` of `tool` in json, answered with its structured content, or the whole
/// answer when the call failed.
fn call(bridge: &mut Bridge, id: u32, tool: &str, mut arguments: Value) -> Value {
    arguments["format"] = json!("json");
    bridge.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}})
    ));
    let answer = bridge.next();
    assert_eq!(answer["id"], id, "{answer}");
    if answer["result"]["isError"] == true || answer["result"]["structuredContent"].is_null() {
        return answer;
    }
    answer["result"]["structuredContent"].clone()
}

/// A Git checkout with one committed file, inside the target directory.
fn checkout(name: &str) -> Scratch {
    let dir = Scratch::new("bridge-checkouts", name);
    std::fs::write(dir.0.join("notes.md"), "# Before\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(&dir.0)
            .status()
            .unwrap();
        assert!(status.success());
    }
    dir
}

#[test]
fn a_session_keeps_its_workspace_attached_and_watched_across_a_daemon_swap() {
    let repo_dir = checkout("reattach");
    let home = Home::new("reattach");
    let repo = &repo_dir.0;
    let mut bridge = Bridge::start(&home);
    bridge.send(&initialize(1));
    assert_eq!(bridge.next()["id"], 1);
    bridge.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    ));
    let opened = call(&mut bridge, 2, "workspace_open", json!({"root": repo}));
    let workspace = opened["workspace_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_owned();
    let attachment = opened["attachment_id"].as_str().unwrap().to_owned();
    let first = home.daemon_pid();

    // The daemon is replaced while the host waits; nothing tells the host. Its next message
    // finds the connection closed and the bridge reconnects.
    assert!(home.run(&["daemon", "stop"]).status.success());
    assert!(exited(first));
    let listed = tools_list(&mut bridge, 3);
    assert!(listed["result"]["tools"].is_array(), "{listed}");
    assert_ne!(home.daemon_pid(), first);

    // An edit made after the swap is seen by the old session's next call: the bridge put its
    // attachment back, so the successor watches the checkout. (Without an attachment the
    // successor's first call indexes the checkout once, and later ones answer stale.)
    let before = call(
        &mut bridge,
        8,
        "graph_search_symbols",
        json!({"workspace_id": workspace, "name": "Before"}),
    );
    assert_eq!(before["coverage"]["complete"], true, "{before}");
    std::fs::write(repo.join("notes.md"), "# AfterSwap\n").unwrap();
    let found = call(
        &mut bridge,
        4,
        "graph_search_symbols",
        json!({"workspace_id": workspace, "name": "AfterSwap"}),
    );
    assert_eq!(
        found["coverage"]["complete"],
        true,
        "{found}\n{}",
        home.log()
    );
    assert_eq!(
        found["symbols"].as_array().map(Vec::len),
        Some(1),
        "{found}"
    );

    // Releasing the attachment the host was given ends the one the bridge holds for it.
    let status = call(
        &mut bridge,
        5,
        "workspace_status",
        json!({"workspace_id": workspace}),
    );
    assert_eq!(status["attachments"], 1, "{status}");
    let released = call(
        &mut bridge,
        6,
        "workspace_release",
        json!({"workspace_id": workspace, "attachment_id": attachment}),
    );
    assert_eq!(released["released"], true, "{released}");
    let status = call(
        &mut bridge,
        7,
        "workspace_status",
        json!({"workspace_id": workspace}),
    );
    assert_eq!(status["attachments"], 0, "{status}");
}
