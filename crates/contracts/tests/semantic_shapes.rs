//! The semantic contract must fit both backend shapes without a special case:
//! one worker per view, and one worker hosting many views. The router below uses only
//! the contract and never asks which shape it is driving.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, GapReason, Page, PageRequest, Provenance, ProviderInfo,
};
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::project::{InputFingerprint, ProjectCandidate, ProjectDiscovery};
use crosscut_contracts::resource::{ManagedProcess, ProcessHost, ProcessSpec, RequestContext};
use crosscut_contracts::revision::{FileChange, FileEntry, RevisionDelta, Snapshot, SnapshotError};
use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{
    DiagnosticReport, DiagnosticScope, Placement, Readiness, RenamePreview, ResolvedFile,
    ResolvedLocation, SemanticBackend, SemanticResult, SemanticWorker, SharingKey, ViewId,
    ViewSpec, WorkerKey,
};
use crosscut_contracts::source::{ByteRange, SourcePosition, WorkspacePath};
use crosscut_contracts::store::BaseMapKey;

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the fakes never suspend"),
    }
}

struct FixedSnapshot {
    revision: WorkspaceRevision,
    root: PathBuf,
}

impl Snapshot for FixedSnapshot {
    fn revision(&self) -> WorkspaceRevision {
        self.revision
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn entry(
        &self,
        _: &RequestContext,
        _: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError> {
        Ok(None)
    }
    fn entries(
        &self,
        _: &RequestContext,
        _: Option<&WorkspacePath>,
        _: Option<&WorkspacePath>,
        _: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError> {
        Ok(Vec::new())
    }
    fn base(&self) -> Option<BaseMapKey> {
        None
    }
    fn differences(
        &self,
        _: &RequestContext,
        _: Option<&WorkspacePath>,
        _: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        Ok(Vec::new())
    }
    fn read(&self, _: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        Err(SnapshotError::NotInRevision(path.clone()))
    }
}

struct NoProcesses;

impl ProcessHost for NoProcesses {
    fn spawn<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async { Err(DomainError::Internal("the fakes start no process".into())) })
    }
}

#[derive(Clone, Copy)]
enum Shape {
    WorkerPerView,
    SharedWorker,
}

/// One fake backend in either shape. The shape changes only what `place` returns and how
/// many views a worker accepts.
struct FakeBackend {
    shape: Shape,
    workers_started: AtomicU64,
}

type OpenView = (ViewSpec, Arc<dyn Snapshot>, Readiness);

struct FakeWorker {
    shape: Shape,
    next_view: AtomicU64,
    views: Mutex<HashMap<ViewId, OpenView>>,
}

impl FakeBackend {
    fn new(shape: Shape) -> Self {
        Self {
            shape,
            workers_started: AtomicU64::new(0),
        }
    }
}

impl SemanticBackend for FakeBackend {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "fake".into(),
            version: "1".into(),
        }
    }

    fn place(&self, view: &ViewSpec) -> Placement {
        let sharing_key = match self.shape {
            Shape::WorkerPerView => format!("{:x}/{:x}", view.workspace.0, view.project_id.0),
            Shape::SharedWorker => format!("{:x}/{:?}", view.repository.0, view.inputs.0),
        };
        Placement {
            sharing_key: SharingKey(sharing_key),
            estimated_bytes: 1,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        _: SharingKey,
        _: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        self.workers_started.fetch_add(1, Ordering::SeqCst);
        let worker: Arc<dyn SemanticWorker> = Arc::new(FakeWorker {
            shape: self.shape,
            next_view: AtomicU64::new(1),
            views: Mutex::new(HashMap::new()),
        });
        Box::pin(async move { Ok(worker) })
    }
}

impl FakeWorker {
    fn answer<T>(&self, view: ViewId, value: T) -> SemanticResult<T> {
        let views = self.views.lock().unwrap();
        let (spec, snapshot, readiness) = views
            .get(&view)
            .ok_or_else(|| DomainError::Internal("unknown view".into()))?;
        let coverage = match readiness {
            Readiness::Ready => Coverage::Complete,
            other => Coverage::Partial(vec![CoverageGap {
                reason: GapReason::BackendLoading,
                path: None,
                detail: format!("{other:?}"),
            }]),
        };
        Ok(Answer {
            revision: snapshot.revision(),
            provenance: Provenance {
                provider: ProviderInfo {
                    name: "fake".into(),
                    version: "1".into(),
                },
                project: Some(spec.project_id),
            },
            coverage,
            value,
        })
    }
}

impl SemanticWorker for FakeWorker {
    fn open_view<'a>(
        &'a self,
        _: &'a RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
    ) -> BoxFuture<'a, Result<ViewId, DomainError>> {
        Box::pin(async move {
            let mut views = self.views.lock().unwrap();
            if matches!(self.shape, Shape::WorkerPerView) && !views.is_empty() {
                return Err(DomainError::Internal("this worker holds one view".into()));
            }
            let id = ViewId(self.next_view.fetch_add(1, Ordering::SeqCst));
            views.insert(id, (spec, snapshot, Readiness::Loading));
            Ok(id)
        })
    }

    fn sync_view<'a>(
        &'a self,
        _: &'a RequestContext,
        view: ViewId,
        _: RevisionDelta,
        snapshot: Arc<dyn Snapshot>,
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let mut views = self.views.lock().unwrap();
            let entry = views
                .get_mut(&view)
                .ok_or_else(|| DomainError::Internal("unknown view".into()))?;
            entry.1 = snapshot;
            entry.2 = Readiness::Ready;
            Ok(())
        })
    }

    fn close_view(&self, view: ViewId) -> BoxFuture<'_, ()> {
        self.views.lock().unwrap().remove(&view);
        Box::pin(async {})
    }

    fn readiness(&self, view: ViewId) -> Readiness {
        self.views.lock().unwrap().get(&view).map_or(
            Readiness::Failed {
                reason: "closed".into(),
            },
            |v| v.2.clone(),
        )
    }

    fn definition<'a>(
        &'a self,
        _: &'a RequestContext,
        view: ViewId,
        at: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Vec<ResolvedLocation>>> {
        Box::pin(async move {
            // Resolve under the view's own root so a cross-view leak is visible.
            let root = self
                .views
                .lock()
                .unwrap()
                .get(&view)
                .map(|v| v.0.root.clone())
                .ok_or_else(|| DomainError::Internal("unknown view".into()))?;
            let target = ResolvedLocation {
                file: ResolvedFile::External(root.join(at.path.as_str())),
                range: ByteRange { start: 0, end: 1 },
            };
            self.answer(view, vec![target])
        })
    }

    fn references<'a>(
        &'a self,
        _: &'a RequestContext,
        view: ViewId,
        _: SourcePosition,
        _: bool,
        _: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>> {
        Box::pin(async move {
            self.answer(
                view,
                Page {
                    items: Vec::new(),
                    next: None,
                },
            )
        })
    }

    fn diagnostics<'a>(
        &'a self,
        _: &'a RequestContext,
        view: ViewId,
        scope: DiagnosticScope,
        _: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<DiagnosticReport>> {
        Box::pin(async move {
            self.answer(
                view,
                DiagnosticReport {
                    analyzed: scope,
                    diagnostics: Page {
                        items: Vec::new(),
                        next: None,
                    },
                },
            )
        })
    }

    fn prepare_rename<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ViewId,
        _: SourcePosition,
        _: String,
    ) -> BoxFuture<'a, SemanticResult<RenamePreview>> {
        Box::pin(async {
            Err(DomainError::Unavailable {
                operation: Operation::PrepareRename,
                reason: "the fake does not rename".into(),
            })
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.views.lock().unwrap().clear();
        Box::pin(async {})
    }
}

/// A shape-agnostic router: the minimum a service needs to place and query views. Workers are
/// keyed by language and sharing key, so equal sharing keys from two backends stay apart.
#[derive(Default)]
struct Router {
    workers: HashMap<WorkerKey, Arc<dyn SemanticWorker>>,
}

impl Router {
    fn open(
        &mut self,
        language: &str,
        backend: &dyn SemanticBackend,
        spec: ViewSpec,
    ) -> (Arc<dyn SemanticWorker>, ViewId) {
        let cx = RequestContext::interactive();
        let key = WorkerKey {
            language: LanguageId(language.into()),
            sharing: backend.place(&spec).sharing_key,
        };
        let worker = match self.workers.get(&key) {
            Some(worker) => worker.clone(),
            None => {
                let worker =
                    block_on(backend.start_worker(&cx, key.sharing.clone(), Arc::new(NoProcesses)))
                        .unwrap();
                self.workers.insert(key, worker.clone());
                worker
            }
        };
        let snapshot = Arc::new(FixedSnapshot {
            revision: WorkspaceRevision {
                workspace_id: spec.workspace,
                sequence: 1,
            },
            root: spec.root.clone(),
        });
        let view = block_on(worker.open_view(&cx, spec, snapshot)).unwrap();
        (worker, view)
    }
}

fn view(workspace: u128, root: &str) -> ViewSpec {
    ViewSpec {
        repository: RepositoryId(9),
        workspace: WorkspaceId(workspace),
        root: PathBuf::from(root),
        project_id: ProjectContextId(workspace * 10),
        project: ProjectCandidate {
            key: "app".into(),
            kind_label: "toy project".into(),
            display_name: "App".into(),
            anchor: None,
        },
        inputs: InputFingerprint([0; 32]),
    }
}

fn define(worker: &dyn SemanticWorker, view: ViewId) -> Answer<Vec<ResolvedLocation>> {
    let at = SourcePosition {
        path: WorkspacePath::new("src/caller.toy").unwrap(),
        offset: 0,
    };
    block_on(worker.definition(&RequestContext::interactive(), view, at)).unwrap()
}

fn drive(shape: Shape) -> (u64, usize) {
    let backend = FakeBackend::new(shape);
    let mut router = Router::default();
    let (worker_a, view_a) = router.open("toy", &backend, view(1, "/checkouts/a"));
    let (worker_b, view_b) = router.open("toy", &backend, view(2, "/checkouts/b"));

    let a = define(worker_a.as_ref(), view_a);
    let b = define(worker_b.as_ref(), view_b);

    // Each answer names its own workspace, revision and checkout.
    assert_eq!(a.revision.workspace_id, WorkspaceId(1));
    assert_eq!(b.revision.workspace_id, WorkspaceId(2));
    let file = |answer: &Answer<Vec<ResolvedLocation>>| answer.value[0].file.clone();
    assert_eq!(
        file(&a),
        ResolvedFile::External(PathBuf::from("/checkouts/a/src/caller.toy"))
    );
    assert_eq!(
        file(&b),
        ResolvedFile::External(PathBuf::from("/checkouts/b/src/caller.toy"))
    );

    // Before the first sync the worker is loading, so the answer is partial, not empty-complete.
    assert!(matches!(&a.coverage, Coverage::Partial(gaps)
        if gaps[0].reason == GapReason::BackendLoading));
    let delta = RevisionDelta {
        from: a.revision,
        to: WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence: 2,
        },
        changes: Vec::new(),
    };
    let next = Arc::new(FixedSnapshot {
        revision: delta.to,
        root: PathBuf::from("/checkouts/a"),
    });
    block_on(worker_a.sync_view(&RequestContext::interactive(), view_a, delta, next)).unwrap();
    let a = define(worker_a.as_ref(), view_a);
    assert_eq!(a.coverage, Coverage::Complete);
    assert_eq!(a.revision.sequence, 2);
    assert_eq!(worker_b.readiness(view_b), Readiness::Loading);

    (
        backend.workers_started.load(Ordering::SeqCst),
        router.workers.len(),
    )
}

#[test]
fn one_worker_per_view_and_one_shared_worker_fit_the_same_contract() {
    assert_eq!(drive(Shape::WorkerPerView), (2, 2));
    assert_eq!(drive(Shape::SharedWorker), (1, 1));
}

/// A language the shipped code has never heard of.
struct ToyPlugin {
    backend: FakeBackend,
}

impl LanguagePlugin for ToyPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("toy".into())
    }
    fn display_name(&self) -> String {
        "Toy".into()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        path.as_str().ends_with(".toy")
    }
    fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable("not built");
        set.set(Operation::Definition, Availability::Available);
        set
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }
    fn walk_exclusions(&self) -> Vec<String> {
        vec!["toy-out".into()]
    }
    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        None
    }
    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        Some(&self.backend)
    }
}

#[test]
fn an_unknown_language_is_usable_through_the_plugin_interface_alone() {
    let plugins: Vec<Box<dyn LanguagePlugin>> = vec![Box::new(ToyPlugin {
        backend: FakeBackend::new(Shape::SharedWorker),
    })];
    let file = WorkspacePath::new("src/caller.toy").unwrap();
    let plugin = plugins.iter().find(|p| p.recognizes(&file)).unwrap();

    assert_eq!(plugin.id(), LanguageId("toy".into()));
    assert_eq!(
        plugin.capabilities().get(Operation::Definition),
        Availability::Available
    );
    assert!(matches!(
        plugin.capabilities().get(Operation::PrepareRename),
        Availability::Unavailable { .. }
    ));

    let mut router = Router::default();
    let (worker, view_id) = router.open(
        &plugin.id().0,
        plugin.semantic().unwrap(),
        view(1, "/checkouts/a"),
    );
    assert_eq!(define(worker.as_ref(), view_id).value.len(), 1);
}

#[test]
fn two_languages_returning_the_same_sharing_key_get_separate_workers() {
    let (one, two) = (
        FakeBackend::new(Shape::SharedWorker),
        FakeBackend::new(Shape::SharedWorker),
    );
    let spec = view(1, "/checkouts/a");
    assert_eq!(one.place(&spec), two.place(&spec), "the keys collide");

    let mut router = Router::default();
    let (worker_one, _) = router.open("toy", &one, spec.clone());
    let (worker_two, _) = router.open("toy2", &two, spec.clone());
    let (again, _) = router.open("toy", &one, spec);

    assert!(!Arc::ptr_eq(&worker_one, &worker_two));
    assert!(Arc::ptr_eq(&worker_one, &again));
    assert_eq!(router.workers.len(), 2);
    assert_eq!(one.workers_started.load(Ordering::SeqCst), 1);
    assert_eq!(two.workers_started.load(Ordering::SeqCst), 1);
}
