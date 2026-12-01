//! Base checkouts: Crosscut-owned checkouts of one tree that semantic workers read
//! (ADR 0003 §1).
//!
//! One checkout per (repository, tree, conversion settings hash, spec), keyed by a hash of
//! all four. Its files are the tree's blobs converted by the same `gix` filter pipeline that
//! gives the base map its bytes ([`crate::source::with_tree_files`]), limited to the spec's
//! non-cone sparse patterns. Its preparation steps then run in order through the
//! [`ProcessHost`], in jobs of their own.
//!
//! Each preparation runs as a task of its own. Concurrent acquisitions of one key wait for the
//! same task; a waiter that is interrupted leaves it, and the task is cancelled only when the
//! last waiter has left. A checkout is trusted only once its preparation finished: its
//! directory is named for the key and a nonce, so a checkout that failed or was abandoned is
//! deleted under a name no later acquisition looks for, and the marker file beside the
//! directory, written last, is what a later daemon looks for when it reopens the directory.
//!
//! A checkout no handle holds is deleted once it has been idle for the grace period. Every
//! checkout's disk use counts against a disk budget of its own (ADR 0003 §1): a new checkout is
//! admitted on the size of the blobs it will write, evicting idle checkouts oldest first to make
//! room, and is measured once prepared and again after its last handle drops, since a backend
//! may write build state beneath it.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::{
    BaseCheckout, BaseCheckoutRequest, BaseCheckouts, Preparation, ProbeError,
};
use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::resource::{
    CancelSignal, CpuClass, Interruption, ProcessHost, ProcessSpec, RequestContext, WorkClass,
};
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::scope::RepositoryId;
use crosscut_contracts::semantic::{BaseCheckoutSpec, CopiedFile, PrepareStep};
use crosscut_contracts::settings::SettingsReader;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::{Selection, TreeWalker};
use gix::bstr::ByteSlice;
use gix::index::entry::{Flags, Mode};
use tokio::sync::{Notify, watch};

use crate::settings::FileSettings;
use crate::source::{convert, convert_options, git_error, with_tree_files};
use crate::walk::CheckoutWalker;

/// Changes whenever how a checkout is written changes, so a later build never trusts a
/// checkout an earlier one wrote.
const FORMAT: &[u8] = b"crosscut base checkout 1";

/// How long a prepared checkout no view holds is kept by default: twice the longest idle stop
/// any shipped worker declares. The service raises it with [`BaseCheckouts::grace_at_least`].
pub const DEFAULT_GRACE: Duration = Duration::from_secs(30 * 60);

/// Why a base was not prepared when the budget had no room.
pub const BUDGET_FULL: &str = "base checkouts fill their disk budget and none is idle to evict";

/// How long a base refused for room is answered from the workspace's own checkout before
/// it is tried again.
pub const FULL_KEPT: Duration = Duration::from_secs(60);

/// The default disk budget for base checkouts.
pub const DEFAULT_DISK_BUDGET_BYTES: u64 = 32 << 30;

/// Longest the sweeper sleeps when nothing is due, so a checkout written to after its release
/// is measured again soon.
const SWEEP_IDLE: Duration = Duration::from_secs(60);

/// How often a step's exit is checked while it runs.
const STEP_POLL: Duration = Duration::from_millis(25);

/// Bytes of a failed step's output kept for its error.
const OUTPUT_TAIL: usize = 64 * 1024;

/// Bytes of a failed step's output its error quotes when no line of it names an error.
const QUOTED_TAIL: usize = 2048;

/// Lines naming an error a failed step's error quotes.
const QUOTED_ERRORS: usize = 10;

/// How long, by default, a base whose prepare step failed answers that failure without
/// running its steps again. A different tree is a different base, so a commit that fixes the
/// build is prepared at once; this bounds how long a failure that was not the tree's (a file
/// another process held) is repeated.
pub const DEFAULT_FAILED_KEPT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug)]
pub struct BaseCheckoutOptions {
    /// How long a checkout no view holds is kept. Raised, never lowered, by
    /// [`BaseCheckouts::grace_at_least`].
    pub grace: Duration,
    /// The most bytes every base checkout together may occupy on disk.
    pub disk_budget_bytes: u64,
    /// How long a failed prepare step's failure stands ([`DEFAULT_FAILED_KEPT`]).
    pub failed_kept: Duration,
}

impl Default for BaseCheckoutOptions {
    fn default() -> Self {
        Self {
            grace: DEFAULT_GRACE,
            disk_budget_bytes: DEFAULT_DISK_BUDGET_BYTES,
            failed_kept: DEFAULT_FAILED_KEPT,
        }
    }
}

/// What the base checkouts occupy, for `daemon.usage`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BaseCheckoutUsage {
    /// Prepared checkouts, held or idle.
    pub checkouts: u32,
    /// Prepared checkouts at least one view holds.
    pub held: u32,
    /// Checkouts being written or prepared.
    pub preparing: u32,
    /// Bytes counted against the budget: prepared checkouts as last measured, preparations
    /// by the size of the blobs they write, and checkouts waiting to be deleted.
    pub bytes: u64,
    pub budget_bytes: u64,
}

/// Makes, keeps and deletes base checkouts beneath one directory.
pub struct BaseCheckoutStore {
    inner: Arc<Inner>,
}

type Key = [u8; 32];

struct Inner {
    directory: PathBuf,
    host: Arc<dyn ProcessHost>,
    /// The plugins whose exclusions decide which directories the walk enters, and so which
    /// attributes files the conversion hash covers.
    plugins: Vec<Arc<dyn LanguagePlugin>>,
    runtime: tokio::runtime::Handle,
    state: Mutex<State>,
    /// Wakes the sweeper.
    sweep: Condvar,
}

struct State {
    grace: Duration,
    budget: u64,
    entries: HashMap<Key, Entry>,
    /// Bases whose prepare step failed, with the reason and when.
    /// Why each tree failed to prepare, until when that stands.
    failed: HashMap<Key, (String, Instant)>,
    /// What each base's latest preparation is doing now, and since when, by its id: an
    /// abandoned preparation still unwinding leaves the entry of the one after it alone.
    activity: HashMap<Key, (u64, String, Instant)>,
    failed_kept: Duration,
    /// Directories to delete, with the bytes they still occupy.
    doomed: Vec<Doomed>,
    /// Bytes admitted for preparations every waiter has left, by preparation, until their
    /// tasks have deleted what they wrote.
    abandoned: HashMap<u64, u64>,
    next_id: u64,
    stopped: bool,
}

enum Entry {
    Preparing(Preparing),
    Ready(Ready),
}

struct Preparing {
    id: u64,
    waiters: usize,
    cancel: Arc<Flag>,
    done: watch::Receiver<Option<Result<(), DomainError>>>,
    /// Bytes admitted against the budget; zero until admission.
    reserved: u64,
}

struct Ready {
    id: u64,
    directory: PathBuf,
    holders: usize,
    /// When the last holder let go; `None` while held.
    released: Option<Instant>,
    bytes: u64,
    /// Whether `bytes` was measured after the last release.
    measured: bool,
}

struct Doomed {
    directory: PathBuf,
    bytes: u64,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn marker(directory: &Path) -> PathBuf {
    let mut name = directory.as_os_str().to_owned();
    name.push(".prepared");
    PathBuf::from(name)
}

impl BaseCheckoutStore {
    /// Keeps checkouts beneath `directory`, creating it. A prepared checkout an earlier daemon
    /// left there is kept as idle from now; anything else there is deleted. Preparations run
    /// on `runtime`. `plugins` are the ones the indexer walks with, so the store computes a
    /// source's conversion hash as the walk does.
    pub fn open(
        directory: PathBuf,
        host: Arc<dyn ProcessHost>,
        plugins: Vec<Arc<dyn LanguagePlugin>>,
        runtime: tokio::runtime::Handle,
        options: BaseCheckoutOptions,
    ) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        let (entries, doomed) = scan(&directory)?;
        let inner = Arc::new(Inner {
            directory,
            host,
            plugins,
            runtime,
            state: Mutex::new(State {
                grace: options.grace,
                budget: options.disk_budget_bytes,
                entries,
                failed: HashMap::new(),
                activity: HashMap::new(),
                failed_kept: options.failed_kept,
                doomed,
                abandoned: HashMap::new(),
                next_id: 1,
                stopped: false,
            }),
            sweep: Condvar::new(),
        });
        let sweeper = inner.clone();
        thread::Builder::new()
            .name("crosscutd-base-sweep".into())
            .spawn(move || sweeper.sweep_loop())?;
        Ok(Self { inner })
    }

    pub fn usage(&self) -> BaseCheckoutUsage {
        let state = lock(&self.inner.state);
        let mut usage = BaseCheckoutUsage {
            budget_bytes: state.budget,
            bytes: state.used(None),
            ..Default::default()
        };
        for entry in state.entries.values() {
            match entry {
                Entry::Preparing(_) => usage.preparing += 1,
                Entry::Ready(ready) => {
                    usage.checkouts += 1;
                    if ready.holders > 0 {
                        usage.held += 1;
                    }
                }
            }
        }
        usage
    }
}

impl Drop for BaseCheckoutStore {
    fn drop(&mut self) {
        lock(&self.inner.state).stopped = true;
        self.inner.sweep.notify_all();
    }
}

impl State {
    /// The failure of the base `key` while it stands; a lapsed one is forgotten.
    fn failure(&mut self, key: &Key) -> Option<String> {
        match self.failed.get(key) {
            Some((reason, until)) if Instant::now() < *until => Some(reason.clone()),
            Some(_) => {
                self.failed.remove(key);
                None
            }
            None => None,
        }
    }

    /// Bytes counted against the budget, leaving out the preparation `except`.
    fn used(&self, except: Option<u64>) -> u64 {
        let entries: u64 = self
            .entries
            .values()
            .map(|entry| match entry {
                Entry::Ready(ready) => ready.bytes,
                Entry::Preparing(p) if Some(p.id) == except => 0,
                Entry::Preparing(p) => p.reserved,
            })
            .sum();
        entries
            + self.doomed.iter().map(|d| d.bytes).sum::<u64>()
            + self.abandoned.values().sum::<u64>()
    }

    /// Moves the idle checkout released longest ago to the doomed list.
    fn evict_oldest_idle(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter_map(|(key, entry)| match entry {
                Entry::Ready(ready) if ready.holders == 0 => Some((*key, ready.released)),
                _ => None,
            })
            .min_by_key(|(_, released)| *released);
        let Some((key, _)) = oldest else {
            return false;
        };
        if let Some(Entry::Ready(ready)) = self.entries.remove(&key) {
            self.doomed.push(Doomed {
                directory: ready.directory,
                bytes: ready.bytes,
            });
        }
        true
    }
}

impl BaseCheckouts for BaseCheckoutStore {
    fn acquire<'a>(
        &'a self,
        cx: &'a RequestContext,
        request: BaseCheckoutRequest,
    ) -> BoxFuture<'a, Result<Arc<dyn BaseCheckout>, DomainError>> {
        Box::pin(self.inner.clone().acquire(cx, request))
    }

    fn copies(&self, source: &Path, patterns: &[String]) -> Result<Vec<CopiedFile>, DomainError> {
        read_copies(source, patterns)
    }

    fn failed(&self, request: &BaseCheckoutRequest) -> Option<String> {
        lock(&self.inner.state).failure(&key_of(request))
    }

    fn preparing(&self, request: &BaseCheckoutRequest) -> Option<Preparation> {
        let state = lock(&self.inner.state);
        let (_, activity, since) = state.activity.get(&key_of(request))?;
        Some(Preparation {
            activity: activity.clone(),
            running_for: since.elapsed(),
        })
    }

    /// Keeps idle checkouts at least `grace`, as the service calls with each worker's
    /// [`idle_stop`](crosscut_contracts::semantic::WorkerPolicy::idle_stop), so a worker
    /// restarted after an idle stop finds its checkout prepared.
    fn grace_at_least(&self, grace: Duration) {
        let mut state = lock(&self.inner.state);
        state.grace = state.grace.max(grace);
    }
}

/// What a preparation is doing, for [`BaseCheckouts::preparing`]; dropping it, as the
/// preparation ends either way, forgets it.
struct Activity<'a> {
    inner: &'a Inner,
    key: Key,
    id: u64,
}

impl<'a> Activity<'a> {
    /// Starts reporting the preparation `id` of `key`, in place of any earlier one's.
    fn new(inner: &'a Inner, key: Key, id: u64, what: String) -> Self {
        lock(&inner.state)
            .activity
            .insert(key, (id, what, Instant::now()));
        Self { inner, key, id }
    }

    /// Reports `what`, unless a later preparation of the key has taken over.
    fn set(&self, what: String) {
        let mut state = lock(&self.inner.state);
        if let Some(entry) = state.activity.get_mut(&self.key)
            && entry.0 == self.id
        {
            *entry = (self.id, what, Instant::now());
        }
    }
}

impl Drop for Activity<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.inner.state);
        if state
            .activity
            .get(&self.key)
            .is_some_and(|(id, _, _)| *id == self.id)
        {
            state.activity.remove(&self.key);
        }
    }
}

/// One acquisition's interest in a preparation. Dropping it while armed, as an interrupted
/// waiter does, gives the interest back.
struct Waiter {
    inner: Arc<Inner>,
    key: Key,
    id: u64,
    armed: bool,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if self.armed {
            self.inner.leave(self.key, self.id);
        }
    }
}

/// A preparation's end, if its task ends without sending an outcome: a panic, or the task
/// dropped with its runtime.
struct Ending {
    inner: Arc<Inner>,
    key: Key,
    id: u64,
    directory: PathBuf,
    done: Option<watch::Sender<Option<Result<(), DomainError>>>>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        let Some(done) = self.done.take() else {
            return;
        };
        {
            let mut state = lock(&self.inner.state);
            let mut bytes = state.abandoned.remove(&self.id).unwrap_or(0);
            if let Some(Entry::Preparing(p)) = state.entries.get(&self.key)
                && p.id == self.id
            {
                bytes += p.reserved;
                state.entries.remove(&self.key);
            }
            state.doomed.push(Doomed {
                directory: self.directory.clone(),
                bytes,
            });
        }
        done.send_replace(Some(Err(DomainError::Internal(
            "a base checkout's preparation ended abnormally".into(),
        ))));
        self.inner.sweep.notify_all();
    }
}

impl Inner {
    async fn acquire(
        self: Arc<Self>,
        cx: &RequestContext,
        request: BaseCheckoutRequest,
    ) -> Result<Arc<dyn BaseCheckout>, DomainError> {
        cx.check()?;
        let key = key_of(&request);
        let (mut done, id) = {
            let mut state = lock(&self.state);
            if let Some(reason) = state.failure(&key) {
                return Err(DomainError::Io(reason));
            }
            match state.entries.get_mut(&key) {
                Some(Entry::Ready(ready)) => {
                    ready.holders += 1;
                    ready.released = None;
                    let directory = ready.directory.clone();
                    let id = ready.id;
                    drop(state);
                    return Ok(self.handle(key, id, directory, &request));
                }
                Some(Entry::Preparing(preparing)) => {
                    preparing.waiters += 1;
                    (preparing.done.clone(), preparing.id)
                }
                None => {
                    let id = state.next_id;
                    state.next_id += 1;
                    let directory = self.directory.join(directory_name(&key));
                    let (sender, receiver) = watch::channel(None);
                    let cancel = Arc::new(Flag::default());
                    state.entries.insert(
                        key,
                        Entry::Preparing(Preparing {
                            id,
                            waiters: 1,
                            cancel: cancel.clone(),
                            done: receiver.clone(),
                            reserved: 0,
                        }),
                    );
                    drop(state);
                    let task =
                        self.clone()
                            .prepare(key, id, request.clone(), directory, cancel, sender);
                    self.runtime.spawn(task);
                    (receiver, id)
                }
            }
        };
        let mut waiter = Waiter {
            inner: self.clone(),
            key,
            id,
            armed: true,
        };
        let outcome = loop {
            if let Some(outcome) = done.borrow_and_update().clone() {
                break outcome;
            }
            tokio::select! {
                changed = done.changed() => {
                    if changed.is_err() {
                        break Err(DomainError::Internal(
                            "a base checkout's preparation ended without an outcome".into(),
                        ));
                    }
                }
                why = interruption(cx) => return Err(why.into()),
            }
        };
        // The preparation counted this waiter as a holder when it finished, or removed it
        // with its entry when it failed.
        waiter.armed = false;
        outcome?;
        let directory = match lock(&self.state).entries.get(&key) {
            Some(Entry::Ready(ready)) if ready.id == id => ready.directory.clone(),
            _ => {
                return Err(DomainError::Internal(
                    "a held base checkout is missing".into(),
                ));
            }
        };
        Ok(self.handle(key, id, directory, &request))
    }

    fn handle(
        self: &Arc<Self>,
        key: Key,
        id: u64,
        root: PathBuf,
        request: &BaseCheckoutRequest,
    ) -> Arc<dyn BaseCheckout> {
        Arc::new(Held {
            inner: self.clone(),
            key,
            id,
            root,
            repository: request.repository,
            tree: request.tree.clone(),
            conversion: request.conversion,
        })
    }

    /// An interrupted waiter leaves. The last one to leave a preparation cancels it and
    /// forgets it, so a later acquisition starts afresh.
    fn leave(&self, key: Key, id: u64) {
        let mut state = lock(&self.state);
        match state.entries.get_mut(&key) {
            Some(Entry::Preparing(preparing)) if preparing.id == id => {
                preparing.waiters -= 1;
                if preparing.waiters == 0 {
                    preparing.cancel.set();
                    let reserved = preparing.reserved;
                    state.entries.remove(&key);
                    // Its writer may still be writing: the bytes stay counted until its task
                    // has deleted them.
                    state.abandoned.insert(id, reserved);
                }
            }
            Some(Entry::Ready(ready)) if ready.id == id => {
                release(ready);
                room_freed(&mut state);
            }
            _ => {}
        }
        drop(state);
        self.sweep.notify_all();
    }

    fn release(&self, key: Key, id: u64) {
        let mut state = lock(&self.state);
        if let Some(Entry::Ready(ready)) = state.entries.get_mut(&key)
            && ready.id == id
        {
            release(ready);
            room_freed(&mut state);
        }
        drop(state);
        self.sweep.notify_all();
    }

    async fn prepare(
        self: Arc<Self>,
        key: Key,
        id: u64,
        request: BaseCheckoutRequest,
        directory: PathBuf,
        cancel: Arc<Flag>,
        done: watch::Sender<Option<Result<(), DomainError>>>,
    ) {
        // Ends the preparation however its task ends, a panic or a dropped task included, so
        // no entry is left preparing for later acquisitions to join.
        let mut ending = Ending {
            inner: self.clone(),
            key,
            id,
            directory: directory.clone(),
            done: Some(done),
        };
        let cx = RequestContext {
            class: WorkClass::Background,
            deadline: None,
            cancel: cancel.clone(),
            origin: Some(request.repository),
        };
        let outcome = self.run(&cx, key, id, &request, &directory).await;
        let sent = match outcome {
            Ok(bytes) => {
                self.finish(key, id, directory, bytes);
                Ok(())
            }
            Err(error) => {
                self.forget(key, id);
                // Nothing here is trusted: the directory has no marker, and its name is never
                // looked for again. Deleted before the waiters hear, so none sees it.
                let doomed = directory.clone();
                let deleted = tokio::task::spawn_blocking(move || delete_checkout(&doomed))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|deleted| deleted);
                if let Err(e) = deleted {
                    eprintln!(
                        "crosscutd: cannot delete base checkout {}: {e}",
                        directory.display()
                    );
                    let bytes = directory_bytes(&directory);
                    lock(&self.state).doomed.push(Doomed { directory, bytes });
                }
                Err(error)
            }
        };
        lock(&self.state).abandoned.remove(&id);
        if let Some(done) = ending.done.take() {
            done.send_replace(Some(sent));
        }
        self.sweep.notify_all();
    }

    /// Removes the preparation `id`'s entry if it is still the key's.
    fn forget(&self, key: Key, id: u64) {
        let mut state = lock(&self.state);
        if matches!(state.entries.get(&key), Some(Entry::Preparing(p)) if p.id == id) {
            state.entries.remove(&key);
        }
    }

    /// Makes a finished preparation's checkout ready, held by every waiter still waiting.
    fn finish(&self, key: Key, id: u64, directory: PathBuf, bytes: u64) {
        let mut state = lock(&self.state);
        state.abandoned.remove(&id);
        let waiters = match state.entries.get(&key) {
            Some(Entry::Preparing(p)) if p.id == id => Some(p.waiters),
            Some(_) => None,
            // Abandoned just as it finished, with nothing else prepared for its key: kept
            // idle rather than thrown away.
            None => Some(0),
        };
        match waiters {
            Some(holders) => {
                state.entries.insert(
                    key,
                    Entry::Ready(Ready {
                        id,
                        directory,
                        holders,
                        released: (holders == 0).then(Instant::now),
                        bytes,
                        measured: true,
                    }),
                );
            }
            None => state.doomed.push(Doomed { directory, bytes }),
        }
    }

    /// Writes and prepares the checkout; returns the bytes it occupies.
    async fn run(
        self: &Arc<Self>,
        cx: &RequestContext,
        key: Key,
        id: u64,
        request: &BaseCheckoutRequest,
        directory: &Path,
    ) -> Result<u64, DomainError> {
        let activity = Activity::new(self, key, id, "writing the checkout of the tree".into());
        let writer = {
            let inner = self.clone();
            let cx = cx.clone();
            let request = request.clone();
            let directory = directory.to_path_buf();
            tokio::task::spawn_blocking(move || {
                check_conversion(&cx, &request, &inner.plugins)?;
                write_checkout(&cx, &request, &directory, |estimate| {
                    inner.admit(key, id, estimate)
                })
            })
        };
        let files = writer.await.map_err(|e| {
            DomainError::Internal(format!("the base checkout writer failed: {e}"))
        })??;
        if !request.spec.copied.is_empty() {
            let copied = request.spec.copied.clone();
            let target = directory.to_path_buf();
            // The copied paths the tree wrote: few files are copied, so only they are looked up.
            let skipped: std::collections::HashSet<String> = copied
                .iter()
                .map(|file| file.path.as_str().to_lowercase())
                .filter(|path| files.iter().any(|f| f.to_lowercase() == *path))
                .collect();
            tokio::task::spawn_blocking(move || write_copies(&target, &copied, &skipped))
                .await
                .map_err(|e| {
                    DomainError::Internal(format!("the copy into the base failed: {e}"))
                })??;
        }
        for step in &request.spec.prepare {
            for run in expand(step, &files) {
                activity.set(format!("running `{}`", run.label));
                self.step(cx, key, directory, &run).await?;
            }
        }
        let measured = directory.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || {
            let bytes = directory_bytes(&measured);
            write_marker(&measured, &key, bytes).map(|()| bytes)
        })
        .await
        .map_err(|e| DomainError::Internal(format!("the base checkout writer failed: {e}")))?
        .map_err(|e| io_error(directory, &e))?;
        cx.check()?;
        Ok(bytes)
    }

    /// Admits `estimate` bytes for the preparation `id`, deleting idle checkouts, oldest
    /// first, to make room.
    fn admit(&self, key: Key, id: u64, estimate: u64) -> Result<(), DomainError> {
        loop {
            let mut state = lock(&self.state);
            if estimate > state.budget {
                return Err(DomainError::OverBudget {
                    requested_bytes: estimate,
                    total_bytes: state.budget,
                });
            }
            if state.used(Some(id)) + estimate <= state.budget {
                return match state.entries.get_mut(&key) {
                    Some(Entry::Preparing(p)) if p.id == id => {
                        p.reserved = estimate;
                        Ok(())
                    }
                    _ => Err(DomainError::Cancelled),
                };
            }
            let evicted = state.evict_oldest_idle();
            drop(state);
            let freed = self.delete_doomed();
            if !evicted && freed == 0 {
                // Kept briefly as the tree's failure, so its views read the workspace's own
                // checkout meanwhile instead of refusing (KI-6559).
                let reason = BUDGET_FULL.to_owned();
                lock(&self.state)
                    .failed
                    .insert(key, (reason.clone(), Instant::now() + FULL_KEPT));
                return Err(DomainError::Busy(reason));
            }
        }
    }

    /// Deletes every doomed directory it can; returns how many it deleted.
    fn delete_doomed(&self) -> usize {
        let doomed: Vec<PathBuf> = lock(&self.state)
            .doomed
            .iter()
            .map(|d| d.directory.clone())
            .collect();
        let mut deleted = Vec::new();
        for directory in doomed {
            match delete_checkout(&directory) {
                Ok(()) => deleted.push(directory),
                Err(e) => eprintln!(
                    "crosscutd: cannot delete base checkout {}: {e}",
                    directory.display()
                ),
            }
        }
        let count = deleted.len();
        lock(&self.state)
            .doomed
            .retain(|d| !deleted.contains(&d.directory));
        count
    }

    async fn step(
        &self,
        cx: &RequestContext,
        key: Key,
        root: &Path,
        step: &PrepareStep,
    ) -> Result<(), DomainError> {
        cx.check()?;
        let working = match &step.directory {
            Some(relative) => root.join(relative.as_str().replace('/', "\\")),
            None => root.to_path_buf(),
        };
        let spec = ProcessSpec {
            label: step.label.clone(),
            program: step.program.clone(),
            args: step.args.clone(),
            working_directory: Some(working),
            environment: step.environment.clone(),
            expected_bytes: step.expected_bytes,
            cpu: CpuClass::Background,
        };
        let process = self.host.spawn(cx, spec).await?;
        let readers = process.take_streams().map(|streams| {
            drop(streams.stdin);
            let out = tokio::task::spawn_blocking(move || tail(streams.stdout));
            let err = tokio::task::spawn_blocking(move || tail(streams.stderr));
            (out, err)
        });
        let code = loop {
            if let Some(code) = process.try_exit_code() {
                break code;
            }
            tokio::select! {
                () = tokio::time::sleep(STEP_POLL) => {}
                why = interruption(cx) => {
                    process.kill();
                    return Err(why.into());
                }
            }
        };
        // A step's descendants end with it, so nothing it started holds a pipe open.
        process.kill();
        let mut output = Vec::new();
        if let Some((out, err)) = readers {
            output.extend(out.await.unwrap_or_default());
            output.extend(err.await.unwrap_or_default());
        }
        if code == 0 {
            return Ok(());
        }
        let reason = format!(
            "preparing the base checkout {}: step `{}` exited with code {code}: {}",
            root.display(),
            step.label,
            quoted(&String::from_utf8_lossy(&output), root)
        );
        let mut state = lock(&self.state);
        let until = Instant::now() + state.failed_kept;
        state.failed.insert(key, (reason.clone(), until));
        drop(state);
        Err(DomainError::Io(reason))
    }

    fn sweep_loop(self: Arc<Self>) {
        loop {
            let mut state = lock(&self.state);
            if state.stopped {
                return;
            }
            let now = Instant::now();
            // A lapsed failure is forgotten here too, for a tree nothing asks for again.
            state.failed.retain(|_, (_, until)| now < *until);
            let grace = state.grace;
            let expired: Vec<Key> = state
                .entries
                .iter()
                .filter_map(|(key, entry)| match entry {
                    Entry::Ready(ready)
                        if ready.holders == 0
                            && ready.released.is_some_and(|at| now >= at + grace) =>
                    {
                        Some(*key)
                    }
                    _ => None,
                })
                .collect();
            for key in expired {
                if let Some(Entry::Ready(ready)) = state.entries.remove(&key) {
                    state.doomed.push(Doomed {
                        directory: ready.directory,
                        bytes: ready.bytes,
                    });
                }
            }
            let unmeasured: Vec<(Key, u64, PathBuf)> = state
                .entries
                .iter()
                .filter_map(|(key, entry)| match entry {
                    Entry::Ready(ready) if ready.holders == 0 && !ready.measured => {
                        Some((*key, ready.id, ready.directory.clone()))
                    }
                    _ => None,
                })
                .collect();
            drop(state);
            if !lock(&self.state).doomed.is_empty() {
                self.delete_doomed();
            }
            for (key, id, directory) in unmeasured {
                let bytes = directory_bytes(&directory);
                let current = {
                    let mut state = lock(&self.state);
                    match state.entries.get_mut(&key) {
                        Some(Entry::Ready(ready)) if ready.id == id => {
                            ready.bytes = bytes;
                            ready.measured = true;
                            true
                        }
                        _ => false,
                    }
                };
                // Outside the lock. A checkout deleted meanwhile has its marker removed first,
                // so at worst this leaves a marker with no directory, which the next open
                // removes.
                if current {
                    let _ = write_marker(&directory, &key, bytes);
                }
            }
            let state = lock(&self.state);
            if state.stopped {
                return;
            }
            let now = Instant::now();
            let mut wait = if state.doomed.is_empty() {
                SWEEP_IDLE
            } else {
                // Retry deletions a backend's open files refused.
                Duration::from_secs(5)
            };
            for entry in state.entries.values() {
                if let Entry::Ready(ready) = entry
                    && ready.holders == 0
                    && let Some(at) = ready.released
                {
                    wait = wait.min((at + state.grace).saturating_duration_since(now));
                }
            }
            let _ = self
                .sweep
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn release(ready: &mut Ready) {
    ready.holders -= 1;
    if ready.holders == 0 {
        ready.released = Some(Instant::now());
        ready.measured = false;
    }
}

/// One acquisition of a checkout. Dropping it gives the acquisition back.
struct Held {
    inner: Arc<Inner>,
    key: Key,
    id: u64,
    root: PathBuf,
    repository: RepositoryId,
    tree: TreeId,
    conversion: [u8; 32],
}

impl BaseCheckout for Held {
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

impl Drop for Held {
    fn drop(&mut self) {
        self.inner.release(self.key, self.id);
    }
}

/// Cancels a preparation once its last waiter has left.
#[derive(Default)]
struct Flag {
    set: AtomicBool,
    notify: Notify,
}

impl Flag {
    fn set(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.is_cancelled() {
                    return;
                }
                notified.await;
            }
        })
    }
}

/// Resolves when `cx` is cancelled or its deadline passes.
async fn interruption(cx: &RequestContext) -> Interruption {
    let deadline = async {
        match cx.deadline {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        () = cx.cancel.cancelled() => Interruption::Cancelled,
        () = deadline => cx.interruption().unwrap_or(Interruption::DeadlineExceeded),
    }
}

/// What determines a checkout's bytes and preparation, hashed with length-prefixed parts.
fn key_of(request: &BaseCheckoutRequest) -> Key {
    let mut hasher = blake3::Hasher::new();
    let mut part = |bytes: &[u8]| {
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    part(FORMAT);
    part(&request.repository.0.to_le_bytes());
    part(request.tree.0.as_bytes());
    part(&request.conversion);
    let BaseCheckoutSpec {
        include,
        copy,
        copied,
        prepare,
    } = &request.spec;
    part(&(include.len() as u64).to_le_bytes());
    for pattern in include {
        part(pattern.as_bytes());
    }
    part(&(prepare.len() as u64).to_le_bytes());
    for step in prepare {
        part(step.label.as_bytes());
        part(step.program.as_os_str().as_encoded_bytes());
        part(&(step.args.len() as u64).to_le_bytes());
        for arg in &step.args {
            part(arg.as_bytes());
        }
        part(
            step.directory
                .as_ref()
                .map_or("", |d| d.as_str())
                .as_bytes(),
        );
        part(&(step.environment.len() as u64).to_le_bytes());
        for (name, value) in &step.environment {
            part(name.as_bytes());
            part(value.as_bytes());
        }
        part(&step.expected_bytes.to_le_bytes());
        match &step.each {
            Some(each) => {
                part(each.pattern.as_bytes());
                part(&(each.at as u64).to_le_bytes());
            }
            None => part(b"once"),
        }
    }
    // After the steps, and only when there are some, so a spec without one keeps the key
    // its checkout was prepared under.
    if !copy.is_empty() || !copied.is_empty() {
        part(b"copy");
        part(&(copy.len() as u64).to_le_bytes());
        for pattern in copy {
            part(pattern.as_bytes());
        }
        part(&(copied.len() as u64).to_le_bytes());
        for file in copied {
            part(file.path.as_str().as_bytes());
            part(&file.bytes);
        }
    }
    *hasher.finalize().as_bytes()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The key's first ten bytes and a nonce: short, because a build beneath it may be held to
/// `MAX_PATH`, and unique, so a failed or abandoned checkout's name is never reused.
fn directory_name(key: &Key) -> String {
    let mut nonce = [0u8; 4];
    if getrandom::fill(&mut nonce).is_err() {
        nonce = std::process::id().to_le_bytes();
    }
    format!("{}-{}", hex(&key[..10]), hex(&nonce))
}

/// Prepared checkouts an earlier daemon left, kept as idle, and everything else, doomed.
fn scan(directory: &Path) -> io::Result<(HashMap<Key, Entry>, Vec<Doomed>)> {
    let mut entries = HashMap::new();
    let mut doomed = Vec::new();
    let now = Instant::now();
    for item in fs::read_dir(directory)? {
        let item = item?;
        let path = item.path();
        let is_marker = path.extension().is_some_and(|e| e == "prepared");
        if is_marker {
            // A marker whose directory is gone is removed; one whose directory exists is read
            // with it.
            let stem = path.with_extension("");
            if !stem.is_dir() {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !item.file_type()?.is_dir() {
            let _ = fs::remove_file(&path);
            continue;
        }
        let found = read_marker(&path);
        match found {
            Some((key, bytes)) if !entries.contains_key(&key) => {
                entries.insert(
                    key,
                    Entry::Ready(Ready {
                        id: 0,
                        directory: path,
                        holders: 0,
                        released: Some(now),
                        bytes,
                        measured: false,
                    }),
                );
            }
            _ => doomed.push(Doomed {
                bytes: directory_bytes(&path),
                directory: path,
            }),
        }
    }
    Ok((entries, doomed))
}

fn write_marker(directory: &Path, key: &Key, bytes: u64) -> io::Result<()> {
    let marker = marker(directory);
    let temporary = marker.with_extension("prepared.tmp");
    fs::write(&temporary, format!("{}\n{bytes}\n", hex(key)))?;
    fs::rename(&temporary, &marker)
}

fn read_marker(directory: &Path) -> Option<(Key, u64)> {
    let text = fs::read_to_string(marker(directory)).ok()?;
    let mut lines = text.lines();
    let key_hex = lines.next()?;
    let bytes = lines.next()?.parse().ok()?;
    if key_hex.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(key_hex.get(at * 2..at * 2 + 2)?, 16).ok()?;
    }
    Some((key, bytes))
}

/// The marker first, so a directory half deleted is never trusted.
fn delete_checkout(directory: &Path) -> io::Result<()> {
    match fs::remove_file(marker(directory)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let _ = fs::remove_file(marker(directory).with_extension("prepared.tmp"));
    match fs::remove_dir_all(directory) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Bytes of every file beneath `directory`, by length.
fn directory_bytes(directory: &Path) -> u64 {
    walkdir::WalkDir::new(directory)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

/// What a failed step's error quotes of its output: the lines naming an error (a compiler's
/// or a build tool's `: error ` lines), each once, their paths beneath the checkout made
/// relative to it; or, when no line names one, the output's end.
fn quoted(output: &str, root: &Path) -> String {
    let prefix = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
    let mut errors: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        if !(lower.contains(": error ") || lower.starts_with("error ")) {
            continue;
        }
        let line = line.replace(&prefix, "");
        if !errors.contains(&line) {
            errors.push(line);
        }
    }
    if errors.is_empty() {
        let output = output.trim();
        let mut start = output.len().saturating_sub(QUOTED_TAIL);
        while !output.is_char_boundary(start) {
            start += 1;
        }
        return output[start..].replace(&prefix, "");
    }
    let total = errors.len();
    errors.truncate(QUOTED_ERRORS);
    let mut text = errors.join("\n");
    if total > QUOTED_ERRORS {
        text.push_str(&format!("\n… and {} more", total - QUOTED_ERRORS));
    }
    text
}

fn tail(mut pipe: impl Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    while let Ok(read) = pipe.read(&mut buffer) {
        if read == 0 {
            break;
        }
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > OUTPUT_TAIL {
            kept.drain(..kept.len() - OUTPUT_TAIL);
        }
    }
    kept
}

fn io_error(path: &Path, error: &io::Error) -> DomainError {
    DomainError::Io(format!("{}: {error}", path.display()))
}

fn probe_error(error: ProbeError) -> DomainError {
    match error {
        ProbeError::Interrupted(why) => why.into(),
        other => DomainError::Io(format!("writing a base checkout: {other:?}")),
    }
}

/// Refuses a tree holding a name that could not be written beneath the checkout as itself:
/// `.`, `..` or empty, a separator or drive prefix, `.git` in any spelling NTFS takes for it, or
/// a Windows device name. Git for Windows refuses these by default, and `gix` refuses them when
/// it builds the index, but only as the repository's `core.protect*` settings say and with an
/// untyped error, so every name in the tree is checked here first, whatever the settings.
fn check_names(source: &Path, tree: &TreeId) -> Result<(), DomainError> {
    use gix::validate::path::component;
    let options = component::Options {
        protect_windows: true,
        protect_hfs: false,
        protect_ntfs: true,
    };
    let repository = gix::open(source).map_err(|e| probe_error(git_error(e)))?;
    let id = gix::ObjectId::from_hex(tree.0.as_bytes()).map_err(|e| probe_error(git_error(e)))?;
    let mut recorder = gix::traverse::tree::Recorder::default();
    repository
        .find_tree(id)
        .map_err(|e| probe_error(git_error(e)))?
        .traverse()
        .breadthfirst(&mut recorder)
        .map_err(|e| probe_error(git_error(e)))?;
    for entry in &recorder.records {
        let name = entry
            .filepath
            .rsplit_str("/")
            .next()
            .unwrap_or(entry.filepath.as_slice());
        let kind = entry.mode.is_link().then_some(component::Mode::Symlink);
        if let Err(error) = component(name.as_bstr(), kind, options) {
            return Err(DomainError::InvalidArgument(format!(
                "the tree holds {}, which a checkout cannot write: {error}",
                entry.filepath.to_str_lossy()
            )));
        }
    }
    Ok(())
}

/// Refuses a request whose conversion hash is not the source's now. The files are written
/// under the source's current settings, so a request made from an older walk would key them
/// by settings they were not written with. The hash is the walk's own: the source walked
/// with the plugins and its own walk settings, as the indexer walks it.
fn check_conversion(
    cx: &RequestContext,
    request: &BaseCheckoutRequest,
    plugins: &[Arc<dyn LanguagePlugin>],
) -> Result<(), DomainError> {
    let settings = FileSettings.read(cx, &request.source)?;
    let summary = CheckoutWalker::new()
        .walk(
            cx,
            &request.source,
            Selection {
                plugins,
                settings: &settings.walk,
            },
            &mut |_| {},
        )
        .map_err(probe_error)?;
    let current = summary
        .checkouts
        .iter()
        .find(|checkout| checkout.relative_root.is_none())
        .and_then(|checkout| checkout.git.as_ref())
        .map(|git| git.conversion);
    match current {
        Some(current) if current == request.conversion => Ok(()),
        Some(current) => Err(DomainError::InvalidArgument(format!(
            "{} converts with settings hashing to {}, not the requested {}: walk it again",
            request.source.display(),
            hex(&current),
            hex(&request.conversion)
        ))),
        None => Err(DomainError::InvalidArgument(format!(
            "{} is not a Git checkout",
            request.source.display()
        ))),
    }
}

/// Writes the tree's files the spec includes into `directory`, as a checkout under the
/// source's conversion settings writes them. `admit` is asked for the blobs' total size first.
/// Returns the paths written, relative to `directory` with forward slashes, in path order.
fn write_checkout(
    cx: &RequestContext,
    request: &BaseCheckoutRequest,
    directory: &Path,
    admit: impl FnOnce(u64) -> Result<(), DomainError>,
) -> Result<Vec<String>, DomainError> {
    cx.check()?;
    check_names(&request.source, &request.tree)?;
    let mut admit = Some(admit);
    let mut admitted = Ok(());
    let mut files = Vec::new();
    let written = with_tree_files(
        &request.source,
        &request.tree,
        |repository, index, pipeline| {
            let ignore_case = repository
                .config_snapshot()
                .boolean("core.ignorecase")
                .unwrap_or(false);
            let case = if ignore_case {
                gix::glob::pattern::Case::Fold
            } else {
                gix::glob::pattern::Case::Sensitive
            };
            let patterns = request.spec.include.join("\n");
            gix::worktree::sparse::apply_patterns(
                index,
                patterns.as_bytes(),
                Path::new("base checkout include"),
                false,
                case,
            )
            .map_err(git_error)?;
            let index: &gix::index::State = index;
            let included = |flags: Flags, mode: Mode| {
                !flags.contains(Flags::SKIP_WORKTREE)
                    && matches!(mode, Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK)
            };
            let mut estimate = 0u64;
            for entry in index.entries() {
                if included(entry.flags, entry.mode) {
                    estimate += repository.find_header(entry.id).map_err(git_error)?.size();
                }
            }
            if let Some(admit) = admit.take()
                && let Err(e) = admit(estimate)
            {
                admitted = Err(e);
                return Ok(());
            }
            fs::create_dir_all(directory).map_err(|e| ProbeError::Io(e.to_string()))?;
            let options = convert_options();
            let mut buffer = Vec::new();
            let mut made = std::collections::HashSet::new();
            for entry in index.entries() {
                if let Some(why) = cx.interruption() {
                    return Err(ProbeError::Interrupted(why));
                }
                if !included(entry.flags, entry.mode) {
                    continue;
                }
                let relative = entry.path(index);
                let Ok(text) = relative.to_str() else {
                    return Err(ProbeError::Git(format!(
                        "{} is not a name this checkout can write",
                        relative.to_str_lossy()
                    )));
                };
                let path = directory.join(text.replace('/', "\\"));
                // Links are written as Git writes them without `core.symlinks`: a file holding the
                // target. Git applies no filter to them.
                let bytes = if entry.mode == Mode::SYMLINK {
                    repository
                        .find_object(entry.id)
                        .map_err(git_error)?
                        .detach()
                        .data
                } else {
                    convert(
                        repository,
                        pipeline,
                        entry.id,
                        relative,
                        options,
                        &mut buffer,
                    )
                    .map_err(ProbeError::Git)?
                };
                if let Some(parent) = path.parent()
                    && made.insert(parent.to_path_buf())
                {
                    fs::create_dir_all(parent).map_err(|e| ProbeError::Io(e.to_string()))?;
                }
                fs::write(&path, &bytes)
                    .map_err(|e| ProbeError::Io(format!("{}: {e}", path.display())))?;
                files.push(text.to_owned());
            }
            link_repository(repository, &request.tree, directory)
        },
    );
    admitted?;
    written.map_err(probe_error)?;
    files.sort();
    Ok(files)
}

/// Makes the checkout a detached linked worktree of its repository on the source's `HEAD`
/// commit, when that commit's tree is the checkout's (ADR 0003 §1): a `.git` directory of its
/// own holding `HEAD` and a `commondir` naming the repository's common directory. A prepare
/// step that asks Git about its repository, such as the location of a tool cache shared by
/// every worktree, is then answered as it would be in any worktree on that commit. The
/// worktree is not registered with the repository, and its `HEAD` and index are its own, so
/// nothing Git does inside it changes the source's worktree list, `HEAD` or index.
fn link_repository(
    repository: &gix::Repository,
    tree: &TreeId,
    directory: &Path,
) -> Result<(), ProbeError> {
    let Ok(head) = repository.head_commit() else {
        return Ok(());
    };
    let wanted = gix::ObjectId::from_hex(tree.0.as_bytes()).ok();
    if head.tree_id().ok().map(|found| found.detach()) != wanted || wanted.is_none() {
        // Another commit is checked out now; steps see no repository rather than the wrong one.
        return Ok(());
    }
    let admin = directory.join(".git");
    let common = repository.common_dir().to_string_lossy().replace('\\', "/");
    let write = |name: &str, text: String| {
        let path = admin.join(name);
        fs::write(&path, text).map_err(|e| ProbeError::Io(format!("{}: {e}", path.display())))
    };
    fs::create_dir_all(&admin).map_err(|e| ProbeError::Io(format!("{}: {e}", admin.display())))?;
    write("commondir", format!("{common}\n"))?;
    write("HEAD", format!("{}\n", head.id))
}

/// Writes each copied file into `target` unless the tree wrote its path (`skipped`, lower
/// case): a copy never replaces what the tree checked out (ADR 0005 §4).
fn write_copies(
    target: &Path,
    copied: &[CopiedFile],
    skipped: &std::collections::HashSet<String>,
) -> Result<(), DomainError> {
    for file in copied {
        if skipped.contains(&file.path.as_str().to_lowercase()) {
            continue;
        }
        let to = file
            .path
            .as_str()
            .split('/')
            .fold(target.to_path_buf(), |at, segment| at.join(segment));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|e| io_error(parent, &e))?;
        }
        fs::write(&to, &file.bytes).map_err(|e| io_error(&to, &e))?;
    }
    Ok(())
}

/// The files beneath `source` that `patterns` match, each once, in path order, with their
/// bytes.
pub(crate) fn read_copies(
    source: &Path,
    patterns: &[String],
) -> Result<Vec<CopiedFile>, DomainError> {
    let mut paths: Vec<String> = patterns
        .iter()
        .flat_map(|pattern| matching_files(source, pattern))
        .collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|relative| {
            let path = WorkspacePath::new(&relative).ok()?;
            let from = relative
                .split('/')
                .fold(source.to_path_buf(), |at, segment| at.join(segment));
            Some(
                fs::read(&from)
                    .map(|bytes| CopiedFile { path, bytes })
                    .map_err(|e| io_error(&from, &e)),
            )
        })
        .collect()
}

/// The files beneath `root` that `pattern` names, relative with `/`, in path order: each
/// segment a name, or a wildcard matched without regard to case against the entries of the
/// directories the segments before it reached.
fn matching_files(root: &Path, pattern: &str) -> Vec<String> {
    let mode = gix_glob::wildmatch::Mode::IGNORE_CASE;
    let segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut reached: Vec<String> = vec![String::new()];
    for (at, segment) in segments.iter().enumerate() {
        let last = at + 1 == segments.len();
        let mut next = Vec::new();
        for prefix in &reached {
            let dir = prefix
                .split('/')
                .filter(|s| !s.is_empty())
                .fold(root.to_path_buf(), |at, s| at.join(s));
            let join = |name: &str| {
                if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                }
            };
            if !segment.contains(['*', '?']) {
                let kind = fs::metadata(dir.join(segment)).ok();
                if kind.is_some_and(|m| if last { m.is_file() } else { m.is_dir() }) {
                    next.push(join(segment));
                }
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let fits = entry
                    .file_type()
                    .is_ok_and(|t| if last { t.is_file() } else { t.is_dir() });
                if fits
                    && gix_glob::wildmatch(segment.as_bytes().into(), name.as_bytes().into(), mode)
                {
                    next.push(join(&name));
                }
            }
        }
        reached = next;
    }
    reached.sort();
    reached
}

/// The runs of `step`: once, or once per written file its `each` pattern matches, in path
/// order, with that file's path inserted into its arguments.
fn expand(step: &PrepareStep, files: &[String]) -> Vec<PrepareStep> {
    let Some(each) = &step.each else {
        return vec![step.clone()];
    };
    let mode =
        gix_glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL | gix_glob::wildmatch::Mode::IGNORE_CASE;
    files
        .iter()
        .filter(|file| {
            gix_glob::wildmatch(each.pattern.as_bytes().into(), file.as_bytes().into(), mode)
        })
        .map(|file| {
            let mut run = step.clone();
            run.each = None;
            run.label = format!("{} {file}", step.label);
            run.args.insert(each.at.min(run.args.len()), file.clone());
            run
        })
        .collect()
}

/// A released checkout can be evicted, so trees refused for room are tried again at once.
fn room_freed(state: &mut State) {
    state.failed.retain(|_, (reason, _)| reason != BUDGET_FULL);
}
