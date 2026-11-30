//! Workspace lifecycle through the public `WorkspaceLifecycle` interface, over fakes only.
//!
//! No test sleeps to create or widen a race: concurrent steps are ordered with gates, a
//! rendezvous and channels, and a timeout only bounds a wait for something that must happen.

mod support;

/// The store contract every test here relies on, checked against the in-memory store with
/// the same suite the SQLite store runs.
#[path = "../../../tests/support/registry_store_conformance.rs"]
#[macro_use]
mod conformance;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::manage::Management;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::scope::{
    AttachmentId, CheckoutKind, ConnectionId, NestedCheckout, NestedKind, RepositoryId,
    RepositoryKind, RootIdentity, Timestamp, WorkspaceId,
};
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    PAGE_LIMIT, RegistryStore, RepositoryRecord, StoreError, WorkspaceRecord,
};
use crosscut_contracts::workspace::{MaintenanceReport, OpenedWorkspace, WorkspaceLifecycle};
use crosscut_service::registry::{Registry, RegistryOptions};
use support::{CountingIds, FakeClock, FakeProbe, MemoryStore, Point, Rendezvous};

const A: ConnectionId = ConnectionId(1);
const B: ConnectionId = ConnectionId(2);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a call that must not be blocked is given before the test calls it blocked.
const PROMPT: Duration = Duration::from_secs(2);

fn memory_store() -> Arc<dyn RegistryStore> {
    MemoryStore::new()
}

registry_store_conformance!(memory_conformance, conformance, memory_store);

struct Fixture {
    probe: Arc<FakeProbe>,
    store: Arc<MemoryStore>,
    ids: Arc<CountingIds>,
    clock: Arc<FakeClock>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            probe: FakeProbe::new(),
            store: MemoryStore::new(),
            ids: CountingIds::new(),
            clock: FakeClock::new(),
        }
    }

    /// A registry over the shared fakes with connections `A` and `B` connected. A second
    /// call simulates a restart.
    fn registry(&self, plugins: Vec<Arc<dyn LanguagePlugin>>) -> Registry {
        self.registry_with(plugins, RegistryOptions::default())
    }

    fn registry_with(
        &self,
        plugins: Vec<Arc<dyn LanguagePlugin>>,
        options: RegistryOptions,
    ) -> Registry {
        let registry = Registry::new(
            self.probe.clone(),
            self.store.clone(),
            self.ids.clone(),
            self.clock.clone(),
            plugins,
            options,
        );
        registry.connect(A, "test");
        registry.connect(B, "test");
        registry
    }

    fn workspace_record(&self, id: WorkspaceId) -> WorkspaceRecord {
        self.store
            .workspaces()
            .into_iter()
            .find(|w| w.id == id)
            .unwrap()
    }
}

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn open(registry: &Registry, connection: ConnectionId, path: &str) -> OpenedWorkspace {
    registry.open(&cx(), connection, Path::new(path)).unwrap()
}

fn attachments(registry: &Registry, workspace: WorkspaceId) -> u32 {
    registry.status(&cx(), workspace).unwrap().attachments
}

fn resolve(registry: &Registry, workspace: WorkspaceId) -> Result<PathBuf, DomainError> {
    registry.resolve(&cx(), workspace).map(|d| d.root)
}

fn maintain(registry: &Registry) -> MaintenanceReport {
    registry.maintain(&RequestContext::background()).unwrap()
}

/// A cancellation the test fires by hand.
#[derive(Default)]
struct Flag(AtomicBool);

impl Flag {
    fn fire(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

fn context(cancel: Arc<Flag>, deadline: Option<Instant>) -> RequestContext {
    RequestContext {
        deadline,
        cancel,
        ..RequestContext::interactive()
    }
}

/// Runs `call` on another thread and reports whether it finished within [`PROMPT`].
fn promptly<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(call()).ok());
    result.recv_timeout(PROMPT).ok()
}

// ---------------------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------------------

#[test]
fn unrelated_repositories_with_the_same_leaf_names_get_distinct_ids() {
    let f = Fixture::new();
    f.probe.primary("/one/app");
    f.probe.primary("/two/app");
    let registry = f.registry(Vec::new());

    let one = open(&registry, A, "/one/app").description;
    let two = open(&registry, A, "/two/app").description;

    assert_ne!(one.repository, two.repository);
    assert_ne!(one.workspace, two.workspace);
    assert_eq!(one.root, PathBuf::from("/one/app"));
    assert_eq!(two.root, PathBuf::from("/two/app"));
}

#[test]
fn the_workspace_listing_pages_by_repository_then_workspace_and_names_who_holds_each() {
    let f = Fixture::new();
    f.probe.primary("/one/app");
    f.probe.worktree("/one/app", "/one/review");
    f.probe.primary("/two/app");
    f.probe.primary("/three/app");
    let registry = f.registry(Vec::new());
    let mut opened: Vec<(RepositoryId, WorkspaceId)> =
        ["/one/app", "/one/review", "/two/app", "/three/app"]
            .into_iter()
            .map(|path| {
                let d = open(&registry, A, path).description;
                (d.repository, d.workspace)
            })
            .collect();
    opened.sort_by_key(|(repository, workspace)| (repository.0, workspace.0));

    let mut listed = Vec::new();
    let mut after = None;
    let mut pages = 0;
    loop {
        let page = registry.workspaces(&cx(), after, 3).unwrap();
        pages += 1;
        assert!(page.entries.len() <= 3, "{page:?}");
        for entry in &page.entries {
            assert_eq!(entry.attachments.len(), 1);
            assert_eq!(entry.attachments[0].client, "test");
            listed.push((entry.description.repository, entry.description.workspace));
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(listed, opened);
    assert_eq!(pages, 2);
    // A page that ends exactly at the last workspace says no other follows.
    assert!(registry.workspaces(&cx(), None, 4).unwrap().next.is_none());
}

#[test]
fn a_linked_worktree_joins_its_repository_with_its_own_workspace() {
    let f = Fixture::new();
    f.probe.primary("/src/engine");
    f.probe.worktree("/src/engine", "/elsewhere/engine-review");
    let registry = f.registry(Vec::new());

    let primary = open(&registry, A, "/src/engine").description;
    let linked = open(&registry, A, "/elsewhere/engine-review").description;

    assert_eq!(primary.repository, linked.repository);
    assert_ne!(primary.workspace, linked.workspace);
    assert_eq!(linked.checkout_kind, CheckoutKind::LinkedWorktree);
    assert_eq!(f.store.repositories().len(), 1);
}

#[test]
fn reopening_a_checkout_or_a_subdirectory_returns_the_same_workspace_with_a_new_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    let first = open(&registry, A, "/repo");
    let again = open(&registry, A, "/repo");
    let deep = open(&registry, B, "/repo/src/deep");

    assert_eq!(first.description, again.description);
    assert_eq!(first.description, deep.description);
    assert_eq!(deep.description.root, PathBuf::from("/repo"));
    let mut issued = [first.attachment, again.attachment, deep.attachment].map(|a| a.0);
    issued.sort();
    issued.windows(2).for_each(|w| assert_ne!(w[0], w[1]));
    assert_eq!(attachments(&registry, first.description.workspace), 3);
    assert_eq!(f.store.workspaces().len(), 1);
}

#[test]
fn reopening_advances_last_opened_at_and_keeps_created_at() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/repo").description.workspace;
    let created = f.workspace_record(workspace);
    assert_eq!(
        (created.created_at, created.last_opened_at),
        (Timestamp(0), Timestamp(0))
    );
    let repository_created = f.store.repositories()[0].created_at;

    f.clock.advance(Duration::from_secs(5));
    open(&registry, B, "/repo/src");
    let reopened = f.workspace_record(workspace);
    assert_eq!(reopened.created_at, Timestamp(0));
    assert_eq!(reopened.last_opened_at, Timestamp(5_000));
    assert_eq!(f.store.repositories()[0].created_at, repository_created);
}

#[test]
fn a_recreated_checkout_replaces_the_old_id_naming_the_new_workspace_once_opened() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/feature");
    let registry = f.registry(Vec::new());
    let old = open(&registry, A, "/wt/feature");
    let old_id = old.description.workspace;

    f.probe.remove("/wt/feature");
    assert_eq!(
        registry.resolve(&cx(), old_id),
        Err(DomainError::WorkspaceGone(old_id))
    );
    // Gone does not retire on a request; maintenance does after the retention period.
    assert!(f.workspace_record(old_id).is_live());
    // Release works while the checkout is gone.
    assert_eq!(registry.release(old_id, old.attachment), Ok(true));

    f.probe.recreate("/wt/feature");
    f.clock.advance(Duration::from_secs(1));
    let replaced = DomainError::WorkspaceReplaced {
        requested: old_id,
        current: None,
    };
    assert_eq!(registry.resolve(&cx(), old_id), Err(replaced.clone()));
    assert_eq!(registry.status(&cx(), old_id), Err(replaced));
    assert_eq!(
        f.workspace_record(old_id).retired_at,
        Some(Timestamp(1_000))
    );

    let new_id = open(&registry, A, "/wt/feature").description.workspace;
    assert_ne!(new_id, old_id);
    assert_eq!(
        registry.resolve(&cx(), old_id),
        Err(DomainError::WorkspaceReplaced {
            requested: old_id,
            current: Some(new_id),
        })
    );
    assert_eq!(registry.resolve(&cx(), new_id).unwrap().workspace, new_id);
}

#[test]
fn opening_a_recreated_checkout_first_retires_the_old_record_at_that_path_ignoring_case() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/feature");
    let registry = f.registry(Vec::new());
    let old_id = open(&registry, A, "/wt/feature").description.workspace;

    // The old directory is gone and a new checkout occupies the same path, spelled differently.
    f.probe.remove("/wt/feature");
    f.probe.worktree("/repo", "/WT/Feature");
    let transactions = f.store.transactions();
    let new_id = open(&registry, A, "/WT/Feature").description.workspace;

    assert_ne!(new_id, old_id);
    // The retirement went in the same transaction as the new workspace.
    assert_eq!(f.store.transactions(), transactions + 1);
    assert!(f.workspace_record(old_id).retired_at.is_some());
    assert_eq!(
        registry.resolve(&cx(), old_id),
        Err(DomainError::WorkspaceReplaced {
            requested: old_id,
            current: Some(new_id),
        })
    );
}

#[test]
fn a_moved_worktree_is_gone_until_reopened_at_its_new_path_then_keeps_its_id() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/old");
    let registry = f.registry(Vec::new());
    let before = open(&registry, A, "/wt/old").description;

    f.probe.move_checkout("/wt/old", "/wt/new");
    assert_eq!(
        registry.resolve(&cx(), before.workspace),
        Err(DomainError::WorkspaceGone(before.workspace))
    );

    let after = open(&registry, A, "/wt/new/src").description;
    assert_eq!(after.workspace, before.workspace);
    assert_eq!(after.repository, before.repository);
    assert_eq!(after.root, PathBuf::from("/wt/new"));
    assert_eq!(registry.resolve(&cx(), before.workspace), Ok(after.clone()));
    let stored = f.store.workspaces();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].root, Path::new("/wt/new"));
    assert!(stored[0].is_live());
}

/// The old path is reused before the moved checkout is reopened, which retires the old
/// record. The root identity still proves it is the same directory, so reopening at the new
/// path revives the original ID.
#[test]
fn a_moved_worktree_keeps_its_id_even_after_its_old_path_was_reused() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = f.registry(Vec::new());
    let moved = open(&registry, A, "/wt/a").description.workspace;

    f.probe.move_checkout("/wt/a", "/wt/b");
    f.probe.worktree("/repo", "/wt/a");
    let newcomer = open(&registry, A, "/wt/a").description.workspace;
    assert_ne!(newcomer, moved);
    assert!(matches!(
        registry.resolve(&cx(), moved),
        Err(DomainError::WorkspaceReplaced { .. })
    ));

    let reopened = open(&registry, A, "/wt/b").description;
    assert_eq!(reopened.workspace, moved);
    assert_eq!(reopened.root, PathBuf::from("/wt/b"));
    assert_eq!(registry.resolve(&cx(), moved), Ok(reopened));
    assert_eq!(f.workspace_record(moved).retired_at, None);
    assert_eq!(
        registry.resolve(&cx(), newcomer).unwrap().workspace,
        newcomer
    );
}

#[test]
fn a_submodule_records_its_superproject_repository_as_parent() {
    let f = Fixture::new();
    let nested = NestedCheckout {
        relative_root: WorkspacePath::new("vendor/lib").unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/super");
    f.probe
        .submodule("/super", "/super/vendor/lib", nested.clone());
    let registry = f.registry(Vec::new());

    let sub = open(&registry, A, "/super/vendor/lib/src").description;
    assert_eq!(sub.checkout_kind, CheckoutKind::Submodule);
    assert_eq!(sub.root, PathBuf::from("/super/vendor/lib"));

    let superproject = open(&registry, A, "/super").description;
    assert_ne!(superproject.repository, sub.repository);
    assert_ne!(superproject.workspace, sub.workspace);
    assert_eq!(superproject.nested, vec![nested]);

    let stored = f.store.repositories();
    let record = |id| stored.iter().find(|r| r.id == id).unwrap();
    assert_eq!(record(sub.repository).parent, Some(superproject.repository));
    assert_eq!(record(superproject.repository).parent, None);
    assert_eq!(stored.len(), 2);
}

#[test]
fn a_subdirectory_of_a_registered_plain_root_reuses_it() {
    let f = Fixture::new();
    f.probe.plain("/notes");
    let registry = f.registry(Vec::new());

    let root = open(&registry, A, "/notes").description;
    let sub = open(&registry, B, "/notes/drafts/2026").description;

    assert_eq!(root.repository_kind, RepositoryKind::Plain);
    assert_eq!(root.checkout_kind, CheckoutKind::Plain);
    assert_eq!(sub, root);
    assert_eq!(attachments(&registry, root.workspace), 2);
    assert_eq!(f.store.workspaces().len(), 1);
}

#[test]
fn a_plain_ancestor_that_no_longer_resolves_is_not_reused() {
    let f = Fixture::new();
    f.probe.plain("/notes");
    let registry = f.registry(Vec::new());
    let root = open(&registry, A, "/notes").description.workspace;

    f.probe.recreate("/notes");
    let sub = open(&registry, A, "/notes/drafts").description;
    assert_ne!(sub.workspace, root);
    assert_eq!(sub.root, PathBuf::from("/notes/drafts"));
}

/// The plain ancestor is verified on disk, then replaced before the open's transaction runs.
/// The transaction must see that the record it relied on is retired and register normally.
#[test]
fn a_plain_ancestor_retired_after_it_was_verified_is_not_reused() {
    let f = Fixture::new();
    f.probe.plain("/notes");
    let registry = Arc::new(f.registry(Vec::new()));
    let ancestor = open(&registry, A, "/notes").description.workspace;

    let gate = f.store.hold(Point::Queue);
    let opener = registry.clone();
    let pending = std::thread::spawn(move || opener.open(&cx(), B, Path::new("/notes/drafts")));
    gate.wait_reached();
    // Verified on disk already; now the directory is replaced and its new incarnation opened.
    f.probe.recreate("/notes");
    let newcomer = open(&registry, A, "/notes").description.workspace;
    gate.open();

    let sub = pending.join().unwrap().unwrap().description;
    assert_ne!(sub.workspace, ancestor);
    assert_ne!(sub.workspace, newcomer);
    assert_eq!(sub.root, PathBuf::from("/notes/drafts"));
    assert!(f.workspace_record(sub.workspace).is_live());
    assert!(!f.workspace_record(ancestor).is_live());
    assert_eq!(resolve(&registry, sub.workspace), Ok(sub.root));
}

/// X's probe of a worktree answers its first directory; before X acts on it, the worktree is
/// removed and added again at the same path and Y registers the new directory. X must not
/// revive the old record and retire Y's: the new directory is the checkout at that path.
#[test]
fn an_open_whose_probe_answer_went_stale_before_its_write_attaches_to_the_current_checkout() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/f");
    let registry = Arc::new(f.registry(Vec::new()));
    let first = open(&registry, A, "/wt/f").description.workspace;

    let gate = f.probe.hold_answered("/wt/f");
    let opener = registry.clone();
    let pending = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/wt/f")));
    gate.wait_reached();
    // X holds an answer naming the first directory. It is replaced, and Y registers the new one.
    f.probe.recreate("/wt/f");
    let current = open(&registry, B, "/wt/f").description.workspace;
    assert_ne!(current, first);
    gate.open();

    let x = pending.join().unwrap().unwrap().description;
    assert_eq!(x.workspace, current, "X attaches to the checkout on disk");
    assert!(f.workspace_record(current).is_live());
    assert!(!f.workspace_record(first).is_live());
    let live_at_root: Vec<WorkspaceId> = f
        .store
        .workspaces()
        .into_iter()
        .filter(|w| w.is_live() && w.root == Path::new("/wt/f"))
        .map(|w| w.id)
        .collect();
    assert_eq!(live_at_root, [current]);
    assert_eq!(resolve(&registry, current), Ok(PathBuf::from("/wt/f")));
    assert_eq!(attachments(&registry, current), 2);
}

/// The same race, but the replacement is registered after X checked the directory, while X
/// waits for the store's writer. X's transaction sees a different directory registered at
/// the root since its snapshot, writes nothing, and X probes again.
#[test]
fn an_open_whose_checkout_is_replaced_and_registered_while_it_waits_for_the_writer_attaches_to_the_new_one()
 {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/f");
    let registry = Arc::new(f.registry(Vec::new()));
    let first = open(&registry, A, "/wt/f").description.workspace;

    let gate = f.store.hold(Point::Queue);
    let opener = registry.clone();
    let pending = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/wt/f")));
    gate.wait_reached();
    f.probe.recreate("/wt/f");
    let current = open(&registry, B, "/wt/f").description.workspace;
    let probes = f.probe.probes();
    gate.open();

    let x = pending.join().unwrap().unwrap().description;
    assert_eq!(x.workspace, current);
    assert!(f.workspace_record(current).is_live());
    assert!(!f.workspace_record(first).is_live());
    assert_eq!(f.probe.probes(), probes + 1, "X probed once more");
    assert_eq!(attachments(&registry, current), 2);
}

#[test]
fn an_open_of_a_checkout_replaced_faster_than_it_can_be_registered_is_busy_after_three_probes() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/f");
    f.probe.churn("/wt/f");
    let registry = f.registry(Vec::new());

    assert!(matches!(
        registry.open(&cx(), A, Path::new("/wt/f")),
        Err(DomainError::Busy(_))
    ));
    assert_eq!(f.probe.probes(), 3);
    assert_eq!(f.store.transactions(), 0);
    assert!(f.store.repositories().is_empty());
    assert!(f.store.workspaces().is_empty());
    assert_eq!(registry.disconnect(A), 0, "no attachment was minted");
}

/// The check that a probe's answer is still current is one filesystem query, not a second
/// Git run.
#[test]
fn an_open_costs_one_probe_one_identity_query_one_snapshot_and_one_transaction() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    for path in ["/repo", "/repo/src"] {
        let before = (
            f.probe.probes(),
            f.probe.identities(),
            f.store.reads(),
            f.store.transactions(),
        );
        open(&registry, A, path);
        assert_eq!(
            (
                f.probe.probes(),
                f.probe.identities(),
                f.store.reads(),
                f.store.transactions()
            ),
            (before.0 + 1, before.1 + 1, before.2 + 1, before.3 + 1),
            "opening {path}"
        );
    }
}

/// The store's fair queues bound and rotate per origin, so a registration's write must carry
/// its repository: under `None`, one repository's burst of opens fills the machine-wide queue
/// and another repository's opens are refused as busy.
#[test]
fn registration_writes_queue_under_their_repository_and_maintenance_under_none() {
    let f = Fixture::new();
    let lib = NestedCheckout {
        relative_root: WorkspacePath::new("vendor/lib").unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/one");
    f.probe.worktree("/one", "/wt/one-review");
    f.probe.primary("/two");
    f.probe.primary("/super");
    f.probe.submodule("/super", "/super/vendor/lib", lib);
    f.probe.plain("/notes");
    let registry = f.registry(Vec::new());

    let one = open(&registry, A, "/one").description.repository;
    let two = open(&registry, A, "/two").description.repository;
    assert_ne!(one, two);
    let reopened = open(&registry, A, "/one/src").description.repository;
    let worktree = open(&registry, A, "/wt/one-review").description.repository;
    let submodule = open(&registry, A, "/super/vendor/lib")
        .description
        .repository;
    let notes = open(&registry, A, "/notes").description.repository;
    let drafts = open(&registry, A, "/notes/drafts").description.repository;
    assert_eq!((reopened, worktree, drafts), (one, one, notes));
    assert_eq!(
        f.store.origins(),
        [one, two, one, one, submodule, notes, notes].map(Some),
        "new repositories queue under the ID they are created with, known ones under theirs"
    );

    // A replacement found by `resolve` retires under the record's repository.
    f.probe.recreate("/two");
    let two_workspace = f
        .store
        .workspaces()
        .into_iter()
        .find(|w| w.repository == two)
        .unwrap()
        .id;
    assert!(matches!(
        registry.resolve(&cx(), two_workspace),
        Err(DomainError::WorkspaceReplaced { .. })
    ));
    assert_eq!(f.store.origins().last(), Some(&Some(two)));

    maintain(&registry);
    assert_eq!(
        f.store.origins().last(),
        Some(&None),
        "maintenance is machine-wide"
    );
}

/// A retired record whose own directory is back at its root (restored from elsewhere, or a
/// remounted drive) is gone, not replaced: reopening revives it.
#[test]
fn a_retired_workspace_whose_own_directory_is_back_is_gone_and_reopening_revives_it() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = f.registry(Vec::new());
    let original = open(&registry, A, "/wt/a").description.workspace;

    // Moved away, and a new worktree at the old path retires the original record there.
    f.probe.move_checkout("/wt/a", "/parked");
    f.probe.worktree("/repo", "/wt/a");
    let newcomer = open(&registry, A, "/wt/a").description.workspace;
    assert!(!f.workspace_record(original).is_live());
    assert_eq!(
        registry.resolve(&cx(), original),
        Err(DomainError::WorkspaceReplaced {
            requested: original,
            current: Some(newcomer),
        })
    );

    // The newcomer is removed and the original directory is moved back.
    f.probe.remove("/wt/a");
    f.probe.move_checkout("/parked", "/wt/a");
    assert_eq!(
        registry.resolve(&cx(), original),
        Err(DomainError::WorkspaceGone(original))
    );
    assert_eq!(open(&registry, A, "/wt/a").description.workspace, original);
    assert_eq!(resolve(&registry, original), Ok(PathBuf::from("/wt/a")));
    assert!(!f.workspace_record(newcomer).is_live());
}

/// The same directory registered under another repository (`git init` in a plain tree, or
/// `.git` deleted from a checkout) keeps its root identity. The record it retired is replaced
/// by the one now live there, not gone: reopening returns the live one, never the old ID.
#[test]
fn a_directory_that_changes_repository_replaces_its_old_record_in_both_directions() {
    let f = Fixture::new();
    f.probe.plain("/proj");
    let registry = f.registry(Vec::new());
    let plain = open(&registry, A, "/proj").description;
    assert_eq!(plain.repository_kind, RepositoryKind::Plain);

    f.probe.git_init("/proj");
    let git = open(&registry, A, "/proj").description;
    assert_eq!(git.repository_kind, RepositoryKind::Git);
    assert_ne!(git.repository, plain.repository);
    assert_ne!(git.workspace, plain.workspace);
    assert_eq!(
        f.workspace_record(git.workspace).identity,
        f.workspace_record(plain.workspace).identity,
        "the directory kept its identity"
    );
    assert!(!f.workspace_record(plain.workspace).is_live());
    assert_eq!(
        registry.resolve(&cx(), plain.workspace),
        Err(DomainError::WorkspaceReplaced {
            requested: plain.workspace,
            current: Some(git.workspace),
        })
    );
    assert_eq!(
        open(&registry, A, "/proj").description.workspace,
        git.workspace
    );

    // Back to plain: the plain record is revived and the Git one is replaced by it.
    f.probe.remove_git("/proj");
    assert_eq!(
        open(&registry, A, "/proj").description.workspace,
        plain.workspace
    );
    assert_eq!(
        registry.resolve(&cx(), git.workspace),
        Err(DomainError::WorkspaceReplaced {
            requested: git.workspace,
            current: Some(plain.workspace),
        })
    );
    assert_eq!(
        open(&registry, A, "/proj").description.workspace,
        plain.workspace
    );
    assert_eq!(
        resolve(&registry, plain.workspace),
        Ok(PathBuf::from("/proj"))
    );
}

#[test]
fn a_bare_repository_is_an_invalid_root_naming_its_worktrees() {
    let f = Fixture::new();
    f.probe.bare("/bare.git", &["/wt/one"]);
    let registry = f.registry(Vec::new());

    assert_eq!(
        registry.open(&cx(), A, Path::new("/bare.git")),
        Err(DomainError::InvalidRoot(ProbeError::NoCheckout {
            worktrees: vec![PathBuf::from("/wt/one")],
        }))
    );
    assert_eq!(
        registry.open(&cx(), A, Path::new("/missing")),
        Err(DomainError::InvalidRoot(ProbeError::NotFound))
    );
    assert!(f.store.repositories().is_empty());
    assert!(f.store.workspaces().is_empty());
    assert_eq!(f.store.transactions(), 0);
}

#[test]
fn a_restarted_registry_keeps_ids_and_forgets_attachments() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/review");
    let before = f.registry(Vec::new());
    let old = open(&before, A, "/wt/review");
    drop(before);

    let after = f.registry(Vec::new());
    let workspace = old.description.workspace;
    assert_eq!(after.resolve(&cx(), workspace), Ok(old.description.clone()));
    let new = open(&after, A, "/wt/review");
    assert_eq!(new.description, old.description);
    assert_ne!(new.attachment, old.attachment);
    assert_eq!(after.release(workspace, old.attachment), Ok(false));
    assert_eq!(attachments(&after, workspace), 1);
    assert_eq!(
        (f.store.repositories().len(), f.store.workspaces().len()),
        (1, 1)
    );
}

#[test]
fn a_restarted_registry_reports_nested_checkouts_without_reopening() {
    let f = Fixture::new();
    let lib = NestedCheckout {
        relative_root: WorkspacePath::new("vendor/lib").unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/super");
    f.probe
        .submodule("/super", "/super/vendor/lib", lib.clone());
    let before = f.registry(Vec::new());
    let opened = open(&before, A, "/super").description;
    assert_eq!(opened.nested, vec![lib.clone()]);
    drop(before);

    let after = f.registry(Vec::new());
    assert_eq!(after.resolve(&cx(), opened.workspace), Ok(opened.clone()));
    assert_eq!(
        after
            .status(&cx(), opened.workspace)
            .unwrap()
            .description
            .nested,
        vec![lib.clone()]
    );
}

#[test]
fn reopening_after_the_nested_list_changed_updates_and_persists_it() {
    let f = Fixture::new();
    let nested = |path: &str| NestedCheckout {
        relative_root: WorkspacePath::new(path).unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/super");
    f.probe.set_nested("/super", vec![nested("a"), nested("b")]);
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/super").description.workspace;

    f.probe.set_nested("/super", vec![nested("b")]);
    let reopened = open(&registry, A, "/super/src").description;
    assert_eq!(reopened.workspace, workspace);
    assert_eq!(reopened.nested, vec![nested("b")]);
    assert_eq!(
        registry.resolve(&cx(), workspace).unwrap().nested,
        vec![nested("b")]
    );
    assert_eq!(f.store.workspaces()[0].nested, vec![nested("b")]);

    let restarted = f.registry(Vec::new());
    assert_eq!(restarted.resolve(&cx(), workspace), Ok(reopened));
}

/// Every thread finishes its probe before any of them reaches the store, so all of them race
/// for the one registration at once; the store's single writer decides it.
#[test]
fn concurrent_opens_of_one_new_root_create_one_workspace() {
    const THREADS: usize = 8;
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    f.probe.meet(Rendezvous::new(THREADS));
    let connections: Vec<ConnectionId> =
        (0..THREADS as u64).map(|n| ConnectionId(100 + n)).collect();
    for connection in &connections {
        registry.connect(*connection, "test");
    }

    let opened: Vec<OpenedWorkspace> = std::thread::scope(|scope| {
        let handles: Vec<_> = connections
            .iter()
            .map(|connection| {
                let registry = &registry;
                scope.spawn(move || open(registry, *connection, "/repo/src"))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let workspace = opened[0].description.workspace;
    assert!(
        opened
            .iter()
            .all(|o| o.description == opened[0].description)
    );
    assert_eq!(
        (f.store.repositories().len(), f.store.workspaces().len()),
        (1, 1)
    );
    assert_eq!(f.store.transactions(), THREADS as u32);
    assert_eq!(attachments(&registry, workspace), THREADS as u32);
}

#[test]
fn every_open_is_exactly_one_store_transaction() {
    let f = Fixture::new();
    let lib = NestedCheckout {
        relative_root: WorkspacePath::new("vendor/lib").unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/super");
    f.probe.submodule("/super", "/super/vendor/lib", lib);
    f.probe.primary("/repo");
    f.probe.plain("/notes");
    let registry = f.registry(Vec::new());

    let mut expected = 0;
    for path in [
        "/repo",             // new repository and workspace
        "/repo",             // reopen
        "/repo/src",         // subdirectory
        "/super/vendor/lib", // submodule: two repositories and a workspace
        "/super",            // superproject workspace in an existing repository
        "/notes",            // plain root
        "/notes/drafts",     // plain reuse
    ] {
        open(&registry, A, path);
        expected += 1;
        assert_eq!(f.store.transactions(), expected, "after opening {path}");
        assert_eq!(f.store.commits(), expected, "after opening {path}");
    }
    f.probe.recreate("/repo");
    open(&registry, A, "/repo"); // a new workspace plus the retirement of the old one
    assert_eq!(f.store.transactions(), expected + 1);
}

#[test]
fn a_failed_write_leaves_no_repository_and_no_workspace_and_a_retry_succeeds() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    f.store.fail_next_commit();
    assert_eq!(
        registry.open(&cx(), A, Path::new("/repo")),
        Err(DomainError::Store(StoreError::Io("disk full".into())))
    );
    assert!(f.store.repositories().is_empty());
    assert!(f.store.workspaces().is_empty());
    assert_eq!(registry.disconnect(A), 0, "no attachment was minted");
    registry.connect(A, "test");

    let opened = open(&registry, A, "/repo");
    assert_eq!(
        (f.store.repositories().len(), f.store.workspaces().len()),
        (1, 1)
    );
    assert_eq!(f.store.repositories()[0].id, opened.description.repository);
    assert_eq!(attachments(&registry, opened.description.workspace), 1);

    let restarted = f.registry(Vec::new());
    assert_eq!(open(&restarted, A, "/repo").description, opened.description);
}

// ---------------------------------------------------------------------------------------
// Attachments and connections
// ---------------------------------------------------------------------------------------

#[test]
fn releasing_twice_reports_true_then_false_and_keeps_another_connections_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let mine = open(&registry, A, "/repo");
    let theirs = open(&registry, B, "/repo");
    let workspace = mine.description.workspace;

    assert_eq!(registry.release(workspace, mine.attachment), Ok(true));
    assert_eq!(registry.release(workspace, mine.attachment), Ok(false));
    assert_eq!(attachments(&registry, workspace), 1);
    assert_eq!(registry.release(workspace, theirs.attachment), Ok(true));
    assert_eq!(attachments(&registry, workspace), 0);
}

#[test]
fn releasing_with_the_wrong_workspace_is_wrong_scope_and_releases_nothing() {
    let f = Fixture::new();
    f.probe.primary("/first");
    f.probe.primary("/second");
    let registry = f.registry(Vec::new());
    let first = open(&registry, A, "/first");
    let second = open(&registry, A, "/second").description.workspace;
    let owner = first.description.workspace;

    assert_eq!(
        registry.release(second, first.attachment),
        Err(DomainError::WrongScope {
            expected: owner,
            actual: second,
        })
    );
    assert_eq!(attachments(&registry, owner), 1);
    assert_eq!(attachments(&registry, second), 1);
    assert_eq!(registry.release(owner, first.attachment), Ok(true));
}

#[test]
fn ids_never_issued_are_unknown_and_releasing_one_releases_nothing() {
    let f = Fixture::new();
    let registry = f.registry(Vec::new());
    let stranger = WorkspaceId(0xdead);

    assert_eq!(
        registry.resolve(&cx(), stranger),
        Err(DomainError::UnknownWorkspace(stranger))
    );
    assert_eq!(
        registry.status(&cx(), stranger),
        Err(DomainError::UnknownWorkspace(stranger))
    );
    // `release` never consults the store, so it cannot tell a never-issued ID apart.
    assert_eq!(registry.release(stranger, AttachmentId(1)), Ok(false));
}

#[test]
fn release_and_disconnect_touch_neither_the_store_nor_the_probe() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let first = open(&registry, A, "/repo");
    let workspace = first.description.workspace;
    open(&registry, B, "/repo");
    let (store_calls, probe_calls) = (f.store.calls(), f.probe.calls());

    assert_eq!(registry.release(workspace, first.attachment), Ok(true));
    assert_eq!(registry.release(workspace, first.attachment), Ok(false));
    assert_eq!(
        registry.release(WorkspaceId(0xdead), AttachmentId(0xbeef)),
        Ok(false)
    );
    assert_eq!(registry.disconnect(B), 1);
    assert_eq!(registry.disconnect(B), 0);
    registry.connect(B, "test");

    assert_eq!(f.store.calls(), store_calls);
    assert_eq!(f.probe.calls(), probe_calls);
}

#[test]
fn disconnect_releases_only_that_connections_attachments() {
    let f = Fixture::new();
    f.probe.primary("/one");
    f.probe.primary("/two");
    let registry = f.registry(Vec::new());
    // Two subagents share connection A and both attach to /one.
    let one = open(&registry, A, "/one").description.workspace;
    open(&registry, A, "/one/src");
    let two = open(&registry, A, "/two").description.workspace;
    let kept = open(&registry, B, "/one");

    assert_eq!(registry.disconnect(A), 3);
    assert_eq!(attachments(&registry, one), 1);
    assert_eq!(attachments(&registry, two), 0);
    assert_eq!(registry.disconnect(A), 0);
    assert_eq!(registry.release(one, kept.attachment), Ok(true));
    assert_eq!(attachments(&registry, one), 0);
}

#[test]
fn an_open_for_a_connection_that_is_not_connected_is_refused_before_any_work() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let stranger = ConnectionId(77);

    assert_eq!(
        registry.open(&cx(), stranger, Path::new("/repo")),
        Err(DomainError::Cancelled)
    );
    assert_eq!((f.probe.calls(), f.store.calls()), (0, 0));
    assert!(f.store.workspaces().is_empty());

    // A connection that disconnected is refused the same way.
    registry.disconnect(B);
    assert_eq!(
        registry.open(&cx(), B, Path::new("/repo")),
        Err(DomainError::Cancelled)
    );
    assert_eq!((f.probe.calls(), f.store.calls()), (0, 0));
}

/// The connection closes while its `open` is in Git, and even reconnects under the same ID
/// before the `open` finishes: the `open` belongs to the closed connection and acquires
/// nothing. The durable record it wrote stays.
#[test]
fn disconnect_during_an_open_held_in_the_probe_leaves_no_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = Arc::new(f.registry(Vec::new()));

    let gate = f.probe.hold("/repo");
    let opener = registry.clone();
    let pending = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/repo")));
    gate.wait_reached();
    assert_eq!(registry.disconnect(A), 0);
    registry.connect(A, "test");
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    let workspace = f.store.workspaces()[0].id;
    assert_eq!(attachments(&registry, workspace), 0);
    assert_eq!(registry.disconnect(A), 0);

    registry.connect(A, "test");
    let reopened = open(&registry, A, "/repo");
    assert_eq!(reopened.description.workspace, workspace);
    assert_eq!(attachments(&registry, workspace), 1);
}

#[test]
fn disconnect_during_an_open_held_in_its_store_transaction_leaves_no_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = Arc::new(f.registry(Vec::new()));

    let gate = f.store.hold(Point::Transaction);
    let opener = registry.clone();
    let pending = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/repo")));
    gate.wait_reached();
    assert_eq!(registry.disconnect(A), 0);
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    assert_eq!(f.store.commits(), 1, "the durable record stays");
    let workspace = f.store.workspaces()[0].id;
    assert_eq!(attachments(&registry, workspace), 0);

    registry.connect(A, "test");
    assert_eq!(open(&registry, A, "/repo").description.workspace, workspace);
    assert_eq!(attachments(&registry, workspace), 1);
}

// ---------------------------------------------------------------------------------------
// Independence and request control
// ---------------------------------------------------------------------------------------

#[test]
fn resolve_returns_while_another_open_is_blocked_in_a_slow_probe() {
    let f = Fixture::new();
    f.probe.primary("/a");
    f.probe.primary("/b");
    let registry = Arc::new(f.registry(Vec::new()));
    let b = open(&registry, A, "/b").description;

    let gate = f.probe.hold("/a");
    let opener = registry.clone();
    let blocked = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/a")));
    gate.wait_reached();

    let resolver = registry.clone();
    let workspace = b.workspace;
    let during = promptly(move || resolver.resolve(&cx(), workspace));
    gate.open();
    blocked.join().unwrap().unwrap();
    assert_eq!(during, Some(Ok(b)), "resolve waited for the probe");
}

#[test]
fn an_open_completes_while_another_open_is_blocked_in_a_slow_probe() {
    let f = Fixture::new();
    f.probe.primary("/a");
    f.probe.primary("/b");
    let registry = Arc::new(f.registry(Vec::new()));

    let gate = f.probe.hold("/a");
    let opener = registry.clone();
    let blocked = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/a")));
    gate.wait_reached();

    let other = registry.clone();
    let during = promptly(move || other.open(&cx(), B, Path::new("/b")).map(|o| o.description));
    gate.open();
    blocked.join().unwrap().unwrap();
    let during = during.expect("the open waited for another open's probe");
    assert_eq!(during.unwrap().root, PathBuf::from("/b"));
}

/// A read never waits behind a write, and `resolve` takes no registry lock that an `open`
/// holds across its transaction.
#[test]
fn resolve_returns_while_another_open_is_held_inside_its_store_transaction() {
    let f = Fixture::new();
    f.probe.primary("/a");
    f.probe.primary("/b");
    let registry = Arc::new(f.registry(Vec::new()));
    let b = open(&registry, A, "/b").description;

    let gate = f.store.hold(Point::Transaction);
    let opener = registry.clone();
    let blocked = std::thread::spawn(move || opener.open(&cx(), A, Path::new("/a")));
    gate.wait_reached();

    let resolver = registry.clone();
    let workspace = b.workspace;
    let during = promptly(move || resolver.status(&cx(), workspace).map(|s| s.description));
    gate.open();
    blocked.join().unwrap().unwrap();
    assert_eq!(
        during,
        Some(Ok(b)),
        "status waited for another open's write"
    );
}

/// An `open` queued for the store's writer behind a held transaction leaves the queue when
/// cancelled and when its deadline passes, while that transaction is still held, and leaves
/// nothing behind.
#[test]
fn an_open_waiting_for_the_writer_leaves_when_cancelled_or_out_of_time_without_the_holder_finishing()
 {
    for interruption in [Interruption::Cancelled, Interruption::DeadlineExceeded] {
        let f = Fixture::new();
        f.probe.primary("/a");
        f.probe.primary("/b");
        let registry = Arc::new(f.registry(Vec::new()));

        let gate = f.store.hold(Point::Transaction);
        let first = registry.clone();
        let holder = std::thread::spawn(move || first.open(&cx(), A, Path::new("/a")));
        gate.wait_reached();

        let flag = Arc::new(Flag::default());
        let deadline = match interruption {
            Interruption::Cancelled => None,
            Interruption::DeadlineExceeded => Some(Instant::now() + Duration::from_millis(500)),
        };
        let (second, waiter_cx) = (registry.clone(), context(flag.clone(), deadline));
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            done.send(second.open(&waiter_cx, B, Path::new("/b"))).ok();
        });
        if interruption == Interruption::Cancelled {
            f.store.wait_for_queue(1);
            flag.fire();
        }
        let outcome = result
            .recv_timeout(PROMPT)
            .expect("the waiter stayed in the queue");

        assert_eq!(outcome, Err(interruption.into()));
        assert!(!holder.is_finished(), "the holder was released first");
        assert_eq!(f.store.interrupted_in_queue(), 1);
        gate.open();
        holder.join().unwrap().unwrap();
        let roots: Vec<PathBuf> = f.store.workspaces().into_iter().map(|w| w.root).collect();
        assert_eq!(roots, [PathBuf::from("/a")]);
        assert_eq!(f.store.commits(), 1);
        assert_eq!(registry.disconnect(B), 0, "no attachment was minted");
    }
}

/// Covers the check on entry to `open`: the fake probe ignores the context, so without that
/// check the probe would run.
#[test]
fn an_open_already_cancelled_or_out_of_time_runs_no_probe_and_no_store_call() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    let cancelled = Arc::new(Flag::default());
    cancelled.fire();
    assert_eq!(
        registry.open(&context(cancelled, None), A, Path::new("/repo")),
        Err(DomainError::Cancelled)
    );
    let late = context(Arc::new(Flag::default()), Some(Instant::now()));
    assert_eq!(
        registry.open(&late, A, Path::new("/repo")),
        Err(DomainError::DeadlineExceeded)
    );
    assert_eq!((f.probe.calls(), f.store.calls()), (0, 0));
    assert_eq!(registry.disconnect(A), 0);
}

/// Covers the check between superproject probes: without it the superproject is probed.
#[test]
fn a_cancellation_during_a_submodule_probe_starts_no_superproject_probe() {
    let f = Fixture::new();
    let lib = NestedCheckout {
        relative_root: WorkspacePath::new("vendor/lib").unwrap(),
        kind: NestedKind::Submodule,
    };
    f.probe.primary("/super");
    f.probe.submodule("/super", "/super/vendor/lib", lib);
    let registry = Arc::new(f.registry(Vec::new()));
    let flag = Arc::new(Flag::default());

    let gate = f.probe.hold("/super/vendor/lib");
    let (opener, opener_cx) = (registry.clone(), context(flag.clone(), None));
    let pending =
        std::thread::spawn(move || opener.open(&opener_cx, A, Path::new("/super/vendor/lib")));
    gate.wait_reached();
    flag.fire();
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    assert_eq!(f.probe.probes(), 1);
    assert_eq!(f.store.calls(), 0);
}

/// Covers the check before the write: the store would also refuse a cancelled caller, but
/// only after it was called, which this test rules out.
#[test]
fn a_cancellation_seen_before_the_write_registers_nothing_and_mints_no_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = Arc::new(f.registry(Vec::new()));
    let cancel = Arc::new(Flag::default());

    // The fake probe finishes normally; only the registry's own check can stop the open
    // before the store is called.
    let gate = f.probe.hold("/repo");
    let (opener, signal) = (registry.clone(), cancel.clone());
    let pending =
        std::thread::spawn(move || opener.open(&context(signal, None), A, Path::new("/repo")));
    gate.wait_reached();
    cancel.fire();
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    assert_eq!(f.store.calls(), 0);
    assert!(f.store.repositories().is_empty());
    assert!(f.store.workspaces().is_empty());
    assert_eq!(registry.disconnect(A), 0);
}

/// Covers the check after the write: the transaction runs to its end, but a caller that gave
/// up gets no attachment, which it could never release.
#[test]
fn a_cancellation_during_the_write_keeps_the_record_and_mints_no_attachment() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = Arc::new(f.registry(Vec::new()));
    let cancel = Arc::new(Flag::default());

    let gate = f.store.hold(Point::Transaction);
    let (opener, signal) = (registry.clone(), cancel.clone());
    let pending =
        std::thread::spawn(move || opener.open(&context(signal, None), A, Path::new("/repo")));
    gate.wait_reached();
    cancel.fire();
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    assert_eq!(f.store.commits(), 1);
    let workspace = f.store.workspaces()[0].id;
    assert_eq!(attachments(&registry, workspace), 0);
    assert_eq!(registry.disconnect(A), 0);
}

#[test]
fn an_interrupted_probe_reports_its_own_reason_and_never_invalid_root() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    for (why, expected) in [
        (
            Interruption::DeadlineExceeded,
            DomainError::DeadlineExceeded,
        ),
        (Interruption::Cancelled, DomainError::Cancelled),
    ] {
        f.probe.fail_next(ProbeError::Interrupted(why));
        assert_eq!(registry.open(&cx(), A, Path::new("/repo")), Err(expected));
    }
    f.probe
        .fail_next(ProbeError::Git("fatal: bad config".into()));
    assert_eq!(
        registry.open(&cx(), A, Path::new("/repo")),
        Err(DomainError::InvalidRoot(ProbeError::Git(
            "fatal: bad config".into()
        )))
    );
    assert_eq!(f.store.calls(), 0);
    assert_eq!(registry.disconnect(A), 0);
}

// ---------------------------------------------------------------------------------------
// Resolve
// ---------------------------------------------------------------------------------------

#[test]
fn resolve_costs_one_store_snapshot_and_one_identity_query() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let opened = open(&registry, A, "/repo").description;
    let (reads, transactions, probes, identities) = (
        f.store.reads(),
        f.store.transactions(),
        f.probe.probes(),
        f.probe.identities(),
    );

    assert_eq!(
        registry.resolve(&cx(), opened.workspace),
        Ok(opened.clone())
    );
    assert_eq!(f.store.reads(), reads + 1);
    assert_eq!(f.store.transactions(), transactions);
    assert_eq!(f.probe.probes(), probes);
    assert_eq!(f.probe.identities(), identities + 1);

    // A retired record is answered from the same single snapshot.
    f.probe.recreate("/repo");
    assert!(registry.resolve(&cx(), opened.workspace).is_err());
    let (reads, identities) = (f.store.reads(), f.probe.identities());
    assert_eq!(
        registry.resolve(&cx(), opened.workspace),
        Err(DomainError::WorkspaceReplaced {
            requested: opened.workspace,
            current: None,
        })
    );
    assert_eq!(f.store.reads(), reads + 1);
    assert_eq!(f.probe.identities(), identities + 1);
}

#[test]
fn identity_failures_of_a_registered_root_are_gone_or_io_and_never_invalid_root() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/repo").description.workspace;

    // The root is now a file.
    f.probe.fail_identity("/repo", ProbeError::NotADirectory);
    assert_eq!(
        registry.resolve(&cx(), workspace),
        Err(DomainError::WorkspaceGone(workspace))
    );
    f.probe.fail_identity("/repo", ProbeError::NotFound);
    assert_eq!(
        registry.status(&cx(), workspace),
        Err(DomainError::WorkspaceGone(workspace))
    );
    f.probe
        .fail_identity("/repo", ProbeError::Io("access is denied".into()));
    assert_eq!(
        registry.resolve(&cx(), workspace),
        Err(DomainError::Io("access is denied".into()))
    );
    assert_eq!(
        registry.status(&cx(), workspace),
        Err(DomainError::Io("access is denied".into()))
    );
    assert!(f.workspace_record(workspace).is_live());

    f.probe.clear_identity_failures();
    assert_eq!(resolve(&registry, workspace), Ok(PathBuf::from("/repo")));
}

#[test]
fn a_failed_retirement_is_retried_on_the_next_resolve() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/repo").description.workspace;

    f.probe.recreate("/repo");
    f.store.fail_next_commit();
    assert!(matches!(
        registry.resolve(&cx(), workspace),
        Err(DomainError::Store(_))
    ));
    assert!(f.workspace_record(workspace).is_live());
    assert_eq!(
        registry.resolve(&cx(), workspace),
        Err(DomainError::WorkspaceReplaced {
            requested: workspace,
            current: None,
        })
    );
    assert!(!f.workspace_record(workspace).is_live());
}

/// `resolve` sees another directory at the root and decides to retire, but before its
/// transaction runs the checkout is reopened at the path it was moved to. The transaction
/// must notice and not retire a workspace that is alive elsewhere.
#[test]
fn resolve_does_not_retire_a_workspace_reopened_at_its_new_path_after_the_comparison() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = Arc::new(f.registry(Vec::new()));
    let workspace = open(&registry, A, "/wt/a").description.workspace;

    f.probe.move_checkout("/wt/a", "/wt/b");
    f.probe.worktree("/repo", "/wt/a");
    let gate = f.store.hold(Point::Queue);
    let resolver = registry.clone();
    let pending = std::thread::spawn(move || resolver.resolve(&cx(), workspace));
    gate.wait_reached();
    let reopened = open(&registry, A, "/wt/b").description;
    gate.open();

    assert_eq!(pending.join().unwrap(), Ok(reopened));
    let record = f.workspace_record(workspace);
    assert!(record.is_live());
    assert_eq!(record.root, PathBuf::from("/wt/b"));
}

// ---------------------------------------------------------------------------------------
// Maintenance
// ---------------------------------------------------------------------------------------

#[test]
fn open_resolve_status_and_construction_never_prune() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    f.probe.plain("/notes");
    let registry = f.registry(Vec::new());

    let primary = open(&registry, A, "/repo").description.workspace;
    let linked = open(&registry, A, "/wt/a").description.workspace;
    open(&registry, A, "/notes");
    open(&registry, A, "/notes/drafts");
    f.probe.recreate("/repo");
    f.probe.remove("/wt/a");
    f.clock.advance(70 * DAY);
    assert!(registry.resolve(&cx(), primary).is_err()); // retires as replaced
    assert!(registry.status(&cx(), primary).is_err());
    assert!(registry.status(&cx(), linked).is_err());
    open(&registry, A, "/repo");
    drop(f.registry(Vec::new()));
    assert_eq!(f.store.prunes(), 0);

    maintain(&registry);
    assert_eq!(f.store.prunes(), 1);
}

#[test]
fn maintenance_retires_a_gone_checkout_unopened_for_retention_then_prunes_it_after_retention_again()
{
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/sub");
    let registry = f.registry(Vec::new());
    let primary = open(&registry, A, "/repo").description.workspace;
    let sub = open(&registry, A, "/wt/sub").description.workspace;

    f.probe.remove("/wt/sub");
    f.clock.advance(29 * DAY);
    assert_eq!(maintain(&registry), MaintenanceReport::default());
    assert!(f.workspace_record(sub).is_live());

    f.clock.advance(2 * DAY);
    let report = maintain(&registry);
    assert_eq!((report.retired, report.more), (1, false));
    assert!(report.pruned.is_empty());
    assert_eq!(
        f.workspace_record(sub).retired_at,
        Some(Timestamp((31 * DAY).as_millis() as u64))
    );
    assert!(f.workspace_record(primary).is_live(), "present is kept");
    assert_eq!(
        registry.resolve(&cx(), sub),
        Err(DomainError::WorkspaceGone(sub))
    );

    f.clock.advance(29 * DAY);
    assert!(maintain(&registry).pruned.is_empty());
    f.clock.advance(2 * DAY);
    assert_eq!(maintain(&registry).pruned, vec![sub]);
    assert_eq!(
        registry.resolve(&cx(), sub),
        Err(DomainError::UnknownWorkspace(sub))
    );
    assert_eq!(resolve(&registry, primary), Ok(PathBuf::from("/repo")));
    assert_eq!(f.store.repositories().len(), 1);
}

#[test]
fn maintenance_leaves_a_recently_opened_gone_checkout_and_a_long_unopened_present_one_live() {
    let f = Fixture::new();
    f.probe.primary("/present");
    f.probe.primary("/recent");
    let registry = f.registry(Vec::new());
    let present = open(&registry, A, "/present").description.workspace;
    open(&registry, A, "/recent");

    f.clock.advance(31 * DAY);
    let recent = open(&registry, A, "/recent").description.workspace;
    f.probe.remove("/recent");
    let report = maintain(&registry);

    assert_eq!(report.retired, 0);
    assert!(f.workspace_record(present).is_live());
    assert!(f.workspace_record(recent).is_live());
}

#[test]
fn maintenance_retires_a_replaced_checkout_unopened_for_retention() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = f.registry(Vec::new());
    let old = open(&registry, A, "/wt/a").description.workspace;

    f.probe.recreate("/wt/a");
    f.clock.advance(31 * DAY);
    assert_eq!(maintain(&registry).retired, 1);
    assert!(!f.workspace_record(old).is_live());
    assert_eq!(
        registry.resolve(&cx(), old),
        Err(DomainError::WorkspaceReplaced {
            requested: old,
            current: None,
        })
    );
}

/// A refusal says nothing about whether the checkout is gone: maintenance neither retires it
/// nor fails the pass, and retires it once its root can be read again and is gone.
#[test]
fn maintenance_leaves_a_checkout_whose_root_cannot_be_read_for_a_later_pass() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/locked");
    f.probe.worktree("/repo", "/wt/gone");
    let registry = f.registry(Vec::new());
    let locked = open(&registry, A, "/wt/locked").description.workspace;
    let gone = open(&registry, A, "/wt/gone").description.workspace;
    f.probe
        .fail_identity("/wt/locked", ProbeError::Io("access is denied".into()));
    f.probe.remove("/wt/gone");
    f.clock.advance(31 * DAY);

    assert_eq!(maintain(&registry).retired, 1);
    assert!(f.workspace_record(locked).is_live());
    assert!(!f.workspace_record(gone).is_live());

    f.probe.clear_identity_failures();
    f.probe.remove("/wt/locked");
    assert_eq!(maintain(&registry).retired, 1);
    assert!(!f.workspace_record(locked).is_live());
}

/// Present but long-unopened checkouts come first in the order maintenance pages through;
/// each pass continues where the last stopped, so they cannot keep it from the gone ones.
#[test]
fn a_maintenance_pass_is_bounded_reports_more_and_the_next_pass_continues() {
    let f = Fixture::new();
    for root in ["/p1", "/p2", "/p3", "/g1", "/g2"] {
        f.probe.primary(root);
    }
    let options = RegistryOptions {
        maintenance_checks: 2,
        maintenance_prunes: 1,
        ..RegistryOptions::default()
    };
    let registry = f.registry_with(Vec::new(), options);
    for root in ["/p1", "/p2", "/p3"] {
        open(&registry, A, root);
    }
    f.clock.advance(Duration::from_secs(1));
    let gone: Vec<WorkspaceId> = ["/g1", "/g2"]
        .into_iter()
        .map(|root| open(&registry, A, root).description.workspace)
        .collect();
    f.probe.remove("/g1");
    f.probe.remove("/g2");
    f.clock.advance(31 * DAY);

    let identities = f.probe.identities();
    let passes: Vec<(u32, bool)> = (0..4)
        .map(|_| {
            let report = maintain(&registry);
            (report.retired, report.more)
        })
        .collect();
    assert_eq!(passes, [(0, true), (1, true), (1, false), (0, true)]);
    assert_eq!(
        f.probe.identities(),
        identities + 7,
        "at most two checks a pass"
    );
    assert!(gone.iter().all(|id| !f.workspace_record(*id).is_live()));

    // Pruning is bounded the same way.
    f.clock.advance(31 * DAY);
    let first = maintain(&registry);
    assert_eq!((first.pruned.len(), first.more), (1, true));
    let second = maintain(&registry);
    assert_eq!(second.pruned.len(), 1);
    let mut pruned = [first.pruned[0], second.pruned[0]];
    pruned.sort_by_key(|id| id.0);
    assert_eq!(pruned.to_vec(), gone);
}

/// Retirements and deletions of one pass are one transaction, which the store refuses past
/// `BATCH_LIMIT` writes. At the largest settings a pass retires `PAGE_LIMIT - 1` records, so
/// it must delete fewer than its prune setting rather than fail every pass.
#[test]
fn a_maintenance_pass_at_the_largest_settings_stays_within_one_batch_of_writes() {
    let f = Fixture::new();
    let options = RegistryOptions {
        maintenance_checks: PAGE_LIMIT,
        maintenance_prunes: PAGE_LIMIT,
        ..RegistryOptions::default()
    };
    let registry = f.registry_with(Vec::new(), options);
    let gone_count = PAGE_LIMIT - 1;
    let seed = |id: u128, retired_at: Option<Timestamp>| WorkspaceRecord {
        id: WorkspaceId(id),
        repository: RepositoryId(1 << 100),
        kind: CheckoutKind::Primary,
        root: PathBuf::from(format!("/seeded/{id}")),
        identity: RootIdentity {
            volume_serial: 7,
            file_id: id,
            created_ticks: 1,
        },
        nested: Vec::new(),
        created_at: Timestamp(0),
        last_opened_at: Timestamp(0),
        retired_at,
    };
    let store: &dyn RegistryStore = &*f.store;
    // Live records whose directories do not exist, and as many long-retired ones as a pass
    // may prune.
    store
        .update(&cx(), move |tx| {
            tx.put_repository(&RepositoryRecord {
                id: RepositoryId(1 << 100),
                kind: RepositoryKind::Git,
                anchor: PathBuf::from("/seeded/.git"),
                anchor_identity: RootIdentity {
                    volume_serial: 7,
                    file_id: 1 << 100,
                    created_ticks: 1,
                },
                parent: None,
                created_at: Timestamp(0),
            })?;
            (0..u128::from(gone_count))
                .try_for_each(|n| tx.put_workspace(&seed(1 << 101 | n, None)))
        })
        .unwrap();
    store
        .update(&cx(), move |tx| {
            (0..u128::from(PAGE_LIMIT))
                .try_for_each(|n| tx.put_workspace(&seed(1 << 102 | n, Some(Timestamp(0)))))
        })
        .unwrap();
    f.clock.advance(31 * DAY);

    let first = maintain(&registry);
    assert_eq!(first.retired, gone_count);
    assert_eq!(first.pruned.len(), 1, "one write left in the batch");
    assert!(first.more);
    let second = maintain(&registry);
    assert_eq!(
        (second.retired, second.pruned.len(), second.more),
        (0, PAGE_LIMIT as usize - 1, false)
    );
}

#[test]
fn a_checkout_retired_as_gone_is_revived_with_its_id_when_the_same_directory_is_opened() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/wt/a").description.workspace;

    f.probe.move_checkout("/wt/a", "/wt/b");
    f.clock.advance(31 * DAY);
    assert_eq!(maintain(&registry).retired, 1);
    assert!(!f.workspace_record(workspace).is_live());

    let revived = open(&registry, A, "/wt/b").description;
    assert_eq!(revived.workspace, workspace);
    assert_eq!(revived.root, PathBuf::from("/wt/b"));
    assert!(f.workspace_record(workspace).is_live());
    assert_eq!(resolve(&registry, workspace), Ok(PathBuf::from("/wt/b")));
}

/// Maintenance checks a checkout and finds it gone, but it is reopened at its new path
/// before maintenance's transaction runs. The transaction must leave it live.
#[test]
fn maintenance_does_not_retire_a_workspace_reopened_after_it_was_checked() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = Arc::new(f.registry(Vec::new()));
    let workspace = open(&registry, A, "/wt/a").description.workspace;
    f.probe.move_checkout("/wt/a", "/wt/b");
    f.clock.advance(31 * DAY);

    let gate = f.store.hold(Point::Queue);
    let maintainer = registry.clone();
    let pending = std::thread::spawn(move || maintainer.maintain(&RequestContext::background()));
    gate.wait_reached();
    open(&registry, A, "/wt/b");
    gate.open();

    assert_eq!(pending.join().unwrap().unwrap().retired, 0);
    assert!(f.workspace_record(workspace).is_live());
}

/// Covers the check between maintenance items: without it the remaining roots are queried.
#[test]
fn a_cancelled_maintenance_pass_stops_between_checks_and_writes_nothing() {
    let f = Fixture::new();
    for root in ["/g1", "/g2", "/g3"] {
        f.probe.primary(root);
    }
    let registry = Arc::new(f.registry(Vec::new()));
    for root in ["/g1", "/g2", "/g3"] {
        open(&registry, A, root);
        f.probe.remove(root);
    }
    f.clock.advance(31 * DAY);
    let (identities, transactions) = (f.probe.identities(), f.store.transactions());

    let flag = Arc::new(Flag::default());
    let gate = f.probe.hold_identity("/g1");
    let (maintainer, maintainer_cx) = (registry.clone(), context(flag.clone(), None));
    let pending = std::thread::spawn(move || maintainer.maintain(&maintainer_cx));
    gate.wait_reached();
    flag.fire();
    gate.open();

    assert_eq!(pending.join().unwrap(), Err(DomainError::Cancelled));
    assert_eq!(f.probe.identities(), identities + 1);
    assert_eq!(f.store.transactions(), transactions);
    assert!(f.store.workspaces().iter().all(WorkspaceRecord::is_live));
}

#[test]
fn a_store_failure_during_maintenance_is_an_error_and_a_following_open_succeeds() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.worktree("/repo", "/wt/a");
    let registry = f.registry(Vec::new());
    let gone = open(&registry, A, "/wt/a").description.workspace;
    f.probe.remove("/wt/a");
    f.clock.advance(31 * DAY);

    f.store.fail_next_commit();
    assert_eq!(
        registry.maintain(&RequestContext::background()),
        Err(DomainError::Store(StoreError::Io("disk full".into())))
    );
    assert!(f.workspace_record(gone).is_live());

    assert_eq!(
        open(&registry, B, "/repo").description.root,
        PathBuf::from("/repo")
    );
    assert_eq!(maintain(&registry).retired, 1);
}

// ---------------------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------------------

/// A language plugin the shipped code has never heard of.
struct Toy {
    id: &'static str,
}

impl Toy {
    fn capabilities() -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable("toy has no backend");
        set.set(Operation::FileOutline, Availability::Available);
        set
    }
}

impl LanguagePlugin for Toy {
    fn id(&self) -> LanguageId {
        LanguageId(self.id.into())
    }
    fn display_name(&self) -> String {
        format!("{} language", self.id)
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        path.as_str().ends_with(".toy")
    }
    fn capabilities(&self) -> CapabilitySet {
        Self::capabilities()
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }
    fn walk_exclusions(&self) -> Vec<crosscut_contracts::plugin::WalkExclusion> {
        Vec::new()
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
        None
    }
}

#[test]
fn an_unknown_toy_language_appears_in_status_with_its_capabilities() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(vec![
        Arc::new(Toy { id: "toy" }),
        Arc::new(Toy { id: "toy2" }),
    ]);
    let workspace = open(&registry, A, "/repo").description.workspace;

    let languages = registry.status(&cx(), workspace).unwrap().languages;
    let ids: Vec<_> = languages.iter().map(|l| l.id.0.as_str()).collect();
    assert_eq!(ids, ["toy", "toy2"]);
    assert_eq!(languages[0].display_name, "toy language");
    // Symbol search, outlines, coverage, neighbors, traces and the graph analyses are answered
    // from the index, so the service, not the plugin, says whether they are available: here,
    // composed without one, they are not, though the plugin claims an outline.
    assert_eq!(
        Toy::capabilities().get(Operation::FileOutline),
        Availability::Available
    );
    let mut expected = Toy::capabilities();
    for operation in [
        Operation::SearchSymbols,
        Operation::FileOutline,
        Operation::IndexCoverage,
        Operation::GraphNeighbors,
        Operation::TracePaths,
        Operation::ChangeImpact,
        Operation::Architecture,
        Operation::Fan,
        Operation::Unreferenced,
        Operation::SymbolSource,
        Operation::SearchText,
        Operation::RankSymbols,
    ] {
        expected.set(
            operation,
            Availability::Unavailable {
                reason: "this daemon was composed without an index".into(),
            },
        );
    }
    assert_eq!(languages[0].capabilities, expected);
}
