//! Compiler-backed providers.
//!
//! A backend decides how its views share workers. The service starts one worker per sharing key
//! and enforces the memory budget. A backend that runs one process per checkout returns a key
//! unique to the view. A backend that hosts many checkouts in one worker returns the same key.

use std::path::PathBuf;
use std::sync::Arc;

use crate::BoxFuture;
use crate::edit::FileOperation;
use crate::error::DomainError;
use crate::evidence::{Answer, Page, PageRequest, ProviderInfo};
use crate::plugin::LanguageId;
use crate::project::{InputFingerprint, ProjectCandidate};
use crate::resource::{ProcessHost, RequestContext};
use crate::revision::{RevisionDelta, Snapshot};
use crate::scope::{ProjectContextId, RepositoryId, WorkspaceId};
use crate::source::{ByteRange, SourcePosition, WorkspacePath};

/// One workspace interpreted in one project context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewSpec {
    pub repository: RepositoryId,
    pub workspace: WorkspaceId,
    pub root: PathBuf,
    pub project_id: ProjectContextId,
    pub project: ProjectCandidate,
    pub inputs: InputFingerprint,
}

/// Views of one backend with equal keys may live in one worker. The key means nothing
/// outside the backend that returned it.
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
    /// Expected private commit this view adds to its worker, for budgeting before it starts.
    pub estimated_bytes: u64,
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

/// The edits a rename would make. The edit service turns this into a bound plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenamePreview {
    pub operations: Vec<FileOperation>,
}

pub type SemanticResult<T> = Result<Answer<T>, DomainError>;

pub trait SemanticBackend: Send + Sync {
    fn provider(&self) -> ProviderInfo;

    /// Where a view should live. Called before any process starts.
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
    fn open_view<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
    ) -> BoxFuture<'a, Result<ViewId, DomainError>>;

    /// Moves a view to a newer revision. The worker answers for `snapshot` afterwards.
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

    /// Stops the worker and every process it started.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}
