//! Workspace lifecycle through the public `WorkspaceLifecycle` interface, over fakes only.

mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::scope::{
    AttachmentId, CheckoutKind, ConnectionId, NestedCheckout, NestedKind, RepositoryKind,
    WorkspaceId,
};
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::workspace::{OpenedWorkspace, WorkspaceLifecycle};
use crosscut_service::registry::Registry;
use support::{CountingIds, FakeProbe, MemoryStore};

const A: ConnectionId = ConnectionId(1);
const B: ConnectionId = ConnectionId(2);

struct Fixture {
    probe: Arc<FakeProbe>,
    store: Arc<MemoryStore>,
    ids: Arc<CountingIds>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            probe: FakeProbe::new(),
            store: MemoryStore::new(),
            ids: CountingIds::new(),
        }
    }

    /// A registry over the shared probe, store and IDs. A second call simulates a restart.
    fn registry(&self, plugins: Vec<Arc<dyn LanguagePlugin>>) -> Registry {
        Registry::new(
            self.probe.clone(),
            self.store.clone(),
            self.ids.clone(),
            plugins,
        )
        .unwrap()
    }
}

fn open(registry: &Registry, connection: ConnectionId, path: &str) -> OpenedWorkspace {
    registry.open(connection, Path::new(path)).unwrap()
}

fn attachments(registry: &Registry, workspace: WorkspaceId) -> u32 {
    registry.status(workspace).unwrap().attachments
}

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
    assert_eq!(f.store.snapshot().repositories.len(), 1);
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
    assert_eq!(f.store.snapshot().workspaces.len(), 1);
}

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
fn ids_never_issued_are_unknown() {
    let f = Fixture::new();
    let registry = f.registry(Vec::new());
    let stranger = WorkspaceId(0xdead);

    assert_eq!(
        registry.resolve(stranger),
        Err(DomainError::UnknownWorkspace(stranger))
    );
    assert_eq!(
        registry.status(stranger),
        Err(DomainError::UnknownWorkspace(stranger))
    );
    assert_eq!(
        registry.release(stranger, AttachmentId(1)),
        Err(DomainError::UnknownWorkspace(stranger))
    );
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
        registry.resolve(old_id),
        Err(DomainError::WorkspaceGone(old_id))
    );
    // Release works while the checkout is gone.
    assert_eq!(registry.release(old_id, old.attachment), Ok(true));

    f.probe.recreate("/wt/feature");
    let replaced = DomainError::WorkspaceReplaced {
        requested: old_id,
        current: None,
    };
    assert_eq!(registry.resolve(old_id), Err(replaced.clone()));
    assert_eq!(registry.status(old_id), Err(replaced));
    assert!(
        f.store
            .snapshot()
            .workspaces
            .iter()
            .any(|w| w.id == old_id && w.retired)
    );

    let new_id = open(&registry, A, "/wt/feature").description.workspace;
    assert_ne!(new_id, old_id);
    assert_eq!(
        registry.resolve(old_id),
        Err(DomainError::WorkspaceReplaced {
            requested: old_id,
            current: Some(new_id),
        })
    );
    assert_eq!(registry.resolve(new_id).unwrap().workspace, new_id);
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
    let new_id = open(&registry, A, "/WT/Feature").description.workspace;

    assert_ne!(new_id, old_id);
    assert_eq!(
        registry.resolve(old_id),
        Err(DomainError::WorkspaceReplaced {
            requested: old_id,
            current: Some(new_id),
        })
    );
    let stored = f.store.snapshot();
    assert!(
        stored
            .workspaces
            .iter()
            .any(|w| w.id == old_id && w.retired)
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
        registry.resolve(before.workspace),
        Err(DomainError::WorkspaceGone(before.workspace))
    );

    let after = open(&registry, A, "/wt/new/src").description;
    assert_eq!(after.workspace, before.workspace);
    assert_eq!(after.repository, before.repository);
    assert_eq!(after.root, PathBuf::from("/wt/new"));
    assert_eq!(registry.resolve(before.workspace), Ok(after.clone()));
    let stored = f.store.snapshot();
    assert_eq!(stored.workspaces.len(), 1);
    assert!(
        stored
            .workspaces
            .iter()
            .any(|w| w.id == after.workspace && w.root == Path::new("/wt/new") && !w.retired)
    );
}

/// Interpretation beyond the brief: the old path is reused before the moved checkout is
/// reopened, which retires the old record. The root identity still proves it is the same
/// directory, so reopening at the new path revives the original ID.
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
        registry.resolve(moved),
        Err(DomainError::WorkspaceReplaced { .. })
    ));

    let reopened = open(&registry, A, "/wt/b").description;
    assert_eq!(reopened.workspace, moved);
    assert_eq!(reopened.root, PathBuf::from("/wt/b"));
    assert_eq!(registry.resolve(moved), Ok(reopened));
    assert_eq!(registry.resolve(newcomer).unwrap().workspace, newcomer);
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

    let stored = f.store.snapshot();
    let record = |id| stored.repositories.iter().find(|r| r.id == id).unwrap();
    assert_eq!(record(sub.repository).parent, Some(superproject.repository));
    assert_eq!(record(superproject.repository).parent, None);
    assert_eq!(stored.repositories.len(), 2);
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
    assert_eq!(f.store.snapshot().workspaces.len(), 1);
}

#[test]
fn a_bare_repository_is_an_invalid_root_naming_its_worktrees() {
    let f = Fixture::new();
    f.probe.bare("/bare.git", &["/wt/one"]);
    let registry = f.registry(Vec::new());

    assert_eq!(
        registry.open(A, Path::new("/bare.git")),
        Err(DomainError::InvalidRoot(ProbeError::NoCheckout {
            worktrees: vec![PathBuf::from("/wt/one")],
        }))
    );
    assert_eq!(
        registry.open(A, Path::new("/missing")),
        Err(DomainError::InvalidRoot(ProbeError::NotFound))
    );
    assert_eq!(f.store.snapshot(), Default::default());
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
    assert_eq!(after.resolve(workspace), Ok(old.description.clone()));
    let new = open(&after, A, "/wt/review");
    assert_eq!(new.description, old.description);
    assert_ne!(new.attachment, old.attachment);
    assert_eq!(after.release(workspace, old.attachment), Ok(false));
    assert_eq!(attachments(&after, workspace), 1);
    let stored = f.store.snapshot();
    assert_eq!((stored.repositories.len(), stored.workspaces.len()), (1, 1));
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
    assert_eq!(after.resolve(opened.workspace), Ok(opened.clone()));
    assert_eq!(
        after.status(opened.workspace).unwrap().description.nested,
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
        registry.resolve(workspace).unwrap().nested,
        vec![nested("b")]
    );
    assert_eq!(f.store.snapshot().workspaces[0].nested, vec![nested("b")]);

    let restarted = f.registry(Vec::new());
    assert_eq!(restarted.resolve(workspace), Ok(reopened));
}

#[test]
fn concurrent_opens_of_one_new_root_create_one_workspace() {
    const THREADS: usize = 8;
    let f = Fixture::new();
    f.probe.primary("/repo");
    f.probe.slow(Duration::from_millis(20));
    let registry = f.registry(Vec::new());
    let barrier = Barrier::new(THREADS);

    let opened: Vec<OpenedWorkspace> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS as u64)
            .map(|n| {
                let (registry, barrier) = (&registry, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    open(registry, ConnectionId(n), "/repo/src")
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let workspace = opened[0].description.workspace;
    assert!(opened.iter().all(|o| o.description.workspace == workspace));
    let stored = f.store.snapshot();
    assert_eq!((stored.repositories.len(), stored.workspaces.len()), (1, 1));
    assert_eq!(attachments(&registry, workspace), THREADS as u32);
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
}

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
    fn walk_exclusions(&self) -> Vec<String> {
        Vec::new()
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

    let languages = registry.status(workspace).unwrap().languages;
    let ids: Vec<_> = languages.iter().map(|l| l.id.0.as_str()).collect();
    assert_eq!(ids, ["toy", "toy2"]);
    assert_eq!(languages[0].display_name, "toy language");
    assert_eq!(languages[0].capabilities, Toy::capabilities());
    assert_eq!(
        languages[0].capabilities.get(Operation::FileOutline),
        Availability::Available
    );
}

#[test]
fn a_failed_workspace_write_surfaces_store_and_a_retry_completes_registration() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    f.store
        .fail_workspace_writes
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        registry.open(A, Path::new("/repo")),
        Err(DomainError::Store(_))
    ));
    let partial = f.store.snapshot();
    assert_eq!(
        (partial.repositories.len(), partial.workspaces.len()),
        (1, 0)
    );

    f.store
        .fail_workspace_writes
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let opened = open(&registry, A, "/repo");
    let stored = f.store.snapshot();
    assert_eq!((stored.repositories.len(), stored.workspaces.len()), (1, 1));
    assert_eq!(stored.repositories[0].id, opened.description.repository);
    assert_eq!(attachments(&registry, opened.description.workspace), 1);

    let restarted = f.registry(Vec::new());
    assert_eq!(open(&restarted, A, "/repo").description, opened.description);
}

#[test]
fn a_failed_repository_write_registers_nothing() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());

    f.store
        .fail_repository_writes
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        registry.open(A, Path::new("/repo")),
        Err(DomainError::Store(_))
    ));
    assert_eq!(f.store.snapshot(), Default::default());

    f.store
        .fail_repository_writes
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let opened = open(&registry, A, "/repo").description;
    assert_eq!(registry.resolve(opened.workspace), Ok(opened));
}

#[test]
fn a_failed_retirement_is_retried_on_the_next_resolve() {
    let f = Fixture::new();
    f.probe.primary("/repo");
    let registry = f.registry(Vec::new());
    let workspace = open(&registry, A, "/repo").description.workspace;

    f.probe.recreate("/repo");
    f.store
        .fail_workspace_writes
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        registry.resolve(workspace),
        Err(DomainError::Store(_))
    ));
    f.store
        .fail_workspace_writes
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        registry.resolve(workspace),
        Err(DomainError::WorkspaceReplaced {
            requested: workspace,
            current: None,
        })
    );
    assert!(f.store.snapshot().workspaces[0].retired);
}
