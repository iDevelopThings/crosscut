//! The generic worker: runs any [`LspServer`] description as a [`SemanticWorker`].
//!
//! Futures it returns must be polled inside a Tokio runtime with time enabled.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::Operation;
use crosscut_contracts::edit::{FileOperation, TextEdit};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest, Provenance, ProviderInfo,
};
use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams, RequestContext, WorkClass,
};
use crosscut_contracts::revision::{FileChange, RevisionDelta, Snapshot, SnapshotError};
use crosscut_contracts::semantic::{
    Diagnostic, DiagnosticReport, DiagnosticScope, PathMap, Readiness, RenamePreview, ResolvedFile,
    ResolvedLocation, SemanticResult, SemanticWorker, Severity, ViewId, ViewSource, ViewSpec,
    WorkerPolicy,
};
use crosscut_contracts::source::{ContentId, SourcePosition, WorkspacePath};
use crosscut_contracts::store::BATCH_LIMIT;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::{RwLock, watch};

use crate::jsonrpc::{CallError, Connection, interruption};
use crate::session::{Session, SessionState};
use crate::text::Text;
use crate::uri::uri_path;
use crate::{ArgPart, DeletedFile, Diagnostics, Listen, LspServer, Sessions};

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

/// Stderr kept for failure reasons.
const STDERR_TAIL: usize = 4096;

/// A server process the worker started.
struct Proc {
    process: Arc<dyn ManagedProcess>,
    /// Interactive requests in flight. The tree runs `Interactive` while any is.
    interactive: Mutex<usize>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    /// Set once stderr has been read to its end.
    stderr_done: Arc<AtomicBool>,
}

impl Proc {
    fn describe(&self, reason: &str) -> String {
        let code = self.process.try_exit_code().map_or_else(
            || "still running".to_owned(),
            |code| format!("exit code {code}"),
        );
        let tail = self.stderr.lock().unwrap();
        let (a, b) = tail.as_slices();
        let text = String::from_utf8_lossy(&[a, b].concat()).trim().to_owned();
        if text.is_empty() {
            format!("the language server stopped ({code}): {reason}")
        } else {
            format!("the language server stopped ({code}): {reason}; stderr: {text}")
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

/// A document the session has open.
struct Doc {
    version: i64,
    text: Arc<Text>,
    /// Open for the view's lifetime: an overlay file, a deleted file shown as a document, or
    /// the document opened so the server loads the project.
    persistent: bool,
    /// Requests holding a temporary document open.
    holders: usize,
}

struct ViewState {
    snapshot: Arc<dyn Snapshot>,
    /// For a view reading a base checkout: every file in which it differs from the base.
    differences: HashMap<WorkspacePath, FileChange>,
    /// Base files the server was told are deleted with a watched-file event.
    deleted_by_event: HashSet<WorkspacePath>,
    /// Overlay files that could not be shown to the server, with why.
    unsent: Vec<CoverageGap>,
}

struct View {
    id: ViewId,
    spec: ViewSpec,
    source: ViewSource,
    session: Session,
    /// The process this view's session runs in: its own, or the worker's daemon.
    proc: Arc<Proc>,
    /// Set for a daemon session, to end the socket on close.
    socket: Option<TcpStream>,
    owns_process: bool,
    closing: Arc<AtomicBool>,
    state: RwLock<ViewState>,
    docs: Mutex<HashMap<WorkspacePath, Doc>>,
    next_version: AtomicI64,
}

struct Daemon {
    proc: Arc<Proc>,
    port: u16,
    /// Set once it has served a session. A daemon that exits before then failed to start,
    /// which the start retries; one that exits after stops the worker.
    served: Arc<AtomicBool>,
}

pub struct LspWorker {
    server: Arc<dyn LspServer>,
    host: Arc<dyn ProcessHost>,
    config: WorkerConfig,
    views: Mutex<HashMap<ViewId, Arc<View>>>,
    next_view: AtomicU64,
    next_log: AtomicU64,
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
            next_log: AtomicU64::new(1),
            daemon: tokio::sync::Mutex::new(None),
            stopped: Arc::new(watch::channel(None).0),
            shutting_down: Arc::new(AtomicBool::new(false)),
        })
    }

    fn view(&self, id: ViewId) -> Result<Arc<View>, DomainError> {
        self.views.lock().unwrap().get(&id).cloned().ok_or_else(|| {
            DomainError::InvalidArgument(format!("this worker has no view {}", id.0))
        })
    }

    /// Starts one server process, its arguments resolved for `root` and `port`.
    async fn spawn(
        &self,
        cx: &RequestContext,
        root: &Path,
        port: Option<u16>,
        working_directory: Option<PathBuf>,
    ) -> Result<(Arc<Proc>, ProcessStreams), DomainError> {
        let launch = self.server.launch();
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
                        let n = self.next_log.fetch_add(1, Ordering::Relaxed);
                        let dir = self
                            .config
                            .log_root
                            .join(format!("{language}-{}-{n}", std::process::id()));
                        std::fs::create_dir_all(&dir)
                            .map_err(|error| DomainError::Io(error.to_string()))?;
                        text.push_str(&dir.to_string_lossy());
                    }
                    ArgPart::ServerRoot => text.push_str(&root.to_string_lossy()),
                }
            }
            args.push(text);
        }
        let spec = ProcessSpec {
            label: format!("{language} language server"),
            program: launch.program,
            args,
            working_directory,
            environment: launch.environment,
            expected_bytes: launch.expected_bytes,
            cpu: CpuClass::Background,
        };
        let process = self.host.spawn(cx, spec).await?;
        let streams = process.take_streams().ok_or_else(|| {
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
    async fn daemon(&self, cx: &RequestContext) -> Result<Arc<Daemon>, DomainError> {
        let mut slot = self.daemon.lock().await;
        if let Some(daemon) = slot.as_ref()
            && daemon.proc.process.try_exit_code().is_none()
        {
            return Ok(daemon.clone());
        }
        let port = reserve_port()?;
        let (proc, streams) = self
            .spawn(cx, &self.config.log_root, Some(port), None)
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
            .map_err(|error| DomainError::Internal(error.to_string()))?;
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
    ) -> Result<(Session, Arc<Proc>, TcpStream), DomainError> {
        let mut last = String::new();
        for _ in 0..DAEMON_ATTEMPTS {
            let daemon = self.daemon(cx).await?;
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
                if let Ok(stream) = TcpStream::connect_timeout(&address, Duration::from_millis(100))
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
                        return Ok((session, daemon.proc.clone(), closer));
                    }
                    Err(CallError::Interrupted(why)) => {
                        let _ = closer.shutdown(std::net::Shutdown::Both);
                        return Err(why.into());
                    }
                    Err(error) => {
                        let _ = closer.shutdown(std::net::Shutdown::Both);
                        if daemon.proc.process.try_exit_code().is_none() {
                            return Err(DomainError::Internal(daemon.proc.describe(&describe(&error))));
                        }
                        last = daemon.proc.describe(&describe(&error));
                    }
                },
                () = daemon.proc.exited() => {
                    // Whatever answered the connection was not the server, which has exited.
                    let _ = closer.shutdown(std::net::Shutdown::Both);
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
        let policy = self.server.policy();
        if self.views.lock().unwrap().len() >= policy.max_views as usize {
            return Err(DomainError::Internal(format!(
                "the worker already holds its {} views",
                policy.max_views
            )));
        }
        let server_root = match &source {
            ViewSource::Own => spec.root.clone(),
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
        let paths = PathMap::new(server_root.clone());
        let state = SessionState::new(self.server.clone(), spec.clone(), paths);
        let (session, proc, socket, owns_process) = match self.server.sessions() {
            Sessions::ProcessPerView => {
                let (proc, streams) = self
                    .spawn(cx, &server_root, None, Some(server_root.clone()))
                    .await?;
                let connection = Connection::start(
                    "language server",
                    streams.stdout,
                    streams.stdin,
                    state.clone(),
                )
                .map_err(|error| DomainError::Internal(error.to_string()))?;
                match Session::initialize(cx, connection, state.clone()).await {
                    Ok(session) => (session, proc, None, true),
                    Err(error) => {
                        proc.process.kill();
                        return Err(match error {
                            CallError::Interrupted(why) => why.into(),
                            other => DomainError::Internal(proc.describe(&describe(&other))),
                        });
                    }
                }
            }
            Sessions::ListeningDaemon(Listen::LoopbackTcp) => {
                let (session, proc, socket) = self.connect_daemon(cx, &state).await?;
                (session, proc, Some(socket), false)
            }
        };
        let id = ViewId(self.next_view.fetch_add(1, Ordering::Relaxed));
        let view = Arc::new(View {
            id,
            spec,
            source,
            session,
            proc,
            socket,
            owns_process,
            closing: Arc::new(AtomicBool::new(false)),
            state: RwLock::new(ViewState {
                snapshot,
                differences: HashMap::new(),
                deleted_by_event: HashSet::new(),
                unsent: Vec::new(),
            }),
            docs: Mutex::default(),
            next_version: AtomicI64::new(1),
        });
        if let Err(error) = self.load_documents(cx, &view).await {
            self.end_view(&view).await;
            return Err(error);
        }
        if owns_process {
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
        self.views.lock().unwrap().insert(id, view);
        Ok(id)
    }

    /// Shows a new view's documents to the server: its differences from a base checkout,
    /// and in any case one document, so a server that loads only on an open does.
    async fn load_documents(
        &self,
        cx: &RequestContext,
        view: &Arc<View>,
    ) -> Result<(), DomainError> {
        let mut state = view.state.write().await;
        if let ViewSource::Base(_) = view.source {
            let differences = all_differences(cx, state.snapshot.as_ref())?;
            let mut unsent = Vec::new();
            for change in in_path_order(&differences) {
                if let Some(gap) = self.show_difference(cx, view, &state, change, None)? {
                    unsent.push(gap);
                }
            }
            state.differences = differences;
            state.unsent = unsent;
            state.deleted_by_event = self.deleted_by_event(view, &state);
        }
        if view.docs.lock().unwrap().is_empty()
            && let Some((path, text)) = self.first_document(cx, view, &state)?
        {
            view.open_doc(&path, text, true);
        }
        Ok(())
    }

    fn deleted_by_event(&self, _view: &View, state: &ViewState) -> HashSet<WorkspacePath> {
        if self.server.deleted_file() != DeletedFile::WatchedFileDeleted {
            return HashSet::new();
        }
        state
            .differences
            .values()
            .filter_map(|change| match change {
                FileChange::Remove(path) => Some(path.clone()),
                FileChange::Upsert(_) => None,
            })
            .collect()
    }

    /// Shows one difference from the base: opens or updates its document, or tells the server
    /// a base file is deleted. `previous` is how the view differed before. Returns a gap for
    /// a file that cannot be shown.
    fn show_difference(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &ViewState,
        change: &FileChange,
        previous: Option<&FileChange>,
    ) -> Result<Option<CoverageGap>, DomainError> {
        let path = match change {
            FileChange::Upsert(entry) => &entry.path,
            FileChange::Remove(path) => path,
        };
        if previous == Some(change) {
            return Ok(None);
        }
        if self.server.language_id(path).is_none() {
            return Ok(None);
        }
        let text = match change {
            FileChange::Upsert(_) => match state.snapshot.read(cx, path) {
                Ok(bytes) => match Text::new(&bytes) {
                    Some(text) => text,
                    None => {
                        return Ok(Some(gap(
                            GapReason::FileUnreadable,
                            path,
                            "the file is not UTF-8 text, so the server reads the base's version",
                        )));
                    }
                },
                Err(error) => return Err(snapshot_error(error)),
            },
            FileChange::Remove(_) => match self.server.deleted_file() {
                DeletedFile::WatchedFileDeleted => {
                    if view.docs.lock().unwrap().contains_key(path) {
                        view.close_doc(path);
                    }
                    view.session.connection.notify(
                        "workspace/didChangeWatchedFiles",
                        json!({"changes": [{"uri": view.session.uri(path), "type": 3}]}),
                    );
                    return Ok(None);
                }
                DeletedFile::EmptyDocument => Text::new(b"").expect("empty text"),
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
                    Text::new(kept.as_bytes()).expect("UTF-8 text")
                }
            },
        };
        let exists = view.docs.lock().unwrap().contains_key(path);
        if exists {
            view.change_doc(path, text);
        } else {
            view.open_doc(path, text, true);
        }
        Ok(None)
    }

    /// The document opened in a view that has none: the project anchor when the plugin takes
    /// it as one, otherwise the first file it does.
    fn first_document(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &ViewState,
    ) -> Result<Option<(WorkspacePath, Text)>, DomainError> {
        let mut candidates = Vec::new();
        if let Some(anchor) = &view.spec.project.anchor
            && self.server.language_id(anchor).is_some()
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
                    if self.server.language_id(&entry.path).is_some() {
                        candidates.push(entry.path.clone());
                        break 'pages;
                    }
                }
                after = page.last().map(|entry| entry.path.clone());
            }
        }
        for path in candidates {
            if let Lookup::Text(text) = view.lookup(cx, state, &path)? {
                return Ok(Some((path, (*text).clone())));
            }
        }
        Ok(None)
    }

    async fn end_view(&self, view: &View) {
        view.closing.store(true, Ordering::SeqCst);
        let grace = self.server.shutdown_grace();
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

    async fn sync(
        &self,
        cx: &RequestContext,
        id: ViewId,
        delta: RevisionDelta,
        snapshot: Arc<dyn Snapshot>,
    ) -> Result<(), DomainError> {
        let view = self.view(id)?;
        let mut state = view.state.write().await;
        let current = state.snapshot.revision();
        if delta.from != current || delta.to != snapshot.revision() {
            return Err(DomainError::Internal(format!(
                "a delta from {:?} to {:?} for a view at {current:?} and a snapshot at {:?}",
                delta.from,
                delta.to,
                snapshot.revision()
            )));
        }
        match &view.source {
            ViewSource::Base(checkout) => {
                let same_base = snapshot.base().is_some_and(|base| {
                    base.tree.as_ref() == Some(checkout.tree())
                        && base.conversion == checkout.conversion()
                });
                if !same_base {
                    return Err(DomainError::Internal(
                        "the view's base changed; close the view and open it again".into(),
                    ));
                }
                let next = all_differences(cx, snapshot.as_ref())?;
                let previous = std::mem::take(&mut state.differences);
                state.snapshot = snapshot;
                let mut unsent = Vec::new();
                for change in in_path_order(&next) {
                    let path = changed_path(change);
                    if let Some(gap) =
                        self.show_difference(cx, &view, &state, change, previous.get(path))?
                    {
                        unsent.push(gap);
                    }
                }
                // Files changed back to their base bytes: the server reads the base again.
                for path in previous.keys().filter(|path| !next.contains_key(*path)) {
                    if view.docs.lock().unwrap().contains_key(path) {
                        view.close_doc(path);
                    }
                    if state.deleted_by_event.contains(path) {
                        view.session.connection.notify(
                            "workspace/didChangeWatchedFiles",
                            json!({"changes": [{"uri": view.session.uri(path), "type": 1}]}),
                        );
                    }
                }
                state.differences = next;
                state.unsent = unsent;
                state.deleted_by_event = self.deleted_by_event(&view, &state);
            }
            ViewSource::Own => {
                let watched = view.session.state.watched();
                let mut events = Vec::new();
                for change in &delta.changes {
                    let (path, kind) = match change {
                        FileChange::Upsert(entry) => {
                            let existed = state
                                .snapshot
                                .entry(cx, &entry.path)
                                .map_err(snapshot_error)?
                                .is_some();
                            (&entry.path, if existed { 2 } else { 1 })
                        }
                        FileChange::Remove(path) => (path, 3),
                    };
                    if watched
                        .as_ref()
                        .is_some_and(|set| set.is_match(path.as_str()))
                    {
                        events.push(json!({"uri": view.session.uri(path), "type": kind}));
                    }
                    let open = view
                        .docs
                        .lock()
                        .unwrap()
                        .get(path)
                        .is_some_and(|doc| doc.persistent);
                    if open {
                        match change {
                            FileChange::Upsert(_) => {
                                let bytes = snapshot.read(cx, path).map_err(snapshot_error)?;
                                if let Some(text) = Text::new(&bytes) {
                                    view.change_doc(path, text);
                                } else {
                                    view.close_doc(path);
                                }
                            }
                            FileChange::Remove(_) => view.close_doc(path),
                        }
                    }
                }
                if !events.is_empty() {
                    view.session.connection.notify(
                        "workspace/didChangeWatchedFiles",
                        json!({"changes": events}),
                    );
                }
                state.snapshot = snapshot;
            }
        }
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
        match view.session.readiness() {
            Readiness::Ready => {}
            other => gaps.push(CoverageGap {
                reason: GapReason::BackendLoading,
                path: None,
                detail: format!("the language server is {other:?}"),
            }),
        }
        gaps.extend(state.unsent.iter().cloned());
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
        let state = view.state.read().await;
        let _raised = view.proc.raise(cx);
        let (text, position) = view.position(cx, &state, &at)?;
        let _open = view.hold(&at.path, &text, false);
        let result = view
            .call(
                cx,
                Operation::Definition,
                "textDocument/definition",
                json!({"textDocument": {"uri": view.session.uri(&at.path)}, "position": position}),
            )
            .await?;
        let mut gaps = Vec::new();
        let mut locations = view.locations(cx, &state, &result, &mut gaps)?;
        locations.sort_by(location_order);
        locations.dedup();
        Ok(self.answer(&view, &state, gaps, locations))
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
        let state = view.state.read().await;
        let call = call_key(&("references", id.0, &at.path, at.offset, include_declaration));
        let start = start_of(&view, &state, call, &page)?;
        let _raised = view.proc.raise(cx);
        let (text, position) = view.position(cx, &state, &at)?;
        let _open = view.hold(&at.path, &text, false);
        let result = view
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
        let mut gaps = Vec::new();
        let mut locations = view.locations(cx, &state, &result, &mut gaps)?;
        locations.sort_by(location_order);
        locations.dedup();
        let page = paged(&view, &state, call, locations, start, page.limit);
        Ok(self.answer(&view, &state, gaps, page))
    }

    async fn diagnostics_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        scope: DiagnosticScope,
        page: PageRequest,
    ) -> SemanticResult<DiagnosticReport> {
        let view = self.view(id)?;
        let state = view.state.read().await;
        let call = call_key(&("diagnostics", id.0, format!("{scope:?}")));
        let start = start_of(&view, &state, call, &page)?;
        let _raised = view.proc.raise(cx);
        let mut gaps = Vec::new();
        let mut found = Vec::new();
        match &scope {
            DiagnosticScope::File(path) => {
                let (text, items) = self
                    .file_diagnostics(cx, &view, &state, path, &mut gaps)
                    .await?;
                found.extend(view.diagnostics(path, &text, &items));
            }
            DiagnosticScope::Project => {
                gaps.push(CoverageGap {
                    reason: GapReason::Other,
                    path: None,
                    detail: "project diagnostics cover only the files the server has reported on"
                        .into(),
                });
                if self.server.diagnostics() == Diagnostics::Pull {
                    let open: Vec<WorkspacePath> = view
                        .docs
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(_, doc)| doc.persistent)
                        .map(|(path, _)| path.clone())
                        .collect();
                    for path in open {
                        let (text, items) = self
                            .file_diagnostics(cx, &view, &state, &path, &mut gaps)
                            .await?;
                        found.extend(view.diagnostics(&path, &text, &items));
                    }
                } else {
                    // What the server has published, as it stands: nothing is opened or
                    // waited for, since the result is partial whatever happens.
                    for path in view.session.state.published_paths() {
                        let Lookup::Text(text) = view.lookup(cx, &state, &path)? else {
                            continue;
                        };
                        let items = view
                            .session
                            .state
                            .published(&path)
                            .map(|published| published.items)
                            .unwrap_or_default();
                        found.extend(view.diagnostics(&path, &text, &items));
                    }
                }
            }
        }
        found.sort_by(|a, b| location_order(&a.location, &b.location));
        let page = paged(&view, &state, call, found, start, page.limit);
        let report = DiagnosticReport {
            analyzed: scope,
            diagnostics: page,
        };
        Ok(self.answer(&view, &state, gaps, report))
    }

    /// One file's diagnostics as of the view's revision, by the server's mode.
    async fn file_diagnostics(
        &self,
        cx: &RequestContext,
        view: &View,
        state: &ViewState,
        path: &WorkspacePath,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<(Arc<Text>, Vec<Value>), DomainError> {
        let text = match view.lookup(cx, state, path)? {
            Lookup::Text(text) => text,
            Lookup::Absent => {
                return Err(DomainError::InvalidArgument(format!(
                    "{} is not in the view's revision",
                    path.as_str()
                )));
            }
            Lookup::Superseded => return Err(superseded(path)),
            Lookup::Unreadable(why) => return Err(DomainError::Io(why)),
        };
        let _open = view.hold(path, &text, true);
        let version = view.docs.lock().unwrap().get(path).map(|doc| doc.version);
        let uri = view.session.uri(path);
        let session = &view.session.state;
        let wait = self.config.diagnostics_wait;
        let missing = |gaps: &mut Vec<CoverageGap>, detail: &str| {
            gaps.push(gap(GapReason::Other, path, detail));
        };
        let items = match self.server.diagnostics() {
            Diagnostics::Pull => {
                if !session.registered("textDocument/diagnostic") {
                    return Err(DomainError::Unavailable {
                        operation: Operation::Diagnostics,
                        reason: "the server offers no pull diagnostics".into(),
                    });
                }
                let report = view
                    .call(
                        cx,
                        Operation::Diagnostics,
                        "textDocument/diagnostic",
                        json!({"textDocument": {"uri": uri}}),
                    )
                    .await?;
                report
                    .get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            }
            Diagnostics::PushAfterChange | Diagnostics::PushAfterSave => {
                let seen = session.publication_count();
                if self.server.diagnostics() == Diagnostics::PushAfterSave {
                    view.session.connection.notify(
                        "textDocument/didSave",
                        json!({"textDocument": {"uri": uri}}),
                    );
                }
                let after_save = self.server.diagnostics() == Diagnostics::PushAfterSave;
                let current = |published: &crate::session::Published| {
                    published.version.is_some()
                        && published.version == version
                        && (!after_save || published.sequence > seen)
                };
                let deadline = Instant::now() + wait;
                loop {
                    if let Some(published) = session.published(path)
                        && current(&published)
                    {
                        break published.items;
                    }
                    let count = session.publication_count();
                    let next = session.next_publication(count);
                    let late = tokio::time::sleep_until(deadline.into());
                    tokio::select! {
                        () = next => {}
                        why = interruption(cx) => return Err(why.into()),
                        () = late => {
                            missing(gaps, "the server published no diagnostics for this version in time");
                            break session.published(path).filter(|p| current(p)).map(|p| p.items).unwrap_or_default();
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
                missing(
                    gaps,
                    "the server publishes diagnostics without a version: these are the last it published",
                );
                session
                    .published(path)
                    .map(|published| published.items)
                    .unwrap_or_default()
            }
        };
        Ok((text, items))
    }

    async fn rename_of(
        &self,
        cx: &RequestContext,
        id: ViewId,
        at: SourcePosition,
        new_name: String,
    ) -> SemanticResult<RenamePreview> {
        let view = self.view(id)?;
        let state = view.state.read().await;
        let _raised = view.proc.raise(cx);
        let (text, position) = view.position(cx, &state, &at)?;
        let _open = view.hold(&at.path, &text, false);
        let edit = view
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
        if edit.is_null() {
            return Err(DomainError::InvalidArgument(
                "the server found nothing to rename at that position".into(),
            ));
        }
        let operations = view.operations(cx, &state, &edit)?;
        Ok(self.answer(&view, &state, Vec::new(), RenamePreview { operations }))
    }
}

/// What a file of the view holds, as of its revision.
enum Lookup {
    Text(Arc<Text>),
    /// Not in the view's revision, or deleted from its base.
    Absent,
    /// The view's own checkout has newer bytes than the revision.
    Superseded,
    Unreadable(String),
}

impl View {
    fn open_doc(&self, path: &WorkspacePath, text: Text, persistent: bool) -> Arc<Text> {
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        let language = self.session.state.language_id(path).unwrap_or_default();
        self.session.connection.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": self.session.uri(path),
                "languageId": language,
                "version": version,
                "text": text.body(),
            }}),
        );
        self.session.touched(path);
        let text = Arc::new(text);
        self.docs.lock().unwrap().insert(
            path.clone(),
            Doc {
                version,
                text: text.clone(),
                persistent,
                holders: usize::from(!persistent),
            },
        );
        text
    }

    fn change_doc(&self, path: &WorkspacePath, text: Text) {
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        self.session.connection.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": self.session.uri(path), "version": version},
                "contentChanges": [{"text": text.body()}],
            }),
        );
        self.session.touched(path);
        if let Some(doc) = self.docs.lock().unwrap().get_mut(path) {
            doc.version = version;
            doc.text = Arc::new(text);
            doc.persistent = true;
        }
    }

    fn close_doc(&self, path: &WorkspacePath) {
        if self.docs.lock().unwrap().remove(path).is_some() {
            self.session.connection.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": self.session.uri(path)}}),
            );
        }
    }

    /// Holds `path` open as a document with the revision's text while a request runs, when
    /// the server could otherwise read newer bytes from disk, or when `always`. Dropping the
    /// guard closes a document the request opened.
    fn hold(&self, path: &WorkspacePath, text: &Arc<Text>, always: bool) -> Option<Held<'_>> {
        // A file the server takes no document for is read from disk.
        self.session.state.language_id(path)?;
        let mut docs = self.docs.lock().unwrap();
        if let Some(doc) = docs.get_mut(path) {
            if doc.persistent {
                return None;
            }
            doc.holders += 1;
            return Some(Held {
                view: self,
                path: path.clone(),
            });
        }
        // A base checkout holds the revision's bytes for every file the view has not changed.
        let base_is_exact = matches!(self.source, ViewSource::Base(_));
        if base_is_exact && !always {
            return None;
        }
        drop(docs);
        self.open_doc(path, (**text).clone(), false);
        Some(Held {
            view: self,
            path: path.clone(),
        })
    }

    fn lookup(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        path: &WorkspacePath,
    ) -> Result<Lookup, DomainError> {
        if let Some(doc) = self.docs.lock().unwrap().get(path)
            && !matches!(state.differences.get(path), Some(FileChange::Remove(_)))
        {
            return Ok(Lookup::Text(doc.text.clone()));
        }
        let from_snapshot = |snapshot: &dyn Snapshot| match snapshot.read(cx, path) {
            Ok(bytes) => Ok(match Text::new(&bytes) {
                Some(text) => Lookup::Text(Arc::new(text)),
                None => Lookup::Unreadable(format!("{} is not UTF-8 text", path.as_str())),
            }),
            Err(SnapshotError::NotInRevision(_)) => Ok(Lookup::Absent),
            Err(SnapshotError::Superseded(_)) => Ok(Lookup::Superseded),
            Err(other) => Err(snapshot_error(other)),
        };
        match &self.source {
            ViewSource::Own => from_snapshot(state.snapshot.as_ref()),
            ViewSource::Base(checkout) => match state.differences.get(path) {
                Some(FileChange::Remove(_)) => Ok(Lookup::Absent),
                Some(FileChange::Upsert(_)) => from_snapshot(state.snapshot.as_ref()),
                None => {
                    let file = PathMap::new(checkout.root().to_path_buf()).server_path(path);
                    match std::fs::read(&file) {
                        Ok(bytes) => Ok(match Text::new(&bytes) {
                            Some(text) => Lookup::Text(Arc::new(text)),
                            None => {
                                Lookup::Unreadable(format!("{} is not UTF-8 text", path.as_str()))
                            }
                        }),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            // Not in the base, and not added by the view.
                            Ok(Lookup::Absent)
                        }
                        Err(error) => Ok(Lookup::Unreadable(format!(
                            "{} could not be read from the base checkout: {error}",
                            path.as_str()
                        ))),
                    }
                }
            },
        }
    }

    /// The text of the requested file and the position in it, in the server's encoding.
    fn position(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        at: &SourcePosition,
    ) -> Result<(Arc<Text>, Value), DomainError> {
        let text = match self.lookup(cx, state, &at.path)? {
            Lookup::Text(text) => text,
            Lookup::Absent => {
                return Err(DomainError::InvalidArgument(format!(
                    "{} is not in the view's revision",
                    at.path.as_str()
                )));
            }
            Lookup::Superseded => return Err(superseded(&at.path)),
            Lookup::Unreadable(why) => return Err(DomainError::Io(why)),
        };
        let position = text
            .position(at.offset, self.session.encoding)
            .ok_or_else(|| {
                DomainError::InvalidArgument(format!(
                    "offset {} is not a character boundary in {}",
                    at.offset,
                    at.path.as_str()
                ))
            })?;
        Ok((text, position))
    }

    async fn call(
        &self,
        cx: &RequestContext,
        operation: Operation,
        method: &str,
        params: Value,
    ) -> Result<Value, DomainError> {
        self.session
            .connection
            .request(cx, method, params)
            .await
            .map_err(|error| match error {
                CallError::Interrupted(why) => why.into(),
                other => DomainError::Unavailable {
                    operation,
                    reason: self.proc.describe(&describe(&other)),
                },
            })
    }

    /// Locations in any of the forms a server returns, in the view's files. A location in a
    /// file the view lacks is dropped; one whose text cannot be read as of the revision is
    /// dropped with a gap.
    fn locations(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        result: &Value,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<Vec<ResolvedLocation>, DomainError> {
        let items: Vec<&Value> = match result {
            Value::Null => Vec::new(),
            Value::Array(items) => items.iter().collect(),
            single => vec![single],
        };
        let mut texts: HashMap<PathBuf, Option<Arc<Text>>> = HashMap::new();
        let mut out = Vec::new();
        for item in items {
            let uri = item
                .get("targetUri")
                .or_else(|| item.get("uri"))
                .and_then(Value::as_str);
            let range = item
                .get("targetSelectionRange")
                .or_else(|| item.get("range"));
            let (Some(uri), Some(range)) = (uri, range) else {
                continue;
            };
            let Some(path) = uri_path(uri) else {
                gaps.push(CoverageGap {
                    reason: GapReason::Other,
                    path: None,
                    detail: format!("the server returned a location that is not a file: {uri}"),
                });
                continue;
            };
            let file = self.session.paths().resolve(&path);
            let text = match texts.get(&path) {
                Some(text) => text.clone(),
                None => {
                    let text = match &file {
                        ResolvedFile::Workspace(inside) => match self.lookup(cx, state, inside)? {
                            Lookup::Text(text) => Some(text),
                            Lookup::Absent => None,
                            Lookup::Superseded => {
                                gaps.push(gap(
                                    GapReason::Other,
                                    inside,
                                    "the file changed on disk after the revision, so the server may have read newer text",
                                ));
                                None
                            }
                            Lookup::Unreadable(why) => {
                                gaps.push(gap(GapReason::FileUnreadable, inside, &why));
                                None
                            }
                        },
                        ResolvedFile::External(outside) => {
                            match std::fs::read(outside).ok().and_then(|b| Text::new(&b)) {
                                Some(text) => Some(Arc::new(text)),
                                None => {
                                    gaps.push(CoverageGap {
                                        reason: GapReason::FileUnreadable,
                                        path: None,
                                        detail: format!("{} could not be read", outside.display()),
                                    });
                                    None
                                }
                            }
                        }
                    };
                    texts.insert(path.clone(), text.clone());
                    text
                }
            };
            let Some(text) = text else { continue };
            match text.range(range, self.session.encoding) {
                Some(range) => out.push(ResolvedLocation { file, range }),
                None => gaps.push(CoverageGap {
                    reason: GapReason::Other,
                    path: match &file {
                        ResolvedFile::Workspace(inside) => Some(inside.clone()),
                        ResolvedFile::External(_) => None,
                    },
                    detail: format!("the server returned a range outside the file: {range}"),
                }),
            }
        }
        Ok(out)
    }

    fn diagnostics(&self, path: &WorkspacePath, text: &Text, items: &[Value]) -> Vec<Diagnostic> {
        items
            .iter()
            .filter_map(|item| {
                let range = text.range(item.get("range")?, self.session.encoding)?;
                let severity = match item.get("severity").and_then(Value::as_u64) {
                    Some(2) => Severity::Warning,
                    Some(3) => Severity::Information,
                    Some(4) => Severity::Hint,
                    _ => Severity::Error,
                };
                let code = match item.get("code") {
                    Some(Value::String(code)) => Some(code.clone()),
                    Some(Value::Number(code)) => Some(code.to_string()),
                    _ => None,
                };
                Some(Diagnostic {
                    location: ResolvedLocation {
                        file: ResolvedFile::Workspace(path.clone()),
                        range,
                    },
                    severity,
                    code,
                    message: item.get("message")?.as_str()?.to_owned(),
                })
            })
            .collect()
    }

    /// A rename's workspace edit as file operations bound to the revision's content.
    fn operations(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        edit: &Value,
    ) -> Result<Vec<FileOperation>, DomainError> {
        let inside = |uri: &str| -> Result<WorkspacePath, DomainError> {
            let path = uri_path(uri).ok_or_else(|| {
                DomainError::InvalidArgument(format!("the rename names a non-file URI {uri}"))
            })?;
            match self.session.paths().resolve(&path) {
                ResolvedFile::Workspace(inside) => Ok(inside),
                ResolvedFile::External(outside) => Err(DomainError::InvalidArgument(format!(
                    "the rename would edit {}, outside the workspace",
                    outside.display()
                ))),
            }
        };
        let expected = |path: &WorkspacePath| -> Result<ContentId, DomainError> {
            state
                .snapshot
                .entry(cx, path)
                .map_err(snapshot_error)?
                .map(|entry| entry.content)
                .ok_or_else(|| {
                    DomainError::InvalidArgument(format!(
                        "the rename edits {}, which is not in the view's revision",
                        path.as_str()
                    ))
                })
        };
        let mut edits: BTreeMap<WorkspacePath, Vec<Value>> = BTreeMap::new();
        let mut operations = Vec::new();
        if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
            for (uri, list) in changes {
                edits
                    .entry(inside(uri)?)
                    .or_default()
                    .extend(list.as_array().cloned().unwrap_or_default());
            }
        }
        for change in edit
            .get("documentChanges")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match change.get("kind").and_then(Value::as_str) {
                Some("create") => operations.push(FileOperation::Create {
                    path: inside(change["uri"].as_str().unwrap_or_default())?,
                    text: String::new(),
                }),
                Some("rename") => {
                    let from = inside(change["oldUri"].as_str().unwrap_or_default())?;
                    operations.push(FileOperation::Rename {
                        expected: expected(&from)?,
                        from,
                        to: inside(change["newUri"].as_str().unwrap_or_default())?,
                    });
                }
                Some("delete") => {
                    let path = inside(change["uri"].as_str().unwrap_or_default())?;
                    operations.push(FileOperation::Delete {
                        expected: expected(&path)?,
                        path,
                    });
                }
                _ => {
                    let uri = change
                        .get("textDocument")
                        .and_then(|doc| doc.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    edits.entry(inside(uri)?).or_default().extend(
                        change
                            .get("edits")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
        }
        let mut modified = Vec::new();
        for (path, list) in edits {
            let text = match self.lookup(cx, state, &path)? {
                Lookup::Text(text) => text,
                Lookup::Superseded => return Err(superseded(&path)),
                Lookup::Absent | Lookup::Unreadable(_) => {
                    return Err(DomainError::InvalidArgument(format!(
                        "the rename edits {}, which cannot be read as of the revision",
                        path.as_str()
                    )));
                }
            };
            let mut text_edits = Vec::new();
            for item in list {
                let range = item
                    .get("range")
                    .and_then(|range| text.range(range, self.session.encoding))
                    .ok_or_else(|| {
                        DomainError::InvalidArgument(format!(
                            "the rename's edit range in {} is outside the file",
                            path.as_str()
                        ))
                    })?;
                text_edits.push(TextEdit {
                    range,
                    new_text: item
                        .get("newText")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                });
            }
            text_edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
            modified.push(FileOperation::Modify {
                expected: expected(&path)?,
                path,
                edits: text_edits,
            });
        }
        modified.extend(operations);
        Ok(modified)
    }
}

/// A document a request holds open. Dropping it closes the document when no other request
/// holds it and the view has not made it persistent since.
struct Held<'a> {
    view: &'a View,
    path: WorkspacePath,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let close = {
            let mut docs = self.view.docs.lock().unwrap();
            match docs.get_mut(&self.path) {
                Some(doc) if !doc.persistent => {
                    doc.holders -= 1;
                    doc.holders == 0
                }
                _ => false,
            }
        };
        if close {
            self.view.close_doc(&self.path);
        }
    }
}

impl SessionState {
    fn language_id(&self, path: &WorkspacePath) -> Option<String> {
        self.server().language_id(path)
    }
}

fn base_root(view: &View) -> Option<PathBuf> {
    match &view.source {
        ViewSource::Base(checkout) => Some(checkout.root().to_path_buf()),
        ViewSource::Own => None,
    }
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
        after = Some(match last {
            FileChange::Upsert(entry) => entry.path.clone(),
            FileChange::Remove(path) => path.clone(),
        });
        for change in page {
            let path = match &change {
                FileChange::Upsert(entry) => entry.path.clone(),
                FileChange::Remove(path) => path.clone(),
            };
            out.insert(path, change);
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

fn snapshot_error(error: SnapshotError) -> DomainError {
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
fn superseded(_path: &WorkspacePath) -> DomainError {
    DomainError::Busy
}

fn gap(reason: GapReason, path: &WorkspacePath, detail: &str) -> CoverageGap {
    CoverageGap {
        reason,
        path: Some(path.clone()),
        detail: detail.to_owned(),
    }
}

fn describe(error: &CallError) -> String {
    match error {
        CallError::Interrupted(why) => format!("{why:?}"),
        CallError::Closed(reason) => reason.clone(),
        CallError::Server(error) => {
            format!("the server answered {}: {}", error.code, error.message)
        }
    }
}

fn location_order(a: &ResolvedLocation, b: &ResolvedLocation) -> std::cmp::Ordering {
    let key = |l: &ResolvedLocation| match &l.file {
        ResolvedFile::Workspace(path) => (0, path.as_str().to_owned()),
        ResolvedFile::External(path) => (1, path.to_string_lossy().into_owned()),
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

fn paged<T>(
    view: &View,
    state: &ViewState,
    call: u64,
    items: Vec<T>,
    start: usize,
    limit: u32,
) -> Page<T> {
    let limit = (limit as usize).max(1);
    let total = items.len();
    let items: Vec<T> = items.into_iter().skip(start).take(limit).collect();
    let end = start + items.len();
    Page {
        items,
        next: (end < total).then(|| Cursor {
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
            let removed = self.views.lock().unwrap().remove(&view);
            if let Some(view) = removed {
                self.end_view(&view).await;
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

    fn stopped(&self) -> BoxFuture<'_, String> {
        let mut receiver = self.stopped.subscribe();
        Box::pin(async move {
            match receiver.wait_for(Option::is_some).await {
                Ok(reason) => reason.clone().unwrap_or_default(),
                Err(_) => "the worker was dropped".into(),
            }
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shutting_down.store(true, Ordering::SeqCst);
            let views: Vec<Arc<View>> =
                self.views.lock().unwrap().drain().map(|(_, v)| v).collect();
            for view in views {
                self.end_view(&view).await;
            }
            if let Some(daemon) = self.daemon.lock().await.take() {
                daemon.proc.process.kill();
            }
        })
    }
}
