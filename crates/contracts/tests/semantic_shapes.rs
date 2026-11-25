//! The semantic contract must fit every backend shape without a special case: one worker per
//! view, one worker hosting many views, and one worker hosting many views on a shared base
//! checkout, falling back to a view's own checkout when its inputs changed. The router below
//! uses only the contract and never asks which shape it is driving.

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
use crosscut_contracts::host::{BaseCheckout, BaseCheckoutRequest};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::project::{InputFingerprint, ProjectCandidate, ProjectDiscovery};
use crosscut_contracts::resource::{ManagedProcess, ProcessHost, ProcessSpec, RequestContext};
use crosscut_contracts::revision::{
    FileChange, FileEntry, RevisionDelta, Snapshot, SnapshotBase, SnapshotError, TreeId,
};
use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{
    BaseCheckoutSpec, CheckoutActivity, CheckoutChoice, DiagnosticReport, DiagnosticScope,
    GeneratedDocument, PathMap, Placement, PrepareStep, Readiness, RenamePreview, ResolvedFile,
    ResolvedLocation, SemanticBackend, SemanticResult, SemanticWorker, SharingKey, ViewBase,
    ViewId, ViewSource, ViewSpec, WorkerKey, WorkerPolicy,
};
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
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
    base: Option<SnapshotBase>,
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
    fn base(&self) -> Option<SnapshotBase> {
        self.base.clone()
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

/// A checkout nothing writes to.
struct Quiet;

impl CheckoutActivity for Quiet {
    fn changed_after(&self, _: WorkspaceRevision) -> bool {
        false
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

    fn bundled_program(&self, _: &Path) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Copy)]
enum Shape {
    WorkerPerView,
    SharedWorker,
    /// One worker per repository; views read a shared base checkout unless their inputs changed.
    SharedBase,
}

fn base_spec() -> BaseCheckoutSpec {
    BaseCheckoutSpec {
        copy: Vec::new(),
        copied: Vec::new(),
        include: vec!["*.toy".into(), "toy.project".into()],
        prepare: vec![PrepareStep {
            label: "toy restore".into(),
            program: PathBuf::from("toy"),
            args: vec!["restore".into()],
            directory: None,
            environment: Vec::new(),
            expected_bytes: 1,
            each: None,
        }],
    }
}

/// One fake backend in any shape. The shape changes only what `place` returns and how many
/// views a worker accepts.
struct FakeBackend {
    shape: Shape,
    workers_started: AtomicU64,
}

/// A view's spec, revision, readiness and the directory its worker reads.
type OpenView = (ViewSpec, Arc<dyn Snapshot>, Readiness, PathBuf);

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
            Shape::SharedBase => format!("{:x}", view.repository.0),
        };
        let checkout = match (self.shape, &view.base) {
            (Shape::SharedBase, Some(base)) if !base.inputs_changed => {
                CheckoutChoice::SharedBase(base_spec())
            }
            _ => CheckoutChoice::Own,
        };
        Placement {
            sharing_key: SharingKey(sharing_key),
            checkout,
            first_view_bytes: 100,
            later_view_bytes: 1,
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
        let (spec, snapshot, readiness, _) = views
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
    fn policy(&self) -> WorkerPolicy {
        WorkerPolicy {
            max_views: if matches!(self.shape, Shape::WorkerPerView) {
                1
            } else {
                8
            },
            max_concurrent_requests: 1,
            idle_stop: None,
        }
    }

    fn open_view<'a>(
        &'a self,
        _: &'a RequestContext,
        spec: ViewSpec,
        snapshot: Arc<dyn Snapshot>,
        source: ViewSource,
    ) -> BoxFuture<'a, Result<ViewId, DomainError>> {
        Box::pin(async move {
            let mut views = self.views.lock().unwrap();
            if views.len() >= self.policy().max_views as usize {
                return Err(DomainError::Internal("the worker is full".into()));
            }
            let server_root = match &source {
                ViewSource::Own(_) => snapshot.root().to_path_buf(),
                ViewSource::Base(checkout) => {
                    let base = snapshot.base();
                    let matches = checkout.repository() == spec.repository
                        && base.as_ref().is_some_and(|base| {
                            base.tree.as_ref() == Some(checkout.tree())
                                && base.conversion == checkout.conversion()
                        });
                    if !matches {
                        return Err(DomainError::Internal("another base checkout".into()));
                    }
                    checkout.root().to_path_buf()
                }
            };
            let id = ViewId(self.next_view.fetch_add(1, Ordering::SeqCst));
            views.insert(id, (spec, snapshot, Readiness::Loading, server_root));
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
            let server_root = self
                .views
                .lock()
                .unwrap()
                .get(&view)
                .map(|v| v.3.clone())
                .ok_or_else(|| DomainError::Internal("unknown view".into()))?;
            // A real backend reports the file where it read it, beneath the directory it was
            // pointed at; the worker maps it back. The second location names that directory
            // itself, so a test can see which checkout answered.
            let map = PathMap::new(server_root.clone());
            let range = ByteRange { start: 0, end: 1 };
            let target = ResolvedLocation {
                file: map.resolve(&map.server_path(&at.path)),
                range,
            };
            let read_from = ResolvedLocation {
                file: ResolvedFile::External(server_root),
                range,
            };
            self.answer(view, vec![target, read_from])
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

    fn hover<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ViewId,
        _: SourcePosition,
    ) -> BoxFuture<'a, SemanticResult<Option<crosscut_contracts::semantic::Hover>>> {
        Box::pin(async { Err(unoffered(Operation::Hover)) })
    }

    fn implementations<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ViewId,
        _: SourcePosition,
        _: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<Page<ResolvedLocation>>> {
        Box::pin(async { Err(unoffered(Operation::Implementations)) })
    }

    fn call_hierarchy<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ViewId,
        _: SourcePosition,
        _: crosscut_contracts::semantic::CallDirection,
        _: PageRequest,
    ) -> BoxFuture<'a, SemanticResult<crosscut_contracts::semantic::CallHierarchy>> {
        Box::pin(async { Err(unoffered(Operation::CallHierarchy)) })
    }

    fn generated_text<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ViewId,
        _: &'a GeneratedDocument,
        _: WorkspaceRevision,
    ) -> BoxFuture<'a, SemanticResult<String>> {
        Box::pin(async {
            Err(DomainError::Unavailable {
                operation: Operation::Definition,
                reason: "the fake generates nothing".into(),
            })
        })
    }

    fn stopped(&self) -> BoxFuture<'_, String> {
        Box::pin(std::future::pending())
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.views.lock().unwrap().clear();
        Box::pin(async {})
    }
}

struct FakeCheckout {
    root: PathBuf,
    repository: RepositoryId,
    tree: TreeId,
    conversion: [u8; 32],
}

impl BaseCheckout for FakeCheckout {
    fn root(&self) -> &Path {
        &self.root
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

type CheckoutKey = (RepositoryId, TreeId, [u8; 32], BaseCheckoutSpec);

/// Base checkouts keyed as the contract requires: one per (repository, tree, conversion, spec).
#[derive(Default)]
struct FakeCheckouts {
    made: HashMap<CheckoutKey, Arc<FakeCheckout>>,
}

impl FakeCheckouts {
    fn acquire(&mut self, request: BaseCheckoutRequest) -> Arc<dyn BaseCheckout> {
        let next = self.made.len();
        self.made
            .entry((
                request.repository,
                request.tree.clone(),
                request.conversion,
                request.spec,
            ))
            .or_insert_with(|| {
                Arc::new(FakeCheckout {
                    root: PathBuf::from(format!("/crosscut/bases/{next}")),
                    repository: request.repository,
                    tree: request.tree,
                    conversion: request.conversion,
                })
            })
            .clone()
    }
}

/// A shape-agnostic router: the minimum a service needs to place and query views. Workers are
/// keyed by language and sharing key, so equal sharing keys from two backends stay apart.
#[derive(Default)]
struct Router {
    workers: HashMap<WorkerKey, Arc<dyn SemanticWorker>>,
    checkouts: FakeCheckouts,
}

impl Router {
    fn open(
        &mut self,
        language: &str,
        backend: &dyn SemanticBackend,
        spec: ViewSpec,
    ) -> (Arc<dyn SemanticWorker>, ViewId) {
        let cx = RequestContext::interactive();
        let placement = backend.place(&spec);
        let key = WorkerKey {
            language: LanguageId(language.into()),
            sharing: placement.sharing_key,
        };
        let source = match placement.checkout {
            CheckoutChoice::Own => ViewSource::Own(Arc::new(Quiet)),
            CheckoutChoice::SharedBase(base_spec) => {
                let base = spec
                    .base
                    .as_ref()
                    .filter(|base| !base.inputs_changed)
                    .expect("the service refuses a shared base for this view");
                ViewSource::Base(self.checkouts.acquire(BaseCheckoutRequest {
                    repository: spec.repository,
                    source: spec.root.clone(),
                    tree: base.tree.clone(),
                    conversion: base.conversion,
                    spec: base_spec,
                }))
            }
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
            base: spec.base.as_ref().map(|base| SnapshotBase {
                map: BaseMapKey([7; 32]),
                tree: Some(base.tree.clone()),
                conversion: base.conversion,
            }),
        });
        let view = block_on(worker.open_view(&cx, spec, snapshot, source)).unwrap();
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
            source_files: None,
            key: "app".into(),
            kind_label: "toy project".into(),
            display_name: "App".into(),
            anchor: None,
        },
        inputs: InputFingerprint([0; 32]),
        settings: SettingValue::empty_table(),
        base: None,
    }
}

const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn on_base(workspace: u128, root: &str, inputs_changed: bool) -> ViewSpec {
    on_converted_base(workspace, root, inputs_changed, [0; 32])
}

fn on_converted_base(
    workspace: u128,
    root: &str,
    inputs_changed: bool,
    conversion: [u8; 32],
) -> ViewSpec {
    ViewSpec {
        base: Some(ViewBase {
            tree: TreeId(TREE.into()),
            conversion,
            inputs_changed,
        }),
        ..view(workspace, root)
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

    // Each answer names its own workspace and revision, a workspace path, and the checkout
    // its worker read.
    assert_eq!(a.revision.workspace_id, WorkspaceId(1));
    assert_eq!(b.revision.workspace_id, WorkspaceId(2));
    let caller = ResolvedFile::Workspace(WorkspacePath::new("src/caller.toy").unwrap());
    for answer in [&a, &b] {
        assert_eq!(answer.value[0].file, caller);
    }
    assert_eq!(
        a.value[1].file,
        ResolvedFile::External(PathBuf::from("/checkouts/a"))
    );
    assert_eq!(
        b.value[1].file,
        ResolvedFile::External(PathBuf::from("/checkouts/b"))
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
        base: None,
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
    fn walk_exclusions(&self) -> Vec<crosscut_contracts::plugin::WalkExclusion> {
        vec![crosscut_contracts::plugin::WalkExclusion::OwnFiles(
            "toy-out".into(),
        )]
    }
    fn check_settings(&self, _: &SettingValue) -> Vec<SettingsProblem> {
        Vec::new()
    }
    fn architecture(&self) -> crosscut_contracts::analysis::ArchitectureRules {
        crosscut_contracts::analysis::ArchitectureRules::default()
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
    assert_eq!(
        define(worker.as_ref(), view_id).value[0].file,
        ResolvedFile::Workspace(WorkspacePath::new("src/caller.toy").unwrap())
    );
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

#[test]
fn views_on_one_base_share_a_checkout_and_a_view_whose_inputs_changed_reads_its_own() {
    let backend = FakeBackend::new(Shape::SharedBase);
    let mut router = Router::default();
    let (worker, a) = router.open("toy", &backend, on_base(1, "/checkouts/a", false));
    let (same, b) = router.open("toy", &backend, on_base(2, "/checkouts/b", false));
    let (also, c) = router.open("toy", &backend, on_base(3, "/checkouts/c", true));
    let (again, d) = router.open("toy", &backend, view(4, "/checkouts/d"));

    // One worker per repository, one checkout for the two views whose inputs match the base.
    assert!(
        Arc::ptr_eq(&worker, &same) && Arc::ptr_eq(&worker, &also) && Arc::ptr_eq(&worker, &again)
    );
    assert_eq!(backend.workers_started.load(Ordering::SeqCst), 1);
    assert_eq!(router.checkouts.made.len(), 1);

    let caller = ResolvedFile::Workspace(WorkspacePath::new("src/caller.toy").unwrap());
    let read_from = |view| {
        let answer = define(worker.as_ref(), view);
        assert_eq!(
            answer.value[0].file, caller,
            "answers come back as the view's paths"
        );
        answer.value[1].file.clone()
    };
    let base = ResolvedFile::External(PathBuf::from("/crosscut/bases/0"));
    assert_eq!(read_from(a), base);
    assert_eq!(read_from(b), base);
    assert_eq!(
        read_from(c),
        ResolvedFile::External(PathBuf::from("/checkouts/c"))
    );
    assert_eq!(
        read_from(d),
        ResolvedFile::External(PathBuf::from("/checkouts/d"))
    );

    // The same tree checked out with other line-ending settings has other bytes, so it is
    // another checkout.
    let (_, e) = router.open(
        "toy",
        &backend,
        on_converted_base(5, "/checkouts/e", false, [1; 32]),
    );
    assert_eq!(router.checkouts.made.len(), 2);
    assert_eq!(
        read_from(e),
        ResolvedFile::External(PathBuf::from("/crosscut/bases/1"))
    );

    // Another spec, such as different sparse patterns or preparation, is another checkout.
    let mut other = base_spec();
    other.include.push("*.extra".into());
    router.checkouts.acquire(BaseCheckoutRequest {
        repository: RepositoryId(9),
        source: PathBuf::from("/checkouts/a"),
        tree: TreeId(TREE.into()),
        conversion: [0; 32],
        spec: other,
    });
    assert_eq!(router.checkouts.made.len(), 3);
}

#[test]
fn a_worker_refuses_a_base_checkout_of_another_repository_tree_or_conversion() {
    let backend = FakeBackend::new(Shape::SharedBase);
    let cx = RequestContext::interactive();
    let worker =
        block_on(backend.start_worker(&cx, SharingKey("9".into()), Arc::new(NoProcesses))).unwrap();
    let spec = on_base(1, "/checkouts/a", false);
    let snapshot = || -> Arc<dyn Snapshot> {
        Arc::new(FixedSnapshot {
            revision: WorkspaceRevision {
                workspace_id: WorkspaceId(1),
                sequence: 1,
            },
            root: PathBuf::from("/checkouts/a"),
            base: Some(SnapshotBase {
                map: BaseMapKey([7; 32]),
                tree: Some(TreeId(TREE.into())),
                conversion: [0; 32],
            }),
        })
    };
    let checkout = |repository, tree: &str, conversion| -> ViewSource {
        ViewSource::Base(Arc::new(FakeCheckout {
            root: PathBuf::from("/crosscut/bases/x"),
            repository: RepositoryId(repository),
            tree: TreeId(tree.into()),
            conversion,
        }))
    };
    for wrong in [
        checkout(8, TREE, [0; 32]),
        checkout(9, "0000000000000000000000000000000000000000", [0; 32]),
        checkout(9, TREE, [1; 32]),
    ] {
        let opened = block_on(worker.open_view(&cx, spec.clone(), snapshot(), wrong));
        assert!(matches!(opened, Err(DomainError::Internal(_))));
    }
    let right = block_on(worker.open_view(&cx, spec, snapshot(), checkout(9, TREE, [0; 32])));
    assert!(right.is_ok());
}

#[test]
fn a_path_map_returns_view_paths_beneath_its_root_and_external_files_elsewhere() {
    let map = PathMap::new(PathBuf::from(r"F:\crosscut\bases\b1"));
    let inside = |p: &str| ResolvedFile::Workspace(WorkspacePath::new(p).unwrap());
    let outside = |p: &str| ResolvedFile::External(PathBuf::from(p));

    assert_eq!(
        map.server_path(&WorkspacePath::new("src/a/B.toy").unwrap()),
        PathBuf::from(r"F:\crosscut\bases\b1\src\a\B.toy")
    );
    assert_eq!(
        map.resolve(Path::new(r"F:\crosscut\bases\b1\src\a\B.toy")),
        inside("src/a/B.toy")
    );
    // Servers report drive letters in either case.
    assert_eq!(
        map.resolve(Path::new(r"f:\crosscut\bases\b1\src\B.toy")),
        inside("src/B.toy")
    );
    // A sibling whose name extends the root's last component is not beneath it.
    assert_eq!(
        map.resolve(Path::new(r"F:\crosscut\bases\b10\src\B.toy")),
        outside(r"F:\crosscut\bases\b10\src\B.toy")
    );
    // Directory names other than the drive compare exactly.
    assert_eq!(
        map.resolve(Path::new(r"F:\Crosscut\bases\b1\src\B.toy")),
        outside(r"F:\Crosscut\bases\b1\src\B.toy")
    );
    // The root itself is no file of the view; an SDK file is external.
    assert_eq!(
        map.resolve(Path::new(r"F:\crosscut\bases\b1")),
        outside(r"F:\crosscut\bases\b1")
    );
    assert_eq!(
        map.resolve(Path::new(r"C:\Program Files\toolchain\lib\core.toylib")),
        outside(r"C:\Program Files\toolchain\lib\core.toylib")
    );
}

fn unoffered(operation: Operation) -> DomainError {
    DomainError::Unavailable {
        operation,
        reason: "the fake does not offer it".into(),
    }
}
