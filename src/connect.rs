//! Finding, starting and greeting the daemon.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crosscut_protocol::{Mode, PROTOCOL_VERSION, Preamble, PreambleReply, endpoint};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, OpenProcess,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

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

pub type Connection = (
    BufReader<ReadHalf<NamedPipeClient>>,
    WriteHalf<NamedPipeClient>,
);

pub enum Failure {
    NotRunning,
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("no daemon is running"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Connects to the daemon of `state`, starting it first when `start` is set and none
/// answers, and completes the preamble.
pub async fn open(state: &Path, mode: Mode, start: bool) -> Result<Connection, Failure> {
    let mut attempt = 1;
    loop {
        match greet(state, mode, start).await {
            Err(Greeting::Unanswered(_)) if attempt < UNANSWERED_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(Greeting::Unanswered(why)) => {
                return Err(Failure::Other(format!(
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

async fn greet(state: &Path, mode: Mode, start: bool) -> Result<Connection, Greeting> {
    let pipe = reach(state, start).await?;
    let (read, mut write) = tokio::io::split(pipe);
    let mut read = BufReader::new(read);
    let preamble = Preamble {
        replace: false,
        crosscut: PROTOCOL_VERSION,
        mode,
        client: format!("crosscut/{}", env!("CARGO_PKG_VERSION")),
    };
    let line = format!("{}\n", serde_json::to_string(&preamble).unwrap_or_default());
    write
        .write_all(line.as_bytes())
        .await
        .map_err(|e| Greeting::Unanswered(format!("the daemon closed the connection: {e}")))?;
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
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate this executable: {e}"))?
        .with_file_name("crosscutd.exe");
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

/// A daemon's process, held open so waiting for it waits for that process even after its ID
/// is reused. Its pipe goes a moment before the process ends, and only the ended process has
/// let go of its binaries; a successor started meanwhile does not count.
pub struct Process(HANDLE);

impl Process {
    pub fn open(pid: u32) -> Result<Self, String> {
        // SAFETY: OpenProcess takes no pointers; a null handle reports failure.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return Err(format!(
                "cannot watch the daemon's process {pid}: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self(handle))
    }

    /// Waits until the process has exited.
    pub async fn exited(&self) -> Result<(), String> {
        let deadline = Instant::now() + CONNECT_WAIT;
        loop {
            // SAFETY: the handle is open until drop; a zero timeout only polls.
            if unsafe { WaitForSingleObject(self.0, 0) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the daemon did not exit within {CONNECT_WAIT:?} of stopping"
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}
