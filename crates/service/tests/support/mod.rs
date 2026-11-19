//! Test doubles for the registry's injected interfaces. Test-only; nothing here ships.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::scope::{
    CheckoutKind, IdSource, NestedCheckout, RepositoryKind, RootIdentity,
};
use crosscut_contracts::store::{
    RegistryState, RegistryStore, RepositoryRecord, StoreError, StoreResult, WorkspaceRecord,
};

#[derive(Clone)]
struct Layout {
    repository_kind: RepositoryKind,
    checkout_kind: CheckoutKind,
    anchor: PathBuf,
    superproject_root: Option<PathBuf>,
    nested: Vec<NestedCheckout>,
}

#[derive(Default)]
struct World {
    /// Checkout layouts by root.
    checkouts: HashMap<PathBuf, Layout>,
    /// Directories that exist now, with their current incarnation.
    identities: HashMap<PathBuf, RootIdentity>,
    bare: HashMap<PathBuf, Vec<PathBuf>>,
    next_identity: u128,
}

impl World {
    fn mint(&mut self, directory: &Path) -> RootIdentity {
        self.next_identity += 1;
        let identity = RootIdentity {
            volume_serial: 7,
            file_id: self.next_identity,
            created_ticks: self.next_identity as u64,
        };
        self.identities.insert(directory.to_path_buf(), identity);
        identity
    }

    fn add(&mut self, root: &Path, layout: Layout) {
        self.mint(root);
        if !self.identities.contains_key(&layout.anchor) {
            let anchor = layout.anchor.clone();
            self.mint(&anchor);
        }
        self.checkouts.insert(root.to_path_buf(), layout);
    }
}

/// A scripted filesystem of checkouts. Tests move, remove and recreate roots between calls.
#[derive(Default)]
pub struct FakeProbe {
    world: Mutex<World>,
    delay: Mutex<Option<Duration>>,
}

impl FakeProbe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A primary Git checkout whose common directory is `root/.git`.
    pub fn primary(&self, root: &str) {
        let root = PathBuf::from(root);
        self.world.lock().unwrap().add(
            &root,
            Layout {
                repository_kind: RepositoryKind::Git,
                checkout_kind: CheckoutKind::Primary,
                anchor: root.join(".git"),
                superproject_root: None,
                nested: Vec::new(),
            },
        );
    }

    /// A linked worktree of the repository whose primary checkout is `primary`.
    pub fn worktree(&self, primary: &str, root: &str) {
        let mut world = self.world.lock().unwrap();
        let anchor = world.checkouts[Path::new(primary)].anchor.clone();
        world.add(
            Path::new(root),
            Layout {
                repository_kind: RepositoryKind::Git,
                checkout_kind: CheckoutKind::LinkedWorktree,
                anchor,
                superproject_root: None,
                nested: Vec::new(),
            },
        );
    }

    /// A submodule checked out at `root` inside `superproject`.
    pub fn submodule(&self, superproject: &str, root: &str, nested: NestedCheckout) {
        let mut world = self.world.lock().unwrap();
        let name = Path::new(root).file_name().unwrap().to_owned();
        let anchor = world.checkouts[Path::new(superproject)]
            .anchor
            .join("modules")
            .join(name);
        world
            .checkouts
            .get_mut(Path::new(superproject))
            .unwrap()
            .nested
            .push(nested);
        world.add(
            Path::new(root),
            Layout {
                repository_kind: RepositoryKind::Git,
                checkout_kind: CheckoutKind::Submodule,
                anchor,
                superproject_root: Some(PathBuf::from(superproject)),
                nested: Vec::new(),
            },
        );
    }

    /// The checkout at `root` now declares exactly these nested checkouts.
    pub fn set_nested(&self, root: &str, nested: Vec<NestedCheckout>) {
        self.world
            .lock()
            .unwrap()
            .checkouts
            .get_mut(Path::new(root))
            .unwrap()
            .nested = nested;
    }

    /// A directory tree without Git.
    pub fn plain(&self, root: &str) {
        let root = PathBuf::from(root);
        self.world.lock().unwrap().add(
            &root,
            Layout {
                repository_kind: RepositoryKind::Plain,
                checkout_kind: CheckoutKind::Plain,
                anchor: root.clone(),
                superproject_root: None,
                nested: Vec::new(),
            },
        );
    }

    pub fn bare(&self, path: &str, worktrees: &[&str]) {
        self.world.lock().unwrap().bare.insert(
            PathBuf::from(path),
            worktrees.iter().map(PathBuf::from).collect(),
        );
    }

    /// The root directory no longer exists.
    pub fn remove(&self, root: &str) {
        self.world
            .lock()
            .unwrap()
            .identities
            .remove(Path::new(root));
    }

    /// A new directory now occupies `root`, as after `git worktree remove` then `add`.
    pub fn recreate(&self, root: &str) {
        self.world.lock().unwrap().mint(Path::new(root));
    }

    /// The same directory now lives at `to`, as after `git worktree move`.
    pub fn move_checkout(&self, from: &str, to: &str) {
        let mut world = self.world.lock().unwrap();
        let layout = world.checkouts.remove(Path::new(from)).unwrap();
        let identity = world.identities.remove(Path::new(from)).unwrap();
        world.checkouts.insert(PathBuf::from(to), layout);
        world.identities.insert(PathBuf::from(to), identity);
    }

    /// Every probe sleeps first, to widen race windows.
    pub fn slow(&self, delay: Duration) {
        *self.delay.lock().unwrap() = Some(delay);
    }
}

impl CheckoutProbe for FakeProbe {
    fn probe(&self, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        if let Some(delay) = *self.delay.lock().unwrap() {
            std::thread::sleep(delay);
        }
        let mut world = self.world.lock().unwrap();
        if let Some(worktrees) = world.bare.get(path) {
            return Err(ProbeError::NoCheckout {
                worktrees: worktrees.clone(),
            });
        }
        let (root, layout) = world
            .checkouts
            .iter()
            .filter(|(root, _)| path.starts_with(root) && world.identities.contains_key(*root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, layout)| (root.clone(), layout.clone()))
            .ok_or(ProbeError::NotFound)?;
        let (root, anchor) = if layout.checkout_kind == CheckoutKind::Plain {
            // A plain directory resolves to the requested path itself.
            (path.to_path_buf(), path.to_path_buf())
        } else {
            (root, layout.anchor.clone())
        };
        let root_identity = match world.identities.get(&root) {
            Some(identity) => *identity,
            None => world.mint(&root),
        };
        let repository_anchor_identity =
            *world.identities.get(&anchor).ok_or(ProbeError::NotFound)?;
        Ok(ProbedCheckout {
            repository_kind: layout.repository_kind,
            checkout_kind: layout.checkout_kind,
            root,
            root_identity,
            repository_anchor: anchor,
            repository_anchor_identity,
            superproject_root: layout.superproject_root,
            nested: layout.nested,
        })
    }

    fn identity(&self, directory: &Path) -> Result<Option<RootIdentity>, ProbeError> {
        Ok(self
            .world
            .lock()
            .unwrap()
            .identities
            .get(directory)
            .copied())
    }
}

/// An in-memory registry store. Share one between two registries to simulate a restart.
#[derive(Default)]
pub struct MemoryStore {
    state: Mutex<RegistryState>,
    pub fail_repository_writes: AtomicBool,
    pub fail_workspace_writes: AtomicBool,
}

impl MemoryStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> RegistryState {
        self.state.lock().unwrap().clone()
    }
}

fn refuse(flag: &AtomicBool) -> StoreResult<()> {
    if flag.load(Ordering::SeqCst) {
        Err(StoreError("disk full".into()))
    } else {
        Ok(())
    }
}

impl RegistryStore for MemoryStore {
    fn load(&self) -> StoreResult<RegistryState> {
        Ok(self.snapshot())
    }

    fn put_repository(&self, record: &RepositoryRecord) -> StoreResult<()> {
        refuse(&self.fail_repository_writes)?;
        let mut state = self.state.lock().unwrap();
        state.repositories.retain(|r| r.id != record.id);
        state.repositories.push(record.clone());
        Ok(())
    }

    fn put_workspace(&self, record: &WorkspaceRecord) -> StoreResult<()> {
        refuse(&self.fail_workspace_writes)?;
        let mut state = self.state.lock().unwrap();
        state.workspaces.retain(|w| w.id != record.id);
        state.workspaces.push(record.clone());
        Ok(())
    }
}

/// Sequential IDs. Share one between registries, as random IDs would never collide.
#[derive(Default)]
pub struct CountingIds(AtomicU64);

impl CountingIds {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl IdSource for CountingIds {
    fn next_id(&self) -> u128 {
        u128::from(self.0.fetch_add(1, Ordering::SeqCst) + 1)
    }
}
