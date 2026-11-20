//! The listener, the preamble, direct mode and the process lifetime.
//!
//! Every connection gets its own [`ConnectionId`], announced to the lifecycle before its first
//! call and disconnected when the stream ends, which releases its attachments. Calls run on
//! the blocking pool, concurrently within and across connections, each under its own
//! cancellation: the client's cancel, the connection closing and the daemon stopping all
//! cancel it.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_protocol::rpc::{self, CancelParams, METHOD_CANCEL, METHOD_DAEMON_STOP};
use crosscut_protocol::{Calls, Mode, PROTOCOL_VERSION, Preamble, PreambleReply, WireError};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::pipe::{self, Security};

/// The longest preamble line accepted, and how long a client may take to send it.
const PREAMBLE_LIMIT: u64 = 64 * 1024;
const PREAMBLE_WAIT: Duration = Duration::from_secs(10);

/// Connections and calls still running. The daemon is idle when there are none.
#[derive(Clone)]
pub struct Activity(Arc<watch::Sender<usize>>);

pub struct Active(Activity);

impl Activity {
    fn new() -> Self {
        Self(Arc::new(watch::channel(0).0))
    }

    fn enter(&self) -> Active {
        self.0.send_modify(|count| *count += 1);
        Active(self.clone())
    }

    /// Resolves once nothing has been active for `period` without a break.
    async fn idle(&self, period: Duration) {
        let mut changes = self.0.subscribe();
        loop {
            changes.wait_for(|count| *count == 0).await.ok();
            let still = tokio::select! {
                () = tokio::time::sleep(period) => true,
                _ = changes.wait_for(|count| *count > 0) => false,
            };
            if still {
                return;
            }
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.0.send_modify(|count| *count -= 1);
    }
}

struct Daemon {
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    activity: Activity,
    /// Cancelled by `daemon.stop` and on exit; every connection and call is its child.
    stop: CancellationToken,
    next_connection: AtomicU64,
}

/// How [`run`] ended.
pub enum Exit {
    Idle,
    Stopped,
}

/// Creates the first pipe instance, or fails with `AlreadyRunning`, before anything else
/// touches the state directory.
pub fn claim(name: &str) -> Result<(NamedPipeServer, Security), ClaimError> {
    let security = Security::current_user().map_err(ClaimError::Failed)?;
    match pipe::create(name, &security, true) {
        Ok(server) => Ok((server, security)),
        // An instance of the name exists: another daemon owns it.
        Err(e) if e.raw_os_error() == Some(5) || e.raw_os_error() == Some(231) => {
            Err(ClaimError::AlreadyRunning)
        }
        Err(e) => Err(ClaimError::Failed(e)),
    }
}

pub enum ClaimError {
    AlreadyRunning,
    Failed(io::Error),
}

/// Serves until the daemon has been idle for `idle` or a client asks it to stop.
pub async fn run(
    name: &str,
    first: NamedPipeServer,
    security: Security,
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    idle: Duration,
) -> io::Result<Exit> {
    let daemon = Arc::new(Daemon {
        lifecycle,
        activity: Activity::new(),
        stop: CancellationToken::new(),
        next_connection: AtomicU64::new(1),
    });
    let mut listening = first;
    let exit = loop {
        tokio::select! {
            connected = listening.connect() => {
                // A client that connected and left at once is not an error of the listener.
                let ready = connected.is_ok();
                // The next instance exists before this one is handed off, so a client never
                // finds the name missing while the daemon runs.
                let next = pipe::create(name, &security, false)?;
                let connection = std::mem::replace(&mut listening, next);
                if ready {
                    let active = daemon.activity.enter();
                    tokio::spawn(serve_connection(daemon.clone(), connection, active));
                }
            }
            () = daemon.activity.idle(idle) => break Exit::Idle,
            () = daemon.stop.cancelled() => break Exit::Stopped,
        }
    };
    daemon.stop.cancel();
    Ok(exit)
}

async fn serve_connection(daemon: Arc<Daemon>, stream: NamedPipeServer, _active: Active) {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let preamble = match read_preamble(&mut read).await {
        Ok(preamble) => preamble,
        Err(refused) => {
            eprintln!("crosscutd: refused a connection: {refused}");
            let _ = reply(&mut write, Some(refused)).await;
            return;
        }
    };
    if reply(&mut write, None).await.is_err() {
        return;
    }
    let id = ConnectionId(daemon.next_connection.fetch_add(1, Ordering::Relaxed));
    daemon.lifecycle.connect(id);
    let closed = daemon.stop.child_token();
    let calls = Arc::new(ConnectionCalls {
        lifecycle: daemon.lifecycle.clone(),
        connection: id,
        closed: closed.clone(),
        activity: daemon.activity.clone(),
    });
    match preamble.mode {
        Mode::Mcp => {
            tokio::select! {
                served = crosscut_mcp::serve(calls, read, write) => {
                    if let Err(e) = served {
                        eprintln!("crosscutd: MCP connection {} from {} ended: {e}", id.0, preamble.client);
                    }
                }
                () = closed.cancelled() => {}
            }
        }
        Mode::Direct => direct(&daemon, calls, read, write, &closed).await,
    }
    closed.cancel();
    let released = daemon.lifecycle.disconnect(id);
    if released > 0 {
        eprintln!(
            "crosscutd: connection {} from {} closed, releasing {released} attachments",
            id.0, preamble.client
        );
    }
}

async fn read_preamble<R: tokio::io::AsyncBufRead + Unpin>(
    read: &mut R,
) -> Result<Preamble, String> {
    let mut line = Vec::new();
    let mut limited = read.take(PREAMBLE_LIMIT);
    let reading = limited.read_until(b'\n', &mut line);
    match tokio::time::timeout(PREAMBLE_WAIT, reading).await {
        Err(_) => return Err("no preamble within ten seconds".into()),
        Ok(Err(e)) => return Err(format!("reading the preamble failed: {e}")),
        Ok(Ok(_)) if !line.ends_with(b"\n") => {
            return Err("the connection ended before a complete preamble line".into());
        }
        Ok(Ok(_)) => {}
    }
    // The version alone is read first, so a client of another version gets the restart
    // message even when the rest of its preamble has changed shape.
    let value: Value = serde_json::from_slice(&line)
        .map_err(|e| format!("the first line is not a Crosscut preamble: {e}"))?;
    match value.get("crosscut").and_then(Value::as_u64) {
        Some(version) if version == u64::from(PROTOCOL_VERSION) => {}
        Some(version) => {
            return Err(format!(
                "This client speaks Crosscut protocol {version} but the running daemon speaks \
                 {PROTOCOL_VERSION}. Stop the daemon with `crosscut daemon stop`, then start \
                 the client again."
            ));
        }
        None => {
            return Err("the first line is not a Crosscut preamble: no `crosscut` version".into());
        }
    }
    serde_json::from_value(value).map_err(|e| format!("the preamble is malformed: {e}"))
}

async fn reply<W: AsyncWrite + Unpin>(write: &mut W, refused: Option<String>) -> io::Result<()> {
    let reply = PreambleReply {
        crosscut: PROTOCOL_VERSION,
        refused,
    };
    write_line(write, &serde_json::to_value(reply).unwrap_or(Value::Null)).await
}

async fn write_line<W: AsyncWrite + Unpin>(write: &mut W, value: &Value) -> io::Result<()> {
    let mut line = value.to_string();
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    write.flush().await
}

/// Newline-delimited JSON-RPC. Requests run concurrently and are answered as they finish.
async fn direct<R, W>(
    daemon: &Daemon,
    calls: Arc<ConnectionCalls>,
    mut read: R,
    mut write: W,
    closed: &CancellationToken,
) where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    // One writer, so concurrent responses never interleave within a line. A sender that
    // passes an acknowledgement learns when its line has been written.
    let (lines, mut queue) = mpsc::unbounded_channel::<(Value, Option<oneshot::Sender<()>>)>();
    let writer = tokio::spawn(async move {
        while let Some((value, written)) = queue.recv().await {
            if write_line(&mut write, &value).await.is_err() {
                break;
            }
            if let Some(written) = written {
                let _ = written.send(());
            }
        }
    });
    // Running requests by their id's JSON text, to find the one a cancel names.
    let running: Arc<Mutex<HashMap<String, CancellationToken>>> = Arc::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = tokio::select! {
            read = read.read_until(b'\n', &mut line) => read,
            () = closed.cancelled() => break,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let request = match rpc::parse_request(&line) {
            Ok(request) => request,
            Err(rejected) => {
                let rpc::Rejected { id, error } = *rejected;
                let _ = lines.send((rpc::response(id, Err(error)), None));
                continue;
            }
        };
        if request.method == METHOD_CANCEL {
            if let Ok(CancelParams { id }) = serde_json::from_value(request.params)
                && let Some(token) = running.lock().unwrap().get(&id.to_string())
            {
                token.cancel();
            }
            continue;
        }
        // Other notifications have nothing to answer.
        let Some(id) = request.id else { continue };
        if request.method == METHOD_DAEMON_STOP {
            let (written, done) = oneshot::channel();
            let _ = lines.send((rpc::response(id, Ok(json!({}))), Some(written)));
            let _ = done.await;
            eprintln!("crosscutd: stopping at a client's request");
            daemon.stop.cancel();
            break;
        }
        let key = id.to_string();
        let token = closed.child_token();
        running.lock().unwrap().insert(key.clone(), token.clone());
        let call = calls.call(&request.method, request.params);
        let lines = lines.clone();
        let running = running.clone();
        tokio::spawn(async move {
            // Dropping the call cancels its work.
            let outcome = tokio::select! {
                outcome = call => outcome,
                () = token.cancelled() => Err(WireError::from(DomainError::Cancelled)),
            };
            running.lock().unwrap().remove(&key);
            let _ = lines.send((rpc::response(id, outcome), None));
        });
    }
    drop(lines);
    // Responses already queued still go out; a closed stream ends the writer at once.
    let _ = writer.await;
}

/// The calls of one connection.
struct ConnectionCalls {
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    connection: ConnectionId,
    closed: CancellationToken,
    activity: Activity,
}

/// A cancellation token as the domain's signal.
struct Signal(CancellationToken);

impl CancelSignal for Signal {
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.0.cancelled())
    }
}

impl Calls for ConnectionCalls {
    fn call(
        &self,
        method: &str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, WireError>> + Send + 'static>> {
        let token = self.closed.child_token();
        let mut cx = RequestContext::interactive();
        cx.cancel = Arc::new(Signal(token.clone()));
        let lifecycle = self.lifecycle.clone();
        let connection = self.connection;
        let method = method.to_owned();
        // Held by the work itself, so a cancelled call keeps the daemon awake until its
        // thread has actually stopped.
        let active = self.activity.enter();
        let cancel_on_drop = token.drop_guard();
        Box::pin(async move {
            let _cancel_on_drop = cancel_on_drop;
            let work = tokio::task::spawn_blocking(move || {
                let _active = active;
                crosscut_protocol::dispatch(&*lifecycle, &cx, connection, &method, params)
            });
            match work.await {
                Ok(outcome) => outcome,
                Err(e) => Err(DomainError::Internal(format!("the call failed: {e}")).into()),
            }
        })
    }
}

/// The database file of a state directory.
pub fn database(state: &Path) -> std::path::PathBuf {
    state.join("crosscut.db")
}
