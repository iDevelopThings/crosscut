//! Compiler-backed providers.
//!
//! A backend decides how its views share workers and what each worker reads. The service starts
//! one worker per sharing key, prepares the checkouts workers read, and enforces the memory
//! budget. A backend that runs one process per checkout returns a key unique to the view. A
//! backend that hosts many checkouts in one worker returns the same key.
//!
//! A view whose semantic inputs equal its base's can be served from a **base checkout**: an
//! immutable, sparse checkout of the base tree that Crosscut owns, with the view's differences
//! from the base applied as in-memory documents. Every unchanged file then has the same path in
//! every view on that base, so whatever a backend caches by path is shared between them, and no
//! backend has a changing directory to watch. A view whose inputs differ, or whose base cannot
//! be checked out again, is served from its own checkout. ADR 0003 records why.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::BoxFuture;
use crate::capability::Operation;
use crate::edit::FileOperation;
use crate::error::DomainError;
use crate::evidence::{Answer, Page, PageRequest, ProviderInfo};
use crate::graph::SymbolKind;
use crate::host::BaseCheckout;
use crate::plugin::LanguageId;
use crate::project::{InputFingerprint, ProjectCandidate};
use crate::resource::{ProcessHost, RequestContext};
use crate::revision::{RevisionDelta, Snapshot, TreeId};
use crate::scope::{ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision};
use crate::settings::SettingValue;
use crate::source::{ByteRange, CharSpan, LineSpan, SourcePosition, WorkspacePath};

/// One workspace interpreted in one project context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewSpec {
    pub repository: RepositoryId,
    pub workspace: WorkspaceId,
    pub root: PathBuf,
    pub project_id: ProjectContextId,
    pub project: ProjectCandidate,
    pub inputs: InputFingerprint,
    /// The plugin's table of the workspace's `crosscut.toml` (an empty table when it has
    /// none), as data only the plugin interprets ([ADR 0004 §3]). `inputs` covers it, so a
    /// changed table is a different view.
    ///
    /// [ADR 0004 §3]: ../../../docs/decisions/0004-project-configuration.md#3-contracts
    pub settings: SettingValue,
    /// The base the view could be served from. `None` when its snapshot has no base or the
    /// base was not built from a Git tree.
    pub base: Option<ViewBase>,
}

/// What a backend needs to decide whether a view can share a base checkout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewBase {
    pub tree: TreeId,
    /// The base's conversion settings hash, from [`SnapshotBase`](crate::revision::SnapshotBase).
    pub conversion: [u8; 32],
    /// Whether any file in which the view differs from its base is one of the project's
    /// semantic inputs: a [`SemanticInputs`](crate::project::SemanticInputs) file, a file
    /// beneath one of its generated roots, or a file matching its `read_from_disk` patterns.
    /// When it is, a base checkout would load the wrong configuration or show the backend old
    /// bytes, so the view needs a checkout of its own.
    pub inputs_changed: bool,
}

/// A step that prepares a new base checkout before any worker reads it, such as a package
/// restore, or a build whose output the backend loads.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PrepareStep {
    /// Shown in resource reports and errors.
    pub label: String,
    pub program: PathBuf,
    /// Relative paths in arguments resolve against `directory`.
    pub args: Vec<String>,
    /// Where the step runs, relative to the checkout root. `None` is the root.
    pub directory: Option<WorkspacePath>,
    pub environment: Vec<(String, String)>,
    /// Private commit the step's process tree is expected to reach.
    pub expected_bytes: u64,
    /// When set, the step runs once for each file of the checkout this matches, in path
    /// order, and not at all when none does: a build that names its entries by a pattern
    /// (ADR 0005 §4). Without it the step runs once.
    pub each: Option<StepFiles>,
}

/// The files a [`PrepareStep`] runs for, matched over the files the checkout wrote, so the
/// same tree and spec always run the same steps.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct StepFiles {
    /// A path pattern relative to the checkout root, matched against the whole path without
    /// regard to case: `*` and `?` stay within one directory, `**/` spans directories.
    pub pattern: String,
    /// Where the matched file's path, relative to the root with forward slashes, is
    /// inserted into the step's arguments.
    pub at: usize,
}

/// How a base checkout is made. Two views get the same checkout only when their repository,
/// tree, conversion settings and spec are all equal, so the spec is part of its identity.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BaseCheckoutSpec {
    /// Which files of the tree to check out, as non-cone sparse-checkout patterns in
    /// gitignore syntax. Must cover every file the backend reads: sources, project files and
    /// every semantic input. A file left out is invisible to the backend, so answers about
    /// it are wrong, not partial.
    pub include: Vec<String>,
    /// Untracked files to bring from the requesting checkout: what a slow build would
    /// generate and the load reads, such as a sample's generated targets (ADR 0005 §4). Each
    /// is a path relative to the root whose segments may hold `*` and `?`, a wildcard
    /// segment matching within itself without regard to case. The backend names them; the
    /// service reads what they match into [`copied`](Self::copied).
    pub copy: Vec<String>,
    /// What `copy` matched in the requesting checkout when the view was planned, written
    /// after the tree and before the steps. Part of the base's key and of the worker's, so a
    /// checkout whose copies differ, or that gains one, gets its own base and worker. A path
    /// the tree wrote is not replaced: the tree is what `include` checks out.
    pub copied: Vec<CopiedFile>,
    /// Run once, in order, after the files are written. A failed step fails the checkout.
    pub prepare: Vec<PrepareStep>,
}

/// An untracked file brought into a base checkout, with the bytes it had when read.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CopiedFile {
    pub path: WorkspacePath,
    pub bytes: Vec<u8>,
}

/// Where a backend wants a view's worker to read its files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckoutChoice {
    /// The view's own checkout, read as it is on disk.
    Own,
    /// A base checkout of [`ViewSpec::base`], made to this spec.
    SharedBase(BaseCheckoutSpec),
}

/// Views of one backend with equal keys may live in one worker. The key means nothing
/// outside the backend that returned it, except that the service appends `:copy=<digest>` to
/// a shared base's key whose `copied` files are not empty (ADR 0005 §4), so a backend that
/// reads its keys back reads them by prefix.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharingKey(pub String);

/// What the service keys its workers by. The language is part of it, so two plugins that
/// return the same sharing key never share a worker.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct WorkerKey {
    pub language: LanguageId,
    pub sharing: SharingKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Placement {
    pub sharing_key: SharingKey,
    pub checkout: CheckoutChoice,
    /// Expected private commit the view adds to a running worker that has not yet loaded the
    /// checkout the view reads: a full project load. Every view on its own checkout costs
    /// this. Starting the worker's processes is claimed separately, by their
    /// [`ProcessSpec`](crate::resource::ProcessSpec).
    pub first_view_bytes: u64,
    /// Expected private commit of a further view on a base checkout the worker has already
    /// loaded: its overlay and what the overlay invalidates.
    pub later_view_bytes: u64,
}

/// What the service holds a worker to. The service never sends a worker more views or more
/// concurrent requests than this, and queues the rest, interactive first and fairly by
/// repository, so one repository's burst cannot take a shared worker from another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerPolicy {
    /// One for a worker that runs one process per view.
    pub max_views: u32,
    pub max_concurrent_requests: u32,
    /// The service stops the worker once it has held no view, or served no request, for this
    /// long. Its base checkouts stay prepared, so a restart loads without preparing again.
    /// `None` keeps it until the memory budget needs its share.
    pub idle_stop: Option<Duration>,
}

/// What the service knows about a live checkout beyond the revisions it has published.
/// The service owns the checkout's watcher and its revisions, so only it can tell a worker
/// that the disk has moved on.
///
/// - **What counts.** A change to a file the backend may read: one the index walks (so one a
///   revision records or would record), one of the view's [`SemanticInputs`] files, or one
///   under its `generated_roots` or matching its `read_from_disk` patterns. Changes under the
///   repository's Git directory, and in trees the index excludes and no input names, such
///   as build output, do not count, so routine Git commands and builds do not mark answers.
/// - **From when.** From the moment the capture of `revision` *began*: a file changed while
///   the walk was running may have been read before the change, so its event counts against
///   that revision.
/// - **How soon.** As the raw watcher event arrives, before any debouncing or coalescing of
///   save bursts, so no answer inside the debounce window goes unmarked.
/// - **How it clears** (ADR 0006 §4). `changed_after(revision)` is true when `revision` is
///   older than the workspace's latest, when the checkout's change sequence is past the
///   watermark (the sequence at which the capture of the last completed pass began), or
///   when a rescan is pending. So it clears once a pass that began after the change
///   completes, whether or not that pass published: a change that leaves the view's map as
///   it was publishes no revision, and the view hears of a changed file outside the map as
///   a watched-file event.
///
/// [`SemanticInputs`]: crate::project::SemanticInputs
pub trait CheckoutActivity: Send + Sync {
    /// Whether the checkout may hold bytes newer than `revision`, as defined above. Cheap:
    /// workers ask it once per answer.
    fn changed_after(&self, revision: WorkspaceRevision) -> bool;
}

/// Where a worker reads a view's files, as the service hands it to [`SemanticWorker::open_view`].
#[derive(Clone)]
pub enum ViewSource {
    /// The snapshot's root, as it is on disk. A backend reads files it has not been given as
    /// documents from disk, which can be ahead of the snapshot until the service publishes
    /// and syncs the next revision; this is why a view with a shareable base reads the base.
    /// The worker asks the checkout's activity when it answers, and marks an answer partial
    /// with [`GapReason::CheckoutChanged`](crate::evidence::GapReason::CheckoutChanged) when
    /// the checkout changed after the answer's revision.
    Own(Arc<dyn CheckoutActivity>),
    /// A prepared base checkout of the snapshot's base. The worker reads unchanged files from
    /// it and applies the snapshot's [`Snapshot::differences`] as in-memory documents.
    /// Holding the reference keeps the checkout on disk.
    ///
    /// It carries no [`CheckoutActivity`]: the base never changes, and the overlay's
    /// freshness is settled before the call is routed, when the service's freshness check
    /// (ADR 0006 §4) catches the snapshot up with every change completed before the call
    /// arrived, or marks the answer partial. A change made while the call runs is outside
    /// that promise.
    Base(Arc<dyn BaseCheckout>),
}

impl std::fmt::Debug for ViewSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Own(_) => f.write_str("Own"),
            Self::Base(checkout) => f.debug_tuple("Base").field(&checkout.root()).finish(),
        }
    }
}

/// Maps the paths a backend reports to the view's paths. A backend reading a base checkout
/// sees the checkout's paths; the view's own files, overlay documents included, are opened at
/// the same relative path beneath that root, so one map serves both.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathMap {
    server_root: PathBuf,
}

impl PathMap {
    /// `server_root` is the directory the backend was pointed at: the view's own root or the
    /// base checkout's.
    pub fn new(server_root: PathBuf) -> Self {
        Self { server_root }
    }

    pub fn server_root(&self) -> &Path {
        &self.server_root
    }

    /// Where the backend sees a view file.
    pub fn server_path(&self, path: &WorkspacePath) -> PathBuf {
        let mut out = self.server_root.clone();
        out.extend(path.as_str().split('/'));
        out
    }

    /// The view file a backend path names, or an external file when the path lies outside the
    /// root, such as an SDK or a package. A drive or UNC prefix compares without regard to
    /// ASCII case, since servers report drive letters in either case; every other component
    /// compares exactly.
    pub fn resolve(&self, path: &Path) -> ResolvedFile {
        let mut rest = path.components();
        for expected in self.server_root.components() {
            let same = match (expected, rest.next()) {
                (Component::Prefix(a), Some(Component::Prefix(b))) => a
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
                (a, Some(b)) => a == b,
                (_, None) => false,
            };
            if !same {
                return ResolvedFile::External(path.to_path_buf());
            }
        }
        let relative: Vec<String> = rest
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        match WorkspacePath::new(&relative.join("/")) {
            Ok(inside) => ResolvedFile::Workspace(inside),
            Err(_) => ResolvedFile::External(path.to_path_buf()),
        }
    }
}

/// A view inside one worker.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ViewId(pub u64);

/// Backends do not mark partial answers. The worker tracks this and the service stamps coverage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Readiness {
    Loading,
    Ready,
    /// Loaded once, now re-reading project inputs. Answers may be stale or partial.
    Reloading,
    Failed {
        reason: String,
    },
}

/// A location a backend resolved to. It may lie outside the workspace, in an SDK or a package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolvedFile {
    Workspace(WorkspacePath),
    External(PathBuf),
    /// A document a source generator produced, which exists on no disk. Its text is read with
    /// [`SemanticWorker::generated_text`] at the answer's revision.
    Generated(GeneratedDocument),
}

/// A generated document, named the way the build names it: the project that ran the
/// generator, the generator, and the hint name it gave the document. Stable across processes
/// and revisions, unlike an output path under build output (ADR 0005 §8).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GeneratedDocument {
    /// The project's file.
    pub project: WorkspacePath,
    pub generator: String,
    pub hint_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedLocation {
    pub file: ResolvedFile,
    pub range: ByteRange,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub location: ResolvedLocation,
    pub severity: Severity,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticScope {
    File(WorkspacePath),
    Project,
}

/// One page of diagnostics plus what was actually analyzed. An empty list over open files
/// only does not show that a project is clean. A project can report tens of thousands, so
/// they always come in pages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticReport {
    pub analyzed: DiagnosticScope,
    pub diagnostics: Page<Diagnostic>,
}

/// What a backend says about the symbol at a position: its declaration or type, and its
/// documentation. Servers write one markdown text; the leading fenced code blocks are the
/// signature and the rest the documentation, so neither depends on which server answered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hover {
    /// The symbol's declaration, type or signature, as the backend writes it, without fences.
    pub signature: Option<String>,
    /// The rest of the backend's text, as markdown.
    pub documentation: Option<String>,
    /// The source the text is about, in the file asked, when the backend names it.
    pub range: Option<ResolvedLocation>,
}

/// Which calls of a function a call hierarchy lists.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CallDirection {
    /// The functions that call it, each with the places in it that do.
    Incoming,
    /// The functions it calls, each with the places in it that do.
    Outgoing,
}

/// A function, method or other callable in a call hierarchy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallItem {
    pub name: String,
    pub kind: SymbolKind,
    /// What the backend adds to the name, such as its container or signature.
    pub detail: Option<String>,
    /// Its name where it is declared: a position to ask about it again.
    pub location: ResolvedLocation,
}

/// One edge of a call hierarchy: the function at its other end and where the calls are.
/// For incoming calls the sites are in `item`, the caller; for outgoing ones they are in
/// the function asked about.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    pub item: CallItem,
    pub sites: Vec<ResolvedLocation>,
}

/// The function at a position and one page of its calls in one direction. No item and no
/// calls, complete, means nothing callable is there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallHierarchy {
    pub item: Option<CallItem>,
    pub calls: Page<Call>,
}

/// The edits a rename would make. The edit service turns this into a bound plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenamePreview {
    pub operations: Vec<FileOperation>,
}

pub type SemanticResult<T> = Result<Answer<T>, DomainError>;

pub trait SemanticBackend: Send + Sync {
    fn provider(&self) -> ProviderInfo;

    /// Where a view should live and what its worker reads. Called before any process starts
    /// or any checkout is made. Returns [`CheckoutChoice::SharedBase`] only for a view whose
    /// [`ViewSpec::base`] is present with `inputs_changed` false; the service refuses it for
    /// any other view.
    fn place(&self, view: &ViewSpec) -> Placement;

    /// Starts a worker for one sharing key. All of its processes come from `host`.
    fn start_worker<'a>(
        &'a self,
        cx: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>>;
}

pub trait SemanticWorker: Send + Sync {
    /// Fixed for the worker's lifetime.
    fn policy(&self) -> WorkerPolicy;

    /// Opens a view reading `source`. A `Base` checkout must be of the view's repository,
    /// tree and conversion settings; any other is refused before anything is loaded, with
    /// [`DomainError::Internal`], since only a defect in the service can present one. So is
    /// a `Base` checkout for a backend that can only read its views' own checkouts. Every
    /// location the worker returns is translated with a [`PathMap`] rooted where it pointed
    /// its backend, and a location in a file the view has deleted from its base is dropped.
    fn open_view<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
        source: ViewSource,
    ) -> BoxFuture<'a, Result<ViewId, DomainError>>;

    /// Moves a view to a newer revision on the same base. The worker answers for `snapshot`
    /// afterwards. `delta` lists what changed since the view's previous revision; a worker
    /// reading a base checkout reconciles its documents with `snapshot.differences()`, which
    /// also covers a file changed back to its base bytes. When the base or the view's inputs
    /// change, the service closes the view and opens it again instead.
    fn sync_view<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        delta: RevisionDelta,
        snapshot: Arc<dyn Snapshot>,
    ) -> BoxFuture<'a, Result<(), DomainError>>;

    fn close_view(&self, view: ViewId) -> BoxFuture<'_, ()>;

    fn readiness(&self, view: ViewId) -> Readiness;

    fn definition<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Vec<ResolvedLocation>>>;

    fn references<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        include_declaration: bool,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>>;

    fn diagnostics<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        scope: DiagnosticScope,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<DiagnosticReport>>;

    fn prepare_rename<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        new_name: String,
    ) -> BoxFuture<'a, SemanticResult<RenamePreview>>;

    /// What the backend says about the symbol at `at`, or `None` when it says nothing.
    fn hover<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Option<Hover>>>;

    /// The implementations of the interface, abstract or virtual member or type at `at`, as
    /// the backend resolves them.
    fn implementations<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>>;

    /// The function at `at` and its calls in `direction`, one level deep, as the backend
    /// resolves them.
    fn call_hierarchy<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
        direction: CallDirection,
        page: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<CallHierarchy>>;

    /// The text of a generated document at `revision`, which must be the view's current
    /// revision: a view that has moved on fails with [`DomainError::RevisionExpired`], as a
    /// cursor does, so a range from one revision is never read against another's text. A
    /// worker whose backend produces no generated documents answers
    /// [`DomainError::Unavailable`] for [`Operation::Definition`], the first operation whose
    /// locations it completes.
    ///
    /// [`Operation::Definition`]: crate::capability::Operation::Definition
    fn generated_text<'a>(
        &'a self,
        cx: &'a RequestContext,
        view: ViewId,
        document: &'a GeneratedDocument,
        revision: WorkspaceRevision,
    ) -> BoxFuture<'a, SemanticResult<String>>;

    /// Resolves, with the reason, once the worker can serve nothing more: its process ended
    /// or its connection broke. The service then marks its views failed, starts a new worker
    /// for the key and opens them again.
    fn stopped(&self) -> BoxFuture<'_, String>;

    /// Stops the worker and every process it started.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// Where in a file a transport's semantic query asks about.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryPosition {
    /// A byte offset, as symbol search reports a name's range.
    Offset(u32),
    /// A zero-based line and column as [`CharPosition`](crate::source::CharPosition) counts
    /// them. A column past the end of the line is its end.
    Line { line: u32, column: u32 },
    /// The symbol named on a zero-based line, for a caller that knows the line but not the
    /// column: the one definition the line declares, or else the one reference on it.
    Named { line: u32 },
}

/// The definition of the symbol at a position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefinitionQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
}

/// The references to the symbol at a position, a page at a time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferencesQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
    /// Whether the symbol's declarations are among them.
    pub include_declaration: bool,
    /// A cursor continues the same query at the same revision; once the workspace has moved
    /// on, it is [`DomainError::RevisionExpired`].
    pub page: PageRequest,
}

/// The diagnostics of a file, or of the project its plugin interprets it in, a page at a
/// time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticsQuery {
    pub path: WorkspacePath,
    /// The whole project rather than the file. What was analyzed is in the answer.
    pub whole_project: bool,
    /// As in [`ReferencesQuery::page`].
    pub page: PageRequest,
}

/// What the backend says about the symbol at a position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoverQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
}

/// The implementations of the symbol at a position, a page at a time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImplementationsQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
    /// As in [`ReferencesQuery::page`].
    pub page: PageRequest,
}

/// The calls into or out of the function at a position, a page at a time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallHierarchyQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
    pub direction: CallDirection,
    /// As in [`ReferencesQuery::page`].
    pub page: PageRequest,
}

/// The text of a generated document an answer located, at that answer's revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedTextQuery {
    /// A file of the view that produced the location, such as the file the answer was asked
    /// about: it selects the view, as it does for every other semantic query.
    pub path: WorkspacePath,
    pub document: GeneratedDocument,
    /// The answer's revision. Once the workspace has moved on, the text is
    /// [`DomainError::RevisionExpired`], so a range is never read against another revision's
    /// text.
    pub revision: WorkspaceRevision,
}

/// A location in a semantic answer as transports see it: a backend's location with the lines
/// it spans and where it starts and ends in characters, when the service could read the file
/// at the answer's revision. A file outside the workspace or a generated document has
/// neither.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredLocation {
    pub file: ResolvedFile,
    pub range: ByteRange,
    pub lines: Option<LineSpan>,
    pub span: Option<CharSpan>,
}

/// A diagnostic as transports see it, located as [`AnsweredLocation`] is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredDiagnostic {
    pub location: AnsweredLocation,
    pub severity: Severity,
    pub code: Option<String>,
    pub message: String,
}

/// A page of diagnostics as transports see it, with what was analyzed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredDiagnostics {
    pub analyzed: DiagnosticScope,
    pub diagnostics: Page<AnsweredDiagnostic>,
}

/// A hover as transports see it, its range located as [`AnsweredLocation`] is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredHover {
    pub signature: Option<String>,
    pub documentation: Option<String>,
    pub range: Option<AnsweredLocation>,
}

/// A call hierarchy's function as transports see it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredCallItem {
    pub name: String,
    pub kind: SymbolKind,
    pub detail: Option<String>,
    pub location: AnsweredLocation,
}

/// A call as transports see it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredCall {
    pub item: AnsweredCallItem,
    pub sites: Vec<AnsweredLocation>,
}

/// A call hierarchy as transports see it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnsweredCallHierarchy {
    pub item: Option<AnsweredCallItem>,
    pub calls: Page<AnsweredCall>,
}

/// The compiler-backed operations as transports see them. The service routes each to the
/// worker of the view that holds the file: it validates the workspace before any work, then
/// settles freshness as a symbol search's first page does (ADR 0006 §1), so the answer
/// reflects every change completed before the call or says why not.
///
/// A file no plugin with a semantic backend owns, or one no project of its plugin
/// interprets, is [`DomainError::Unavailable`]. So is a view whose worker failed to start or
/// stopped more often than the service restarts it, with the reason (ADR 0003 §4).
pub trait SemanticQueries: Send + Sync {
    fn definition(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: DefinitionQuery,
    ) -> SemanticResult<Vec<AnsweredLocation>>;

    fn references(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ReferencesQuery,
    ) -> SemanticResult<Page<AnsweredLocation>>;

    fn diagnostics(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: DiagnosticsQuery,
    ) -> SemanticResult<AnsweredDiagnostics>;

    /// `None` when the backend says nothing about the position.
    fn hover(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: HoverQuery,
    ) -> SemanticResult<Option<AnsweredHover>>;

    fn implementations(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ImplementationsQuery,
    ) -> SemanticResult<Page<AnsweredLocation>>;

    fn call_hierarchy(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: CallHierarchyQuery,
    ) -> SemanticResult<AnsweredCallHierarchy>;

    /// The text of a generated document at the revision named; see [`GeneratedTextQuery`].
    fn generated_text(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: GeneratedTextQuery,
    ) -> SemanticResult<String>;

    /// Whether `operation` can be answered for files of `language` in `workspace`: this
    /// composition has compiler-backed providers, the language's plugin declares the
    /// operation available, and its worker has not been given up for the workspace. What a
    /// graph answer points to for resolving its inferred items. Starts and asks no worker,
    /// so a file no project of the plugin interprets can still be unavailable when asked.
    fn compiler_backed(
        &self,
        workspace: WorkspaceId,
        language: &LanguageId,
        operation: Operation,
    ) -> bool;
}
