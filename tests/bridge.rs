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
        let daemon = Path::new(env!("CARGO_BIN_EXE_crosscut")).with_file_name("crosscutd.exe");
        assert!(
            daemon.is_file(),
            "{} is missing; build the workspace (`cargo test --workspace` does)",
            daemon.display()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_crosscut"));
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
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint::pipe_name(&self.0))
            .unwrap();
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
        let mut child = home
            .command(&["mcp"])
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
