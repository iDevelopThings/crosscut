//! Test doubles for the registry's injected interfaces. Test-only; nothing here ships.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{
    CheckoutKind, Clock, IdSource, NestedCheckout, RepositoryId, RepositoryKind, RootIdentity,
    Timestamp, WorkspaceId,
};
use crosscut_contracts::store::{
    BATCH_LIMIT, OpenedCursor, PAGE_LIMIT, RegistryJob, RegistryRead, RegistryStore,
    RegistryTransaction, RepositoryRecord, StoreError, StoreResult, WorkspaceRecord, root_key,
};

/// The longest a fake or a test waits for something that must happen, so a broken test
/// fails instead of hanging.
const PATIENCE: Duration = Duration::from_secs(10);

/// A point a fake stops at until the test opens it.
#[derive(Default)]
pub struct Gate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Called by the fake: marks the gate reached, then waits for it to open.
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        let deadline = Instant::now() + PATIENCE;
        while !state.1 && Instant::now() < deadline {
            state = self.changed.wait_timeout(state, PATIENCE).unwrap().0;
        }
    }

    /// Waits until a caller is stopped at the gate.
    pub fn wait_reached(&self) {
        let mut state = self.state.lock().unwrap();
        let deadline = Instant::now() + PATIENCE;
        while !state.0 {
            assert!(Instant::now() < deadline, "nothing reached the gate");
            state = self.changed.wait_timeout(state, PATIENCE).unwrap().0;
        }
    }

    pub fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// Holds every caller until `parties` of them have arrived, then releases them together.
pub struct Rendezvous {
    arrived: Mutex<usize>,
    changed: Condvar,
    parties: usize,
}

impl Rendezvous {
    pub fn new(parties: usize) -> Arc<Self> {
        Arc::new(Self {
            arrived: Mutex::new(0),
            changed: Condvar::new(),
            parties,
        })
    }

    fn arrive(&self) {
        let mut arrived = self.arrived.lock().unwrap();
        *arrived += 1;
        self.changed.notify_all();
        let deadline = Instant::now() + PATIENCE;
        while *arrived < self.parties {
            assert!(Instant::now() < deadline, "not every party arrived");
            arrived = self.changed.wait_timeout(arrived, PATIENCE).unwrap().0;
        }
    }
}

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
///
/// It does not consult the request context by itself, so a test can tell the registry's own
/// checks apart from the probe's: a probe that stops early is scripted with
/// [`FakeProbe::fail_next`].
#[derive(Default)]
pub struct FakeProbe {
    world: Mutex<World>,
    /// The next probe of this exact path stops at the gate.
    hold: Mutex<Option<(PathBuf, Arc<Gate>)>>,
    /// The next probe of this exact path computes its answer, then stops at the gate.
    hold_answered: Mutex<Option<(PathBuf, Arc<Gate>)>>,
    /// Roots that a new directory replaces right after every probe that reports them.
    churning: Mutex<Vec<PathBuf>>,
    /// The next identity query of this exact path stops at the gate.
    hold_identity: Mutex<Option<(PathBuf, Arc<Gate>)>>,
    /// Every probe, after computing its answer, waits here.
    rendezvous: Mutex<Option<Arc<Rendezvous>>>,
    /// The next probe returns this error, after any hold.
    fail_next: Mutex<Option<ProbeError>>,
    /// Identity queries of these paths fail until cleared.
    identity_failures: Mutex<HashMap<PathBuf, ProbeError>>,
    probes: AtomicU32,
    identities: AtomicU32,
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

    /// `git init` in the existing directory `root`: it becomes a primary Git checkout with a
    /// new `root/.git` and keeps its own identity.
    pub fn git_init(&self, root: &str) {
        let root = PathBuf::from(root);
        let mut world = self.world.lock().unwrap();
        assert!(
            world.identities.contains_key(&root),
            "no directory at {root:?}"
        );
        let anchor = root.join(".git");
        world.mint(&anchor);
        world.checkouts.insert(
            root,
            Layout {
                repository_kind: RepositoryKind::Git,
                checkout_kind: CheckoutKind::Primary,
                anchor,
                superproject_root: None,
                nested: Vec::new(),
            },
        );
    }

    /// `.git` is deleted from the primary checkout at `root`: the directory, with its own
    /// identity, is now a plain tree.
    pub fn remove_git(&self, root: &str) {
        let root = PathBuf::from(root);
        let mut world = self.world.lock().unwrap();
        let anchor = world.checkouts[&root].anchor.clone();
        world.identities.remove(&anchor);
        world.checkouts.insert(
            root.clone(),
            Layout {
                repository_kind: RepositoryKind::Plain,
                checkout_kind: CheckoutKind::Plain,
                anchor: root,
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

    /// The next probe of exactly `path` stops at the returned gate.
    pub fn hold(&self, path: &str) -> Arc<Gate> {
        let gate = Gate::new();
        *self.hold.lock().unwrap() = Some((PathBuf::from(path), gate.clone()));
        gate
    }

    /// The next probe of exactly `path` computes its answer from the directory as it is, then
    /// stops at the returned gate, so the test can change the directory before the caller
    /// sees an answer that is already out of date.
    pub fn hold_answered(&self, path: &str) -> Arc<Gate> {
        let gate = Gate::new();
        *self.hold_answered.lock().unwrap() = Some((PathBuf::from(path), gate.clone()));
        gate
    }

    /// From now on, right after a probe reports the checkout at `root`, a new directory
    /// replaces it: every answer is out of date by the time the caller acts on it.
    pub fn churn(&self, root: &str) {
        self.churning.lock().unwrap().push(PathBuf::from(root));
    }

    /// The next identity query of exactly `path` stops at the returned gate.
    pub fn hold_identity(&self, path: &str) -> Arc<Gate> {
        let gate = Gate::new();
        *self.hold_identity.lock().unwrap() = Some((PathBuf::from(path), gate.clone()));
        gate
    }

    /// Every probe from now on waits, after computing its answer, until `rendezvous` has
    /// seen all its parties.
    pub fn meet(&self, rendezvous: Arc<Rendezvous>) {
        *self.rendezvous.lock().unwrap() = Some(rendezvous);
    }

    /// The next probe fails with `error`, as a real probe does when Git is interrupted.
    pub fn fail_next(&self, error: ProbeError) {
        *self.fail_next.lock().unwrap() = Some(error);
    }

    /// Identity queries of exactly `path` fail with `error` from now on.
    pub fn fail_identity(&self, path: &str, error: ProbeError) {
        self.identity_failures
            .lock()
            .unwrap()
            .insert(PathBuf::from(path), error);
    }

    pub fn clear_identity_failures(&self) {
        self.identity_failures.lock().unwrap().clear();
    }

    /// Calls to `probe` (Git processes in the real probe).
    pub fn probes(&self) -> u32 {
        self.probes.load(Ordering::SeqCst)
    }

    /// Calls to `identity` (filesystem queries).
    pub fn identities(&self) -> u32 {
        self.identities.load(Ordering::SeqCst)
    }

    /// Calls to either.
    pub fn calls(&self) -> u32 {
        self.probes() + self.identities()
    }

    fn take_hold(slot: &Mutex<Option<(PathBuf, Arc<Gate>)>>, path: &Path) -> Option<Arc<Gate>> {
        let mut hold = slot.lock().unwrap();
        match hold.as_ref() {
            Some((at, _)) if at == path => hold.take().map(|(_, gate)| gate),
            _ => None,
        }
    }

    fn resolve(&self, path: &Path) -> Result<ProbedCheckout, ProbeError> {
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
}

impl CheckoutProbe for FakeProbe {
    fn probe_alone(&self, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        self.probe(&RequestContext::interactive(), path)
    }

    fn probe(&self, _cx: &RequestContext, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = Self::take_hold(&self.hold, path) {
            gate.pass();
        }
        let answer = match self.fail_next.lock().unwrap().take() {
            Some(error) => Err(error),
            None => self.resolve(path),
        };
        if let Ok(checkout) = &answer
            && self.churning.lock().unwrap().contains(&checkout.root)
        {
            self.world.lock().unwrap().mint(&checkout.root);
        }
        if let Some(gate) = Self::take_hold(&self.hold_answered, path) {
            gate.pass();
        }
        let rendezvous = self.rendezvous.lock().unwrap().clone();
        if let Some(rendezvous) = rendezvous {
            rendezvous.arrive();
        }
        answer
    }

    fn anchor(&self, path: &Path) -> Result<Option<RootIdentity>, ProbeError> {
        Ok(self
            .resolve(path)
            .ok()
            .map(|checkout| checkout.repository_anchor_identity))
    }

    fn identity(&self, directory: &Path) -> Result<Option<RootIdentity>, ProbeError> {
        self.identities.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = Self::take_hold(&self.hold_identity, directory) {
            gate.pass();
        }
        if let Some(error) = self.identity_failures.lock().unwrap().get(directory) {
            return Err(error.clone());
        }
        // Paths compare ignoring case, as on the Windows filesystems Crosscut runs on.
        let key = root_key(directory);
        let world = self.world.lock().unwrap();
        Ok(world
            .identities
            .iter()
            .find(|(path, _)| root_key(path) == key)
            .map(|(_, identity)| *identity))
    }
}

/// The committed state of a [`MemoryStore`]. Every read is a scan, which is fine for a test
/// double: what matters is that it answers what the SQLite store answers.
#[derive(Clone, Default)]
struct Tables {
    repositories: BTreeMap<u128, RepositoryRecord>,
    workspaces: BTreeMap<u128, WorkspaceRecord>,
}

impl RegistryRead for Tables {
    fn repository(&self, id: RepositoryId) -> StoreResult<Option<RepositoryRecord>> {
        Ok(self.repositories.get(&id.0).cloned())
    }

    fn repository_by_anchor(
        &self,
        kind: RepositoryKind,
        anchor_identity: &RootIdentity,
    ) -> StoreResult<Option<RepositoryRecord>> {
        Ok(self
            .repositories
            .values()
            .find(|r| r.kind == kind && r.anchor_identity == *anchor_identity)
            .cloned())
    }

    fn workspace(&self, id: WorkspaceId) -> StoreResult<Option<WorkspaceRecord>> {
        Ok(self.workspaces.get(&id.0).cloned())
    }

    fn workspaces_by_identity(
        &self,
        repository: RepositoryId,
        identity: &RootIdentity,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        let mut found: Vec<WorkspaceRecord> = self
            .workspaces
            .values()
            .filter(|w| w.repository == repository && w.identity == *identity)
            .cloned()
            .collect();
        // Live first, then most recently retired, then by ID.
        found.sort_by_key(|w| {
            (
                w.retired_at.is_some(),
                std::cmp::Reverse(w.retired_at),
                w.id.0,
            )
        });
        found.truncate(PAGE_LIMIT as usize);
        Ok(found)
    }

    fn live_workspaces_at(&self, root: &Path) -> StoreResult<Vec<WorkspaceRecord>> {
        let key = root_key(root);
        Ok(self
            .workspaces
            .values()
            .filter(|w| w.is_live() && root_key(&w.root) == key)
            .take(PAGE_LIMIT as usize)
            .cloned()
            .collect())
    }

    fn repositories(
        &self,
        after_id: Option<RepositoryId>,
        limit: u32,
    ) -> StoreResult<Vec<RepositoryRecord>> {
        Ok(self
            .repositories
            .range((after(after_id, |id| id.0), std::ops::Bound::Unbounded))
            .map(|(_, r)| r.clone())
            .take(limit.min(PAGE_LIMIT) as usize)
            .collect())
    }

    fn live_workspaces_in(
        &self,
        repository: RepositoryId,
        after_id: Option<WorkspaceId>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        Ok(self
            .workspaces
            .range((after(after_id, |id| id.0), std::ops::Bound::Unbounded))
            .map(|(_, w)| w)
            .filter(|w| w.repository == repository && w.is_live())
            .take(limit.min(PAGE_LIMIT) as usize)
            .cloned()
            .collect())
    }

    fn live_workspaces_opened_before(
        &self,
        before: Timestamp,
        after_cursor: Option<OpenedCursor>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        let position = |w: &WorkspaceRecord| (w.last_opened_at, w.id.0);
        let start = after_cursor.map(|c| (c.last_opened_at, c.workspace.0));
        let mut found: Vec<WorkspaceRecord> = self
            .workspaces
            .values()
            .filter(|w| w.is_live() && w.last_opened_at < before)
            .filter(|w| start.is_none_or(|start| position(w) > start))
            .cloned()
            .collect();
        found.sort_by_key(position);
        found.truncate(limit.min(PAGE_LIMIT) as usize);
        Ok(found)
    }

    fn retired_workspaces_before(
        &self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>> {
        Ok(self
            .retired_page(retired_before, limit.min(PAGE_LIMIT) as usize)
            .into_iter()
            .map(|(_, id, _)| WorkspaceId(id))
            .collect())
    }
}

impl Tables {
    /// The first `limit` workspaces retired before `retired_before` as (retired at, ID,
    /// repository), oldest retirement first, then by ID: what both the listing and the
    /// prune select.
    fn retired_page(
        &self,
        retired_before: Timestamp,
        limit: usize,
    ) -> Vec<(Timestamp, u128, u128)> {
        let mut found: Vec<(Timestamp, u128, u128)> = self
            .workspaces
            .values()
            .filter_map(|w| {
                w.retired_at
                    .filter(|at| *at < retired_before)
                    .map(|at| (at, w.id.0, w.repository.0))
            })
            .collect();
        found.sort();
        found.truncate(limit);
        found
    }
}

fn after<T: Copy>(id: Option<T>, raw: impl Fn(T) -> u128) -> std::ops::Bound<u128> {
    id.map_or(std::ops::Bound::Unbounded, |id| {
        std::ops::Bound::Excluded(raw(id))
    })
}

/// One write transaction: a private copy of the tables, committed by the store on success.
/// Enforces the rules the SQLite schema does.
struct Draft<'a> {
    tables: Tables,
    writes: usize,
    prunes: &'a AtomicU32,
}

impl Draft<'_> {
    /// Counts `items` toward the transaction's batch, refusing it past [`BATCH_LIMIT`].
    fn write(&mut self, items: usize) -> StoreResult<()> {
        self.writes = self.writes.saturating_add(items);
        if self.writes > BATCH_LIMIT {
            return Err(StoreError::BatchTooLarge { items: self.writes });
        }
        Ok(())
    }
}

impl RegistryRead for Draft<'_> {
    fn repository(&self, id: RepositoryId) -> StoreResult<Option<RepositoryRecord>> {
        self.tables.repository(id)
    }

    fn repository_by_anchor(
        &self,
        kind: RepositoryKind,
        anchor_identity: &RootIdentity,
    ) -> StoreResult<Option<RepositoryRecord>> {
        self.tables.repository_by_anchor(kind, anchor_identity)
    }

    fn workspace(&self, id: WorkspaceId) -> StoreResult<Option<WorkspaceRecord>> {
        self.tables.workspace(id)
    }

    fn workspaces_by_identity(
        &self,
        repository: RepositoryId,
        identity: &RootIdentity,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        self.tables.workspaces_by_identity(repository, identity)
    }

    fn live_workspaces_at(&self, root: &Path) -> StoreResult<Vec<WorkspaceRecord>> {
        self.tables.live_workspaces_at(root)
    }

    fn repositories(
        &self,
        after: Option<RepositoryId>,
        limit: u32,
    ) -> StoreResult<Vec<RepositoryRecord>> {
        self.tables.repositories(after, limit)
    }

    fn live_workspaces_in(
        &self,
        repository: RepositoryId,
        after: Option<WorkspaceId>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        self.tables.live_workspaces_in(repository, after, limit)
    }

    fn live_workspaces_opened_before(
        &self,
        before: Timestamp,
        after: Option<OpenedCursor>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        self.tables
            .live_workspaces_opened_before(before, after, limit)
    }

    fn retired_workspaces_before(
        &self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>> {
        self.tables.retired_workspaces_before(retired_before, limit)
    }
}

impl RegistryTransaction for Draft<'_> {
    fn put_repository(&mut self, record: &RepositoryRecord) -> StoreResult<()> {
        self.write(1)?;
        if let Some(parent) = record.parent
            && !self.tables.repositories.contains_key(&parent.0)
        {
            return Err(StoreError::Constraint("parent repository missing".into()));
        }
        self.tables.repositories.insert(record.id.0, record.clone());
        Ok(())
    }

    fn put_workspace(&mut self, record: &WorkspaceRecord) -> StoreResult<()> {
        if record.nested.len() > BATCH_LIMIT {
            return Err(StoreError::BatchTooLarge {
                items: record.nested.len(),
            });
        }
        self.write(1)?;
        if !self.tables.repositories.contains_key(&record.repository.0) {
            return Err(StoreError::Constraint("repository missing".into()));
        }
        let mut seen = std::collections::HashSet::new();
        if !record.nested.iter().all(|n| seen.insert(&n.relative_root)) {
            return Err(StoreError::Constraint("duplicate nested path".into()));
        }
        self.tables.workspaces.insert(record.id.0, record.clone());
        Ok(())
    }

    fn prune_retired(
        &mut self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>> {
        self.prunes.fetch_add(1, Ordering::SeqCst);
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        if limit > BATCH_LIMIT {
            return Err(StoreError::BatchTooLarge { items: limit });
        }
        let doomed = self.tables.retired_page(retired_before, limit);
        self.write(doomed.len())?;
        let mut candidates = BTreeSet::new();
        for (_, workspace, repository) in &doomed {
            self.tables.workspaces.remove(workspace);
            candidates.insert(*repository);
        }
        while let Some(repository) = candidates.pop_first() {
            let used = self
                .tables
                .workspaces
                .values()
                .any(|w| w.repository.0 == repository)
                || self
                    .tables
                    .repositories
                    .values()
                    .any(|r| r.parent == Some(RepositoryId(repository)));
            if !used && let Some(removed) = self.tables.repositories.remove(&repository) {
                candidates.extend(removed.parent.map(|p| p.0));
            }
        }
        Ok(doomed
            .into_iter()
            .map(|(_, id, _)| WorkspaceId(id))
            .collect())
    }
}

/// Where a [`MemoryStore`] call can be held.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Point {
    /// In `read`, before the snapshot is taken.
    Read,
    /// In `transact`, before the caller queues for the writer.
    Queue,
    /// In `transact`, holding the writer, before the job runs.
    Transaction,
}

#[derive(Default)]
struct Writer {
    busy: bool,
    waiting: usize,
}

/// Releases the writer however the transaction ends, a panicking job included.
struct Turn<'a>(&'a MemoryStore);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut writer = self.0.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.busy = false;
        self.0.writer_changed.notify_all();
    }
}

/// An in-memory registry store with the semantics of the SQLite one: a read sees one
/// committed snapshot and never waits for the writer; transactions run one at a time, see
/// their own writes and commit wholly or not at all; a caller interrupted while it waits for
/// its turn leaves with [`StoreError::Interrupted`] and its job does not run. Share one
/// between two registries to simulate a restart.
#[derive(Default)]
pub struct MemoryStore {
    committed: Mutex<Tables>,
    writer: Mutex<Writer>,
    writer_changed: Condvar,
    holds: Mutex<HashMap<Point, Arc<Gate>>>,
    /// The next transaction runs its job, then fails to commit as an I/O error.
    fail_next_commit: AtomicBool,
    reads: AtomicU32,
    transactions: AtomicU32,
    commits: AtomicU32,
    prunes: AtomicU32,
    /// Callers that left the writer's queue because they were interrupted.
    interrupted_in_queue: AtomicU32,
    /// The origin each transaction was submitted under, in submission order: the key the
    /// SQLite store's fair queues bound and rotate by.
    origins: Mutex<Vec<Option<RepositoryId>>>,
}

impl MemoryStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The next call to pass `point` stops at the returned gate.
    pub fn hold(&self, point: Point) -> Arc<Gate> {
        let gate = Gate::new();
        self.holds.lock().unwrap().insert(point, gate.clone());
        gate
    }

    pub fn fail_next_commit(&self) {
        self.fail_next_commit.store(true, Ordering::SeqCst);
    }

    /// Waits until `count` callers are queued for the writer.
    pub fn wait_for_queue(&self, count: usize) {
        let mut writer = self.writer.lock().unwrap();
        let deadline = Instant::now() + PATIENCE;
        while writer.waiting < count {
            assert!(Instant::now() < deadline, "nobody queued for the writer");
            writer = self
                .writer_changed
                .wait_timeout(writer, PATIENCE)
                .unwrap()
                .0;
        }
    }

    /// Every stored repository in ID order, for assertions.
    pub fn repositories(&self) -> Vec<RepositoryRecord> {
        let tables = self.committed.lock().unwrap();
        tables.repositories.values().cloned().collect()
    }

    /// Every stored workspace in ID order, for assertions.
    pub fn workspaces(&self) -> Vec<WorkspaceRecord> {
        let tables = self.committed.lock().unwrap();
        tables.workspaces.values().cloned().collect()
    }

    /// Read snapshots requested.
    pub fn reads(&self) -> u32 {
        self.reads.load(Ordering::SeqCst)
    }

    /// Transactions requested, whether or not they ran or committed.
    pub fn transactions(&self) -> u32 {
        self.transactions.load(Ordering::SeqCst)
    }

    pub fn commits(&self) -> u32 {
        self.commits.load(Ordering::SeqCst)
    }

    /// Calls to `prune_retired` inside transactions.
    pub fn prunes(&self) -> u32 {
        self.prunes.load(Ordering::SeqCst)
    }

    /// The origin of every transaction requested so far, in order.
    pub fn origins(&self) -> Vec<Option<RepositoryId>> {
        self.origins.lock().unwrap().clone()
    }

    pub fn interrupted_in_queue(&self) -> u32 {
        self.interrupted_in_queue.load(Ordering::SeqCst)
    }

    /// Every call of any kind.
    pub fn calls(&self) -> u32 {
        self.reads() + self.transactions()
    }

    fn pass(&self, point: Point) {
        let held = self.holds.lock().unwrap().remove(&point);
        if let Some(gate) = held {
            gate.pass();
        }
    }

    /// Waits for the writer, leaving the queue when `cx` is interrupted.
    fn take_turn(&self, cx: &RequestContext) -> StoreResult<Turn<'_>> {
        let mut writer = self.writer.lock().unwrap();
        writer.waiting += 1;
        self.writer_changed.notify_all();
        loop {
            if let Err(why) = cx.check() {
                writer.waiting -= 1;
                self.writer_changed.notify_all();
                self.interrupted_in_queue.fetch_add(1, Ordering::SeqCst);
                return Err(StoreError::Interrupted(why));
            }
            if !writer.busy {
                writer.busy = true;
                writer.waiting -= 1;
                self.writer_changed.notify_all();
                return Ok(Turn(self));
            }
            writer = self
                .writer_changed
                .wait_timeout(writer, RequestContext::POLL)
                .unwrap()
                .0;
        }
    }
}

impl RegistryStore for MemoryStore {
    fn read(
        &self,
        cx: &RequestContext,
        job: &mut dyn FnMut(&dyn RegistryRead) -> StoreResult<()>,
    ) -> StoreResult<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        cx.check().map_err(StoreError::Interrupted)?;
        self.pass(Point::Read);
        let snapshot = self.committed.lock().unwrap().clone();
        job(&snapshot)
    }

    fn transact(&self, cx: &RequestContext, job: RegistryJob) -> StoreResult<()> {
        self.transactions.fetch_add(1, Ordering::SeqCst);
        self.origins.lock().unwrap().push(cx.origin);
        self.pass(Point::Queue);
        let _turn = self.take_turn(cx)?;
        self.pass(Point::Transaction);
        let mut draft = Draft {
            tables: self.committed.lock().unwrap().clone(),
            writes: 0,
            prunes: &self.prunes,
        };
        // As the SQLite store does: a panicking job rolls back and is reported, not rethrown.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut draft))).map_err(
            |_| StoreError::Internal("the write job ended without a result (it panicked)".into()),
        )??;
        if self.fail_next_commit.swap(false, Ordering::SeqCst) {
            return Err(StoreError::Io("disk full".into()));
        }
        *self.committed.lock().unwrap() = draft.tables;
        self.commits.fetch_add(1, Ordering::SeqCst);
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

/// A clock the test moves by hand.
#[derive(Default)]
pub struct FakeClock(AtomicU64);

impl FakeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst))
    }
}
