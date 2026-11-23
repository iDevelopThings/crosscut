//! Finding, starting and greeting the daemon.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crosscut_protocol::rpc::{JSONRPC, METHOD_DAEMON_STOP};
use crosscut_protocol::{Mode, PROTOCOL_VERSION, Preamble, PreambleReply, endpoint};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
};

use crate::peer::{self, DAEMON_EXE, Process};

/// How long a client keeps trying to reach a daemon that is starting or busy.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// The daemon answers a preamble at once; a daemon that does not is wedged.
const REPLY_WAIT: Duration = Duration::from_secs(10);
/// Connections a daemon closed without answering before the client gives up. A daemon
/// closes them while it exits, idle or stopped, and its successor answers the next.
const UNANSWERED_ATTEMPTS: u32 = 5;
const ERROR_PIPE_BUSY: i32 = 231;
/// The daemon's exit code when another daemon already owns the pipe.
const ALREADY_RUNNING: i32 = 3;
/// Daemons of another build one client stops before it accepts whichever daemon answers: a
/// second install starting its own daemon in a loop must not make this one loop too.
const REPLACEMENTS: u32 = 2;

pub type Connection = (
    BufReader<ReadHalf<NamedPipeClient>>,
    WriteHalf<NamedPipeClient>,
);

pub enum Failure {
    NotRunning,
    /// Every daemon reached closed the connection unanswered: one was exiting throughout.
    Gone(String),
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("no daemon is running"),
            Self::Gone(message) | Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// How a client treats the daemon it finds.
#[derive(Clone, Copy)]
pub struct Reach {
    /// Start the daemon beside this executable when none answers.
    pub start: bool,
    /// Stop a daemon started from another file than the one beside this executable, or from
    /// that file before it was replaced, and start this one's instead.
    pub replace_other_build: bool,
}

/// Connects to the daemon of `state` as `reach` says, after checking that the process
/// serving the pipe runs as this user, and completes the preamble.
pub async fn open(state: &Path, mode: Mode, mut reach: Reach) -> Result<Connection, Failure> {
    let mut attempt = 1;
    let mut replaced = 0;
    loop {
        match greet(state, mode, reach).await {
            Err(Greeting::OtherBuild(pipe, server)) => {
                stand_down(pipe, &server).await?;
                eprintln!(
                    "crosscut: replaced the daemon of another build (process {})",
                    server.pid
                );
                replaced += 1;
                reach.replace_other_build = replaced < REPLACEMENTS;
            }
            Err(Greeting::Unanswered(_)) if attempt < UNANSWERED_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(Greeting::Unanswered(why)) => {
                return Err(Failure::Gone(format!(
                    "{why}; see {}",
                    log_path(state).display()
                )));
            }
            Err(Greeting::Failed(failure)) => return Err(failure),
            Ok(connection) => return Ok(connection),
        }
    }
}

enum Greeting {
    /// The daemon went away without answering: it was exiting. Worth another attempt.
    Unanswered(String),
    /// The daemon is another build than the one beside this client, which asked to replace it.
    OtherBuild(NamedPipeClient, Process),
    Failed(Failure),
}

impl From<Failure> for Greeting {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl From<String> for Greeting {
    fn from(message: String) -> Self {
        Self::Failed(Failure::Other(message))
    }
}

async fn greet(state: &Path, mode: Mode, how: Reach) -> Result<Connection, Greeting> {
    let pipe = reach(state, how.start).await?;
    let me = peer::current_user()
        .map_err(|e| format!("cannot read the user this client runs as: {e}"))?;
    let server = peer::verified_server(&pipe, &endpoint::pipe_name(state), &me)?;
    if how.replace_other_build && server.is_other_build(&daemon_exe()?) {
        return Err(Greeting::OtherBuild(pipe, server));
    }
    let (mut read, write) = preamble(pipe, mode, false).await?;
    let mut answer = String::new();
    match tokio::time::timeout(REPLY_WAIT, read.read_line(&mut answer)).await {
        Ok(Ok(0)) => {
            return Err(Greeting::Unanswered(
                "the daemon closed the connection without answering".into(),
            ));
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            return Err(Greeting::Unanswered(format!(
                "the daemon did not answer the preamble: {e}"
            )));
        }
        Err(_) => {
            return Err(Greeting::from(format!(
                "the daemon did not answer the preamble within {REPLY_WAIT:?}; stop it with \
                 `crosscut daemon stop`"
            )));
        }
    }
    let reply: PreambleReply = serde_json::from_str(&answer).map_err(|e| {
        format!(
            "the daemon's answer to the preamble is not one this client understands ({e}). \
             Stop the daemon with `crosscut daemon stop` and try again."
        )
    })?;
    if let Some(refused) = reply.refused {
        return Err(Greeting::from(refused));
    }
    Ok((read, write))
}

/// Splits `pipe` and sends the preamble.
async fn preamble(
    pipe: NamedPipeClient,
    mode: Mode,
    replace: bool,
) -> Result<Connection, Greeting> {
    let (read, mut write) = tokio::io::split(pipe);
    let preamble = Preamble {
        replace,
        crosscut: PROTOCOL_VERSION,
        mode,
        client: format!("crosscut/{}", env!("CARGO_PKG_VERSION")),
    };
    let line = format!("{}\n", serde_json::to_string(&preamble).unwrap_or_default());
    write
        .write_all(line.as_bytes())
        .await
        .map_err(|e| Greeting::Unanswered(format!("the daemon closed the connection: {e}")))?;
    Ok((BufReader::new(read), write))
}

/// Asks the daemon on `pipe`, whose process is `server`, to stop, and waits for its process
/// to exit. A daemon of another protocol stops for the preamble's `replace`; one of this
/// protocol takes `daemon.stop`, which ends its calls and connections and keeps its state.
async fn stand_down(pipe: NamedPipeClient, server: &Process) -> Result<(), Failure> {
    let failed = |why: String| Failure::Other(format!("replacing the daemon failed: {why}"));
    let Ok((mut read, mut write)) = preamble(pipe, Mode::Direct, true).await else {
        // It closed the connection: it is already going.
        return Ok(server.exited().await?);
    };
    let mut answer = String::new();
    let answered = tokio::time::timeout(REPLY_WAIT, read.read_line(&mut answer)).await;
    if matches!(answered, Ok(Ok(n)) if n > 0) {
        let reply: Value = serde_json::from_str(&answer)
            .map_err(|e| failed(format!("its answer is not JSON ({e})")))?;
        let stopping = reply.get("stopping").and_then(Value::as_bool) == Some(true);
        match reply.get("refused").and_then(Value::as_str) {
            Some(_) if stopping => {}
            Some(refused) => return Err(failed(refused.to_owned())),
            None => {
                let stop = json!({"jsonrpc": JSONRPC, "id": 1, "method": METHOD_DAEMON_STOP});
                write
                    .write_all(format!("{stop}\n").as_bytes())
                    .await
                    .map_err(|e| failed(e.to_string()))?;
                // The answer comes before the daemon ends; none means it already is ending.
                let mut stopped = String::new();
                let _ = tokio::time::timeout(REPLY_WAIT, read.read_line(&mut stopped)).await;
            }
        }
    }
    drop((read, write));
    Ok(server.exited().await?)
}

/// The daemon this client starts: `crosscutd.exe` beside its own executable.
fn daemon_exe() -> Result<std::path::PathBuf, String> {
    Ok(std::env::current_exe()
        .map_err(|e| format!("cannot locate this executable: {e}"))?
        .with_file_name(DAEMON_EXE))
}

async fn reach(state: &Path, start: bool) -> Result<NamedPipeClient, Failure> {
    let name = endpoint::pipe_name(state);
    let deadline = Instant::now() + CONNECT_WAIT;
    let mut started: Option<Child> = None;
    let mut delay = Duration::from_millis(5);
    loop {
        match ClientOptions::new().open(&name) {
            Ok(pipe) => return Ok(pipe),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !start {
                    return Err(Failure::NotRunning);
                }
                match &mut started {
                    None => started = Some(spawn(state)?),
                    Some(child) => {
                        // A daemon that lost the race to another exits at once; the winner
                        // will appear. Any other exit is a failure worth reporting now.
                        if let Ok(Some(status)) = child.try_wait()
                            && status.code() != Some(ALREADY_RUNNING)
                        {
                            return Err(Failure::Other(format!(
                                "the daemon exited with {status}; see {}",
                                log_path(state).display()
                            )));
                        }
                    }
                }
            }
            Err(e) => return Err(Failure::Other(format!("cannot open {name}: {e}"))),
        }
        if Instant::now() >= deadline {
            return Err(Failure::Other(format!(
                "no daemon answered on {name} within {CONNECT_WAIT:?}; see {}",
                log_path(state).display()
            )));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(100));
    }
}

fn log_path(state: &Path) -> std::path::PathBuf {
    endpoint::log_path(state)
}

/// Starts `crosscutd` from this executable's directory, detached, logging to the state dir.
fn spawn(state: &Path) -> Result<Child, String> {
    let exe = daemon_exe()?;
    std::fs::create_dir_all(state)
        .map_err(|e| format!("cannot create {}: {e}", state.display()))?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(state))
        .map_err(|e| format!("cannot open {}: {e}", log_path(state).display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("cannot open the daemon log: {e}"))?;
    disinherit_stdio();
    let command = |flags: u32| {
        let mut command = Command::new(&exe);
        command
            .current_dir(state)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_err.try_clone()?))
            .creation_flags(flags);
        command.spawn()
    };
    let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    drop(log);
    // Outside the host's job when the job allows it, so closing the host's session does not
    // end a daemon other sessions share.
    command(detached | CREATE_BREAKAWAY_FROM_JOB)
        .or_else(|_| command(detached))
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))
}

/// The daemon outlives this process, so it must not hold this process's stdio: a host waits
/// for end of file on the bridge's stdout, which never comes while a child holds a copy.
fn disinherit_stdio() {
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle returns this process's own handle or null/invalid, which
        // SetHandleInformation rejects harmlessly.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
