//! One view inside a worker: its session, the documents it shows the server, and the state
//! each answer is computed from.
//!
//! A request takes the view's current state and computes from it alone; a sync builds the
//! next state completely before it changes anything, then shows the server its documents
//! and installs the state in one step. A request that finds the state replaced while it ran
//! computes again from the new one, so no answer mixes two revisions.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use crosscut_contracts::capability::Operation;
use crosscut_contracts::edit::{FileOperation, TextEdit};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, Snapshot, SnapshotError};
use crosscut_contracts::semantic::{
    Diagnostic, GeneratedDocument, PathMap, ResolvedFile, ResolvedLocation, Severity, ViewId,
    ViewSource, ViewSpec,
};
use crosscut_contracts::source::{ContentId, SourcePosition, WorkspacePath};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::jsonrpc::{CallError, INTERNAL_ERROR, METHOD_NOT_FOUND, NOT_ANSWERED};
use crate::session::Session;
use crate::text::Text;
use crate::uri::{GENERATED, uri_path};
use crate::worker::{Proc, describe, gap, snapshot_error, superseded};

/// Results shared by identical requests on one revision, so pages of one answer come from
/// one backend call and concurrent identical requests make one.
const CACHED_CALLS: usize = 64;

pub(crate) type Shared = Arc<dyn Any + Send + Sync>;

/// What a view answers from.
pub(crate) struct ViewState {
    pub snapshot: Arc<dyn Snapshot>,
    /// For a view reading a base checkout: every file in which it differs from the base.
    pub differences: HashMap<WorkspacePath, FileChange>,
    /// Base files the server was told are deleted with a watched-file event.
    pub deleted_by_event: HashSet<WorkspacePath>,
    /// Overlay files that could not be shown to the server, with why.
    pub unsent: BTreeMap<WorkspacePath, CoverageGap>,
    /// The text of every document this state keeps open.
    pub texts: HashMap<WorkspacePath, Arc<Text>>,
    /// The document opened so the server loads, when the view has no overlay document.
    pub anchor: Option<WorkspacePath>,
    /// For a server shown every file ([`crate::OpenEvery`]): the files it was shown.
    pub every: Option<Every>,
    /// Publications the session had received when this state was installed. A pushed
    /// publication from before then may describe the previous revision.
    pub published_at: u64,
}

impl ViewState {
    pub(crate) fn empty(snapshot: Arc<dyn Snapshot>) -> Self {
        Self {
            snapshot,
            differences: HashMap::new(),
            deleted_by_event: HashSet::new(),
            unsent: BTreeMap::new(),
            texts: HashMap::new(),
            anchor: None,
            every: None,
            published_at: 0,
        }
    }
}

/// The files [`crate::OpenEvery`] names that a view shows its server: the first `limit` of
/// them in path order, the order of [`Snapshot::entries`], so no file past the last kept one
/// is kept.
#[derive(Clone, Debug, Default)]
pub(crate) struct Every {
    pub kept: BTreeSet<WorkspacePath>,
    /// How many files the view holds that the rule names, kept or not.
    pub total: usize,
}

/// A change to what the server has open, decided before any is sent.
pub(crate) enum DocAction {
    /// Open the document, or replace its text, and keep it open.
    Show(WorkspacePath, Arc<Text>),
    Close(WorkspacePath),
    /// A watched-file event: 1 created, 2 changed, 3 deleted.
    Event(WorkspacePath, u8),
}

/// A document the session has open.
struct Doc {
    version: i64,
    text: Arc<Text>,
    /// Kept open by the view's state rather than by requests.
    persistent: bool,
    /// Requests holding a temporary document open.
    holders: usize,
}

/// Results of calls on the current state. Cleared when the state is replaced.
#[derive(Default)]
struct Cache {
    cells: HashMap<u64, Arc<OnceCell<Shared>>>,
    order: VecDeque<u64>,
}

/// A view's session once it is initialized, and what it runs in.
pub(crate) struct Started {
    pub session: Session,
    /// The process this view's session runs in: its own, or the worker's daemon.
    pub proc: Arc<Proc>,
    /// Set for a daemon session, to end the socket on close.
    pub socket: Option<TcpStream>,
    pub owns_process: bool,
}

pub(crate) struct View {
    pub id: ViewId,
    pub spec: ViewSpec,
    pub source: ViewSource,
    pub session: Session,
    /// The process this view's session runs in: its own, or the worker's daemon.
    pub proc: Arc<Proc>,
    /// Set for a daemon session, to end the socket on close.
    pub socket: Option<TcpStream>,
    pub owns_process: bool,
    pub closing: Arc<AtomicBool>,
    state: Mutex<Arc<ViewState>>,
    /// Serializes syncs. Requests never wait on it.
    pub sync_lock: tokio::sync::Mutex<()>,
    docs: Mutex<HashMap<WorkspacePath, Doc>>,
    next_version: AtomicI64,
    cache: Mutex<Cache>,
}

/// What a file of the view holds, as of a state's revision.
pub(crate) enum Lookup {
    Text(Arc<Text>),
    /// Deleted by the view from its base.
    Deleted,
    /// Not in the revision: excluded from the index, or written after the revision.
    Absent,
    /// The view's own checkout has newer bytes than the revision.
    Superseded,
    Unreadable(String),
}

impl View {
    pub(crate) fn new(
        id: ViewId,
        spec: ViewSpec,
        source: ViewSource,
        started: Started,
        snapshot: Arc<dyn Snapshot>,
    ) -> Self {
        Self {
            id,
            spec,
            source,
            session: started.session,
            proc: started.proc,
            socket: started.socket,
            owns_process: started.owns_process,
            closing: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(Arc::new(ViewState::empty(snapshot))),
            sync_lock: tokio::sync::Mutex::new(()),
            docs: Mutex::default(),
            next_version: AtomicI64::new(1),
            cache: Mutex::default(),
        }
    }

    pub(crate) fn current(&self) -> Arc<ViewState> {
        self.state.lock().unwrap().clone()
    }

    pub(crate) fn is_current(&self, state: &Arc<ViewState>) -> bool {
        Arc::ptr_eq(&self.state.lock().unwrap(), state)
    }

    /// Shows the server `actions` and makes `state` the view's state. Nothing here can fail,
    /// so a sync either installs a whole state or changes nothing.
    pub(crate) fn install(&self, mut state: ViewState, actions: Vec<DocAction>) {
        state.published_at = self.session.state.publication_count();
        let mut docs = self.docs.lock().unwrap();
        let mut events = Vec::new();
        for action in actions {
            match action {
                DocAction::Show(path, text) => self.show(&mut docs, &path, text, true),
                DocAction::Close(path) => self.close(&mut docs, &path),
                DocAction::Event(path, kind) => {
                    events.push(json!({"uri": self.session.uri(&path), "type": kind}));
                }
            }
        }
        if !events.is_empty() {
            self.session.connection.notify(
                "workspace/didChangeWatchedFiles",
                json!({"changes": events}),
            );
        }
        // The cache is locked across the swap, so no result of the old state is cached
        // after it is cleared.
        let mut cache = self.cache.lock().unwrap();
        *self.state.lock().unwrap() = Arc::new(state);
        cache.cells.clear();
        cache.order.clear();
    }

    /// Opens a document or brings its text up to date. Called with the documents locked, so
    /// the decision and the message it sends are one step.
    fn show(
        &self,
        docs: &mut HashMap<WorkspacePath, Doc>,
        path: &WorkspacePath,
        text: Arc<Text>,
        persistent: bool,
    ) {
        if let Some(doc) = docs.get_mut(path) {
            if persistent {
                doc.persistent = true;
            } else if !doc.persistent {
                doc.holders += 1;
            }
            let counting = self.session.counting;
            if doc.text.document(counting) != text.document(counting) {
                let version = self.next_version.fetch_add(1, Ordering::Relaxed);
                self.session.connection.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": self.session.uri(path), "version": version},
                        "contentChanges": [{"text": text.document(counting)}],
                    }),
                );
                self.session.touched(path);
                doc.version = version;
                doc.text = text;
            }
            return;
        }
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        let language = self
            .session
            .state
            .server()
            .language_id(&self.spec.settings, path)
            .unwrap_or_default();
        self.session.connection.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": self.session.uri(path),
                "languageId": language,
                "version": version,
                "text": text.document(self.session.counting),
            }}),
        );
        self.session.touched(path);
        docs.insert(
            path.clone(),
            Doc {
                version,
                text,
                persistent,
                holders: usize::from(!persistent),
            },
        );
    }

    fn close(&self, docs: &mut HashMap<WorkspacePath, Doc>, path: &WorkspacePath) {
        if docs.remove(path).is_some() {
            self.session.connection.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": self.session.uri(path)}}),
            );
        }
    }

    pub(crate) fn version_of(&self, path: &WorkspacePath) -> Option<i64> {
        self.docs.lock().unwrap().get(path).map(|doc| doc.version)
    }

    /// Holds `path` open as a document with `text`, as of `state`, while a request runs,
    /// when the server could otherwise read other bytes from disk, or when `always`.
    /// Dropping the guard closes a document the request opened once no other request holds
    /// it. A request whose state a sync has replaced shows the server nothing, since its text
    /// could overwrite what a request on the current state is being answered from: it fails
    /// with [`DomainError::Busy`], and the request computes again on the current state.
    pub(crate) fn hold(
        &self,
        state: &Arc<ViewState>,
        path: &WorkspacePath,
        text: &Arc<Text>,
        always: bool,
    ) -> Result<Option<Held<'_>>, DomainError> {
        // A file the server takes no document for is read from disk.
        if self
            .session
            .state
            .server()
            .language_id(&self.spec.settings, path)
            .is_none()
        {
            return Ok(None);
        }
        let mut docs = self.docs.lock().unwrap();
        // `install` holds the documents while it replaces the state, so this is decided
        // against the state as it stands until the guard is made.
        if !self.is_current(state) {
            return Err(DomainError::Busy(
                "a sync replaced the view's state while the request started".into(),
            ));
        }
        if docs.get(path).is_some_and(|doc| doc.persistent) {
            return Ok(None);
        }
        // A base checkout holds the revision's bytes for every file the view has not changed.
        if !docs.contains_key(path) && matches!(self.source, ViewSource::Base(_)) && !always {
            return Ok(None);
        }
        self.show(&mut docs, path, text.clone(), false);
        Ok(Some(Held {
            view: self,
            path: path.clone(),
        }))
    }

    /// Where the result of one call on `state` is shared: the cached cell while `state` is
    /// current, otherwise a cell of the caller's own.
    pub(crate) fn cell(&self, key: u64, state: &Arc<ViewState>) -> Arc<OnceCell<Shared>> {
        let mut cache = self.cache.lock().unwrap();
        if !self.is_current(state) {
            return Arc::new(OnceCell::new());
        }
        if let Some(cell) = cache.cells.get(&key) {
            return cell.clone();
        }
        while cache.order.len() >= CACHED_CALLS {
            if let Some(old) = cache.order.pop_front() {
                cache.cells.remove(&old);
            }
        }
        let cell = Arc::new(OnceCell::new());
        cache.cells.insert(key, cell.clone());
        cache.order.push_back(key);
        cell
    }

    /// Drops `cell` from the cache, so the next identical call computes again.
    pub(crate) fn forget(&self, key: u64, cell: &Arc<OnceCell<Shared>>) {
        let mut cache = self.cache.lock().unwrap();
        if cache
            .cells
            .get(&key)
            .is_some_and(|cached| Arc::ptr_eq(cached, cell))
        {
            cache.cells.remove(&key);
            cache.order.retain(|k| *k != key);
        }
    }

    pub(crate) fn lookup(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        path: &WorkspacePath,
    ) -> Result<Lookup, DomainError> {
        if let Some(FileChange::Remove(_)) = state.differences.get(path) {
            return Ok(Lookup::Deleted);
        }
        if let Some(text) = state.texts.get(path) {
            return Ok(Lookup::Text(text.clone()));
        }
        let from_snapshot = || match state.snapshot.read(cx, path) {
            Ok(bytes) => Ok(text_or_unreadable(&bytes, path)),
            Err(SnapshotError::NotInRevision(_)) => Ok(Lookup::Absent),
            Err(SnapshotError::Superseded(_)) => Ok(Lookup::Superseded),
            Err(other) => Err(snapshot_error(other)),
        };
        match &self.source {
            ViewSource::Own(_) => from_snapshot(),
            ViewSource::Base(checkout) => {
                if state.differences.contains_key(path) {
                    return from_snapshot();
                }
                let file = PathMap::new(checkout.root().to_path_buf()).server_path(path);
                match std::fs::read(&file) {
                    Ok(bytes) => Ok(text_or_unreadable(&bytes, path)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(Lookup::Absent)
                    }
                    Err(error) => Ok(Lookup::Unreadable(format!(
                        "{} could not be read from the base checkout: {error}",
                        path.as_str()
                    ))),
                }
            }
        }
    }

    /// The text of a file a request names, as of `state`'s revision.
    pub(crate) fn requested_text(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        path: &WorkspacePath,
    ) -> Result<Arc<Text>, DomainError> {
        match self.lookup(cx, state, path)? {
            Lookup::Text(text) => Ok(text),
            Lookup::Deleted | Lookup::Absent => Err(DomainError::InvalidArgument(format!(
                "{} is not in the view's revision",
                path.as_str()
            ))),
            Lookup::Superseded => Err(superseded(path)),
            Lookup::Unreadable(why) => Err(DomainError::Io(why)),
        }
    }

    /// The text of the requested file and the position in it, in the server's encoding.
    pub(crate) fn position(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        at: &SourcePosition,
    ) -> Result<(Arc<Text>, Value), DomainError> {
        let text = self.requested_text(cx, state, &at.path)?;
        let position = text
            .position(at.offset, self.session.counting)
            .ok_or_else(|| {
                DomainError::InvalidArgument(format!(
                    "offset {} is not a character boundary in {}",
                    at.offset,
                    at.path.as_str()
                ))
            })?;
        Ok((text, position))
    }

    /// A request's result, with the coverage gaps the server reported for it.
    pub(crate) async fn call(
        &self,
        cx: &RequestContext,
        operation: Operation,
        method: &str,
        params: Value,
    ) -> Result<(Value, Vec<CoverageGap>), DomainError> {
        let reply = self
            .session
            .connection
            .request_noted(cx, method, params)
            .await
            .map_err(|error| match error {
                CallError::Interrupted(why) => why.into(),
                // A position or a rename the server refuses, such as a new name that is not an
                // identifier, or a position with nothing to resolve, rename or call. Servers
                // differ: one answers such a position with nothing, another with an error, in
                // code 0 or -32602. A failure inside the server, a method it lacks or a
                // dropped request is not a refusal.
                CallError::Server(refused)
                    if matches!(
                        operation,
                        Operation::Definition
                            | Operation::References
                            | Operation::PrepareRename
                            | Operation::Hover
                            | Operation::Implementations
                            | Operation::CallHierarchy
                    ) && ![INTERNAL_ERROR, METHOD_NOT_FOUND].contains(&refused.code)
                        && !NOT_ANSWERED.contains(&refused.code) =>
                {
                    DomainError::InvalidArgument(refused.message)
                }
                // The server answered, so neither its state nor its log explains this.
                CallError::Server(_) => DomainError::Unavailable {
                    operation,
                    reason: describe(&error),
                },
                other => DomainError::Unavailable {
                    operation,
                    reason: self.proc.describe(&describe(&other)),
                },
            })?;
        Ok((reply.result, self.coverage(&reply.notes)))
    }

    /// The gaps of `$/crosscut/coverage` notifications, with server paths translated into
    /// the view. A path outside it stays in the detail.
    fn coverage(&self, notes: &[Value]) -> Vec<CoverageGap> {
        let listed = notes.iter().flat_map(|note| {
            note.get("gaps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        });
        listed
            .map(|item| {
                let field = |name: &str| item.get(name).and_then(Value::as_str);
                let reason = match field("reason") {
                    Some("outside_project") => GapReason::OutsideProject,
                    Some("not_searched") => GapReason::NotSearched,
                    _ => GapReason::Other,
                };
                let detail = field("detail").unwrap_or_default().to_owned();
                let (path, detail) = match field("path").map(PathBuf::from) {
                    None => (None, detail),
                    Some(server) => match self.session.paths().resolve(&server) {
                        ResolvedFile::Workspace(inside) => (Some(inside), detail),
                        _ => (None, format!("{}: {detail}", server.display())),
                    },
                };
                CoverageGap {
                    reason,
                    path,
                    detail,
                }
            })
            .collect()
    }

    /// Locations in any of the forms a server returns, in the view's files. A location in a
    /// file the view deleted from its base is dropped. One in a file the revision does not
    /// hold is read from disk and kept, with a gap; one whose text cannot be read is dropped
    /// with a gap. A generated document's location takes its text from `generated`, by URI;
    /// one missing there is dropped, its gap already recorded.
    pub(crate) fn locations(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        result: &Value,
        generated: &HashMap<String, (GeneratedDocument, Arc<Text>)>,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<Vec<ResolvedLocation>, DomainError> {
        let items = location_items(result);
        let found = self.locate_each(cx, state, &items, generated, gaps)?;
        Ok(found.into_iter().flatten().collect())
    }

    /// Each `(uri, range)` as a location, in order: `None` for one that could not be
    /// resolved, with its gap, or that lies in a file the view has deleted.
    pub(crate) fn locate_each(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        items: &[(&str, &Value)],
        generated: &HashMap<String, (GeneratedDocument, Arc<Text>)>,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<Vec<Option<ResolvedLocation>>, DomainError> {
        let mut texts: HashMap<PathBuf, Option<Arc<Text>>> = HashMap::new();
        let mut out = Vec::with_capacity(items.len());
        for &(uri, range) in items {
            if self.generated_documents() && uri.starts_with(GENERATED) {
                let Some((document, text)) = generated.get(uri) else {
                    out.push(None);
                    continue;
                };
                match text.range(range, self.session.counting) {
                    Some(range) => out.push(Some(ResolvedLocation {
                        file: ResolvedFile::Generated(document.clone()),
                        range,
                    })),
                    None => {
                        out.push(None);
                        gaps.push(gap(
                            GapReason::Other,
                            &document.project,
                            &format!(
                                "the server returned a range outside the generated document {}: {range}",
                                document.hint_name
                            ),
                        ));
                    }
                }
                continue;
            }
            let Some(path) = uri_path(uri) else {
                out.push(None);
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
                    let text = self.location_text(cx, state, &file, &path, gaps)?;
                    texts.insert(path.clone(), text.clone());
                    text
                }
            };
            let Some(text) = text else {
                out.push(None);
                continue;
            };
            match text.range(range, self.session.counting) {
                Some(range) => out.push(Some(ResolvedLocation { file, range })),
                None => {
                    out.push(None);
                    gaps.push(CoverageGap {
                        reason: GapReason::Other,
                        path: match &file {
                            ResolvedFile::Workspace(inside) => Some(inside.clone()),
                            ResolvedFile::External(_) => None,
                            ResolvedFile::Generated(document) => Some(document.project.clone()),
                        },
                        detail: format!("the server returned a range outside the file: {range}"),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Whether the server names generated documents with `crosscut-generated:` URIs.
    pub(crate) fn generated_documents(&self) -> bool {
        self.session.state.server().extensions().generated_documents
    }

    fn location_text(
        &self,
        cx: &RequestContext,
        state: &ViewState,
        file: &ResolvedFile,
        path: &Path,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<Option<Arc<Text>>, DomainError> {
        let from_disk =
            |gaps: &mut Vec<CoverageGap>, inside: Option<&WorkspacePath>| match std::fs::read(path)
                .ok()
                .and_then(|bytes| Text::new(&bytes))
            {
                Some(text) => Some(Arc::new(text)),
                None => {
                    gaps.push(CoverageGap {
                        reason: GapReason::FileUnreadable,
                        path: inside.cloned(),
                        detail: format!("{} could not be read", path.display()),
                    });
                    None
                }
            };
        Ok(match file {
            ResolvedFile::External(_) => from_disk(gaps, None),
            // Locations come from paths here, and a path never names a generated document;
            // `crosscut-generated:` locations are read through the server (ADR 0005 §8).
            ResolvedFile::Generated(document) => {
                gaps.push(gap(
                    GapReason::Other,
                    &document.project,
                    "a generated document's text is read through the server, not from a path",
                ));
                None
            }
            ResolvedFile::Workspace(inside) => match self.lookup(cx, state, inside)? {
                Lookup::Text(text) => Some(text),
                Lookup::Deleted => None,
                Lookup::Absent => {
                    let text = from_disk(gaps, Some(inside));
                    if text.is_some() {
                        gaps.push(gap(
                            GapReason::Other,
                            inside,
                            "the file is not in the view's revision (excluded from the index or written after it); its range was read from disk",
                        ));
                    }
                    text
                }
                Lookup::Superseded => {
                    gaps.push(gap(
                        GapReason::CheckoutChanged,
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
        })
    }

    pub(crate) fn diagnostics(
        &self,
        path: &WorkspacePath,
        text: &Text,
        items: &[Value],
    ) -> Vec<Diagnostic> {
        items
            .iter()
            .filter_map(|item| {
                let range = text.range(item.get("range")?, self.session.counting)?;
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
    pub(crate) fn operations(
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
                // A path never resolves to a generated document.
                ResolvedFile::Generated(_) => Err(DomainError::Internal(
                    "a path resolved to a generated document".into(),
                )),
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
            let uri_of = |field: &str| change[field].as_str().unwrap_or_default().to_owned();
            match change.get("kind").and_then(Value::as_str) {
                Some("create") => operations.push(FileOperation::Create {
                    path: inside(&uri_of("uri"))?,
                    text: String::new(),
                }),
                Some("rename") => {
                    let from = inside(&uri_of("oldUri"))?;
                    operations.push(FileOperation::Rename {
                        expected: expected(&from)?,
                        from,
                        to: inside(&uri_of("newUri"))?,
                    });
                }
                Some("delete") => {
                    let path = inside(&uri_of("uri"))?;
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
                Lookup::Deleted | Lookup::Absent | Lookup::Unreadable(_) => {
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
                    .and_then(|range| text.range(range, self.session.counting))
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

/// The URI and range of each location in a definition or references result, in any of the
/// forms a server returns.
pub(crate) fn location_items(result: &Value) -> Vec<(&str, &Value)> {
    let items: Vec<&Value> = match result {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().collect(),
        single => vec![single],
    };
    items
        .into_iter()
        .filter_map(|item| {
            let uri = item
                .get("targetUri")
                .or_else(|| item.get("uri"))
                .and_then(Value::as_str)?;
            let range = item
                .get("targetSelectionRange")
                .or_else(|| item.get("range"))?;
            Some((uri, range))
        })
        .collect()
}

fn text_or_unreadable(bytes: &[u8], path: &WorkspacePath) -> Lookup {
    match Text::new(bytes) {
        Some(text) => Lookup::Text(Arc::new(text)),
        None => Lookup::Unreadable(format!("{} is not UTF-8 text", path.as_str())),
    }
}

/// A document a request holds open.
pub(crate) struct Held<'a> {
    view: &'a View,
    path: WorkspacePath,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut docs = self.view.docs.lock().unwrap();
        let close = match docs.get_mut(&self.path) {
            Some(doc) if !doc.persistent => {
                doc.holders -= 1;
                doc.holders == 0
            }
            _ => false,
        };
        if close {
            self.view.close(&mut docs, &self.path);
        }
    }
}
