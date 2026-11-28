//! One LSP session: a connection, what the server told it, and what it asked for.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::semantic::{PathMap, Readiness, ResolvedFile, ViewSpec};
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::jsonrpc::{CallError, Connection, Incoming, METHOD_NOT_FOUND, RpcError};
use crate::settings::ServerBlock;
use crate::text::{Counting, encoding_name};
use crate::uri::{file_uri, uri_path};
use crate::{LspServer, Program, ReadyWhen, ViewContext};

/// Diagnostics the server last published for one file.
#[derive(Clone, Debug)]
pub(crate) struct Published {
    pub version: Option<i64>,
    pub items: Vec<Value>,
    /// Increases with every publication the session receives, for any file.
    pub sequence: u64,
}

/// What the session's handler shares with the worker.
pub(crate) struct SessionState {
    server: Arc<dyn LspServer>,
    spec: ViewSpec,
    paths: PathMap,
    /// The view's `server` block, over the plugin's configuration answers.
    block: ServerBlock,
    /// Readiness, and how many times it has changed.
    readiness: watch::Sender<(Readiness, u64)>,
    /// Work-done progress tokens in flight, with their titles.
    progress: Mutex<HashMap<String, String>>,
    /// The tokens of progress begun once a notification-signalled server was ready. While
    /// any is open the session is reloading; it is ready again at the next signal, or once
    /// all of them have ended, since a server sends its signal once per load batch and not
    /// for other work it reports as progress.
    reloads: Mutex<HashSet<String>>,
    /// Registrations by ID: the method and its options.
    registrations: Mutex<HashMap<String, (String, Value)>>,
    /// Counts registrations and unregistrations, so a waiter can wait for the next.
    registered: watch::Sender<u64>,
    diagnostics: Mutex<HashMap<WorkspacePath, Published>>,
    /// Counts publications, so a waiter can wait for the next one.
    published: watch::Sender<u64>,
    /// The worker's stop signal, which `crosscut/failed` sets.
    stopped: Arc<watch::Sender<Option<String>>>,
}

/// The Crosscut notification that carries a request's coverage gaps (ADR 0005 §8).
pub(crate) const COVERAGE: &str = "$/crosscut/coverage";
/// The Crosscut notification that the server's load failed (ADR 0005 §8).
const FAILED: &str = "crosscut/failed";

impl SessionState {
    pub(crate) fn new(
        server: Arc<dyn LspServer>,
        spec: ViewSpec,
        paths: PathMap,
        stopped: Arc<watch::Sender<Option<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            block: ServerBlock::of(&spec.settings),
            spec,
            paths,
            readiness: watch::channel((Readiness::Loading, 0)).0,
            progress: Mutex::default(),
            reloads: Mutex::default(),
            registrations: Mutex::default(),
            registered: watch::channel(0).0,
            diagnostics: Mutex::default(),
            published: watch::channel(0).0,
            stopped,
        })
    }

    pub(crate) fn readiness(&self) -> Readiness {
        self.readiness.borrow().0.clone()
    }

    pub(crate) fn block(&self) -> &ServerBlock {
        &self.block
    }

    pub(crate) fn server(&self) -> &dyn LspServer {
        self.server.as_ref()
    }

    /// Every file the server has published diagnostics for.
    pub(crate) fn published_paths(&self) -> Vec<WorkspacePath> {
        self.diagnostics.lock().unwrap().keys().cloned().collect()
    }

    pub(crate) fn set_readiness(&self, readiness: Readiness) {
        self.readiness.send_if_modified(|(current, changes)| {
            // A failure is final.
            if matches!(current, Readiness::Failed { .. }) || *current == readiness {
                return false;
            }
            *current = readiness;
            *changes += 1;
            true
        });
    }

    fn mark_loading(&self) {
        let next = match self.readiness() {
            Readiness::Ready | Readiness::Reloading => Readiness::Reloading,
            _ => Readiness::Loading,
        };
        self.set_readiness(next);
    }

    pub(crate) fn published(&self, path: &WorkspacePath) -> Option<Published> {
        self.diagnostics.lock().unwrap().get(path).cloned()
    }

    pub(crate) fn publication_count(&self) -> u64 {
        *self.published.borrow()
    }

    /// Resolves once a publication beyond `seen` has arrived.
    pub(crate) async fn next_publication(&self, seen: u64) {
        let mut receiver = self.published.subscribe();
        let _ = receiver.wait_for(|count| *count > seen).await;
    }

    /// The options of every registration for a method, in a stable order.
    pub(crate) fn registrations_of(&self, method: &str) -> Vec<Value> {
        let registrations = self.registrations.lock().unwrap();
        let mut found: Vec<(&String, &Value)> = registrations
            .iter()
            .filter(|(_, (registered, _))| registered == method)
            .map(|(id, (_, options))| (id, options))
            .collect();
        found.sort_by(|a, b| a.0.cmp(b.0));
        found
            .into_iter()
            .map(|(_, options)| options.clone())
            .collect()
    }

    /// The patterns the server asked to watch, relative to the server root.
    pub(crate) fn watched(&self) -> Option<GlobSet> {
        let registrations = self.registrations.lock().unwrap();
        let mut builder = GlobSetBuilder::new();
        let mut any = false;
        for (method, options) in registrations.values() {
            if method != "workspace/didChangeWatchedFiles" {
                continue;
            }
            let watchers = options.get("watchers").and_then(Value::as_array);
            for watcher in watchers.into_iter().flatten() {
                let Some(pattern) = self.watch_pattern(watcher.get("globPattern")) else {
                    continue;
                };
                if let Ok(glob) = GlobBuilder::new(&pattern)
                    .case_insensitive(true)
                    .literal_separator(true)
                    .build()
                {
                    builder.add(glob);
                    any = true;
                }
            }
        }
        any.then(|| builder.build().ok()).flatten()
    }

    /// A glob relative to the server root: a plain pattern, or a relative pattern whose base
    /// lies beneath the root.
    fn watch_pattern(&self, glob: Option<&Value>) -> Option<String> {
        match glob? {
            Value::String(pattern) => {
                // An absolute pattern under the root becomes relative to it.
                let root = self
                    .paths
                    .server_root()
                    .to_string_lossy()
                    .replace('\\', "/");
                let pattern = pattern.replace('\\', "/");
                let under = pattern.len() > root.len()
                    && pattern.is_char_boundary(root.len())
                    && pattern[..root.len()].eq_ignore_ascii_case(&root);
                Some(if under {
                    pattern[root.len()..].trim_start_matches('/').to_owned()
                } else {
                    pattern
                })
            }
            Value::Object(relative) => {
                let base = relative.get("baseUri")?;
                let base = base.as_str().or_else(|| base.get("uri")?.as_str())?;
                let pattern = relative.get("pattern")?.as_str()?;
                match self.paths.resolve(&uri_path(base)?) {
                    ResolvedFile::Workspace(prefix) => {
                        Some(format!("{}/{pattern}", prefix.as_str()))
                    }
                    ResolvedFile::External(path) if path == self.paths.server_root() => {
                        Some(pattern.to_owned())
                    }
                    // A path never resolves to a generated document.
                    ResolvedFile::External(_) | ResolvedFile::Generated(_) => None,
                }
            }
            _ => None,
        }
    }

    pub(crate) fn context(&self) -> ViewContext<'_> {
        ViewContext {
            spec: &self.spec,
            paths: &self.paths,
        }
    }
}

impl Incoming for SessionState {
    fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "workspace/configuration" => {
                let items = params.get("items").and_then(Value::as_array);
                let answers: Vec<Value> = items
                    .into_iter()
                    .flatten()
                    .map(|item| {
                        let section = item.get("section").and_then(Value::as_str).unwrap_or("");
                        self.block
                            .configuration(
                                section,
                                self.server.configuration(&self.context(), section),
                            )
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                Ok(Value::Array(answers))
            }
            "client/registerCapability" => {
                let mut registrations = self.registrations.lock().unwrap();
                let list = params.get("registrations").and_then(Value::as_array);
                for registration in list.into_iter().flatten() {
                    let id = registration.get("id").and_then(Value::as_str).unwrap_or("");
                    let method = registration.get("method").and_then(Value::as_str);
                    let options = registration.get("registerOptions").cloned();
                    if let Some(method) = method {
                        registrations.insert(
                            id.to_owned(),
                            (method.to_owned(), options.unwrap_or(Value::Null)),
                        );
                    }
                }
                drop(registrations);
                self.registered.send_modify(|count| *count += 1);
                Ok(Value::Null)
            }
            "client/unregisterCapability" => {
                let mut registrations = self.registrations.lock().unwrap();
                // The protocol spells the field this way.
                let list = params.get("unregisterations").and_then(Value::as_array);
                for registration in list.into_iter().flatten() {
                    if let Some(id) = registration.get("id").and_then(Value::as_str) {
                        registrations.remove(id);
                    }
                }
                drop(registrations);
                self.registered.send_modify(|count| *count += 1);
                Ok(Value::Null)
            }
            "window/workDoneProgress/create" | "window/showMessageRequest" => Ok(Value::Null),
            "workspace/workspaceFolders" => Ok(json!([{
                "uri": file_uri(self.paths.server_root()),
                "name": "root",
            }])),
            "workspace/applyEdit" => Ok(json!({
                "applied": false,
                "failureReason": "the client applies edits only through its own edit service",
            })),
            "window/showDocument" => Ok(json!({"success": false})),
            _ => Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("the client does not implement {method}"),
            }),
        }
    }

    fn correlated(&self) -> Option<&str> {
        self.server.extensions().coverage.then_some(COVERAGE)
    }

    fn notification(&self, method: &str, params: Value) {
        if method == FAILED && self.server.extensions().failure {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("the language server reported a failure without a reason");
            let reason = format!("the language server failed: {reason}");
            self.set_readiness(Readiness::Failed {
                reason: reason.clone(),
            });
            self.stopped.send_if_modified(|current| {
                current.is_none().then(|| *current = Some(reason)).is_some()
            });
            return;
        }
        let ready = self.server.ready_when();
        if let ReadyWhen::Notification(signal) = &ready
            && method == signal
        {
            self.reloads.lock().unwrap().clear();
            self.set_readiness(Readiness::Ready);
            return;
        }
        match method {
            "$/progress" => {
                let token = match params.get("token") {
                    Some(Value::String(token)) => token.clone(),
                    Some(other) => other.to_string(),
                    None => return,
                };
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                match value.get("kind").and_then(Value::as_str) {
                    Some("begin") => {
                        let title = value.get("title").and_then(Value::as_str).unwrap_or("");
                        self.progress
                            .lock()
                            .unwrap()
                            .insert(token.clone(), title.to_owned());
                        match &ready {
                            ReadyWhen::ProgressEnds(prefix)
                                if title.starts_with(prefix.as_str()) =>
                            {
                                self.mark_loading()
                            }
                            // A load batch, or other work, in progress: answers may be stale
                            // until the next signal or until that work ends.
                            ReadyWhen::Notification(_)
                                if matches!(
                                    self.readiness(),
                                    Readiness::Ready | Readiness::Reloading
                                ) =>
                            {
                                self.reloads.lock().unwrap().insert(token);
                                self.set_readiness(Readiness::Reloading)
                            }
                            _ => {}
                        }
                    }
                    Some("end") => {
                        let title = self.progress.lock().unwrap().remove(&token);
                        if let (ReadyWhen::ProgressEnds(prefix), Some(title)) = (&ready, title)
                            && title.starts_with(prefix.as_str())
                        {
                            self.set_readiness(Readiness::Ready);
                        }
                        if let ReadyWhen::Notification(_) = &ready {
                            let mut reloads = self.reloads.lock().unwrap();
                            if reloads.remove(&token)
                                && reloads.is_empty()
                                && self.readiness() == Readiness::Reloading
                            {
                                drop(reloads);
                                self.set_readiness(Readiness::Ready);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "textDocument/publishDiagnostics" => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return;
                };
                let Some(path) = uri_path(uri) else { return };
                let ResolvedFile::Workspace(path) = self.paths.resolve(&path) else {
                    return;
                };
                let items = params
                    .get("diagnostics")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let version = params.get("version").and_then(Value::as_i64);
                let mut store = self.diagnostics.lock().unwrap();
                let sequence = *self.published.borrow() + 1;
                store.insert(
                    path,
                    Published {
                        version,
                        items,
                        sequence,
                    },
                );
                self.published.send_replace(sequence);
            }
            _ => {}
        }
    }
}

/// A started session: the connection and what `initialize` negotiated.
pub(crate) struct Session {
    pub connection: Arc<Connection>,
    pub state: Arc<SessionState>,
    pub counting: Counting,
    pub server_info: (String, String),
    /// The `...Provider` capabilities `initialize` declared, other than `false` or `null`.
    providers: HashSet<String>,
    /// When each document was last opened or changed, for settling unversioned diagnostics.
    pub changed: Mutex<HashMap<WorkspacePath, Instant>>,
}

impl Session {
    /// Runs `initialize`, `initialized` and the plugin's notifications after it.
    pub(crate) async fn initialize(
        cx: &RequestContext,
        connection: Arc<Connection>,
        state: Arc<SessionState>,
    ) -> Result<Self, CallError> {
        let server = state.server.clone();
        let wanted = server.position_encoding();
        let root = state.paths.server_root().to_path_buf();
        let root_uri = file_uri(&root);
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "crosscut", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri,
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": [{"uri": root_uri, "name": "root"}],
            "initializationOptions": server.initialization_options(&state.context()),
            "capabilities": client_capabilities(wanted),
        });
        let result = connection.request(cx, "initialize", params).await?;
        let capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let encoding = match capabilities.get("positionEncoding").and_then(Value::as_str) {
            None | Some("utf-16") => PositionEncoding::Utf16,
            Some("utf-8") if wanted == PositionEncoding::Utf8 => PositionEncoding::Utf8,
            Some(other) => {
                return Err(CallError::Server(RpcError {
                    code: 0,
                    message: format!("the server chose the position encoding {other}"),
                }));
            }
        };
        let providers = capabilities
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| {
                key.ends_with("Provider") && !matches!(value, Value::Null | Value::Bool(false))
            })
            .map(|(key, _)| key.clone())
            .collect();
        // A statically declared pull-diagnostics provider counts as a registration.
        if capabilities.get("diagnosticProvider").is_some() {
            state.registrations.lock().unwrap().insert(
                "static:textDocument/diagnostic".into(),
                (
                    "textDocument/diagnostic".into(),
                    capabilities["diagnosticProvider"].clone(),
                ),
            );
        }
        let info = result.get("serverInfo");
        let name = info
            .and_then(|i| i.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let program = match server.launch().program {
                    Program::OnPath(name) => PathBuf::from(name),
                    Program::Bundled(relative) | Program::InServerRoot(relative) => relative,
                };
                program
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let version = info
            .and_then(|i| i.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        connection.notify("initialized", json!({}));
        for notification in server.after_initialized(&state.context()) {
            connection.notify(&notification.method, notification.params);
        }
        if server.ready_when() == ReadyWhen::Initialized {
            state.set_readiness(Readiness::Ready);
        }
        Ok(Self {
            connection,
            state,
            counting: Counting {
                encoding,
                mark: server.byte_order_mark(),
            },
            server_info: (name, version),
            providers,
            changed: Mutex::default(),
        })
    }

    /// Whether the server answers `method`: it declared `provider` in `initialize`, or
    /// registered the method since.
    pub(crate) async fn offers(&self, provider: &str, method: &str) -> bool {
        self.providers.contains(provider) || !self.registered(method).await.is_empty()
    }

    /// The options of every registration for `method`, once the server has made one or its
    /// load has ended. A server registers its dynamic capabilities as it starts, which can
    /// come after a first call: a worker process starting on a busy machine had not registered
    /// diagnostics 350 ms after `initialized`, and the calls sent then were refused.
    pub(crate) async fn registered(&self, method: &str) -> Vec<Value> {
        let mut registered = self.state.registered.subscribe();
        let mut readiness = self.state.readiness.subscribe();
        loop {
            registered.borrow_and_update();
            readiness.borrow_and_update();
            let found = self.state.registrations_of(method);
            if !found.is_empty() || self.readiness() != Readiness::Loading {
                return found;
            }
            tokio::select! {
                _ = registered.changed() => {}
                _ = readiness.changed() => {}
                _ = self.connection.closed() => {}
            }
        }
    }

    pub(crate) fn uri(&self, path: &WorkspacePath) -> String {
        file_uri(&self.state.paths.server_path(path))
    }

    pub(crate) fn paths(&self) -> &PathMap {
        &self.state.paths
    }

    pub(crate) fn touched(&self, path: &WorkspacePath) {
        self.changed
            .lock()
            .unwrap()
            .insert(path.clone(), Instant::now());
    }

    pub(crate) fn last_change(&self, path: &WorkspacePath) -> Option<Instant> {
        self.changed.lock().unwrap().get(path).copied()
    }

    /// Readiness, failed once the connection has ended.
    pub(crate) fn readiness(&self) -> Readiness {
        self.mark().0
    }

    /// Readiness with a count of its changes, so a caller can tell whether it changed
    /// between two readings. A failure the server reported outlasts the connection it
    /// closes afterwards.
    pub(crate) fn mark(&self) -> (Readiness, u64) {
        let (readiness, changes) = self.state.readiness.borrow().clone();
        match self.connection.closed_reason() {
            Some(_) if matches!(readiness, Readiness::Failed { .. }) => (readiness, u64::MAX),
            Some(reason) => (Readiness::Failed { reason }, u64::MAX),
            None => (readiness, changes),
        }
    }
}

fn client_capabilities(encoding: PositionEncoding) -> Value {
    json!({
        "general": {"positionEncodings": [encoding_name(encoding)]},
        "workspace": {
            "applyEdit": false,
            "configuration": true,
            "workspaceFolders": true,
            "didChangeWatchedFiles": {"dynamicRegistration": true, "relativePatternSupport": true},
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
        "textDocument": {
            "synchronization": {"dynamicRegistration": true, "didSave": true},
            "definition": {"linkSupport": true},
            "references": {},
            "rename": {"prepareSupport": false},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "implementation": {"linkSupport": true},
            "callHierarchy": {},
            "publishDiagnostics": {"versionSupport": true},
            "diagnostic": {"dynamicRegistration": true},
        },
        "window": {"workDoneProgress": true},
    })
}
