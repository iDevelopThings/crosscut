//! The listener, the preamble, direct mode and the process lifetime.
//!
//! Every connection gets its own [`ConnectionId`], announced to the operations before its first
//! call and disconnected when the stream ends, which releases its attachments. Calls run on
//! the blocking pool, concurrently within and across connections, each under its own
//! cancellation: the client's cancel, the connection closing and the daemon stopping all
//! cancel it. The connection closes when its read side ends, at once, without waiting for
//! the calls still running, which are cancelled and attach nothing.
//!
//! Every call is admitted machine-wide under the repository it names ([`crate::admission`]),
//! whichever connection sends it, so one repository's burst across any number of connections
//! cannot take the blocking pool from another's calls. One connection also holds at most
//! [`CONNECTION_CALLS`] calls at all; past that a call is answered `busy` at once.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::manage::{Change, ChangeSink};
use crosscut_contracts::resource::UsageSample;
use crosscut_contracts::resource::{BudgetReport, MemoryBudget};
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::Operations;
use crosscut_host::Accounting;
use crosscut_host::{BaseCheckoutStore, BaseCheckoutUsage};
use crosscut_protocol::rpc::{
    self, CancelParams, METHOD_CANCEL, METHOD_DAEMON_CONFIG, METHOD_DAEMON_CONNECTIONS,
    METHOD_DAEMON_LOG, METHOD_DAEMON_STATUS, METHOD_DAEMON_STOP, METHOD_DAEMON_SUBSCRIBE,
    METHOD_DAEMON_USAGE, NOTIFICATION_CHANGED,
};
use crosscut_protocol::{
    BaseCheckoutsUsage, CallScope, Calls, DaemonConfig, DaemonConnections, DaemonLogRequest,
    DaemonStatus, DaemonUsage, ErrorData, LifetimeUsage, MemoryBudgetUsage, Mode, PROTOCOL_VERSION,
    Preamble, PreambleReply, UsageTotals, WireChange, WireConnection, WireError, WireGrant,
    WireRevision,
};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::admission::{Admission, CONNECTION_CALLS, Places};
use crate::pipe::{self, Security};
use crate::usage::{Asker, Measurer};

/// The longest preamble line accepted, and how long a client may take to send it.
const PREAMBLE_LIMIT: u64 = 64 * 1024;
const PREAMBLE_WAIT: Duration = Duration::from_secs(10);

/// Direct-mode responses queued for the writer. A request holds its place among
/// [`CONNECTION_CALLS`] until its response is queued, and a refusal waits for queue space, so a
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
    operations: Arc<dyn Operations>,
    activity: Activity,
    /// Cancelled by `daemon.stop` and on exit; every connection and call is its child.
    stop: CancellationToken,
    next_connection: AtomicU64,
    /// What `daemon.status` reports beside the counts.
    about: About,
    /// Measures the daemon and its helpers for `daemon.usage`, or why it cannot.
    measurer: Result<Arc<Measurer>, String>,
    /// The base checkouts, whose disk use `daemon.usage` reports.
    bases: Arc<BaseCheckoutStore>,
    /// Connections whose preamble was accepted and that have not closed.
    connections: Count,
    /// Calls holding a thread, until their work stops.
    calls_running: Count,
    /// Calls admitted and waiting for a thread.
    calls_waiting: Count,
    /// Admits every connection's calls under their repositories.
    admission: Admission,
    /// Threads resolving the repository a call names on disk before it is admitted.
    resolving: Arc<Semaphore>,
    /// Open connections by ID, for `daemon.connections`.
    open: Mutex<std::collections::BTreeMap<u64, OpenConnection>>,
}

/// One open connection as `daemon.connections` reports it.
struct OpenConnection {
    client: String,
    mode: Mode,
    since: Instant,
    /// Its calls admitted and not finished.
    calls: Count,
}

/// Changes of state, for every subscribed connection. Sending never blocks; a subscriber that
/// falls behind by more than [`CHANGES_KEPT`] is told it lagged.
pub struct Changes(broadcast::Sender<Change>);

/// Changes kept for a subscriber that has not taken them yet.
const CHANGES_KEPT: usize = 256;

impl Changes {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(broadcast::channel(CHANGES_KEPT).0))
    }
}

impl ChangeSink for Changes {
    fn changed(&self, change: Change) {
        let _ = self.0.send(change);
    }
}

fn wire_change(change: &Change) -> WireChange {
    match change {
        Change::Connections => WireChange::Connections,
        Change::Workspace(workspace) => WireChange::Workspace {
            workspace_id: (*workspace).into(),
        },
        Change::Index {
            workspace,
            running,
            revision,
        } => WireChange::Index {
            workspace_id: (*workspace).into(),
            running: *running,
            revision: revision.map(|r| WireRevision(r.sequence)),
        },
        Change::Worker(worker) => WireChange::Worker { worker: worker.0 },
        Change::Maintenance => WireChange::Maintenance,
    }
}

/// Calls resolving the repository they name at once, across every connection. Each is a few
/// metadata calls; past these a call waits for one to finish, first come, first served.
const RESOLVING: usize = 4;

/// The daemon's fixed facts, for `daemon.status` and `daemon.config`, and what it shares
/// with the composed service.
pub struct About {
    pub state_dir: String,
    pub idle: Duration,
    pub started: Instant,
    pub config: DaemonConfig,
    /// The memory budget and the label of each helper process, for `daemon.usage`.
    pub accounting: Arc<Accounting>,
    pub changes: Arc<Changes>,
}

#[cfg(test)]
impl About {
    /// A daemon of `state_dir` with the default settings and an unlimited budget.
    pub fn for_test(state_dir: &Path, idle: Duration) -> Self {
        Self {
            state_dir: state_dir.display().to_string(),
            idle,
            started: Instant::now(),
            config: DaemonConfig {
                state_dir: state_dir.display().to_string(),
                idle_exit_secs: idle.as_secs(),
                git_executable: None,
                base_checkout_disk_budget_bytes: 0,
                memory_budget_bytes: u64::MAX,
                environment: Vec::new(),
            },
            accounting: Accounting::new(crosscut_host::MachineBudget::new(u64::MAX)),
            changes: Changes::new(),
        }
    }
}

/// A live count, kept by guards.
#[derive(Clone, Default)]
struct Count(Arc<AtomicUsize>);

/// Counts one until dropped.
struct Counted(Count);

impl Count {
    fn enter(&self) -> Counted {
        self.0.fetch_add(1, Ordering::SeqCst);
        Counted(self.clone())
    }

    fn get(&self) -> u32 {
        u32::try_from(self.0.load(Ordering::SeqCst)).unwrap_or(u32::MAX)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Daemon {
    fn status(&self) -> DaemonStatus {
        DaemonStatus {
            protocol: PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            state_dir: self.about.state_dir.clone(),
            uptime_secs: self.about.started.elapsed().as_secs(),
            idle_exit_secs: self.about.idle.as_secs(),
            connections: self.connections.get(),
            calls_running: self.calls_running.get(),
            calls_waiting: self.calls_waiting.get(),
        }
    }
}

/// A measurement as `daemon.usage` reports it, each helper's root process with the label it
/// was started as.
fn daemon_usage(
    started: Instant,
    sample: UsageSample,
    bases: BaseCheckoutUsage,
    accounting: &Accounting,
) -> DaemonUsage {
    let labels = accounting.labels();
    let BudgetReport {
        total_bytes,
        claimed_bytes,
        waiting,
        grants,
    } = accounting.budget().report();
    let processes: Vec<crosscut_protocol::ProcessUsage> = sample
        .processes
        .into_iter()
        .map(|p| crosscut_protocol::ProcessUsage {
            label: labels.get(&p.pid).cloned(),
            pid: p.pid,
            parent_pid: p.parent,
            name: p.name,
            cpu_time_ms: p.cpu_time_ms,
            resident_bytes: p.resident_bytes,
            committed_bytes: p.committed_bytes,
            io_read_bytes: p.io_read_bytes,
            io_written_bytes: p.io_written_bytes,
        })
        .collect();
    let total = processes
        .iter()
        .fold(UsageTotals::default(), |t, p| UsageTotals {
            processes: t.processes + 1,
            cpu_time_ms: t.cpu_time_ms.saturating_add(p.cpu_time_ms),
            resident_bytes: t.resident_bytes.saturating_add(p.resident_bytes),
            committed_bytes: t.committed_bytes.saturating_add(p.committed_bytes),
            io_read_bytes: t.io_read_bytes.saturating_add(p.io_read_bytes),
            io_written_bytes: t.io_written_bytes.saturating_add(p.io_written_bytes),
        });
    DaemonUsage {
        uptime_ms: u64::try_from(sample.taken.saturating_duration_since(started).as_millis())
            .unwrap_or(u64::MAX),
        cpu_count: sample.cpu_count,
        total,
        processes,
        lifetime: LifetimeUsage {
            processes_started: sample.lifetime.processes_started,
            cpu_time_ms: sample.lifetime.cpu_time_ms,
            io_read_bytes: sample.lifetime.io_read_bytes,
            io_written_bytes: sample.lifetime.io_written_bytes,
        },
        base_checkouts: BaseCheckoutsUsage {
            checkouts: bases.checkouts,
            held: bases.held,
            preparing: bases.preparing,
            bytes: bases.bytes,
            budget_bytes: bases.budget_bytes,
        },
        memory: MemoryBudgetUsage {
            total_bytes,
            claimed_bytes,
            waiting,
            grants: grants
                .into_iter()
                .map(|grant| WireGrant {
                    label: grant.label,
                    bytes: grant.bytes,
                    repository_id: grant.origin.map(Into::into),
                    pid: grant.pid,
                })
                .collect(),
        },
    }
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
    operations: Arc<dyn Operations>,
    about: About,
    measurer: Result<Arc<Measurer>, String>,
    bases: Arc<BaseCheckoutStore>,
) -> io::Result<(Exit, NamedPipeServer)> {
    let idle = about.idle;
    let daemon = Arc::new(Daemon {
        operations,
        measurer,
        bases,
        activity: Activity::new(),
        stop: CancellationToken::new(),
        next_connection: AtomicU64::new(1),
        about,
        connections: Count::default(),
        calls_running: Count::default(),
        calls_waiting: Count::default(),
        admission: Admission::default(),
        resolving: Arc::new(Semaphore::new(RESOLVING)),
        open: Mutex::default(),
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
        // A client that checked who serves the pipe and closed it unused.
        Err(refused) if refused.unused => return,
        Err(refused) => {
            eprintln!("crosscutd: refused a connection: {}", refused.message);
            let _ = reply(&mut write, Some(&refused)).await;
            if refused.stopping {
                eprintln!("crosscutd: stopping for a client of another protocol version");
                daemon.stop.cancel();
            }
            return;
        }
    };
    if reply(&mut write, None).await.is_err() {
        return;
    }
    let id = ConnectionId(daemon.next_connection.fetch_add(1, Ordering::Relaxed));
    daemon.operations.connect(id, &preamble.client);
    let closed = daemon.stop.child_token();
    let _connected = daemon.connections.enter();
    let mine = Count::default();
    daemon.open.lock().unwrap().insert(
        id.0,
        OpenConnection {
            client: preamble.client.clone(),
            mode: preamble.mode,
            since: Instant::now(),
            calls: mine.clone(),
        },
    );
    daemon.about.changes.changed(Change::Connections);
    let calls = Arc::new(ConnectionCalls {
        operations: daemon.operations.clone(),
        connection: id,
        closed: closed.clone(),
        activity: daemon.activity.clone(),
        running: daemon.calls_running.clone(),
        waiting: daemon.calls_waiting.clone(),
        places: Places::default(),
        admission: daemon.admission.clone(),
        resolving: daemon.resolving.clone(),
        mine,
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
        Mode::Direct => direct(&daemon, id, calls, read, write, &closed).await,
    }
    closed.cancel();
    let released = daemon.operations.disconnect(id);
    daemon.open.lock().unwrap().remove(&id.0);
    daemon.about.changes.changed(Change::Connections);
    if released > 0 {
        eprintln!(
            "crosscutd: connection {} from {} closed, releasing {released} attachments",
            id.0, preamble.client
        );
    }
}

/// Why a preamble was refused, and whether the daemon stops for it.
struct Refusal {
    message: String,
    stopping: bool,
    /// The client closed the connection before sending a byte.
    unused: bool,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            stopping: false,
            unused: false,
        }
    }
}

impl From<&str> for Refusal {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

async fn read_preamble<R: tokio::io::AsyncBufRead + Unpin>(
    read: &mut R,
) -> Result<Preamble, Refusal> {
    let mut line = Vec::new();
    let mut limited = read.take(PREAMBLE_LIMIT);
    let reading = limited.read_until(b'\n', &mut line);
    match tokio::time::timeout(PREAMBLE_WAIT, reading).await {
        Err(_) => return Err("no preamble within ten seconds".into()),
        // The direct client opens an instance to check who serves the pipe, and sends nothing.
        Ok(Ok(0) | Err(_)) if line.is_empty() => {
            return Err(Refusal {
                message: "the client sent nothing".into(),
                stopping: false,
                unused: true,
            });
        }
        Ok(Err(e)) => return Err(format!("reading the preamble failed: {e}").into()),
        Ok(Ok(_)) if !line.ends_with(b"\n") => {
            return Err("the connection ended before a complete preamble line".into());
        }
        Ok(Ok(_)) => {}
    }
    // The version alone is read first, so a client of another version gets the restart
    // message even when the rest of its preamble has changed shape.
    let value: Value = serde_json::from_slice(&line)
        .map_err(|e| Refusal::from(format!("the first line is not a Crosscut preamble: {e}")))?;
    match value.get("crosscut").and_then(Value::as_u64) {
        Some(version) if version == u64::from(PROTOCOL_VERSION) => {}
        // Read before the rest of the preamble, whose shape may differ between versions.
        Some(version) if value.get("replace").and_then(Value::as_bool) == Some(true) => {
            return Err(Refusal {
                message: format!(
                    "This client speaks Crosscut protocol {version} but this daemon speaks \
                     {PROTOCOL_VERSION}; it is stopping so the client can start its own."
                ),
                stopping: true,
                unused: false,
            });
        }
        // What follows an MCP preamble is MCP, which negotiates its own version, so a bridge
        // of another build that reconnects after this daemon replaced its own is served.
        Some(version) if value.get("mode").and_then(Value::as_str) == Some("mcp") => {
            let client = value
                .get("client")
                .and_then(Value::as_str)
                .unwrap_or("unnamed");
            return Ok(Preamble {
                crosscut: u32::try_from(version).unwrap_or(u32::MAX),
                mode: Mode::Mcp,
                client: client.to_owned(),
                replace: false,
            });
        }
        Some(version) => {
            return Err(format!(
                "This client speaks Crosscut protocol {version} but the running daemon speaks \
                 {PROTOCOL_VERSION}. Stop the daemon with `crosscut daemon stop`, then start \
                 the client again."
            )
            .into());
        }
        None => {
            return Err("the first line is not a Crosscut preamble: no `crosscut` version".into());
        }
    }
    serde_json::from_value(value)
        .map_err(|e| Refusal::from(format!("the preamble is malformed: {e}")))
}

async fn reply<W: AsyncWrite + Unpin>(write: &mut W, refused: Option<&Refusal>) -> io::Result<()> {
    let reply = PreambleReply {
        crosscut: PROTOCOL_VERSION,
        refused: refused.map(|refused| refused.message.clone()),
        pid: refused.map(|_| std::process::id()),
        stopping: refused.is_some_and(|refused| refused.stopping),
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
    daemon: &Arc<Daemon>,
    connection: ConnectionId,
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
    // A request's place, held from reading it until its response is queued. The call's own
    // place ends with its thread, before the answer is queued; this one also covers the
    // queueing, so a client that does not read stops being read. It is why the
    // connection-wide refusal never fires in direct mode, only in MCP.
    let places = Arc::new(Semaphore::new(CONNECTION_CALLS));
    let usage = daemon.measurer.clone().map(Asker::new);
    // The task forwarding changes, once the client subscribes.
    let mut subscription: Option<tokio::task::JoinHandle<()>> = None;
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
        if request.method == METHOD_DAEMON_STATUS {
            // Answered here, never queued behind the connection's calls.
            let status = serde_json::to_value(daemon.status())
                .map_err(|e| DomainError::Internal(e.to_string()).into());
            if lines.send((rpc::response(id, status), None)).await.is_err() {
                break;
            }
            continue;
        }
        if request.method == METHOD_DAEMON_CONNECTIONS {
            let answer = serde_json::to_value(daemon.connections_of(connection))
                .map_err(|e| DomainError::Internal(e.to_string()).into());
            if lines.send((rpc::response(id, answer), None)).await.is_err() {
                break;
            }
            continue;
        }
        if request.method == METHOD_DAEMON_CONFIG {
            let answer = serde_json::to_value(&daemon.about.config)
                .map_err(|e| DomainError::Internal(e.to_string()).into());
            if lines.send((rpc::response(id, answer), None)).await.is_err() {
                break;
            }
            continue;
        }
        if request.method == METHOD_DAEMON_LOG {
            let asked = if request.params.is_null() {
                Ok(DaemonLogRequest::default())
            } else {
                serde_json::from_value::<DaemonLogRequest>(request.params)
                    .map_err(WireError::invalid_params)
            };
            let path = crosscut_protocol::endpoint::log_path(Path::new(&daemon.about.state_dir));
            let lines = lines.clone();
            tokio::spawn(async move {
                let answer = match asked {
                    Ok(asked) => tokio::task::spawn_blocking(move || {
                        let lines = asked.lines.unwrap_or(crate::log::DEFAULT_LINES);
                        let log = crate::log::tail(&path, lines)?;
                        serde_json::to_value(log).map_err(|e| DomainError::Internal(e.to_string()))
                    })
                    .await
                    .unwrap_or_else(|e| Err(DomainError::Internal(e.to_string())))
                    .map_err(WireError::from),
                    Err(error) => Err(error),
                };
                let _ = lines.send((rpc::response(id, answer), None)).await;
            });
            continue;
        }
        if request.method == METHOD_DAEMON_SUBSCRIBE {
            if subscription.is_none() {
                subscription = Some(forward_changes(
                    daemon.about.changes.0.subscribe(),
                    lines.clone(),
                    closed.clone(),
                ));
            }
            if lines
                .send((rpc::response(id, Ok(json!({}))), None))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }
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
        if request.method == METHOD_DAEMON_USAGE {
            // Measured on the measuring thread under the connection's own small allowance,
            // so neither busy calls, full places nor a full blocking pool hold it up.
            let asked = match &usage {
                Ok(asker) => asker.ask().ok_or_else(|| {
                    DomainError::Busy("a usage measurement is already running".into())
                }),
                Err(reason) => Err(DomainError::Internal(format!(
                    "usage cannot be measured: {reason}"
                ))),
            };
            let asked = match asked {
                Ok(asked) => asked,
                Err(error) => {
                    // Waits for queue space, so reading stops while the client is not reading.
                    if lines
                        .send((rpc::response(id, Err(error.into())), None))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            let started = daemon.about.started;
            let bases = daemon.bases.clone();
            let accounting = daemon.about.accounting.clone();
            let lines = lines.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                // A closed connection's request is dropped; the thread skips it if it has not
                // started measuring.
                let sample = tokio::select! {
                    sample = asked.answer() => sample,
                    () = closed.cancelled() => return,
                };
                let usage = sample
                    .ok_or_else(|| DomainError::Internal("the measuring thread has ended".into()))
                    .and_then(|sample| {
                        serde_json::to_value(daemon_usage(
                            started,
                            sample,
                            bases.usage(),
                            &accounting,
                        ))
                        .map_err(|e| DomainError::Internal(e.to_string()))
                    })
                    .map_err(WireError::from);
                let _ = lines.send((rpc::response(id, usage), None)).await;
            });
            continue;
        }
        let Ok(place) = places.clone().try_acquire_owned() else {
            // Waits for queue space, so reading stops while the client is not reading.
            let busy = rpc::response(id, Err(connection_full().into()));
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
    if let Some(subscription) = subscription {
        subscription.abort();
    }
    drop(lines);
    // The cancelled calls answer at once; a closed stream ends the writer at once.
    let _ = writer.await;
}

/// Sends each change to the connection as a notification, in order, until it closes. Waits
/// for queue space like a response, so a client that does not read lags instead of growing
/// the daemon.
fn forward_changes(
    mut changes: broadcast::Receiver<Change>,
    lines: mpsc::Sender<(Value, Option<oneshot::Sender<()>>)>,
    closed: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let change = tokio::select! {
                change = changes.recv() => change,
                () = closed.cancelled() => return,
            };
            let change = match change {
                Ok(change) => wire_change(&change),
                Err(broadcast::error::RecvError::Lagged(_)) => WireChange::Lagged,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let params = serde_json::to_value(change).unwrap_or(Value::Null);
            let note = rpc::notification(NOTIFICATION_CHANGED, params);
            if lines.send((note, None)).await.is_err() {
                return;
            }
        }
    })
}

impl Daemon {
    fn connections_of(&self, asking: ConnectionId) -> DaemonConnections {
        DaemonConnections {
            connections: self
                .open
                .lock()
                .unwrap()
                .iter()
                .map(|(&id, open)| WireConnection {
                    connection_id: id,
                    client: open.client.clone(),
                    mode: open.mode,
                    connected_secs: open.since.elapsed().as_secs(),
                    calls: open.calls.get(),
                    this: id == asking.0,
                })
                .collect(),
        }
    }
}

/// The calls of one connection.
struct ConnectionCalls {
    operations: Arc<dyn Operations>,
    connection: ConnectionId,
    closed: CancellationToken,
    activity: Activity,
    /// Counts this connection's calls holding a thread into `daemon.status`.
    running: Count,
    /// Counts this connection's calls waiting for a thread into `daemon.status`.
    waiting: Count,
    /// The calls this connection holds.
    places: Places,
    /// The daemon's admission, shared by every connection.
    admission: Admission,
    resolving: Arc<Semaphore>,
    /// Counts this connection's calls into `daemon.connections`.
    mine: Count,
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
        let Some(place) = self.places.take() else {
            return Box::pin(std::future::ready(Err(connection_full().into())));
        };
        let scope = crosscut_protocol::scope_of(method, &params);
        let admission = self.admission.clone();
        let resolving = self.resolving.clone();
        let token = self.closed.child_token();
        let mut cx = RequestContext::interactive();
        cx.cancel = Arc::new(Signal(token.clone()));
        let operations = self.operations.clone();
        let connection = self.connection;
        let method = method.to_owned();
        // Held by the work itself, so a cancelled call keeps the daemon awake until its
        // thread has actually stopped.
        let active = (self.activity.enter(), self.mine.enter());
        let waiting = self.waiting.enter();
        let running = self.running.clone();
        let cancel_on_drop = token.clone().drop_guard();
        let called = method.to_owned();
        let workspace = match &scope {
            Some(CallScope::Workspace(id)) => {
                format!(" {}", crosscut_protocol::WorkspaceIdStr::from(*id))
            }
            _ => String::new(),
        };
        let asked = std::time::Instant::now();
        let started = Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
        let ran = started.clone();
        let call = async move {
            let _cancel_on_drop = cancel_on_drop;
            let admitted = async {
                let share = match scope {
                    None => None,
                    Some(CallScope::Management) => {
                        Some(crosscut_contracts::resource::Share::Management)
                    }
                    Some(CallScope::Workspace(workspace)) => {
                        operations.share_of_workspace(workspace)
                    }
                    Some(CallScope::Root(root)) => {
                        let _resolving = resolving.acquire().await;
                        let operations = operations.clone();
                        tokio::task::spawn_blocking(move || {
                            operations.share_of_root(Path::new(&root))
                        })
                        .await
                        .ok()
                        .flatten()
                    }
                };
                admission.thread(share).await
            };
            let thread = tokio::select! {
                thread = admitted => thread?,
                () = token.cancelled() => return Err(DomainError::Cancelled.into()),
            };
            *ran.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(std::time::Instant::now());
            let active = (active, running.enter());
            drop(waiting);
            // The place and the thread stay with the work until it stops, cancelled or not.
            let work = tokio::task::spawn_blocking(move || {
                let _active = active;
                let _thread = thread;
                let _place = place;
                crosscut_protocol::dispatch(&*operations, &cx, connection, &method, params)
            });
            match work.await {
                Ok(outcome) => outcome,
                Err(e) => Err(DomainError::Internal(format!("the call failed: {e}")).into()),
            }
        };
        Box::pin(async move {
            let outcome = call.await;
            let total = asked.elapsed();
            if total >= SLOW_CALL {
                let waited = started
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .map_or(total, |at| at.duration_since(asked));
                eprintln!(
                    "{} crosscutd: {called}{workspace} took {:.1} s: {:.1} s waiting for a thread,                      {}",
                    humantime::format_rfc3339_seconds(std::time::SystemTime::now() - total),
                    total.as_secs_f64(),
                    waited.as_secs_f64(),
                    match &outcome {
                        Ok(_) => "answered".to_owned(),
                        Err(error) => format!("failed: {}", error.message),
                    }
                );
            }
            // Each refusal names its limit, so a busy answer can be traced to it afterwards.
            if let Err(WireError {
                data: ErrorData::Busy(busy),
                ..
            }) = &outcome
            {
                eprintln!(
                    "{} crosscutd: {called}{workspace} was busy: {}",
                    humantime::format_rfc3339_seconds(std::time::SystemTime::now()),
                    busy.detail
                );
            }
            outcome
        })
    }
}

/// The database file of a state directory.
pub fn database(state: &Path) -> std::path::PathBuf {
    state.join("crosscut.db")
}

/// A call that takes this long is logged with how long it waited for a thread.
const SLOW_CALL: std::time::Duration = std::time::Duration::from_secs(10);

/// The refusal of a call past the calls one connection may hold.
fn connection_full() -> DomainError {
    DomainError::Busy(format!(
        "this connection already holds {} calls",
        crate::admission::CONNECTION_CALLS
    ))
}
