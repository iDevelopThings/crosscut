//! One shared watch per open checkout, with its change sequence, pending paths and watermark
//! (ADR 0006 §3–§4).
//!
//! **Sharing.** The map is keyed by the checkout root's identity, so every client attached to
//! a checkout shares its watch, which is dropped when the last attachment is released.
//!
//! **Counting.** Each counted change advances the checkout's change sequence at once, adds
//! its path to the next pass's pending paths and restarts a 200 ms timer, whose expiry asks
//! for a background pass. A rescan empties the pending paths, since the walk it asks for
//! covers them. A pass takes the sequence and the pending work in one step at the start of
//! its capture ([`Checkout::take`]), so a change lands either in that pass or in the next,
//! and on completing sets the **watermark** to the sequence it took.
//!
//! **Locks.** The map lock and each checkout's state lock guard memory only. Creating and
//! dropping a watch, and the stats of the repository state files, run with neither held.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crosscut_contracts::host::{
    BarrierError, ChangeSink, ChangeWatcher, RescanReason, Unwatched, WatchGuard, WatchRules,
};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{RootIdentity, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::CheckoutActivity;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{BATCH_LIMIT, WorkspaceRecord};
use crosscut_contracts::walk::{SourceReader, StateFile, StateRole};

/// How long after the last counted change the background pass runs.
pub const DEBOUNCE: Duration = Duration::from_millis(200);

/// What a pass took at the start of its capture.
#[derive(Clone, Debug, Default)]
pub struct Taken {
    /// The change sequence the pass covers: the watermark once it completes.
    pub sequence: u64,
    /// Paths changed since the last pass, in order, without repeats.
    pub paths: Vec<WorkspacePath>,
    /// Why the root must be walked again, when it must.
    pub rescan: Option<String>,
    /// `HEAD`'s tree may have moved, so the pass chooses the base again.
    pub head_moved: bool,
    /// How many rescans had been marked, so a pass learns whether one was marked since.
    epoch: u64,
}

impl Taken {
    /// Whether this pass walks the whole root.
    pub fn full(&self) -> bool {
        self.rescan.is_some() || self.head_moved
    }
}

/// Every open checkout's watch.
pub struct Watches {
    watcher: Arc<dyn ChangeWatcher>,
    reader: Arc<dyn SourceReader>,
    inner: Mutex<Inner>,
    timer: Arc<Timer>,
}

#[derive(Default)]
struct Inner {
    by_root: HashMap<RootIdentity, Entry>,
    by_workspace: HashMap<WorkspaceId, RootIdentity>,
}

struct Entry {
    checkout: Arc<Checkout>,
    attachments: u32,
}

impl Watches {
    /// `due` is called on the timer's thread with each workspace whose debounce expired.
    pub fn new(
        watcher: Arc<dyn ChangeWatcher>,
        reader: Arc<dyn SourceReader>,
        due: Box<dyn Fn(WorkspaceId) + Send + Sync>,
    ) -> Self {
        Self {
            watcher,
            reader,
            inner: Mutex::default(),
            timer: Timer::start(due),
        }
    }

    /// Attaches a client to `record`'s checkout, watching it first when no one else does.
    /// The watch is established before this returns, so a pass whose capture begins after
    /// it misses nothing.
    ///
    /// A checkout that is unwatched stays so only until it is opened again (ADR 0006 §3):
    /// opening it starts a new watch, which keeps the attachments of the old one.
    pub fn attach(&self, record: &WorkspaceRecord, rules: WatchRules) -> Arc<Checkout> {
        {
            let mut inner = lock(&self.inner);
            if let Some(entry) = inner.by_root.get_mut(&record.identity)
                && entry.checkout.workspace == record.id
                && entry.checkout.unwatched().is_none()
            {
                entry.attachments += 1;
                return entry.checkout.clone();
            }
        }
        let created = Checkout::start(record, &*self.watcher, rules, self.timer.clone());
        let mut inner = lock(&self.inner);
        let mut attachments = 1;
        let replaced = match inner.by_root.get_mut(&record.identity) {
            // Another attach won the race with a live watch; this one's is dropped unused.
            Some(entry)
                if entry.checkout.workspace == record.id
                    && entry.checkout.unwatched().is_none() =>
            {
                entry.attachments += 1;
                return entry.checkout.clone();
            }
            // The same workspace's watch was lost: the new one takes its attachments.
            Some(entry) if entry.checkout.workspace == record.id => {
                attachments += entry.attachments;
                inner.by_root.remove(&record.identity)
            }
            Some(_) => inner.by_root.remove(&record.identity),
            None => None,
        };
        if let Some(old) = &replaced {
            inner.by_workspace.remove(&old.checkout.workspace);
        }
        inner.by_root.insert(
            record.identity,
            Entry {
                checkout: created.clone(),
                attachments,
            },
        );
        inner.by_workspace.insert(record.id, record.identity);
        drop(inner);
        drop(replaced);
        created
    }

    /// Releases one attachment; the last one drops the watch and closes its handle.
    pub fn detach(&self, workspace: WorkspaceId) {
        let dropped = {
            let mut inner = lock(&self.inner);
            let Some(root) = inner.by_workspace.get(&workspace).copied() else {
                return;
            };
            let Some(entry) = inner.by_root.get_mut(&root) else {
                return;
            };
            entry.attachments = entry.attachments.saturating_sub(1);
            if entry.attachments > 0 {
                return;
            }
            inner.by_workspace.remove(&workspace);
            inner.by_root.remove(&root)
        };
        if let Some(entry) = dropped {
            self.timer.cancel(workspace);
            drop(entry);
        }
    }

    /// The watched checkout of `workspace`, if any client has it open.
    pub fn get(&self, workspace: WorkspaceId) -> Option<Arc<Checkout>> {
        let inner = lock(&self.inner);
        let root = inner.by_workspace.get(&workspace)?;
        inner.by_root.get(root).map(|entry| entry.checkout.clone())
    }

    /// Stats the checkout's repository state files and marks what moved (ADR 0006 §2).
    pub fn check_state(&self, checkout: &Checkout) {
        let recorded = lock(&checkout.state).repository.clone();
        let mut moved = Vec::new();
        for (at, file) in recorded.iter().enumerate() {
            let now = self.reader.stat(&file.path).ok().flatten();
            if now != file.stat {
                moved.push((at, now));
            }
        }
        if moved.is_empty() {
            return;
        }
        let mut state = lock(&checkout.state);
        for (at, now) in moved {
            // Applied once: another call may have applied this change meanwhile, and a pass
            // may have recorded its files since, with stats older than this one.
            let was = &recorded[at];
            let Some(file) = state
                .repository
                .iter_mut()
                .find(|file| file.path == was.path && file.stat != now)
            else {
                continue;
            };
            file.stat = now;
            let role = file.role;
            let why = format!("{} changed", file.path.display());
            match role {
                StateRole::Head => state.head_moved = true,
                StateRole::Rules | StateRole::Index => {
                    state.rescan.get_or_insert(why);
                    state.epoch += 1;
                }
            }
            state.sequence += 1;
        }
    }
}

/// One watched checkout.
pub struct Checkout {
    pub workspace: WorkspaceId,
    record: WorkspaceRecord,
    guard: Result<Box<dyn WatchGuard>, Unwatched>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sequence: u64,
    /// The sequence the capture of the last completed pass began at.
    watermark: u64,
    /// Changed paths not yet taken by a pass, in arrival order.
    pending: Vec<WorkspacePath>,
    pending_set: BTreeSet<WorkspacePath>,
    rescan: Option<String>,
    head_moved: bool,
    epoch: u64,
    /// The state files of the last full walk, with the stat it began with.
    repository: Vec<StateFile>,
    /// The latest published sequence this process knows of.
    latest: Option<u64>,
}

impl State {
    fn changed_since_watermark(&self) -> bool {
        self.sequence > self.watermark || self.rescan.is_some() || self.head_moved
    }
}

impl Checkout {
    fn start(
        record: &WorkspaceRecord,
        watcher: &dyn ChangeWatcher,
        rules: WatchRules,
        timer: Arc<Timer>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Checkout>| {
            let sink = Arc::new(Sink {
                checkout: this.clone(),
                timer,
            });
            Self {
                workspace: record.id,
                record: record.clone(),
                guard: watcher.watch(&record.root, rules, sink),
                state: Mutex::new(State {
                    // Nothing is indexed since the watch began: the first pass walks the
                    // whole root, and a call before it ends waits for it.
                    sequence: 1,
                    rescan: Some("the checkout has not been walked since it was watched".into()),
                    ..State::default()
                }),
            }
        })
    }

    pub fn record(&self) -> &WorkspaceRecord {
        &self.record
    }

    /// Why the checkout is not watched, if it is not.
    pub fn unwatched(&self) -> Option<Unwatched> {
        match &self.guard {
            Ok(guard) => guard.unwatched(),
            Err(why) => Some(why.clone()),
        }
    }

    /// Waits until every change completed before the call has been counted.
    pub fn barrier(&self, cx: &RequestContext) -> Result<(), BarrierError> {
        match &self.guard {
            Ok(guard) => guard.barrier(cx),
            Err(why) => Err(BarrierError::Unwatched(why.clone())),
        }
    }

    /// The change sequence now, with any pending rescan or moved `HEAD` counted as a change
    /// past the watermark. A call's target.
    pub fn sequence(&self) -> u64 {
        lock(&self.state).sequence
    }

    /// Whether a pass has covered every change up to `target`. A rescan or a moved `HEAD`
    /// marked before the target advanced the sequence, so the pass that clears it is the
    /// one that reaches the target.
    pub fn reached(&self, target: u64) -> bool {
        lock(&self.state).watermark >= target
    }

    /// Whether the timer's background pass has anything to do.
    pub fn has_work(&self) -> bool {
        let state = lock(&self.state);
        !state.pending.is_empty() || state.changed_since_watermark()
    }

    /// Takes the sequence and the pending work in one step, at the start of a capture.
    pub fn take(&self) -> Taken {
        let mut state = lock(&self.state);
        state.pending_set.clear();
        Taken {
            sequence: state.sequence,
            paths: std::mem::take(&mut state.pending),
            rescan: state.rescan.take(),
            head_moved: std::mem::take(&mut state.head_moved),
            epoch: state.epoch,
        }
    }

    /// A pass that took `taken` completed. `full` carries the rules and state files of its
    /// walk; the rules reach the watch only if no rescan was marked since the walk began,
    /// so rules that may already be stale never clear the watch's own caution.
    pub fn complete(
        &self,
        taken: &Taken,
        latest: Option<WorkspaceRevision>,
        full: Option<(WatchRules, Vec<StateFile>)>,
    ) {
        let rules = {
            let mut state = lock(&self.state);
            state.watermark = state.watermark.max(taken.sequence);
            if let Some(latest) = latest {
                state.latest = Some(latest.sequence);
            }
            match full {
                Some((rules, files)) => {
                    state.repository = files;
                    (state.epoch == taken.epoch).then_some(rules)
                }
                None => None,
            }
        };
        if let (Some(rules), Ok(guard)) = (rules, &self.guard) {
            guard.set_rules(rules);
        }
    }

    /// A pass that took `taken` failed: what it took is pending again.
    pub fn restore(&self, taken: Taken) {
        let mut state = lock(&self.state);
        for path in taken.paths {
            if state.pending_set.insert(path.clone()) {
                state.pending.push(path);
            }
        }
        if state.rescan.is_none() {
            state.rescan = taken.rescan;
        }
        state.head_moved |= taken.head_moved;
    }

    /// The service's answer to [`CheckoutActivity`] for views on this checkout.
    pub fn activity(self: &Arc<Self>) -> Arc<dyn CheckoutActivity> {
        Arc::new(Activity(self.clone()))
    }

    /// Counts paths Crosscut itself wrote as changes, as the watch would (ADR 0006 §5), so
    /// the next pass reads them without waiting for the watch's own events.
    pub fn written(&self, paths: Vec<WorkspacePath>) {
        self.counted(paths);
    }

    fn counted(&self, paths: Vec<WorkspacePath>) {
        let mut state = lock(&self.state);
        state.sequence += 1;
        if state.rescan.is_some() {
            return;
        }
        for path in paths {
            if state.pending_set.insert(path.clone()) {
                state.pending.push(path);
            }
        }
        // More paths than a path pass takes: a walk costs less than they would.
        if state.pending.len() > BATCH_LIMIT {
            state.pending.clear();
            state.pending_set.clear();
            state.epoch += 1;
            state.rescan = Some(format!("more than {BATCH_LIMIT} paths changed"));
        }
    }

    fn rescan(&self, reason: &RescanReason) {
        let mut state = lock(&self.state);
        state.sequence += 1;
        state.epoch += 1;
        state.pending.clear();
        state.pending_set.clear();
        state.rescan.get_or_insert_with(|| format!("{reason:?}"));
    }
}

/// `changed_after(revision)` by ADR 0006 §4: older than the latest, the change sequence past
/// the watermark, or a rescan pending.
struct Activity(Arc<Checkout>);

impl CheckoutActivity for Activity {
    fn changed_after(&self, revision: WorkspaceRevision) -> bool {
        let state = lock(&self.0.state);
        state
            .latest
            .is_some_and(|latest| revision.sequence < latest)
            || state.changed_since_watermark()
    }
}

/// What the watch hands its classified changes to. Holds the checkout weakly, since the
/// checkout owns the watch.
struct Sink {
    checkout: Weak<Checkout>,
    timer: Arc<Timer>,
}

impl ChangeSink for Sink {
    fn changed(&self, paths: Vec<WorkspacePath>) {
        if let Some(checkout) = self.checkout.upgrade() {
            checkout.counted(paths);
            self.timer.arm(checkout.workspace);
        }
    }

    fn rescan(&self, reason: RescanReason) {
        if let Some(checkout) = self.checkout.upgrade() {
            checkout.rescan(&reason);
            self.timer.arm(checkout.workspace);
        }
    }
}

/// The debounce: one thread, one deadline per workspace, restarted by each counted change.
struct Timer {
    deadlines: Mutex<HashMap<WorkspaceId, Instant>>,
    changed: Condvar,
}

impl Timer {
    fn start(due: Box<dyn Fn(WorkspaceId) + Send + Sync>) -> Arc<Self> {
        let timer = Arc::new(Self {
            deadlines: Mutex::default(),
            changed: Condvar::new(),
        });
        let weak = Arc::downgrade(&timer);
        let spawned = std::thread::Builder::new()
            .name("crosscut-debounce".into())
            .spawn(move || Self::run(&weak, &*due));
        if let Err(error) = spawned {
            // Without the timer only calls start passes; each still catches up.
            eprintln!("crosscutd: cannot start the debounce timer: {error}");
        }
        timer
    }

    fn arm(&self, workspace: WorkspaceId) {
        lock(&self.deadlines).insert(workspace, Instant::now() + DEBOUNCE);
        self.changed.notify_all();
    }

    fn cancel(&self, workspace: WorkspaceId) {
        lock(&self.deadlines).remove(&workspace);
    }

    fn run(weak: &Weak<Self>, due: &(dyn Fn(WorkspaceId) + Send + Sync)) {
        loop {
            let Some(timer) = weak.upgrade() else { return };
            let fired: Vec<WorkspaceId> = {
                let mut deadlines = lock(&timer.deadlines);
                let now = Instant::now();
                let fired: Vec<WorkspaceId> = deadlines
                    .iter()
                    .filter(|(_, at)| **at <= now)
                    .map(|(workspace, _)| *workspace)
                    .collect();
                for workspace in &fired {
                    deadlines.remove(workspace);
                }
                if fired.is_empty() {
                    let wait = deadlines
                        .values()
                        .min()
                        .map_or(Duration::from_secs(1), |at| {
                            at.saturating_duration_since(now)
                        });
                    let _unused = timer
                        .changed
                        .wait_timeout(deadlines, wait.min(Duration::from_secs(1)))
                        .unwrap_or_else(PoisonError::into_inner);
                }
                fired
            };
            drop(timer);
            for workspace in fired {
                due(workspace);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
