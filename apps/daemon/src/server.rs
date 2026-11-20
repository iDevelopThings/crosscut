//! The listener, the preamble, direct mode and the process lifetime.
//!
//! Every connection gets its own [`ConnectionId`], announced to the lifecycle before its first
//! call and disconnected when the stream ends, which releases its attachments. Calls run on
//! the blocking pool, concurrently within and across connections, each under its own
//! cancellation: the client's cancel, the connection closing and the daemon stopping all
//! cancel it. The connection closes when its read side ends, at once, without waiting for
//! the calls still running, which are cancelled and attach nothing.
//!
//! One connection runs at most [`CALLS_RUNNING`] calls on threads and holds at most
//! [`CALLS_IN_FLIGHT`] at all; past that a call is answered `busy` at once, so one client
//! cannot take the blocking pool from the others.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_protocol::rpc::{self, CancelParams, METHOD_CANCEL, METHOD_DAEMON_STOP};
use crosscut_protocol::{Calls, Mode, PROTOCOL_VERSION, Preamble, PreambleReply, WireError};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::pipe::{self, Security};

/// The longest preamble line accepted, and how long a client may take to send it.
const PREAMBLE_LIMIT: u64 = 64 * 1024;
const PREAMBLE_WAIT: Duration = Duration::from_secs(10);

/// Calls of one connection running on the blocking pool at once.
pub const CALLS_RUNNING: usize = 16;
/// Calls of one connection running or waiting for a thread; one more is answered `busy`.
pub const CALLS_IN_FLIGHT: usize = 256;
/// Direct-mode responses queued for the writer. A request holds its place among
/// [`CALLS_IN_FLIGHT`] until its response is queued, and a refusal waits for queue space, so a
/// client that does not read stops being read instead of growing the daemon.
const RESPONSES_QUEUED: usize = 64;
/// Attempts to create the next pipe instance before the listener gives up.
const CREATE_ATTEMPTS: u32 = 20;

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

/// Serves until the daemon has been idle for `idle` or a client asks it to stop. Returns the
/// listening instance with the exit, for the caller to hold until the process ends: while it
/// exists no second daemon can claim the name, so two never share the database. A client
/// that connects to it meanwhile is never answered and retries.
pub async fn run(
    name: &str,
    first: NamedPipeServer,
    security: Security,
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    idle: Duration,
) -> io::Result<(Exit, NamedPipeServer)> {
    let daemon = Arc::new(Daemon {
        lifecycle,
        activity: Activity::new(),
        stop: CancellationToken::new(),
        next_connection: AtomicU64::new(1),
    });
    let mut listening = first;
    let exit = loop {
        tokio::select! {
            // A client already waiting is served before an idle exit is considered.
            biased;
            connected = listening.connect() => {
                // A client that connected and left at once is not an error of the listener.
                let ready = connected.is_ok();
                // The next instance exists before this one is handed off, so a client never
                // finds the name missing while the daemon runs.
                let next = next_instance(name, &security).await?;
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
    Ok((exit, listening))
}

/// A failure to create one instance is retried briefly before it ends the daemon.
async fn next_instance(name: &str, security: &Security) -> io::Result<NamedPipeServer> {
    let mut attempt = 1;
    loop {
        match pipe::create(name, security, false) {
            Ok(server) => return Ok(server),
            Err(e) if attempt < CREATE_ATTEMPTS => {
                eprintln!("crosscutd: creating a pipe instance failed, retrying: {e}");
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Cancels the connection when its stream ends or fails, so the calls still running stop at
/// once instead of when the mode's own reader notices.
struct CancelAtEnd<R> {
    inner: R,
    closed: CancellationToken,
}

impl<R: AsyncRead + Unpin> AsyncRead for CancelAtEnd<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(result) = &polled
            && (result.is_err() || (buf.remaining() > 0 && buf.filled().len() == before))
        {
            self.closed.cancel();
        }
        polled
    }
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
        threads: Arc::new(Semaphore::new(CALLS_RUNNING)),
        in_flight: Arc::new(AtomicUsize::new(0)),
    });
    // The buffered preamble reader stays underneath, so bytes sent with the preamble are kept.
    let read = BufReader::new(CancelAtEnd {
        inner: read,
        closed: closed.clone(),
    });
    match preamble.mode {
        Mode::Mcp => {
            // rmcp waits for its handlers after end of stream; the cancelled token ends this
            // connection at once instead, and the handlers' calls with it.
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
    let (lines, mut queue) =
        mpsc::channel::<(Value, Option<oneshot::Sender<()>>)>(RESPONSES_QUEUED);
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
    // Running requests by their id's JSON text, to find the one a cancel names. The
    // generation keeps a finished request from removing a later one that reused its id.
    let running: Arc<Mutex<HashMap<String, (u64, CancellationToken)>>> = Arc::default();
    let mut generation = 0u64;
    // A request's place, held from reading it until its response is queued.
    let places = Arc::new(Semaphore::new(CALLS_IN_FLIGHT));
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
                if lines
                    .send((rpc::response(id, Err(error)), None))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        if request.method == METHOD_CANCEL {
            if let Ok(CancelParams { id }) = serde_json::from_value(request.params)
                && let Some((_, token)) = running.lock().unwrap().get(&id.to_string())
            {
                token.cancel();
            }
            continue;
        }
        // Other notifications have nothing to answer.
        let Some(id) = request.id else { continue };
        if request.method == METHOD_DAEMON_STOP {
            let (written, done) = oneshot::channel();
            let _ = lines
                .send((rpc::response(id, Ok(json!({}))), Some(written)))
                .await;
            let _ = done.await;
            eprintln!("crosscutd: stopping at a client's request");
            daemon.stop.cancel();
            break;
        }
        let Ok(place) = places.clone().try_acquire_owned() else {
            // Waits for queue space, so reading stops while the client is not reading.
            let busy = rpc::response(id, Err(DomainError::Busy.into()));
            if lines.send((busy, None)).await.is_err() {
                break;
            }
            continue;
        };
        let key = id.to_string();
        let token = closed.child_token();
        generation += 1;
        let mine = generation;
        running
            .lock()
            .unwrap()
            .insert(key.clone(), (mine, token.clone()));
        let call = calls.call(&request.method, request.params);
        let lines = lines.clone();
        let running = running.clone();
        tokio::spawn(async move {
            // Dropping the call cancels its work.
            let outcome = tokio::select! {
                outcome = call => outcome,
                () = token.cancelled() => Err(WireError::from(DomainError::Cancelled)),
            };
            {
                let mut running = running.lock().unwrap();
                if running
                    .get(&key)
                    .is_some_and(|(generation, _)| *generation == mine)
                {
                    running.remove(&key);
                }
            }
            let _ = lines.send((rpc::response(id, outcome), None)).await;
            drop(place);
        });
    }
    // The loop has ended: by end of stream (which `CancelAtEnd` has already turned into a
    // cancel), a read error or a stop. Cancel what still runs now, not when it finishes.
    closed.cancel();
    drop(lines);
    // The cancelled calls answer at once; a closed stream ends the writer at once.
    let _ = writer.await;
}

/// The calls of one connection.
struct ConnectionCalls {
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    connection: ConnectionId,
    closed: CancellationToken,
    activity: Activity,
    /// [`CALLS_RUNNING`] permits, one held by each call's thread.
    threads: Arc<Semaphore>,
    /// Calls running or waiting for a permit.
    in_flight: Arc<AtomicUsize>,
}

/// Counts one call in flight until dropped.
struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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
        if self.in_flight.fetch_add(1, Ordering::SeqCst) >= CALLS_IN_FLIGHT {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            return Box::pin(std::future::ready(Err(DomainError::Busy.into())));
        }
        let in_flight = InFlight(self.in_flight.clone());
        let threads = self.threads.clone();
        let token = self.closed.child_token();
        let mut cx = RequestContext::interactive();
        cx.cancel = Arc::new(Signal(token.clone()));
        let lifecycle = self.lifecycle.clone();
        let connection = self.connection;
        let method = method.to_owned();
        // Held by the work itself, so a cancelled call keeps the daemon awake until its
        // thread has actually stopped.
        let active = self.activity.enter();
        let cancel_on_drop = token.clone().drop_guard();
        Box::pin(async move {
            let _cancel_on_drop = cancel_on_drop;
            let thread = tokio::select! {
                permit = threads.acquire_owned() => permit,
                () = token.cancelled() => return Err(DomainError::Cancelled.into()),
            };
            let Ok(thread) = thread else {
                return Err(DomainError::Internal("the call limit closed".into()).into());
            };
            // The permit and the count stay with the thread until it stops, cancelled or not.
            let work = tokio::task::spawn_blocking(move || {
                let _active = active;
                let _thread = thread;
                let _in_flight = in_flight;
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
