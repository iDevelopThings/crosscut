//! The generic worker: runs any [`LspServer`] description as a [`SemanticWorker`].
//!
//! Futures it returns must be polled inside a Tokio runtime with time and I/O enabled. On a
//! multi-threaded runtime the snapshot and file reads it makes run under
//! [`tokio::task::block_in_place`], so they do not stall other tasks on the worker thread; on
//! a current-thread runtime they run inline.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::Operation;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest, Provenance, ProviderInfo,
};
use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams, RequestContext, WorkClass,
};
use crosscut_contracts::revision::{FileChange, RevisionDelta, Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::semantic::{
    Call, CallDirection, CallHierarchy, CallItem, Diagnostic, DiagnosticReport, DiagnosticScope,
    GeneratedDocument, Hover, PathMap, Readiness, RenamePreview, ResolvedFile, ResolvedLocation,
    SemanticResult, SemanticWorker, ViewId, ViewSource, ViewSpec, WorkerPolicy,
};
use crosscut_contracts::source::{SourcePosition, WorkspacePath};
use crosscut_contracts::store::BATCH_LIMIT;
use regex::Regex;
use serde_json::{Value, json};
use tokio::runtime::RuntimeFlavor;
use tokio::sync::watch;

use crate::jsonrpc::{CallError, Connection, interruption};
use crate::markup::{hover_parts, symbol_kind};
use crate::session::{Published, Session, SessionState};
use crate::settings::ServerBlock;
use crate::text::Text;
use crate::uri::{GENERATED, GeneratedUri, file_uri};
use crate::view::{DocAction, Every, Lookup, Shared, Started, View, ViewState, location_items};
use crate::{
    ArgPart, DeletedFile, Diagnostics, Listen, LspServer, MovedFile, OpenEvery, Program, Sessions,
};

/// How a worker runs its processes. The daemon supplies these.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// Each process gets a fresh log directory beneath this.
    pub log_root: PathBuf,
    /// Longest a diagnostics request waits for the server to publish before it answers
    /// with partial coverage. A request's own deadline applies too.
    pub diagnostics_wait: Duration,
    /// Longest a listening server may take to accept its first session.
    pub startup_timeout: Duration,
}

impl WorkerConfig {
    pub fn new(log_root: PathBuf) -> Self {
        Self {
            log_root,
            diagnostics_wait: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(30),
        }
    }
}

/// How many times a listening server is started before the worker gives up, for a port
/// another process took between the worker reserving it and the server binding it.
const DAEMON_ATTEMPTS: u32 = 3;

/// How many entries the worker looks through for a document to open in a view with none.
const DOCUMENT_SEARCH: u32 = 8 * 512;
/// Files listed per read when a view opens every file.
const EVERY_PAGE: u32 = 512;

/// Numbers every server process's log directory across the daemon: two workers of one
/// server, or a worker started again after a stop, must not share one, since a server that
/// finds its log file held open by another may refuse to start.
static NEXT_LOG: AtomicU64 = AtomicU64::new(1);

/// Stderr kept for failure reasons.
const STDERR_TAIL: usize = 4096;

/// How many states a request computes from before it answers from one a sync replaced.
const STATE_ATTEMPTS: u32 = 3;

/// A server process the worker started.
pub(crate) struct Proc {
    process: Arc<dyn ManagedProcess>,
    /// Interactive requests in flight. The tree runs `Interactive` while any is.
    interactive: Mutex<usize>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    /// Set once stderr has been read to its end.
    stderr_done: Arc<AtomicBool>,
}

impl Proc {
    pub(crate) fn describe(&self, reason: &str) -> String {
        let state = self.process.try_exit_code().map_or_else(
            || "failed (still running)".to_owned(),
            |code| format!("stopped (exit code {code})"),
        );
        let tail = self.stderr.lock().unwrap();
        let (a, b) = tail.as_slices();
        let text = String::from_utf8_lossy(&[a, b].concat()).trim().to_owned();
        if text.is_empty() {
            format!("the language server {state}: {reason}")
        } else {
            format!("the language server {state}: {reason}; stderr: {text}")
        }
    }

    /// Raises the tree for an interactive request until the guard drops.
    fn raise(self: &Arc<Self>, cx: &RequestContext) -> Option<Raised> {
        if cx.class != WorkClass::Interactive {
            return None;
        }
        let mut count = self.interactive.lock().unwrap();
        *count += 1;
        if *count == 1 {
            self.process.set_cpu_class(CpuClass::Interactive);
        }
        Some(Raised(self.clone()))
    }

    /// Waits briefly for the exit code and the last of stderr, then describes the stop.
    /// Blocks the calling thread.
    fn describe_exit(&self, reason: &str) -> String {
        for _ in 0..50 {
            if self.process.try_exit_code().is_some() && self.stderr_done.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.describe(reason)
    }

    async fn exited(&self) {
        while self.process.try_exit_code().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

struct Raised(Arc<Proc>);

impl Drop for Raised {
    fn drop(&mut self) {
        let mut count = self.0.interactive.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            self.0.process.set_cpu_class(CpuClass::Background);
        }
    }
}

struct Daemon {
    proc: Arc<Proc>,
    port: u16,
    /// Set once it has served a session. A daemon that exits before then failed to start,
    /// which the start retries; one that exits after stops the worker.
    served: Arc<AtomicBool>,
}

#[derive(Default)]
struct Views {
    open: HashMap<ViewId, Arc<View>>,
    /// Views being opened, which count against the policy's limit.
    opening: usize,
}

/// A place among the worker's views, held while one opens.
struct Slot<'a> {
    views: &'a Mutex<Views>,
    filled: bool,
}

impl Slot<'_> {
    fn fill(mut self, view: Arc<View>) {
        let mut views = self.views.lock().unwrap();
        views.opening -= 1;
        views.open.insert(view.id, view);
        self.filled = true;
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if !self.filled {
            self.views.lock().unwrap().opening -= 1;
        }
    }
}

/// Ends what an open started if the open is abandoned midway, as when its caller drops it.
struct Abandon {
    proc: Option<Arc<Proc>>,
    socket: Option<TcpStream>,
}

impl Abandon {
    fn disarm(mut self) {
        self.proc = None;
        self.socket = None;
    }
}

impl Drop for Abandon {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        if let Some(proc) = &self.proc {
            proc.process.kill();
        }
    }
}

/// A result shared by identical calls on one state.
struct Computed<T> {
    value: T,
    gaps: Vec<CoverageGap>,
    /// Whether later calls on the same state may reuse it. One computed while the server was
    /// loading, or one that depends on when it was asked, is shared only with calls already
    /// waiting for it.
    keep: bool,
}

/// One file's diagnostics, and what qualifies them.
struct FileReport {
    items: Vec<Value>,
    gaps: Vec<CoverageGap>,
    /// The result depends on when it was asked rather than only on the state.
    volatile: bool,
}

/// What a difference from the base shows the server.
enum Shown {
    Text(Text),
    /// A file whose text cannot be sent: the server reads the base's version.
    Unsent(CoverageGap),
    /// A deleted base file the server is told about with a watched-file event.
    DeletedByEvent,
}

pub struct LspWorker {
    server: Arc<dyn LspServer>,
    host: Arc<dyn ProcessHost>,
    config: WorkerConfig,
    views: Mutex<Views>,
    next_view: AtomicU64,
    daemon: tokio::sync::Mutex<Option<Arc<Daemon>>>,
    stopped: Arc<watch::Sender<Option<String>>>,
    shutting_down: Arc<AtomicBool>,
}

impl LspWorker {
    /// A worker for one sharing key. It starts no process until a view opens.
    pub fn new(
        server: Arc<dyn LspServer>,
        host: Arc<dyn ProcessHost>,
        config: WorkerConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            host,
            config,
            views: Mutex::default(),
            next_view: AtomicU64::new(1),
            daemon: tokio::sync::Mutex::new(None),
            stopped: Arc::new(watch::channel(None).0),
            shutting_down: Arc::new(AtomicBool::new(false)),
        })
    }

    fn view(&self, id: ViewId) -> Result<Arc<View>, DomainError> {
        self.views
            .lock()
            .unwrap()
            .open
            .get(&id)
            .cloned()
            .ok_or_else(|| {
                DomainError::InvalidArgument(format!("this worker has no view {}", id.0))
            })
    }

    fn reserve(&self) -> Result<Slot<'_>, DomainError> {
        let max = self.server.policy().max_views as usize;
        let mut views = self.views.lock().unwrap();
        if views.open.len() + views.opening >= max {
            return Err(DomainError::Internal(format!(
                "the worker already holds its {max} views"
            )));
        }
        views.opening += 1;
        Ok(Slot {
            views: &self.views,
            filled: false,
        })
    }

    /// Starts one server process, its arguments resolved for `root` and `port`, with the
    /// `server` block of the view that starts it.
    async fn spawn(
        &self,
        cx: &RequestContext,
        root: &Path,
        port: Option<u16>,
        working_directory: Option<PathBuf>,
        block: &ServerBlock,
    ) -> Result<(Arc<Proc>, ProcessStreams), DomainError> {
        let launch = self.server.launch();
        let program = match &launch.program {
            Program::OnPath(name) => PathBuf::from(name),
            Program::Bundled(relative) => {
                self.host
                    .bundled_program(relative)
                    .ok_or_else(|| DomainError::Unavailable {
                        operation: Operation::Definition,
                        reason: format!(
                            "{} is not installed beside the daemon",
                            relative.display()
                        ),
                    })?
            }
            Program::InServerRoot(relative) => {
                let program = root.join(relative);
                if !blocking(|| program.is_file()) {
                    return Err(DomainError::Unavailable {
                        operation: Operation::Definition,
                        reason: format!(
                            "{} is not installed in the checkout; install its packages",
                            program.display()
                        ),
                    });
                }
                program
            }
        };
        let language = self.server.language().0;
        let mut args = Vec::new();
        for arg in &launch.args {
            let mut text = String::new();
            for part in &arg.0 {
                match part {
                    ArgPart::Text(value) => text.push_str(value),
                    ArgPart::Port => text.push_str(
                        &port
                            .ok_or_else(|| {
                                DomainError::Internal("a port argument without a listener".into())
                            })?
                            .to_string(),
                    ),
                    ArgPart::LogDirectory => {
                        let n = NEXT_LOG.fetch_add(1, Ordering::Relaxed);
                        let dir = self
                            .config
                            .log_root
                            .join(format!("{language}-{}-{n}", std::process::id()));
                        blocking(|| std::fs::create_dir_all(&dir))
                            .map_err(|error| DomainError::Io(error.to_string()))?;
                        text.push_str(&dir.to_string_lossy());
                    }
                    ArgPart::ServerRoot => text.push_str(&root.to_string_lossy()),
                }
            }
            args.push(text);
        }
        args.extend(block.args.iter().cloned());
        let spec = ProcessSpec {
            label: format!("{language} language server"),
            program,
            args,
            working_directory,
            environment: block.environment_over(launch.environment),
            expected_bytes: launch.expected_bytes,
            cpu: CpuClass::Background,
        };
        let process = self.host.spawn(cx, spec).await?;
        let streams = process.take_streams().ok_or_else(|| {
            process.kill();
            DomainError::Internal("the host gave the language server no streams".into())
        })?;
        let ProcessStreams {
            stdin,
            stdout,
            stderr,
        } = streams;
        let tail: Arc<Mutex<VecDeque<u8>>> = Arc::default();
        let done = Arc::new(AtomicBool::new(false));
        drain(stderr, tail.clone(), done.clone());
        let proc = Arc::new(Proc {
            process,
            interactive: Mutex::new(0),
            stderr: tail,
            stderr_done: done,
        });
        Ok((
            proc,
            ProcessStreams {
                stdin,
                stdout,
                stderr: Box::new(std::io::empty()),
            },
        ))
    }

    /// The running daemon, started if there is none.
    async fn daemon(
        &self,
        cx: &RequestContext,
        block: &ServerBlock,
    ) -> Result<Arc<Daemon>, DomainError> {
        let mut slot = self.daemon.lock().await;
        if let Some(daemon) = slot.as_ref()
            && daemon.proc.process.try_exit_code().is_none()
        {
            return Ok(daemon.clone());
        }
        let port = reserve_port()?;
        let (proc, streams) = self
            .spawn(cx, &self.config.log_root, Some(port), None, block)
            .await?;
        // The daemon is spoken to over sockets; its output only needs draining. Its end is
        // the end of every session it holds.
        let stopped = self.stopped.clone();
        let shutting_down = self.shutting_down.clone();
        let watched = proc.clone();
        let served = Arc::new(AtomicBool::new(false));
        let has_served = served.clone();
        std::thread::Builder::new()
            .name("language server output".into())
            .spawn(move || {
                let mut stdout = streams.stdout;
                let _ = std::io::copy(&mut stdout, &mut std::io::sink());
                let reason = watched.describe_exit("the listening server exited");
                if watched.process.try_exit_code().is_some()
                    && has_served.load(Ordering::SeqCst)
                    && !shutting_down.load(Ordering::SeqCst)
                {
                    stopped.send_if_modified(|current| {
                        current.is_none().then(|| *current = Some(reason)).is_some()
                    });
                }
            })
            .map_err(|error| {
                proc.process.kill();
                DomainError::Internal(error.to_string())
            })?;
        drop(streams.stdin);
        let daemon = Arc::new(Daemon { proc, port, served });
        *slot = Some(daemon.clone());
        Ok(daemon)
    }

    /// Connects a session to the daemon, starting it again on a fresh port if it exited
    /// before serving one, as it does when another process took its port.
    async fn connect_daemon(
        &self,
        cx: &RequestContext,
        state: &Arc<SessionState>,
    ) -> Result<Started, DomainError> {
        let mut last = String::new();
        for _ in 0..DAEMON_ATTEMPTS {
            let daemon = self.daemon(cx, state.block()).await?;
            let started = Instant::now();
            let stream = loop {
                if daemon.proc.process.try_exit_code().is_some() {
                    break None;
                }
                if let Some(why) = cx.interruption() {
                    return Err(why.into());
                }
                if started.elapsed() > self.config.startup_timeout {
                    daemon.proc.process.kill();
                    return Err(DomainError::Internal(
                        daemon
                            .proc
                            .describe("the listening server accepted no connection in time"),
                    ));
                }
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, daemon.port));
                let attempt = tokio::time::timeout(
                    Duration::from_millis(100),
                    tokio::net::TcpStream::connect(address),
                );
                if let Ok(Ok(stream)) = attempt.await
                    && let Ok(stream) = stream.into_std()
                    && stream.set_nonblocking(false).is_ok()
                {
                    break Some(stream);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let Some(stream) = stream else {
                last = daemon
                    .proc
                    .describe("the listening server exited before serving");
                continue;
            };
            let _ = stream.set_nodelay(true);
            let (reader, closer) = match (stream.try_clone(), stream.try_clone()) {
                (Ok(reader), Ok(closer)) => (reader, closer),
                (Err(error), _) | (_, Err(error)) => {
                    return Err(DomainError::Io(error.to_string()));
                }
            };
            // Shuts the socket on every way out but success, including the caller dropping
            // this future, so the connection's threads end.
            let abandon = Abandon {
                proc: None,
                socket: closer.try_clone().ok(),
            };
            let connection = Connection::start(
                "language server session",
                Box::new(reader),
                Box::new(stream),
                state.clone(),
            )
            .map_err(|error| DomainError::Internal(error.to_string()))?;
            let initialized = Session::initialize(cx, connection.clone(), state.clone());
            tokio::select! {
                session = initialized => match session {
                    Ok(session) => {
                        daemon.served.store(true, Ordering::SeqCst);
                        abandon.disarm();
                        return Ok(Started {
                            session,
                            proc: daemon.proc.clone(),
                            socket: Some(closer),
                            owns_process: false,
                        });
                    }
                    Err(CallError::Interrupted(why)) => return Err(why.into()),
                    Err(error) => {
                        if daemon.proc.process.try_exit_code().is_none() {
                            return Err(DomainError::Internal(daemon.proc.describe(&describe(&error))));
                        }
                        last = daemon.proc.describe(&describe(&error));
                    }
                },
                () = daemon.proc.exited() => {
                    // Whatever answered the connection was not the server, which has exited.
                    last = daemon.proc.describe("the listening server exited before serving");
                }
            }
        }
        Err(DomainError::Internal(format!(
            "the listening server did not start after {DAEMON_ATTEMPTS} attempts: {last}"
        )))
    }

    async fn open(
        &self,
        cx: &RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
        source: ViewSource,
    ) -> Result<ViewId, DomainError> {
        if let Some(reason) = self.stopped.borrow().clone() {
            return Err(DomainError::Internal(reason));
        }
        check_snapshot(&spec, snapshot.as_ref())?;
        let server_root = match &source {
            ViewSource::Own(_) => spec.root.clone(),
            ViewSource::Base(checkout) => {
                check_base(
                    self.server.as_ref(),
                    &spec,
                    snapshot.as_ref(),
                    checkout.as_ref(),
                )?;
                checkout.root().to_path_buf()
            }
        };
        let slot = self.reserve()?;
        let paths = PathMap::new(server_root.clone());
        let state = SessionState::new(
            self.server.clone(),
            spec.clone(),
            paths,
            self.stopped.clone(),
        );
        let (started, abandon) = match self.server.sessions() {
            Sessions::ProcessPerView => {
                let (proc, streams) = self
                    .spawn(
                        cx,
                        &server_root,
                        None,
                        Some(server_root.clone()),
                        state.block(),
                    )
                    .await?;
                let abandon = Abandon {
                    proc: Some(proc.clone()),
                    socket: None,
                };
                let connection = Connection::start(
                    "language server",
                    streams.stdout,
                    streams.stdin,
                    state.clone(),
                )
                .map_err(|error| DomainError::Internal(error.to_string()))?;
                let session = Session::initialize(cx, connection, state.clone())
                    .await
                    .map_err(|error| match error {
                        CallError::Interrupted(why) => why.into(),
                        other => DomainError::Internal(proc.describe(&describe(&other))),
                    })?;
                let started = Started {
                    session,
                    proc,
                    socket: None,
                    owns_process: true,
                };
                (started, abandon)
            }
            Sessions::ListeningDaemon(Listen::LoopbackTcp) => {
                let started = self.connect_daemon(cx, &state).await?;
                let abandon = Abandon {
                    proc: None,
                    socket: started.socket.as_ref().and_then(|s| s.try_clone().ok()),
                };
                (started, abandon)
            }
        };
        let id = ViewId(self.next_view.fetch_add(1, Ordering::Relaxed));
        let view = Arc::new(View::new(id, spec, source, started, snapshot.clone()));
        let empty = ViewState::empty(snapshot.clone());
        match blocking(|| self.plan(cx, &view, &empty, snapshot, None)) {
            Ok((state, actions)) => view.install(state, actions),
            Err(error) => {
                end_view(view, self.server.shutdown_grace()).await;
                return Err(error);
            }
        }
        if view.owns_process {
            let stopped = self.stopped.clone();
            let shutting_down = self.shutting_down.clone();
            let closing = view.closing.clone();
            let connection = view.session.connection.clone();
            let proc = view.proc.clone();
            tokio::spawn(async move {
                let reason = connection.closed().await;
                if closing.load(Ordering::SeqCst) || shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                let reason = tokio::task::spawn_blocking(move || proc.describe_exit(&reason))
                    .await
                    .unwrap_or_else(|_| "the language server stopped".into());
                stopped.send_if_modified(|current| {
                    current.is_none().then(|| *current = Some(reason)).is_some()
                });
            });
        }
        slot.fill(view);
        abandon.disarm();
        Ok(id)
    }

    /// The state a view moves to at `snapshot` from `previous`, and what the server must be
    /// shown for it. It reads all it needs and changes nothing, so a failure leaves the view
    /// as it was.
    fn plan(
        &self,
        cx: &RequestContext,
        view: &View,
        previous: &ViewState,
        snapshot: Arc<dyn Snapshot>,
        delta: Option<&RevisionDelta>,
    ) -> Result<(ViewState, Vec<DocAction>), DomainError> {
        let mut next = ViewState::empty(snapshot.clone());
        let mut actions = Vec::new();
        match &view.source {
            ViewSource::Base(_) => {
                let differences = all_differences(cx, snapshot.as_ref())?;
                for change in in_path_order(&differences) {
                    let path = changed_path(change);
                    if self.server.language_id(&view.spec.settings, path).is_none() {
                        continue;
                    }
                    if previous.differences.get(path) == Some(change) {
                        carry(previous, &mut next, path);
                        continue;
                    }
                    match self.difference_text(cx, view, snapshot.as_ref(), change)? {
                        Shown::Text(text) => {
                            let text = Arc::new(text);
                            next.texts.insert(path.clone(), text.clone());
                            actions.push(DocAction::Show(path.clone(), text));
                        }
                        Shown::Unsent(gap) => {
                            next.unsent.insert(path.clone(), gap);
                        }
                        Shown::DeletedByEvent => {
                            next.deleted_by_event.insert(path.clone());
                            if !previous.deleted_by_event.contains(path) {
                                actions.push(DocAction::Event(path.clone(), 3));
                            }
                        }
                    }
                }
                next.differences = differences;
                // A document the view has not changed from its base, the anchor, stays.
                for (path, text) in &previous.texts {
                    if !previous.differences.contains_key(path)
                        && !next.differences.contains_key(path)
                    {
                        next.texts.insert(path.clone(), text.clone());
                    }
                }
                // Files changed back to their base bytes: the server reads the base again.
                for path in &previous.deleted_by_event {
                    if !next.deleted_by_event.contains(path) {
                        actions.push(DocAction::Event(path.clone(), 1));
                    }
                }
            }
            ViewSource::Own(_) => {
                let changes: HashMap<&WorkspacePath, &FileChange> = delta
                    .map(|delta| {
                        delta
                            .changes
                            .iter()
                            .map(|change| (changed_path(change), change))
                            .collect()
                    })
                    .unwrap_or_default();
                for (path, text) in &previous.texts {
                    match changes.get(path) {
                        None => {
                            next.texts.insert(path.clone(), text.clone());
                        }
                        Some(FileChange::Upsert(_)) => {
                            let bytes = snapshot.read(cx, path).map_err(snapshot_error)?;
                            if let Some(text) = Text::new(&bytes) {
                                let text = Arc::new(text);
                                next.texts.insert(path.clone(), text.clone());
                                actions.push(DocAction::Show(path.clone(), text));
                            }
                        }
                        Some(FileChange::Remove(_)) => {}
                    }
                }
                let watched = view.session.state.watched();
                for change in delta.iter().flat_map(|delta| &delta.changes) {
                    let path = changed_path(change);
                    if !watched
                        .as_ref()
                        .is_some_and(|set| set.is_match(path.as_str()))
                    {
                        continue;
                    }
                    let kind = match change {
                        FileChange::Upsert(_) => {
                            let existed = previous
                                .snapshot
                                .entry(cx, path)
                                .map_err(snapshot_error)?
                                .is_some();
                            if existed { 2 } else { 1 }
                        }
                        FileChange::Remove(_) => 3,
                    };
                    actions.push(DocAction::Event(path.clone(), kind));
                }
            }
        }
        if let Some(every) = self.server.open_every() {
            self.open_every(cx, view, previous, delta, &mut next, &mut actions, &every)?;
        }
        next.anchor = previous
            .anchor
            .clone()
            .filter(|anchor| next.texts.contains_key(anchor));
        // A server that loads only on an open gets one document.
        if next.texts.is_empty()
            && let Some((path, text)) = self.first_document(cx, view, &next)?
        {
            next.texts.insert(path.clone(), text.clone());
            actions.push(DocAction::Show(path.clone(), text));
            next.anchor = Some(path);
        }
        for path in previous.texts.keys() {
            if !next.texts.contains_key(path) {
                actions.push(DocAction::Close(path.clone()));
            }
        }
        Ok((next, actions))
    }

    /// What one difference from the base shows the server.
    fn difference_text(
        &self,
        cx: &RequestContext,
        view: &View,
        snapshot: &dyn Snapshot,
        change: &FileChange,
    ) -> Result<Shown, DomainError> {
        let path = changed_path(change);
        match change {
            FileChange::Upsert(_) => {
                let bytes = snapshot.read(cx, path).map_err(snapshot_error)?;
                Ok(match Text::new(&bytes) {
                    Some(text) => Shown::Text(text),
                    None => Shown::Unsent(gap(
                        GapReason::FileUnreadable,
                        path,
                        "the file is not UTF-8 text, so the server reads the base's version",
                    )),
                })
            }
            FileChange::Remove(_) => match self.server.deleted_file() {
                DeletedFile::WatchedFileDeleted => Ok(Shown::DeletedByEvent),
                DeletedFile::EmptyDocument => Ok(Shown::Text(Text::new(b"").expect("empty text"))),
                DeletedFile::KeepLinesMatching(pattern) => {
                    let regex = Regex::new(&pattern).map_err(|error| {
                        DomainError::Internal(format!("the plugin's deleted-file pattern: {error}"))
                    })?;
                    let base = base_root(view).map(|root| PathMap::new(root).server_path(path));
                    let kept = base
                        .and_then(|file| std::fs::read(file).ok())
                        .and_then(|bytes| Text::new(&bytes))
                        .map(|text| {
                            text.body()
                                .lines()
                                .filter(|line| regex.is_match(line))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    Ok(Shown::Text(Text::new(kept.as_bytes()).expect("UTF-8 text")))
                }
            },
        }
    }

    /// Shows the server the files `every` names, as of `next`'s revision, and closes those it
    /// no longer names. The view's differences from a base stay open whatever it names. A
    /// sync with a delta follows its changes, listing only past the last kept file when a
    /// removal frees a place; a view's first state lists every file.
    #[allow(clippy::too_many_arguments)]
    fn open_every(
        &self,
        cx: &RequestContext,
        view: &View,
        previous: &ViewState,
        delta: Option<&RevisionDelta>,
        next: &mut ViewState,
        actions: &mut Vec<DocAction>,
        every: &OpenEvery,
    ) -> Result<(), DomainError> {
        let extensions: Vec<String> = every.extensions.iter().map(|e| e.to_lowercase()).collect();
        let named = |path: &WorkspacePath| {
            let key = path.comparison_key();
            extensions
                .iter()
                .any(|extension| key.ends_with(extension.as_str()))
        };
        let set = match (&previous.every, delta) {
            (Some(before), Some(delta)) => {
                let mut set = before.clone();
                for change in &delta.changes {
                    let path = changed_path(change);
                    if !named(path) {
                        continue;
                    }
                    let held = previous
                        .snapshot
                        .entry(cx, path)
                        .map_err(snapshot_error)?
                        .is_some();
                    match change {
                        FileChange::Remove(_) if held => {
                            set.total -= 1;
                            set.kept.remove(path);
                        }
                        FileChange::Upsert(_) if !held => {
                            // Kept only before the last kept file, or when every file is
                            // kept, so the kept files stay the first in path order.
                            if set.kept.len() == set.total
                                || set.kept.last().is_some_and(|last| path < last)
                            {
                                set.kept.insert(path.clone());
                            }
                            set.total += 1;
                        }
                        _ => {}
                    }
                }
                while set.kept.len() > every.limit {
                    set.kept.pop_last();
                }
                // A removed file's place goes to the first file after the last kept one.
                if set.kept.len() < every.limit.min(set.total) {
                    let after = set.kept.last().cloned();
                    fill_every(
                        cx,
                        next.snapshot.as_ref(),
                        &named,
                        after,
                        &mut set,
                        every.limit,
                        false,
                    )?;
                }
                set
            }
            _ => {
                let mut set = Every::default();
                fill_every(
                    cx,
                    next.snapshot.as_ref(),
                    &named,
                    None,
                    &mut set,
                    every.limit,
                    true,
                )?;
                set
            }
        };
        let differences = &next.differences;
        next.texts
            .retain(|path, _| set.kept.contains(path) || differences.contains_key(path));
        for path in &set.kept {
            if next.texts.contains_key(path) || next.unsent.contains_key(path) {
                continue;
            }
            match view.lookup(cx, next, path)? {
                Lookup::Text(text) => {
                    next.texts.insert(path.clone(), text.clone());
                    actions.push(DocAction::Show(path.clone(), text));
                }
                Lookup::Superseded => return Err(superseded(path)),
                Lookup::Unreadable(why) => {
                    next.unsent
                        .insert(path.clone(), gap(GapReason::FileUnreadable, path, &why));
                }
                Lookup::Deleted | Lookup::Absent => {}
            }
        }
        next.every = Some(set);
        Ok(())
    }

    /// A rename on a view holding files past [`OpenEvery::limit`] would change only those the
    /// server was shown, leaving the rest on the old name, so it is refused.
    fn refuse_rename_past_every(&self, state: &ViewState) -> Result<(), DomainError> {
        let (Some(set), Some(every)) = (&state.every, self.server.open_every()) else {
            return Ok(());
        };
        let (shown, total) = (set.kept.len(), set.total);
        if total <= shown {
            return Ok(());
        }
        Err(DomainError::Unavailable {
            operation: Operation::PrepareRename,
            reason: format!(
                "the server renames only in the files it is shown, at most {shown}, and the view holds {total} files, so a rename would miss {}; {}",
                total - shown,
                every.advice
            ),
        })
    }

    /// For a search of the whole project: the files past [`OpenEvery::limit`], which the
    /// server was never shown and so did not search.
    fn beyond_every(state: &ViewState) -> Option<CoverageGap> {
        let every = state.every.as_ref()?;
        let (shown, total) = (every.kept.len(), every.total);
        (total > shown).then(|| CoverageGap {
            reason: GapReason::LimitReached,
            path: None,
            detail: format!(
                "the server searches only the files it is shown, and the view showed it the first {shown} of its {total} files in path order, so {} were not searched",
                total - shown
            ),
        })
    }

    /// The document opened in a view that has none: the project anchor when the plugin takes
    /// it as one, otherwise the first file it does.
    fn first_document(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &ViewState,
    ) -> Result<Option<(WorkspacePath, Arc<Text>)>, DomainError> {
        let mut candidates = Vec::new();
        if let Some(anchor) = &view.spec.project.anchor
            && self
                .server
                .language_id(&view.spec.settings, anchor)
                .is_some()
        {
            candidates.push(anchor.clone());
        }
        if candidates.is_empty() {
            let mut after: Option<WorkspacePath> = None;
            let mut seen = 0;
            'pages: while seen < DOCUMENT_SEARCH {
                let page = state
                    .snapshot
                    .entries(cx, None, after.as_ref(), 512)
                    .map_err(snapshot_error)?;
                if page.is_empty() {
                    break;
                }
                for entry in &page {
                    seen += 1;
                    if self
                        .server
                        .language_id(&view.spec.settings, &entry.path)
                        .is_some()
                    {
                        candidates.push(entry.path.clone());
                        break 'pages;
                    }
                }
                after = page.last().map(|entry| entry.path.clone());
            }
        }
        for path in candidates {
            if let Lookup::Text(text) = view.lookup(cx, state, &path)? {
                return Ok(Some((path, text)));
            }
        }
        Ok(None)
    }

    async fn sync(
        &self,
        cx: &RequestContext,
        id: ViewId,
        delta: RevisionDelta,
        snapshot: Arc<dyn Snapshot>,
    ) -> Result<(), DomainError> {
        let view = self.view(id)?;
        let _syncing = view.sync_lock.lock().await;
        let previous = view.current();
        let current = previous.snapshot.revision();
        if delta.from != current || delta.to != snapshot.revision() {
            return Err(DomainError::Internal(format!(
                "a delta from {:?} to {:?} for a view at {current:?} and a snapshot at {:?}",
                delta.from,
                delta.to,
                snapshot.revision()
            )));
        }
        check_snapshot(&view.spec, snapshot.as_ref())?;
        if let ViewSource::Base(checkout) = &view.source {
            let same_base = snapshot.base().is_some_and(|base| {
                base.tree.as_ref() == Some(checkout.tree())
                    && base.conversion == checkout.conversion()
            });
            if !same_base {
                return Err(DomainError::Internal(
                    "the view's base changed; close the view and open it again".into(),
                ));
            }
        }
        let (next, actions) = blocking(|| self.plan(cx, &view, &previous, snapshot, Some(&delta)))?;
        view.install(next, actions);
        Ok(())
    }

    fn provenance(&self, view: &View) -> Provenance {
        let (name, version) = view.session.server_info.clone();
        Provenance {
            provider: ProviderInfo { name, version },
            project: Some(view.spec.project_id),
        }
    }

    fn answer<T>(
        &self,
        view: &View,
        state: &ViewState,
        mut gaps: Vec<CoverageGap>,
        value: T,
    ) -> Answer<T> {
        gaps.extend(state.unsent.values().cloned());
        gaps.extend(
            self.server
                .missing_from_checkout(&view.session.state.context()),
        );
        // Asked as the answer is made, after the server replied: a change reported while the
        // request ran counts. Never cached with a result.
        let revision = state.snapshot.revision();
        if let ViewSource::Own(activity) = &view.source
            && activity.changed_after(revision)
        {
            gaps.push(CoverageGap {
                reason: GapReason::CheckoutChanged,
                path: None,
                detail: "the checkout changed on disk after this revision, and the server reads files it was not given from disk".into(),
            });
        }
        Answer {
            revision: state.snapshot.revision(),
            provenance: self.provenance(view),
            coverage: if gaps.is_empty() {
                Coverage::Complete
            } else {
                Coverage::Partial(gaps)
            },
            value,
        }
    }

    async fn definition_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
    ) -> SemanticResult<Vec<ResolvedLocation>> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("definition", &at.path, at.offset));
        let mut state = view.current();
        let mut attempt = 0;
        loop {
            let found =
                match shared(&view, &state, key, find_definition(cx, &view, &state, &at)).await {
                    Ok(found) => found,
                    Err(error) => match retry(&view, &state, &error, &mut attempt) {
                        Some(next) => {
                            state = next;
                            continue;
                        }
                        None => return Err(error),
                    },
                };
            let mut gaps = found.gaps.clone();
            if let Some(next) = moved(&view, &state, &mut attempt, &mut gaps) {
                state = next;
                continue;
            }
            return Ok(self.answer(&view, &state, gaps, found.value.clone()));
        }
    }

    async fn references_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
        include_declaration: bool,
        page: PageRequest,
    ) -> SemanticResult<Page<ResolvedLocation>> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("references", &at.path, at.offset, include_declaration));
        let mut state = view.current();
        let mut attempt = 0;
        loop {
            let start = start_of(&view, &state, key, &page)?;
            let found = match shared(
                &view,
                &state,
                key,
                find_references(cx, &view, &state, &at, include_declaration),
            )
            .await
            {
                Ok(found) => found,
                Err(error) => match retry(&view, &state, &error, &mut attempt) {
                    Some(next) => {
                        state = next;
                        continue;
                    }
                    None => return Err(error),
                },
            };
            let mut gaps = found.gaps.clone();
            if let Some(next) = moved(&view, &state, &mut attempt, &mut gaps) {
                state = next;
                continue;
            }
            gaps.extend(Self::beyond_every(&state));
            let items = paged(&view, &state, key, &found.value, start, page.limit);
            return Ok(self.answer(&view, &state, gaps, items));
        }
    }

    async fn diagnostics_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        scope: DiagnosticScope,
        page: PageRequest,
    ) -> SemanticResult<DiagnosticReport> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("diagnostics", format!("{scope:?}")));
        let mut state = view.current();
        let mut attempt = 0;
        loop {
            let start = start_of(&view, &state, key, &page)?;
            let found = match shared(
                &view,
                &state,
                key,
                self.find_diagnostics(cx, &view, &state, &scope),
            )
            .await
            {
                Ok(found) => found,
                Err(error) => match retry(&view, &state, &error, &mut attempt) {
                    Some(next) => {
                        state = next;
                        continue;
                    }
                    None => return Err(error),
                },
            };
            let mut gaps = found.gaps.clone();
            if let Some(next) = moved(&view, &state, &mut attempt, &mut gaps) {
                state = next;
                continue;
            }
            let report = DiagnosticReport {
                analyzed: scope,
                diagnostics: paged(&view, &state, key, &found.value, start, page.limit),
            };
            return Ok(self.answer(&view, &state, gaps, report));
        }
    }

    async fn find_diagnostics(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &Arc<ViewState>,
        scope: &DiagnosticScope,
    ) -> Result<Computed<Vec<Diagnostic>>, DomainError> {
        let before = view.session.mark();
        let mut gaps = Vec::new();
        let mut found = Vec::new();
        let mut volatile = false;
        match scope {
            DiagnosticScope::File(path) => {
                let text = blocking(|| view.requested_text(cx, state, path))?;
                let report = self.file_diagnostics(cx, view, state, path, &text).await?;
                found.extend(view.diagnostics(path, &text, &report.items));
                gaps.extend(report.gaps);
                volatile |= report.volatile;
            }
            DiagnosticScope::Project => {
                gaps.push(CoverageGap {
                    reason: GapReason::Other,
                    path: None,
                    detail: "project diagnostics cover only the files the server has reported on"
                        .into(),
                });
                let mode = self.server.diagnostics();
                let mut open: Vec<(&WorkspacePath, &Arc<Text>)> = state.texts.iter().collect();
                open.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                if matches!(mode, Diagnostics::Pull | Diagnostics::InAnswer) {
                    for (path, text) in open {
                        let report = self.file_diagnostics(cx, view, state, path, text).await?;
                        found.extend(view.diagnostics(path, text, &report.items));
                        gaps.extend(report.gaps);
                        volatile |= report.volatile;
                    }
                } else if mode == Diagnostics::PublishedBeforeAnswer {
                    // One file's requests diagnose what the server diagnoses for them, and it
                    // publishes every change it found before answering, so once they have
                    // answered every file's last publication is current.
                    if let Some((path, text)) = open.first() {
                        let report = self.file_diagnostics(cx, view, state, path, text).await?;
                        gaps.extend(report.gaps);
                        volatile |= report.volatile;
                    }
                    let mut paths = view.session.state.published_paths();
                    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                    for path in paths {
                        let Some(published) = view.session.state.published(&path) else {
                            continue;
                        };
                        if let Lookup::Text(text) = blocking(|| view.lookup(cx, state, &path))? {
                            found.extend(view.diagnostics(&path, &text, &published.items));
                        }
                    }
                } else {
                    // What the server has published since the state was installed, as it
                    // stands: nothing is opened or waited for, since the result is partial
                    // whatever happens.
                    volatile = true;
                    let mut paths = view.session.state.published_paths();
                    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                    for path in paths {
                        let Some(published) = view.session.state.published(&path) else {
                            continue;
                        };
                        let Lookup::Text(text) = blocking(|| view.lookup(cx, state, &path))? else {
                            continue;
                        };
                        let fresh = published.sequence > state.published_at
                            && (published.version.is_none()
                                || published.version == view.version_of(&path));
                        if fresh {
                            found.extend(view.diagnostics(&path, &text, &published.items));
                        } else {
                            gaps.push(gap(
                                GapReason::Other,
                                &path,
                                "the server's last diagnostics for this file may describe another revision, so they are left out",
                            ));
                        }
                    }
                }
            }
        }
        found.sort_by(|a, b| location_order(&a.location, &b.location));
        Ok(computed(view, &before, found, gaps, volatile))
    }

    /// One file's diagnostics as of `state`, by the server's mode.
    async fn file_diagnostics(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &Arc<ViewState>,
        path: &WorkspacePath,
        text: &Arc<Text>,
    ) -> Result<FileReport, DomainError> {
        let _open = view.hold(state, path, text, true)?;
        let version = view.version_of(path);
        let uri = view.session.uri(path);
        let session = &view.session.state;
        match self.server.diagnostics() {
            Diagnostics::Pull => {
                let registrations = tokio::select! {
                    found = view.session.registered("textDocument/diagnostic") => found,
                    why = interruption(cx) => return Err(why.into()),
                };
                if registrations.is_empty() {
                    return Err(DomainError::Unavailable {
                        operation: Operation::Diagnostics,
                        reason: "the server offers no pull diagnostics".into(),
                    });
                }
                // A server may register several providers, each answering for its own
                // identifier.
                let mut identifiers: Vec<Option<String>> = registrations
                    .iter()
                    .map(|options| {
                        options
                            .get("identifier")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect();
                identifiers.sort();
                identifiers.dedup();
                let mut items = Vec::new();
                let mut coverage = Vec::new();
                for identifier in identifiers {
                    let mut params = json!({"textDocument": {"uri": uri}});
                    if let Some(identifier) = identifier {
                        params["identifier"] = json!(identifier);
                    }
                    let (report, gaps) = view
                        .call(
                            cx,
                            Operation::Diagnostics,
                            "textDocument/diagnostic",
                            params,
                        )
                        .await?;
                    coverage.extend(gaps);
                    items.extend(
                        report
                            .get("items")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
                Ok(FileReport {
                    items,
                    gaps: coverage,
                    volatile: false,
                })
            }
            mode @ (Diagnostics::PublishedBeforeAnswer | Diagnostics::InAnswer) => {
                let requests = self.server.diagnostics_requests(&session.context(), path);
                if requests.is_empty() {
                    return Err(DomainError::Internal(
                        "the plugin gives no request for diagnostics".into(),
                    ));
                }
                let mut items = Vec::new();
                let mut gaps = Vec::new();
                for request in requests {
                    let (answer, coverage) = view
                        .call(cx, Operation::Diagnostics, &request.method, request.params)
                        .await?;
                    gaps.extend(coverage);
                    if mode == Diagnostics::InAnswer {
                        items.extend(self.server.diagnostics_in_answer(&answer));
                    }
                }
                // The reader records each publication before it hands over the answer that
                // follows it, so this is the last the server sent before answering.
                if mode == Diagnostics::PublishedBeforeAnswer {
                    items = session
                        .published(path)
                        .map(|published| published.items)
                        .unwrap_or_default();
                }
                Ok(FileReport {
                    items,
                    gaps,
                    volatile: false,
                })
            }
            Diagnostics::PushAfterChange => {
                // A publication for the open version, received after the state was installed:
                // one from before may describe the previous revision at an unchanged version.
                let fresh = |published: &Published| {
                    published.version.is_some()
                        && published.version == version
                        && published.sequence > state.published_at
                };
                let deadline = Instant::now() + self.config.diagnostics_wait;
                loop {
                    let count = session.publication_count();
                    if let Some(published) = session.published(path)
                        && fresh(&published)
                    {
                        return Ok(FileReport {
                            items: published.items,
                            gaps: Vec::new(),
                            volatile: false,
                        });
                    }
                    tokio::select! {
                        () = session.next_publication(count) => {}
                        why = interruption(cx) => return Err(why.into()),
                        () = tokio::time::sleep_until(deadline.into()) => {
                            return Ok(FileReport {
                                items: Vec::new(),
                                gaps: vec![gap(
                                    GapReason::Other,
                                    path,
                                    "the server published no diagnostics for this version in time",
                                )],
                                volatile: true,
                            });
                        }
                    }
                }
            }
            Diagnostics::PushUnversioned { settle } => {
                let since = view.session.last_change(path).unwrap_or_else(Instant::now);
                let until = (since + settle).max(Instant::now());
                tokio::select! {
                    () = tokio::time::sleep_until(until.into()) => {}
                    why = interruption(cx) => return Err(why.into()),
                }
                Ok(FileReport {
                    items: session
                        .published(path)
                        .map(|published| published.items)
                        .unwrap_or_default(),
                    gaps: vec![gap(
                        GapReason::Other,
                        path,
                        "the server publishes diagnostics without a version: these are the last it published",
                    )],
                    volatile: true,
                })
            }
        }
    }

    /// The answer `compute` gives on the view's current state, shared by identical calls on
    /// it, computed again on the newer state when a sync replaced it meanwhile, and shaped by
    /// `shape` from the page's start.
    async fn shared_answer<T, R, Fut>(
        &self,
        view: &Arc<View>,
        key: u64,
        page: Option<&PageRequest>,
        compute: impl Fn(Arc<ViewState>) -> Fut,
        shape: impl Fn(&View, &ViewState, &T, usize) -> R,
        whole_project: bool,
    ) -> SemanticResult<R>
    where
        T: Send + Sync + 'static,
        Fut: Future<Output = Result<Computed<T>, DomainError>>,
    {
        let mut state = view.current();
        let mut attempt = 0;
        loop {
            let start = match page {
                Some(page) => start_of(view, &state, key, page)?,
                None => 0,
            };
            let found = match shared(view, &state, key, compute(state.clone())).await {
                Ok(found) => found,
                Err(error) => match retry(view, &state, &error, &mut attempt) {
                    Some(next) => {
                        state = next;
                        continue;
                    }
                    None => return Err(error),
                },
            };
            let mut gaps = found.gaps.clone();
            if let Some(next) = moved(view, &state, &mut attempt, &mut gaps) {
                state = next;
                continue;
            }
            if whole_project {
                gaps.extend(Self::beyond_every(&state));
            }
            let value = shape(view, &state, &found.value, start);
            return Ok(self.answer(view, &state, gaps, value));
        }
    }

    async fn hover_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
    ) -> SemanticResult<Option<Hover>> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("hover", &at.path, at.offset));
        let (view_ref, at_ref) = (&view, &at);
        self.shared_answer(
            &view,
            key,
            None,
            |state| async move { find_hover(cx, view_ref, &state, at_ref).await },
            |_, _, found: &Option<Hover>, _| found.clone(),
            false,
        )
        .await
    }

    async fn implementations_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
        page: PageRequest,
    ) -> SemanticResult<Page<ResolvedLocation>> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("implementation", &at.path, at.offset));
        let (view_ref, at_ref) = (&view, &at);
        self.shared_answer(
            &view,
            key,
            Some(&page),
            |state| async move { find_implementations(cx, view_ref, &state, at_ref).await },
            |view, state, found: &Vec<ResolvedLocation>, start| {
                paged(view, state, key, found, start, page.limit)
            },
            true,
        )
        .await
    }

    async fn calls_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
        direction: CallDirection,
        page: PageRequest,
    ) -> SemanticResult<CallHierarchy> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let key = call_key(&("callHierarchy", &at.path, at.offset, direction));
        let (view_ref, at_ref) = (&view, &at);
        self.shared_answer(
            &view,
            key,
            Some(&page),
            |state| async move { find_calls(cx, view_ref, &state, at_ref, direction).await },
            |view, state, found: &(Option<CallItem>, Vec<Call>), start| CallHierarchy {
                item: found.0.clone(),
                calls: paged(view, state, key, &found.1, start, page.limit),
            },
            direction == CallDirection::Incoming,
        )
        .await
    }

    async fn rename_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
        new_name: String,
    ) -> SemanticResult<RenamePreview> {
        let view = self.view(id)?;
        let _raised = view.proc.raise(cx);
        let mut state = view.current();
        let mut attempt = 0;
        loop {
            self.refuse_rename_past_every(&state)?;
            let found =
                match find_rename(cx, self.server.as_ref(), &view, &state, &at, &new_name).await {
                    Ok(found) => found,
                    Err(error) => match retry(&view, &state, &error, &mut attempt) {
                        Some(next) => {
                            state = next;
                            continue;
                        }
                        None => return Err(error),
                    },
                };
            let mut gaps = found.gaps;
            if let Some(next) = moved(&view, &state, &mut attempt, &mut gaps) {
                state = next;
                continue;
            }
            return Ok(self.answer(&view, &state, gaps, found.value));
        }
    }
}

async fn find_definition(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
) -> Result<Computed<Vec<ResolvedLocation>>, DomainError> {
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    let (result, coverage) = view
        .call(
            cx,
            Operation::Definition,
            "textDocument/definition",
            json!({"textDocument": {"uri": view.session.uri(&at.path)}, "position": position}),
        )
        .await?;
    located(cx, view, state, &before, &result, coverage).await
}

async fn find_references(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
    include_declaration: bool,
) -> Result<Computed<Vec<ResolvedLocation>>, DomainError> {
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    let (result, coverage) = view
        .call(
            cx,
            Operation::References,
            "textDocument/references",
            json!({
                "textDocument": {"uri": view.session.uri(&at.path)},
                "position": position,
                "context": {"includeDeclaration": include_declaration},
            }),
        )
        .await?;
    located(cx, view, state, &before, &result, coverage).await
}

async fn find_rename(
    cx: &RequestContext,
    server: &dyn LspServer,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
    new_name: &str,
) -> Result<Computed<RenamePreview>, DomainError> {
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    // A file the rename moves that the server's answer leaves out.
    let mut moved = None;
    let mut coverage = Vec::new();
    let asked =
        server.file_moved_by_rename_request(&view.session.state.context(), &at.path, &position);
    if let Some(request) = asked {
        let (answer, gaps) = view
            .call(
                cx,
                Operation::PrepareRename,
                &request.method,
                request.params,
            )
            .await?;
        coverage.extend(gaps);
        moved = server.file_moved_by_rename(&answer, new_name);
    }
    server
        .check_new_name(new_name, moved.as_ref())
        .map_err(DomainError::InvalidArgument)?;
    let (mut edit, gaps) = view
        .call(
            cx,
            Operation::PrepareRename,
            "textDocument/rename",
            json!({
                "textDocument": {"uri": view.session.uri(&at.path)},
                "position": position,
                "newName": new_name,
            }),
        )
        .await?;
    coverage.extend(gaps);
    if edit.is_null() {
        return Err(DomainError::InvalidArgument(
            "the server found nothing to rename at that position".into(),
        ));
    }
    if let Some(MovedFile { from, to }) = moved {
        let rename = json!({"kind": "rename", "oldUri": file_uri(&from), "newUri": file_uri(&to)});
        match edit
            .get_mut("documentChanges")
            .and_then(Value::as_array_mut)
        {
            Some(changes) => changes.push(rename),
            None => edit["documentChanges"] = json!([rename]),
        }
    }
    let operations = blocking(|| view.operations(cx, state, &edit))?;
    Ok(computed(
        view,
        &before,
        RenamePreview { operations },
        coverage,
        true,
    ))
}

/// Refuses an operation the server did not say it answers, before anything is sent.
async fn offered(
    cx: &RequestContext,
    view: &View,
    operation: Operation,
    provider: &str,
    method: &str,
) -> Result<(), DomainError> {
    let offers = tokio::select! {
        offers = view.session.offers(provider, method) => offers,
        why = interruption(cx) => return Err(why.into()),
    };
    if offers {
        return Ok(());
    }
    Err(DomainError::Unavailable {
        operation,
        reason: format!("{} does not offer {method}", view.session.server_info.0),
    })
}

async fn find_hover(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
) -> Result<Computed<Option<Hover>>, DomainError> {
    offered(
        cx,
        view,
        Operation::Hover,
        "hoverProvider",
        "textDocument/hover",
    )
    .await?;
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    let uri = view.session.uri(&at.path);
    let (result, coverage) = view
        .call(
            cx,
            Operation::Hover,
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position}),
        )
        .await?;
    let (signature, documentation) = hover_parts(result.get("contents").unwrap_or(&Value::Null));
    let said = signature.is_some() || documentation.is_some();
    let mut gaps = Vec::new();
    let range = match result.get("range") {
        Some(range) if said => blocking(|| {
            view.locate_each(
                cx,
                state,
                &[(uri.as_str(), range)],
                &HashMap::new(),
                &mut gaps,
            )
        })?
        .pop()
        .flatten(),
        _ => None,
    };
    let hover = said.then_some(Hover {
        signature,
        documentation,
        range,
    });
    let volatile = !gaps.is_empty();
    gaps.extend(coverage);
    Ok(computed(view, &before, hover, gaps, volatile))
}

async fn find_implementations(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
) -> Result<Computed<Vec<ResolvedLocation>>, DomainError> {
    offered(
        cx,
        view,
        Operation::Implementations,
        "implementationProvider",
        "textDocument/implementation",
    )
    .await?;
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    let (result, coverage) = view
        .call(
            cx,
            Operation::Implementations,
            "textDocument/implementation",
            json!({"textDocument": {"uri": view.session.uri(&at.path)}, "position": position}),
        )
        .await?;
    located(cx, view, state, &before, &result, coverage).await
}

/// The function at `at`, prepared by the server, and its calls in `direction`, each call's
/// sites in order. A server that prepares several functions at one position answers for the
/// first, with a gap naming how many it prepared.
async fn find_calls(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    at: &SourcePosition,
    direction: CallDirection,
) -> Result<Computed<(Option<CallItem>, Vec<Call>)>, DomainError> {
    let operation = Operation::CallHierarchy;
    offered(
        cx,
        view,
        operation,
        "callHierarchyProvider",
        "textDocument/prepareCallHierarchy",
    )
    .await?;
    let before = view.session.mark();
    let (text, position) = blocking(|| view.position(cx, state, at))?;
    let _open = view.hold(state, &at.path, &text, false)?;
    let (prepared, mut coverage) = view
        .call(
            cx,
            operation,
            "textDocument/prepareCallHierarchy",
            json!({"textDocument": {"uri": view.session.uri(&at.path)}, "position": position}),
        )
        .await?;
    let prepared = match prepared {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        single => vec![single],
    };
    let Some(item) = prepared.first() else {
        return Ok(computed(view, &before, (None, Vec::new()), coverage, false));
    };
    if prepared.len() > 1 {
        coverage.push(CoverageGap {
            reason: GapReason::Other,
            path: Some(at.path.clone()),
            detail: format!(
                "the server found {} functions at this position; these are the calls of the first, {}",
                prepared.len(),
                item.get("name").and_then(Value::as_str).unwrap_or_default()
            ),
        });
    }
    let (method, other) = match direction {
        CallDirection::Incoming => ("callHierarchy/incomingCalls", "from"),
        CallDirection::Outgoing => ("callHierarchy/outgoingCalls", "to"),
    };
    let (answer, more) = view
        .call(cx, operation, method, json!({"item": item}))
        .await?;
    coverage.extend(more);
    let calls: Vec<&Value> = answer.as_array().into_iter().flatten().collect();
    let sites_of = |call: &Value| -> Vec<Value> {
        call.get("fromRanges")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    // Every place in one list, so each file is read once: the function's name, then each
    // call's other end and its sites, which are in the caller.
    let name_of = |item: &Value| {
        (
            item.get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            item.get("selectionRange").cloned().unwrap_or(Value::Null),
        )
    };
    let mut places = vec![name_of(item)];
    for call in &calls {
        let end = name_of(call.get(other).unwrap_or(&Value::Null));
        let caller = match direction {
            CallDirection::Incoming => end.0.clone(),
            CallDirection::Outgoing => places[0].0.clone(),
        };
        places.push(end);
        places.extend(
            sites_of(call)
                .into_iter()
                .map(|range| (caller.clone(), range)),
        );
    }
    let listed = Value::Array(
        places
            .iter()
            .map(|(uri, range)| json!({"uri": uri, "range": range}))
            .collect(),
    );
    let mut gaps = Vec::new();
    let generated = generated_documents(cx, view, state, &listed, &mut gaps).await?;
    let items: Vec<(&str, &Value)> = places
        .iter()
        .map(|(uri, range)| (uri.as_str(), range))
        .collect();
    let mut located =
        blocking(|| view.locate_each(cx, state, &items, &generated, &mut gaps))?.into_iter();
    let call_item = |value: &Value, location: Option<ResolvedLocation>| {
        location.map(|location| CallItem {
            name: value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            kind: symbol_kind(value.get("kind").and_then(Value::as_u64)),
            detail: value
                .get("detail")
                .and_then(Value::as_str)
                .filter(|detail| !detail.is_empty())
                .map(str::to_owned),
            location,
        })
    };
    let asked = call_item(item, located.next().flatten());
    let mut found = Vec::new();
    for call in &calls {
        let end = call_item(
            call.get(other).unwrap_or(&Value::Null),
            located.next().flatten(),
        );
        let count = sites_of(call).len();
        let mut sites: Vec<ResolvedLocation> = located.by_ref().take(count).flatten().collect();
        sites.sort_by(location_order);
        sites.dedup();
        if let Some(item) = end {
            found.push(Call { item, sites });
        }
    }
    found.sort_by(|a, b| location_order(&a.item.location, &b.item.location));
    let volatile = !gaps.is_empty();
    gaps.extend(coverage);
    Ok(computed(view, &before, (asked, found), gaps, volatile))
}

/// The locations of a definition or references result, with the gaps the server reported
/// for it and those resolving them found.
async fn located(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    before: &(Readiness, u64),
    result: &Value,
    coverage: Vec<CoverageGap>,
) -> Result<Computed<Vec<ResolvedLocation>>, DomainError> {
    let mut gaps = Vec::new();
    let generated = generated_documents(cx, view, state, result, &mut gaps).await?;
    let mut locations = blocking(|| view.locations(cx, state, result, &generated, &mut gaps))?;
    locations.sort_by(location_order);
    locations.dedup();
    // Gaps found here come from reading the disk, from the checkout having moved, or from a
    // generated document's text the server did not give, all of which depend on when the
    // call was made, so a partial answer is not kept. The server's own gaps belong to the
    // state, as its answer does.
    let volatile = !gaps.is_empty();
    gaps.extend(coverage);
    Ok(computed(view, before, locations, gaps, volatile))
}

/// The generated documents a result names, by URI, each with its text, read once.
/// A document whose URI does not decode, whose project is outside the view, or whose text
/// the server does not give is left out with a gap.
async fn generated_documents(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    result: &Value,
    gaps: &mut Vec<CoverageGap>,
) -> Result<HashMap<String, (GeneratedDocument, Arc<Text>)>, DomainError> {
    let mut found = HashMap::new();
    if !view.generated_documents() {
        return Ok(found);
    }
    let mut seen = HashSet::new();
    for (uri, _) in location_items(result) {
        if !uri.starts_with(GENERATED) || !seen.insert(uri) {
            continue;
        }
        let Some(parts) = GeneratedUri::decode(uri) else {
            gaps.push(CoverageGap {
                reason: GapReason::Other,
                path: None,
                detail: format!(
                    "the server named a generated document with a malformed URI: {uri}"
                ),
            });
            continue;
        };
        let ResolvedFile::Workspace(project) = view.session.paths().resolve(&parts.project) else {
            gaps.push(CoverageGap {
                reason: GapReason::Other,
                path: None,
                detail: format!(
                    "a document generated in {}, outside the view",
                    parts.project.display()
                ),
            });
            continue;
        };
        let document = GeneratedDocument {
            project,
            generator: parts.generator,
            hint_name: parts.hint_name,
        };
        match generated_text(cx, view, state, &document, uri).await {
            Ok(text) => {
                found.insert(uri.to_owned(), (document, text));
            }
            Err(error) if cx.interruption().is_some() => return Err(error),
            Err(error) => gaps.push(gap(
                GapReason::Other,
                &document.project,
                &format!(
                    "the text of the generated document {} could not be read: {error}",
                    document.hint_name
                ),
            )),
        }
    }
    Ok(found)
}

/// A generated document's text as of `state`, from `crosscut/generatedText` at `uri`. One
/// request per document per state: calls on the same state share it.
async fn generated_text(
    cx: &RequestContext,
    view: &View,
    state: &Arc<ViewState>,
    document: &GeneratedDocument,
    uri: &str,
) -> Result<Arc<Text>, DomainError> {
    let key = call_key(&("crosscut/generatedText", document));
    let found = shared(view, state, key, async {
        let (result, _) = view
            .call(
                cx,
                Operation::Definition,
                "crosscut/generatedText",
                json!({"uri": uri}),
            )
            .await?;
        let text = result
            .get("text")
            .and_then(Value::as_str)
            .and_then(|text| Text::new(text.as_bytes()))
            .ok_or_else(|| {
                DomainError::Internal(
                    "the server answered crosscut/generatedText without a text".into(),
                )
            })?;
        Ok(Computed {
            value: Arc::new(text),
            gaps: Vec::new(),
            keep: true,
        })
    })
    .await?;
    Ok(found.value.clone())
}

/// A computed result, with a gap unless the server was ready throughout: from `before`,
/// read as the computation began, to now. A server that finished loading while it answered
/// may have answered from a partial load.
fn computed<T>(
    view: &View,
    before: &(Readiness, u64),
    value: T,
    mut gaps: Vec<CoverageGap>,
    volatile: bool,
) -> Computed<T> {
    let after = view.session.mark();
    let loading = if before.0 == Readiness::Ready && after == *before {
        None
    } else {
        Some(CoverageGap {
            reason: GapReason::BackendLoading,
            path: None,
            detail: match &after.0 {
                Readiness::Ready => {
                    "the language server finished loading while this was computed".into()
                }
                other => format!("the language server is {other:?}"),
            },
        })
    };
    let keep = loading.is_none() && !volatile;
    gaps.extend(loading);
    Computed { value, gaps, keep }
}

/// The result of the call `key` on `state`: one already computed or being computed, or
/// `compute`. Concurrent identical calls make one server request, and later pages reuse it.
/// A failed or abandoned computation is not shared: the next waiter computes again.
async fn shared<T: Send + Sync + 'static>(
    view: &View,
    state: &Arc<ViewState>,
    key: u64,
    compute: impl Future<Output = Result<Computed<T>, DomainError>>,
) -> Result<Arc<Computed<T>>, DomainError> {
    let cell = view.cell(key, state);
    let value = cell
        .get_or_try_init(|| async move { compute.await.map(|c| Arc::new(c) as Shared) })
        .await?
        .clone();
    let value = value
        .downcast::<Computed<T>>()
        .map_err(|_| DomainError::Internal("two kinds of call share a cache key".into()))?;
    if !value.keep {
        view.forget(key, &cell);
    }
    Ok(value)
}

/// The state to compute again from, when a computation on `state` failed with `Busy` after a
/// sync replaced it: a request on a replaced state shows the server nothing, and a file's
/// bytes may have moved on since. Any other failure, and `Busy` on the current state, stands.
fn retry(
    view: &View,
    state: &Arc<ViewState>,
    error: &DomainError,
    attempt: &mut u32,
) -> Option<Arc<ViewState>> {
    if !matches!(error, DomainError::Busy(_) | DomainError::Superseded(_)) || view.is_current(state)
    {
        return None;
    }
    *attempt += 1;
    (*attempt < STATE_ATTEMPTS).then(|| view.current())
}

/// The state to compute again from, when a sync replaced `state` while an answer was
/// computed from it. After the last attempt the answer stands, with a gap.
fn moved(
    view: &View,
    state: &Arc<ViewState>,
    attempt: &mut u32,
    gaps: &mut Vec<CoverageGap>,
) -> Option<Arc<ViewState>> {
    if view.is_current(state) {
        return None;
    }
    *attempt += 1;
    if *attempt < STATE_ATTEMPTS {
        return Some(view.current());
    }
    gaps.push(CoverageGap {
        reason: GapReason::Other,
        path: None,
        detail: "the view moved to newer revisions while this was computed, so the server may have answered from newer text".into(),
    });
    None
}

/// Runs blocking work without stalling the runtime's other tasks where the runtime allows.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// Keeps what the view showed for an unchanged difference.
fn carry(previous: &ViewState, next: &mut ViewState, path: &WorkspacePath) {
    if let Some(text) = previous.texts.get(path) {
        next.texts.insert(path.clone(), text.clone());
    }
    if let Some(gap) = previous.unsent.get(path) {
        next.unsent.insert(path.clone(), gap.clone());
    }
    if previous.deleted_by_event.contains(path) {
        next.deleted_by_event.insert(path.clone());
    }
}

/// Ends a view's session: a polite shutdown within the server's grace, then the socket or
/// the process.
async fn end_view(view: Arc<View>, grace: Duration) {
    view.closing.store(true, Ordering::SeqCst);
    let cx = RequestContext {
        deadline: Some(Instant::now() + grace),
        ..RequestContext::background()
    };
    if view.session.connection.closed_reason().is_none() {
        let _ = view
            .session
            .connection
            .request(&cx, "shutdown", Value::Null)
            .await;
        view.session.connection.notify("exit", Value::Null);
        // The server ends the session on `exit`; the socket is closed only after, or
        // when it takes longer than the grace period, so `exit` is not lost unsent.
        let _ = tokio::time::timeout(grace, view.session.connection.closed()).await;
    }
    if let Some(socket) = &view.socket {
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
    if view.owns_process {
        let _ = tokio::time::timeout(grace, view.proc.exited()).await;
        view.proc.process.kill();
    }
}

fn base_root(view: &View) -> Option<PathBuf> {
    match &view.source {
        ViewSource::Base(checkout) => Some(checkout.root().to_path_buf()),
        ViewSource::Own(_) => None,
    }
}

/// Refuses a snapshot of another workspace or checkout than the view's.
fn check_snapshot(spec: &ViewSpec, snapshot: &dyn Snapshot) -> Result<(), DomainError> {
    let revision = snapshot.revision();
    if revision.workspace_id != spec.workspace || snapshot.root() != spec.root {
        return Err(DomainError::Internal(format!(
            "a snapshot of workspace {:?} at {} for a view of workspace {:?} at {}",
            revision.workspace_id,
            snapshot.root().display(),
            spec.workspace,
            spec.root.display()
        )));
    }
    Ok(())
}

fn check_base(
    server: &dyn LspServer,
    spec: &ViewSpec,
    snapshot: &dyn Snapshot,
    checkout: &dyn crosscut_contracts::host::BaseCheckout,
) -> Result<(), DomainError> {
    if !server.accepts_base_checkout() {
        return Err(DomainError::Internal(
            "this language server reads only its views' own checkouts".into(),
        ));
    }
    let Some(base) = &spec.base else {
        return Err(DomainError::Internal(
            "a base checkout for a view with no base".into(),
        ));
    };
    if base.inputs_changed {
        return Err(DomainError::Internal(
            "a base checkout for a view whose semantic inputs differ from its base".into(),
        ));
    }
    let snapshot_base = snapshot.base();
    let matches = checkout.repository() == spec.repository
        && checkout.tree() == &base.tree
        && checkout.conversion() == base.conversion
        && snapshot_base.as_ref().is_some_and(|b| {
            b.tree.as_ref() == Some(&base.tree) && b.conversion == base.conversion
        });
    if !matches {
        return Err(DomainError::Internal(
            "the base checkout is of another repository, tree or conversion than the view".into(),
        ));
    }
    Ok(())
}

/// Every difference of a snapshot from its base, keyed by path.
fn all_differences(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
) -> Result<HashMap<WorkspacePath, FileChange>, DomainError> {
    let mut out = HashMap::new();
    let mut after: Option<WorkspacePath> = None;
    loop {
        let page = snapshot
            .differences(cx, after.as_ref(), BATCH_LIMIT as u32)
            .map_err(snapshot_error)?;
        let Some(last) = page.last() else { break };
        after = Some(changed_path(last).clone());
        for change in page {
            out.insert(changed_path(&change).clone(), change);
        }
    }
    Ok(out)
}

/// Differences in path order, so the server sees them the same way on every run.
fn in_path_order(differences: &HashMap<WorkspacePath, FileChange>) -> Vec<&FileChange> {
    let mut changes: Vec<&FileChange> = differences.values().collect();
    changes.sort_by(|a, b| changed_path(a).as_str().cmp(changed_path(b).as_str()));
    changes
}

fn changed_path(change: &FileChange) -> &WorkspacePath {
    match change {
        FileChange::Upsert(entry) => &entry.path,
        FileChange::Remove(path) => path,
    }
}

pub(crate) fn snapshot_error(error: SnapshotError) -> DomainError {
    match error {
        SnapshotError::Interrupted(why) => why.into(),
        SnapshotError::Store(error) => error.into(),
        SnapshotError::NotInRevision(path) => {
            DomainError::InvalidArgument(format!("{} is not in the view's revision", path.as_str()))
        }
        SnapshotError::Superseded(path) => superseded(&path),
        SnapshotError::Io(detail) => DomainError::Io(detail),
    }
}

/// The revision's bytes of a file are gone from its checkout. A newer revision is on its way,
/// and retrying on it succeeds.
pub(crate) fn superseded(path: &WorkspacePath) -> DomainError {
    DomainError::Superseded(path.as_str().to_owned())
}

pub(crate) fn gap(reason: GapReason, path: &WorkspacePath, detail: &str) -> CoverageGap {
    CoverageGap {
        reason,
        path: Some(path.clone()),
        detail: detail.to_owned(),
    }
}

pub(crate) fn describe(error: &CallError) -> String {
    match error {
        CallError::Interrupted(why) => format!("{why:?}"),
        CallError::Closed(reason) => reason.clone(),
        CallError::Server(error) => {
            format!("the server answered {}: {}", error.code, error.message)
        }
    }
}

fn location_order(a: &ResolvedLocation, b: &ResolvedLocation) -> std::cmp::Ordering {
    let key = |l: &ResolvedLocation| -> (u8, String, String, String) {
        match &l.file {
            ResolvedFile::Workspace(path) => {
                (0, path.as_str().to_owned(), String::new(), String::new())
            }
            ResolvedFile::External(path) => (
                1,
                path.to_string_lossy().into_owned(),
                String::new(),
                String::new(),
            ),
            ResolvedFile::Generated(document) => (
                2,
                document.project.as_str().to_owned(),
                document.generator.clone(),
                document.hint_name.clone(),
            ),
        }
    };
    key(a)
        .cmp(&key(b))
        .then(a.range.start.cmp(&b.range.start))
        .then(a.range.end.cmp(&b.range.end))
}

fn call_key(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Where a page starts: the cursor's position, if it was issued for this view, revision and
/// call.
fn start_of(
    view: &View,
    state: &ViewState,
    call: u64,
    page: &PageRequest,
) -> Result<usize, DomainError> {
    let Some(cursor) = &page.after else {
        return Ok(0);
    };
    let current = state.snapshot.revision();
    if cursor.revision != current {
        return Err(DomainError::RevisionExpired {
            requested: cursor.revision,
            current,
        });
    }
    let mut parts = cursor.token.split(':');
    let (Some(owner), Some(key), Some(index), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(DomainError::InvalidArgument("a malformed cursor".into()));
    };
    if owner != view.id.0.to_string() || key != format!("{call:016x}") {
        return Err(DomainError::InvalidArgument(
            "the cursor was issued for another call".into(),
        ));
    }
    index
        .parse()
        .map_err(|_| DomainError::InvalidArgument("a malformed cursor".into()))
}

fn paged<T: Clone>(
    view: &View,
    state: &ViewState,
    call: u64,
    items: &[T],
    start: usize,
    limit: u32,
) -> Page<T> {
    let limit = (limit as usize).max(1);
    let page: Vec<T> = items.iter().skip(start).take(limit).cloned().collect();
    let end = start + page.len();
    Page {
        items: page,
        next: (end < items.len()).then(|| Cursor {
            revision: state.snapshot.revision(),
            token: format!("{}:{call:016x}:{end}", view.id.0),
        }),
    }
}

/// A loopback port free at the moment of asking. Another process can take it before the
/// server binds it; the daemon start retries on a fresh one when that happens.
fn reserve_port() -> Result<u16, DomainError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|error| DomainError::Io(format!("no loopback port: {error}")))?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| DomainError::Io(error.to_string()))
}

/// Reads a stream to its end, keeping its last bytes.
fn drain(mut stream: Box<dyn Read + Send>, tail: Arc<Mutex<VecDeque<u8>>>, done: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("language server stderr".into())
        .spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => {
                        done.store(true, Ordering::SeqCst);
                        return;
                    }
                    Ok(n) => {
                        let mut tail = tail.lock().unwrap();
                        tail.extend(&buffer[..n]);
                        while tail.len() > STDERR_TAIL {
                            tail.pop_front();
                        }
                    }
                }
            }
        });
}

impl SemanticWorker for LspWorker {
    fn policy(&self) -> WorkerPolicy {
        self.server.policy()
    }

    fn open_view<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
        source: ViewSource,
    ) -> BoxFuture<'a, Result<ViewId, DomainError>> {
        Box::pin(self.open(cx, spec, snapshot, source))
    }

    fn sync_view<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        delta: RevisionDelta,
        snapshot: Arc<dyn Snapshot>,
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(self.sync(cx, view, delta, snapshot))
    }

    fn close_view(&self, view: ViewId) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let removed = self.views.lock().unwrap().open.remove(&view);
            if let Some(view) = removed {
                end_view(view, self.server.shutdown_grace()).await;
            }
        })
    }

    fn readiness(&self, view: ViewId) -> Readiness {
        match self.view(view) {
            Ok(view) => view.session.readiness(),
            Err(_) => Readiness::Failed {
                reason: format!("this worker has no view {}", view.0),
            },
        }
    }

    fn definition<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Vec<ResolvedLocation>>> {
        Box::pin(self.definition_of(cx, view, at))
    }

    fn references<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        include_declaration: bool,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>> {
        Box::pin(self.references_of(cx, view, at, include_declaration, page))
    }

    fn diagnostics<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        scope: DiagnosticScope,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<DiagnosticReport>> {
        Box::pin(self.diagnostics_of(cx, view, scope, page))
    }

    fn prepare_rename<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        new_name: String,
    ) -> BoxFuture<'a, SemanticResult<RenamePreview>> {
        Box::pin(self.rename_of(cx, view, at, new_name))
    }

    fn hover<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Option<Hover>>> {
        Box::pin(self.hover_of(cx, view, at))
    }

    fn implementations<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>> {
        Box::pin(self.implementations_of(cx, view, at, page))
    }

    fn call_hierarchy<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        direction: CallDirection,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<CallHierarchy>> {
        Box::pin(self.calls_of(cx, view, at, direction, page))
    }

    /// Checks the revision first, so a stale range is refused whatever the server offers,
    /// and again after the server answers, so text from a newer revision is never returned.
    fn generated_text<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        document: &'a GeneratedDocument,
        revision: WorkspaceRevision,
    ) -> BoxFuture<'a, SemanticResult<String>> {
        Box::pin(async move {
            let view = self.view(view)?;
            let state = view.current();
            let expired = |current: WorkspaceRevision| DomainError::RevisionExpired {
                requested: revision,
                current,
            };
            if revision != state.snapshot.revision() {
                return Err(expired(state.snapshot.revision()));
            }
            if !view.generated_documents() {
                return Err(DomainError::Unavailable {
                    operation: Operation::Definition,
                    reason: "the server produces no generated documents".into(),
                });
            }
            let _raised = view.proc.raise(cx);
            let uri = GeneratedUri {
                project: view.session.paths().server_path(&document.project),
                generator: document.generator.clone(),
                hint_name: document.hint_name.clone(),
            }
            .encode();
            let text = generated_text(cx, &view, &state, document, &uri).await?;
            if !view.is_current(&state) {
                return Err(expired(view.current().snapshot.revision()));
            }
            Ok(self.answer(&view, &state, Vec::new(), text.whole()))
        })
    }

    fn stopped(&self) -> BoxFuture<'_, String> {
        let mut receiver = self.stopped.subscribe();
        Box::pin(async move {
            match receiver.wait_for(Option::is_some).await {
                Ok(reason) => reason.clone().unwrap_or_default(),
                Err(_) => "the worker was dropped".into(),
            }
        })
    }

    /// Ends every view at once, each within the server's grace, then the daemon.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shutting_down.store(true, Ordering::SeqCst);
            let views: Vec<Arc<View>> = self
                .views
                .lock()
                .unwrap()
                .open
                .drain()
                .map(|(_, v)| v)
                .collect();
            let grace = self.server.shutdown_grace();
            let mut ending = tokio::task::JoinSet::new();
            for view in views {
                ending.spawn(end_view(view, grace));
            }
            while ending.join_next().await.is_some() {}
            if let Some(daemon) = self.daemon.lock().await.take() {
                daemon.proc.process.kill();
            }
        })
    }
}

/// Adds the files `named` accepts after `after`, in path order, to `set` until it keeps
/// `limit`. With `count`, lists to the end, counting each into `set.total`.
fn fill_every(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    named: &dyn Fn(&WorkspacePath) -> bool,
    mut after: Option<WorkspacePath>,
    set: &mut Every,
    limit: usize,
    count: bool,
) -> Result<(), DomainError> {
    loop {
        let page = snapshot
            .entries(cx, None, after.as_ref(), EVERY_PAGE)
            .map_err(snapshot_error)?;
        for entry in page.iter().filter(|entry| named(&entry.path)) {
            if count {
                set.total += 1;
            }
            if set.kept.len() < limit {
                set.kept.insert(entry.path.clone());
            } else if !count {
                return Ok(());
            }
        }
        match page.last() {
            Some(last) if page.len() == EVERY_PAGE as usize => after = Some(last.path.clone()),
            _ => return Ok(()),
        }
    }
}
