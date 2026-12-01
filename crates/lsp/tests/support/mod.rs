//! A scripted fake language server, run as an in-process "process" by a fake host.
//!
//! The fake speaks real `Content-Length` framed JSON-RPC over operating-system pipes (one per
//! direction, as a child's standard streams) or loopback TCP (for a listening server). It
//! answers `initialize` and `shutdown` itself, logs every message the client sends, answers
//! other requests from the test's script, and lets the test send notifications and requests
//! to the client. It is a test double: it shows what the worker sends and how it treats
//! replies, not how any real server behaves.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::host::BaseCheckout;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
use crosscut_contracts::resource::{
    CancelSignal, CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams,
    RequestContext,
};
use crosscut_contracts::revision::{
    FileChange, FileEntry, Snapshot, SnapshotBase, SnapshotError, TreeId,
};
use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{CheckoutActivity, ViewBase, ViewSpec, WorkerPolicy};
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::{ContentId, PositionEncoding, WorkspacePath};
use crosscut_contracts::store::BaseMapKey;
use crosscut_lsp::{
    Arg, ArgPart, DeletedFile, Diagnostics, Extensions, Launch, Listen, LspServer, MovedFile,
    Notification, OpenEvery, Program, ReadyWhen, Request, Sessions, ViewContext, file_uri, frame,
    read_message,
};
use serde_json::{Value, json};

pub const WAIT: Duration = Duration::from_secs(10);

/// What the script answers a request with.
pub enum Reply {
    Result(Value),
    Error(i64, String),
    /// The result, after a delay.
    After(Duration, Value),
    /// No answer at all.
    Never,
}

type Script = dyn Fn(&FakeSession, &str, &Value) -> Reply + Send + Sync;

/// Everything the fake host started, shared with the test.
pub struct Fake {
    pub spawns: Mutex<Vec<ProcessSpec>>,
    pub cpu: Mutex<Vec<CpuClass>>,
    sessions: Mutex<Vec<Arc<FakeSession>>>,
    sessions_changed: Condvar,
    script: Box<Script>,
    /// Merged into the `initialize` result.
    pub initialize: Mutex<Value>,
    /// Ports to occupy before the next listening server binds, one per spawn.
    squat: Mutex<Vec<()>>,
    squatters: Mutex<Vec<TcpListener>>,
    processes: Mutex<Vec<Arc<FakeProcess>>>,
    /// Requests the fake never answers, built-in ones included.
    pub hang: Mutex<HashSet<String>>,
    /// The daemon's directory, beneath which bundled programs are found when they are
    /// listed in `installed`.
    pub installed: Mutex<Vec<PathBuf>>,
}

impl Fake {
    pub fn new(
        script: impl Fn(&FakeSession, &str, &Value) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            spawns: Mutex::default(),
            cpu: Mutex::default(),
            sessions: Mutex::default(),
            sessions_changed: Condvar::new(),
            script: Box::new(script),
            initialize: Mutex::new(
                json!({"capabilities": {}, "serverInfo": {"name": "fake", "version": "1"}}),
            ),
            squat: Mutex::default(),
            squatters: Mutex::default(),
            processes: Mutex::default(),
            installed: Mutex::default(),
            hang: Mutex::default(),
        })
    }

    /// The next listening server finds its port already taken.
    pub fn squat_next_port(&self) {
        self.squat.lock().unwrap().push(());
    }

    pub fn host(self: &Arc<Self>) -> Arc<dyn ProcessHost> {
        Arc::new(FakeHost(self.clone()))
    }

    /// The `n`th session any process accepted, waiting for it.
    pub fn session(&self, n: usize) -> Arc<FakeSession> {
        let deadline = Instant::now() + WAIT;
        let mut sessions = self.sessions.lock().unwrap();
        while sessions.len() <= n {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no session {n}");
            sessions = self
                .sessions_changed
                .wait_timeout(sessions, left)
                .unwrap()
                .0;
        }
        sessions[n].clone()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    pub fn process(&self, n: usize) -> Arc<FakeProcess> {
        self.processes.lock().unwrap()[n].clone()
    }

    fn serve(
        self: &Arc<Self>,
        process: Arc<FakeProcess>,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        socket: Option<TcpStream>,
    ) {
        let session = Arc::new(FakeSession {
            fake: Arc::downgrade(self),
            process: process.clone(),
            writer: Mutex::new(Some(writer)),
            socket,
            log: Mutex::default(),
            logged: Condvar::new(),
            next_id: AtomicI64::new(1000),
            waiting: Mutex::default(),
            docs: Mutex::default(),
        });
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.push(session.clone());
            self.sessions_changed.notify_all();
        }
        process.sessions.lock().unwrap().push(session.clone());
        let fake = self.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(message)) = read_message(&mut reader) {
                fake.handle(&session, message);
            }
            if session.socket.is_none() {
                // A process spoken to over its streams ends with them.
                process.exit(0);
            }
            session.close();
        });
    }

    fn handle(&self, session: &Arc<FakeSession>, message: Value) {
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = message.get("id").cloned();
        match (method, id) {
            (None, Some(id)) => {
                if let Some(waiter) = session
                    .waiting
                    .lock()
                    .unwrap()
                    .remove(&id.as_i64().unwrap_or(-1))
                {
                    let _ = waiter.send(message);
                }
            }
            (Some(method), id) => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                session.track(&method, &params);
                session.record(message.clone());
                let Some(id) = id else {
                    if method == "exit" {
                        if session.socket.is_none() {
                            session.process.exit(0);
                        }
                        session.close();
                    }
                    return;
                };
                let reply = match method.as_str() {
                    _ if self.hang.lock().unwrap().contains(&method) => Reply::Never,
                    "initialize" => Reply::Result(self.initialize.lock().unwrap().clone()),
                    "shutdown" => Reply::Result(Value::Null),
                    _ => (self.script)(session, &method, &params),
                };
                match reply {
                    Reply::Result(result) => session.send(&json!({"jsonrpc": "2.0", "id": id, "result": result})),
                    Reply::Error(code, text) => session.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})),
                    Reply::After(delay, result) => {
                        let session = session.clone();
                        thread::spawn(move || {
                            thread::sleep(delay);
                            session.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
                        });
                    }
                    Reply::Never => {}
                }
            }
            (None, None) => {}
        }
    }
}

/// One connection's view of the client.
pub struct FakeSession {
    fake: std::sync::Weak<Fake>,
    pub process: Arc<FakeProcess>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    socket: Option<TcpStream>,
    log: Mutex<Vec<Value>>,
    logged: Condvar,
    next_id: AtomicI64,
    waiting: Mutex<HashMap<i64, mpsc::Sender<Value>>>,
    /// Open documents by URI: version and text.
    docs: Mutex<BTreeMap<String, (i64, String)>>,
}

impl FakeSession {
    fn send(&self, message: &Value) {
        if let Some(writer) = self.writer.lock().unwrap().as_mut() {
            let _ = writer
                .write_all(&frame(message))
                .and_then(|()| writer.flush());
        }
    }

    fn close(&self) {
        self.writer.lock().unwrap().take();
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn record(&self, message: Value) {
        self.log.lock().unwrap().push(message);
        self.logged.notify_all();
    }

    fn track(&self, method: &str, params: &Value) {
        let mut docs = self.docs.lock().unwrap();
        match method {
            "textDocument/didOpen" => {
                let doc = &params["textDocument"];
                docs.insert(
                    doc["uri"].as_str().unwrap().to_owned(),
                    (
                        doc["version"].as_i64().unwrap(),
                        doc["text"].as_str().unwrap().to_owned(),
                    ),
                );
            }
            "textDocument/didChange" => {
                let uri = params["textDocument"]["uri"].as_str().unwrap().to_owned();
                let version = params["textDocument"]["version"].as_i64().unwrap();
                let text = params["contentChanges"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                docs.insert(uri, (version, text));
            }
            "textDocument/didClose" => {
                docs.remove(params["textDocument"]["uri"].as_str().unwrap());
            }
            _ => {}
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request to the client and waits for its whole response message.
    pub fn ask(&self, method: &str, params: Value) -> Value {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.recv_timeout(WAIT).expect("the client answered")
    }

    /// Every message the client sent, in order.
    pub fn received(&self) -> Vec<Value> {
        self.log.lock().unwrap().clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.received()
            .iter()
            .filter_map(|m| m["method"].as_str().map(str::to_owned))
            .collect()
    }

    /// Waits for the first message from the client matching `wanted`, past the first `skip`.
    pub fn wait_for(&self, skip: usize, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        let mut log = self.log.lock().unwrap();
        loop {
            if let Some(found) = log.iter().skip(skip).find(|m| wanted(m)) {
                return found.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "the client never sent the message; it sent {:#?}",
                *log
            );
            log = self.logged.wait_timeout(log, left).unwrap().0;
        }
    }

    pub fn wait_method(&self, method: &str) -> Value {
        self.wait_for(0, |m| m["method"] == method)
    }

    pub fn docs(&self) -> BTreeMap<String, (i64, String)> {
        self.docs.lock().unwrap().clone()
    }
}

/// An in-process stand-in for a process tree.
pub struct FakeProcess {
    id: u32,
    exit: Mutex<Option<i32>>,
    streams: Mutex<Option<ProcessStreams>>,
    /// The fake's ends of its stdout and stderr pipes.
    outputs: Mutex<Vec<Box<dyn Write + Send>>>,
    sessions: Mutex<Vec<Arc<FakeSession>>>,
    killed: AtomicBool,
    fake: std::sync::Weak<Fake>,
}

impl FakeProcess {
    /// Ends the process as if it crashed or exited: its streams and sockets close.
    pub fn exit(&self, code: i32) {
        self.exit.lock().unwrap().get_or_insert(code);
        self.killed.store(true, Ordering::SeqCst);
        self.outputs.lock().unwrap().clear();
        for session in self.sessions.lock().unwrap().iter() {
            session.close();
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        *self.exit.lock().unwrap()
    }

    pub fn write_stderr(&self, text: &str) {
        if let Some(stderr) = self.outputs.lock().unwrap().get_mut(1) {
            let _ = stderr.write_all(text.as_bytes());
        }
    }
}

impl ManagedProcess for FakeProcess {
    fn process_id(&self) -> u32 {
        self.id
    }
    fn take_streams(&self) -> Option<ProcessStreams> {
        self.streams.lock().unwrap().take()
    }
    fn private_commit_bytes(&self) -> u64 {
        0
    }
    fn try_exit_code(&self) -> Option<i32> {
        self.exit_code()
    }
    fn set_cpu_class(&self, class: CpuClass) {
        if let Some(fake) = self.fake.upgrade() {
            fake.cpu.lock().unwrap().push(class);
        }
    }
    fn kill(&self) {
        self.exit(1);
    }
}

struct FakeHost(Arc<Fake>);

static NEXT_PROCESS: AtomicU64 = AtomicU64::new(1);

/// Where the fake host installs the programs it ships.
pub const INSTALLED: &str = r"C:\crosscut";

impl ProcessHost for FakeHost {
    fn bundled_program(&self, relative: &Path) -> Option<PathBuf> {
        let installed = self.0.installed.lock().unwrap();
        installed
            .iter()
            .any(|listed| listed == relative)
            .then(|| Path::new(INSTALLED).join(relative))
    }

    fn spawn<'a>(
        &'a self,
        _cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            let fake = &self.0;
            fake.spawns.lock().unwrap().push(spec.clone());
            let (stdin_read, stdin_write) = std::io::pipe().unwrap();
            let (stdout_read, stdout_write) = std::io::pipe().unwrap();
            let (stderr_read, stderr_write) = std::io::pipe().unwrap();
            let process = Arc::new(FakeProcess {
                id: NEXT_PROCESS.fetch_add(1, Ordering::Relaxed) as u32,
                exit: Mutex::new(None),
                streams: Mutex::new(Some(ProcessStreams {
                    stdin: Box::new(stdin_write),
                    stdout: Box::new(stdout_read),
                    stderr: Box::new(stderr_read),
                })),
                outputs: Mutex::default(),
                sessions: Mutex::default(),
                killed: AtomicBool::new(false),
                fake: Arc::downgrade(fake),
            });
            fake.processes.lock().unwrap().push(process.clone());
            let port = spec
                .args
                .iter()
                .find_map(|arg| arg.strip_prefix("--port="))
                .map(|p| p.parse::<u16>().unwrap());
            match port {
                None => {
                    let stdout = stdout_write.try_clone().unwrap();
                    process.outputs.lock().unwrap().extend([
                        Box::new(stdout_write) as Box<dyn Write + Send>,
                        Box::new(stderr_write),
                    ]);
                    fake.serve(
                        process.clone(),
                        Box::new(stdin_read),
                        Box::new(stdout),
                        None,
                    );
                }
                Some(port) => {
                    if fake.squat.lock().unwrap().pop().is_some() {
                        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
                        fake.squatters.lock().unwrap().push(taken);
                    }
                    process.outputs.lock().unwrap().extend([
                        Box::new(stdout_write) as Box<dyn Write + Send>,
                        Box::new(stderr_write),
                    ]);
                    drop(stdin_read);
                    let fake = fake.clone();
                    let process = process.clone();
                    thread::spawn(move || {
                        let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
                            process.write_stderr("the port is in use\n");
                            process.exit(1);
                            return;
                        };
                        listener.set_nonblocking(true).unwrap();
                        while !process.killed.load(Ordering::SeqCst) {
                            match listener.accept() {
                                Ok((stream, _)) => {
                                    stream.set_nonblocking(false).unwrap();
                                    let reader = stream.try_clone().unwrap();
                                    let writer = stream.try_clone().unwrap();
                                    fake.serve(
                                        process.clone(),
                                        Box::new(reader),
                                        Box::new(writer),
                                        Some(stream),
                                    );
                                }
                                Err(_) => thread::sleep(Duration::from_millis(5)),
                            }
                        }
                    });
                }
            }
            Ok(process as Arc<dyn ManagedProcess>)
        })
    }
}

/// A toy language: `.toy` files are documents, everything else is not.
#[derive(Clone)]
pub struct Toy {
    pub sessions: Sessions,
    pub ready: ReadyWhen,
    pub diagnostics: Diagnostics,
    pub deleted: DeletedFile,
    pub accepts_base: bool,
    pub encoding: PositionEncoding,
    pub program: Program,
    pub extensions: Extensions,
    /// A checkout without a `toy_modules` directory is missing its packages.
    pub needs_modules: bool,
    /// Asks `toy/moves` whether a rename moves a file, answered `{"from", "to"}` or null.
    pub asks_moves: bool,
    /// Refuses a new name with a space or a dot, or one with a `/` for a rename that moves a
    /// file.
    pub checks_names: bool,
    /// Names a log directory for each process, as `--logs=<dir>`.
    pub logs: bool,
    pub open_every: Option<OpenEvery>,
}

impl Toy {
    pub fn per_view() -> Self {
        Self {
            sessions: Sessions::ProcessPerView,
            ready: ReadyWhen::Initialized,
            diagnostics: Diagnostics::PushAfterChange,
            deleted: DeletedFile::EmptyDocument,
            accepts_base: true,
            encoding: PositionEncoding::Utf16,
            program: Program::OnPath("toy-server".into()),
            extensions: Extensions::default(),
            needs_modules: false,
            asks_moves: false,
            checks_names: false,
            logs: false,
            open_every: None,
        }
    }

    pub fn daemon() -> Self {
        Self {
            sessions: Sessions::ListeningDaemon(Listen::LoopbackTcp),
            ..Self::per_view()
        }
    }
}

impl LspServer for Toy {
    fn language(&self) -> LanguageId {
        LanguageId("toy".into())
    }
    fn launch(&self) -> Launch {
        let mut args = match self.sessions {
            Sessions::ProcessPerView => vec![
                Arg::text("--stdio"),
                Arg(vec![ArgPart::Text("--root=".into()), ArgPart::ServerRoot]),
            ],
            Sessions::ListeningDaemon(_) => {
                vec![Arg(vec![ArgPart::Text("--port=".into()), ArgPart::Port])]
            }
        };
        if self.logs {
            args.push(Arg(vec![
                ArgPart::Text("--logs=".into()),
                ArgPart::LogDirectory,
            ]));
        }
        Launch {
            program: self.program.clone(),
            args,
            environment: vec![("TOY_THREADS".into(), "2".into())],
            expected_bytes: 1 << 20,
            threads: Some(2),
        }
    }
    fn sessions(&self) -> Sessions {
        self.sessions
    }
    fn policy(&self) -> WorkerPolicy {
        WorkerPolicy {
            max_views: if self.sessions == Sessions::ProcessPerView {
                1
            } else {
                8
            },
            max_concurrent_requests: 4,
            idle_stop: None,
        }
    }
    fn position_encoding(&self) -> PositionEncoding {
        self.encoding
    }
    fn initialization_options(&self, view: &ViewContext<'_>) -> Value {
        json!({"root": view.paths.server_root()})
    }
    fn after_initialized(&self, view: &ViewContext<'_>) -> Vec<Notification> {
        vec![Notification {
            method: "toy/load".into(),
            params: json!({"project": view.spec.project.key}),
        }]
    }
    fn configuration(&self, view: &ViewContext<'_>, section: &str) -> Option<Value> {
        (section == "toy").then(|| json!({"root": view.paths.server_root()}))
    }
    fn ready_when(&self) -> ReadyWhen {
        self.ready.clone()
    }
    fn diagnostics(&self) -> Diagnostics {
        self.diagnostics.clone()
    }
    /// `toy/diagnose` for the file's server path.
    fn diagnostics_requests(&self, view: &ViewContext<'_>, file: &WorkspacePath) -> Vec<Request> {
        vec![Request {
            method: "toy/diagnose".into(),
            params: json!({"file": view.paths.server_path(file)}),
        }]
    }
    /// The answer's `items`.
    fn diagnostics_in_answer(&self, answer: &Value) -> Vec<Value> {
        answer["items"].as_array().cloned().unwrap_or_default()
    }
    fn file_moved_by_rename_request(
        &self,
        view: &ViewContext<'_>,
        file: &WorkspacePath,
        position: &Value,
    ) -> Option<Request> {
        self.asks_moves.then(|| Request {
            method: "toy/moves".into(),
            params: json!({"file": view.paths.server_path(file), "position": position}),
        })
    }
    /// The answer's `from` and `to`, with the new name as `to`'s file name.
    fn file_moved_by_rename(&self, answer: &Value, new_name: &str) -> Option<MovedFile> {
        Some(MovedFile {
            from: PathBuf::from(answer.get("from")?.as_str()?),
            to: PathBuf::from(answer.get("to")?.as_str()?).join(new_name),
        })
    }
    fn check_new_name(&self, name: &str, moves: Option<&MovedFile>) -> Result<(), String> {
        let bad: &[char] = if moves.is_some() { &['/'] } else { &[' ', '.'] };
        if self.checks_names && name.contains(bad) {
            return Err(format!("{name:?} is not a toy name"));
        }
        Ok(())
    }
    fn missing_from_checkout(&self, view: &ViewContext<'_>) -> Vec<CoverageGap> {
        if !self.needs_modules || view.paths.server_root().join("toy_modules").is_dir() {
            return Vec::new();
        }
        vec![CoverageGap {
            reason: GapReason::Other,
            path: None,
            detail: "toy_modules is not installed".into(),
        }]
    }
    fn deleted_file(&self) -> DeletedFile {
        self.deleted.clone()
    }
    fn open_every(&self) -> Option<OpenEvery> {
        self.open_every.clone()
    }
    fn language_id(
        &self,
        _: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        path.as_str().ends_with(".toy").then(|| "toy".into())
    }
    fn accepts_base_checkout(&self) -> bool {
        self.accepts_base
    }

    fn extensions(&self) -> Extensions {
        self.extensions
    }
    fn shutdown_grace(&self) -> Duration {
        Duration::from_millis(500)
    }
}

/// A directory removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "crosscut-lsp-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn write(&self, path: &str, text: &str) {
        let file = self.0.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn wp(path: &str) -> WorkspacePath {
    WorkspacePath::new(path).unwrap()
}

pub fn content(bytes: &[u8]) -> ContentId {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let word = hasher.finish().to_le_bytes();
    let mut id = [0u8; 32];
    for chunk in id.chunks_mut(8) {
        chunk.copy_from_slice(&word);
    }
    ContentId(id)
}

pub const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// A revision held in memory. `differences` are its differences from its base; with no base
/// they are the whole view.
pub struct FakeSnapshot {
    pub revision: WorkspaceRevision,
    pub root: PathBuf,
    pub files: BTreeMap<WorkspacePath, Vec<u8>>,
    pub base: Option<SnapshotBase>,
    pub differences: Vec<FileChange>,
    pub superseded: HashSet<WorkspacePath>,
    /// Files whose reads fail with an I/O error.
    pub failing: HashSet<WorkspacePath>,
    /// A file whose first read waits until the test sends on the channel.
    pub gate: Mutex<Option<(WorkspacePath, mpsc::Receiver<()>)>>,
}

impl FakeSnapshot {
    pub fn new(sequence: u64, root: &Path, files: &[(&str, &str)]) -> Self {
        Self {
            revision: WorkspaceRevision {
                workspace_id: WorkspaceId(1),
                sequence,
            },
            root: root.to_path_buf(),
            files: files
                .iter()
                .map(|(p, t)| (wp(p), t.as_bytes().to_vec()))
                .collect(),
            base: None,
            differences: Vec::new(),
            superseded: HashSet::new(),
            failing: HashSet::new(),
            gate: Mutex::default(),
        }
    }

    /// Stored against a base of `TREE`, differing from it in `changed` (paths in this view)
    /// and `removed`.
    pub fn on_base(mut self, changed: &[&str], removed: &[&str]) -> Self {
        self.base = Some(SnapshotBase {
            map: BaseMapKey([7; 32]),
            tree: Some(TreeId(TREE.into())),
            conversion: [3; 32],
        });
        let mut differences: Vec<FileChange> = changed
            .iter()
            .map(|p| FileChange::Upsert(self.entry_of(&wp(p)).unwrap()))
            .chain(removed.iter().map(|p| FileChange::Remove(wp(p))))
            .collect();
        differences.sort_by_key(|c| match c {
            FileChange::Upsert(e) => e.path.as_str().to_owned(),
            FileChange::Remove(p) => p.as_str().to_owned(),
        });
        self.differences = differences;
        self
    }

    fn entry_of(&self, path: &WorkspacePath) -> Option<FileEntry> {
        self.files.get(path).map(|bytes| FileEntry {
            path: path.clone(),
            content: content(bytes),
            size: bytes.len() as u64,
            extraction: None,
        })
    }
}

impl Snapshot for FakeSnapshot {
    fn revision(&self) -> WorkspaceRevision {
        self.revision
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn entry(
        &self,
        _: &RequestContext,
        path: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError> {
        Ok(self.entry_of(path))
    }
    fn entries(
        &self,
        _: &RequestContext,
        _under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError> {
        Ok(self
            .files
            .keys()
            .filter(|p| after.is_none_or(|a| p.as_str() > a.as_str()))
            .take(limit as usize)
            .filter_map(|p| self.entry_of(p))
            .collect())
    }
    fn base(&self) -> Option<SnapshotBase> {
        self.base.clone()
    }
    fn differences(
        &self,
        _: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        Ok(self
            .differences
            .iter()
            .filter(|c| {
                let p = match c {
                    FileChange::Upsert(e) => &e.path,
                    FileChange::Remove(p) => p,
                };
                after.is_none_or(|a| p.as_str() > a.as_str())
            })
            .take(limit as usize)
            .cloned()
            .collect())
    }
    fn read(&self, _: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        if self.superseded.contains(path) {
            return Err(SnapshotError::Superseded(path.clone()));
        }
        let gated = {
            let mut gate = self.gate.lock().unwrap();
            match gate.take() {
                Some((gated, wait)) if &gated == path => Some(wait),
                other => {
                    *gate = other;
                    None
                }
            }
        };
        if let Some(wait) = gated {
            let _ = wait.recv();
        }
        if self.failing.contains(path) {
            return Err(SnapshotError::Io(format!(
                "{} could not be read",
                path.as_str()
            )));
        }
        self.files
            .get(path)
            .map(|b| Arc::from(b.as_slice()))
            .ok_or_else(|| SnapshotError::NotInRevision(path.clone()))
    }
}

pub struct FakeCheckout {
    pub dir: TempDir,
    pub repository: RepositoryId,
    pub tree: TreeId,
    pub conversion: [u8; 32],
}

impl FakeCheckout {
    pub fn new(files: &[(&str, &str)]) -> Arc<Self> {
        let dir = TempDir::new("base");
        for (path, text) in files {
            dir.write(path, text);
        }
        Arc::new(Self {
            dir,
            repository: RepositoryId(1),
            tree: TreeId(TREE.into()),
            conversion: [3; 32],
        })
    }
}

impl BaseCheckout for FakeCheckout {
    fn root(&self) -> &Path {
        &self.dir.0
    }
    fn repository(&self) -> RepositoryId {
        self.repository
    }
    fn tree(&self) -> &TreeId {
        &self.tree
    }
    fn conversion(&self) -> [u8; 32] {
        self.conversion
    }
}

pub fn spec(root: &Path, anchor: Option<&str>, base: bool) -> ViewSpec {
    ViewSpec {
        repository: RepositoryId(1),
        workspace: WorkspaceId(1),
        root: root.to_path_buf(),
        project_id: ProjectContextId(1),
        project: ProjectCandidate {
            source_files: None,
            key: "toy-project".into(),
            kind_label: "toy project".into(),
            display_name: "Toy".into(),
            anchor: anchor.map(wp),
        },
        inputs: InputFingerprint([0; 32]),
        settings: SettingValue::empty_table(),
        base: base.then(|| ViewBase {
            tree: TreeId(TREE.into()),
            conversion: [3; 32],
            inputs_changed: false,
        }),
    }
}

/// A checkout's disk as the service reports it: the revision sequence the disk has reached,
/// zero for one that has not moved since any revision.
#[derive(Default)]
pub struct Disk(AtomicU64);

impl Disk {
    /// The watcher reported changes that the revision `sequence` captures.
    pub fn moved_to(&self, sequence: u64) {
        self.0.store(sequence, Ordering::SeqCst);
    }
}

impl CheckoutActivity for Disk {
    fn changed_after(&self, revision: WorkspaceRevision) -> bool {
        self.0.load(Ordering::SeqCst) > revision.sequence
    }
}

/// A checkout nothing writes to.
pub fn quiet() -> Arc<Disk> {
    Arc::default()
}

/// A cancellation signal the test fires.
#[derive(Default)]
pub struct Trigger(AtomicBool);

impl Trigger {
    pub fn fire(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CancelSignal for Trigger {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            while !self.is_cancelled() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }
}

/// A location the fake returns: `file` beneath `root`, in the URI form servers send with a
/// lower-case, encoded drive colon.
pub fn odd_uri(path: &Path) -> String {
    let uri = file_uri(path);
    // file:///C:/x -> file:///c%3A/x
    let (head, tail) = uri.split_at("file:///".len());
    let mut chars = tail.chars();
    let drive = chars.next().unwrap().to_ascii_lowercase();
    let rest: String = chars.collect();
    match rest.strip_prefix(':') {
        Some(rest) => format!("{head}{drive}%3A{rest}"),
        None => uri,
    }
}

pub fn range(sl: u32, sc: u32, el: u32, ec: u32) -> Value {
    json!({"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}})
}

/// Waits for a condition the worker reaches on its own.
pub async fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
