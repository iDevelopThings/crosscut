//! The indexer: walks a workspace, learns each file's content, publishes a revision against a
//! shared base, stores the facts its files lack and makes their names findable (ADR 0002 §7).
//!
//! **A pass**, for one workspace:
//!
//! 1. Walk the checkout ([`TreeWalker`]) and record the nested checkouts the walk found.
//! 2. Learn every file's content: from the stat cache when its stat is unchanged, otherwise by
//!    reading and hashing it. Content is never taken from Git's index.
//! 3. Publish. Against the previous revision's base when the changes since fit an amendment;
//!    otherwise against the sealed base that leaves the smallest overlay, choosing among the
//!    previous base, the bases of the repository's other live workspaces and the base of the
//!    checkout's own `HEAD` tree, building that one when no base fits. A base built from a
//!    tree holds the bytes a fresh checkout of the tree writes ([`SourceReader::tree`]). Only
//!    when even that leaves more than [`BATCH_LIMIT`] differences is a base built from the
//!    checkout's own listing. A pass that changes nothing publishes nothing.
//! 4. Store the facts every extracted file of the published view lacks, after its entry, as
//!    [`FactStore::present`] requires. A changed file is parsed from the tree of the content
//!    its path held in the previous revision ([`ExtractInput::previous`]).
//! 5. Post names ([`ViewStore::index_names`]) for the base and the overlay, record stats, and
//!    collect the revisions no reader holds ([`ViewStore::collect_revisions`]).
//!
//! **Passes given paths** (ADR 0006 §4). An open checkout is watched ([`Watches`]). When the
//! watch has marked no rescan and `HEAD` has not moved, a pass re-reads only the paths that
//! changed since the last one, each included or excluded by the walk's own per-path rules
//! ([`TreeWalker::walk_paths`]), and amends the previous revision. A rescan, a moved `HEAD`,
//! a first pass and `workspace.index` walk the whole root; a moved `HEAD` also chooses the
//! base again. A counted file outside the view's map changes no revision: its stat record
//! settles equal bytes, so a rewrite with the same bytes does not repeat.
//!
//! **Freshness.** [`Indexer::current`] is where every first page of a checkout-scoped read
//! takes its snapshot: a barrier on the checkout's watch, a check of its repository state
//! files, then a catch-up pass if the watermark is behind, all within the call's deadline
//! and 2 s. What it cannot settle it reports as a coverage gap.
//!
//! **Concurrency.** One pass per workspace at a time. A request made while a pass runs joins
//! the next pass, which starts when the current one ends, so it sees every edit made before it
//! was asked; requests that arrive meanwhile share that one pass. A pass runs on its own
//! thread under the indexer's own context, so a requester that gives up stops waiting without
//! stopping the pass for the others. A base is built once: a pass that needs a base another
//! pass is building waits for it. Extraction across all passes shares one set of worker
//! slots, interactive passes first and each class taking turns by repository, with a
//! guaranteed turn for background passes ([`Slots`]).
//!
//! **Readers.** A reader holds the revision it reads, and a cursor holds its page's revision
//! for a grace period ([`Revisions`]). A pass collects every revision neither held nor the
//! latest.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::slots::Slots;
use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::Availability;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::graph::{
    ExtractError, ExtractInput, ExtractionProfile, FactExtractor, FactKey, FileFacts, ProfileChoice,
};
use crosscut_contracts::host::{BarrierError, ChangeWatcher, ProbeError, Unwatched, WatchRules};
use crosscut_contracts::manage::{Change, ChangeSink, Notifier};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{
    Clock, NestedCheckout, NestedKind, Timestamp, WorkspaceId, WorkspaceRevision,
};
use crosscut_contracts::settings::{ProjectSettings, SETTINGS_FILE, SettingsReader, WalkSettings};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapKey, BaseMapState, BaseOrigin, FACT_ROW_LIMIT, FactStore, HashCacheStore,
    IndexTarget, Overlay, PAGE_LIMIT, Publication, PublishedRevision, RegistryStore, StatRecord,
    StoreError, StoreResult, Sweep, SweepCursor, SymbolIndex, ViewStore, WorkspaceRecord,
};
use crosscut_contracts::walk::{
    Selection, SourceReader, StateFile, TreeEvent, TreeWalker, WalkEvent, WalkSummary, WalkedFile,
};
use crosscut_contracts::workspace::{IndexReport, IndexStatus, PassPhase, PassProgress};

use crate::snapshot::{Revisions, StoreSnapshot};
use crate::watches::{Checkout, Taken, Watches};

/// The longest a call waits for its barrier and catch-up together (ADR 0006 §4).
pub const FRESHNESS_BOUND: Duration = Duration::from_secs(2);

/// `cx` with its deadline no later than [`FRESHNESS_BOUND`] from now.
fn bounded(cx: &RequestContext) -> RequestContext {
    let bound = std::time::Instant::now() + FRESHNESS_BOUND;
    let mut bounded = cx.clone();
    bounded.deadline = Some(cx.deadline.map_or(bound, |deadline| deadline.min(bound)));
    bounded
}

/// What a whole walk tells the watch: its rules, and the repository state files it read.
type FullWalk = (WatchRules, Vec<StateFile>);

/// A workspace's files that no rules index, as its last walks listed them.
#[derive(Default)]
struct Uncovered {
    /// Each language and lowercase extension met, with why its files are not indexed and
    /// how many of `files` it holds.
    kinds: Vec<UncoveredKind>,
    /// Each such file, with its index in `kinds`.
    files: BTreeMap<WorkspacePath, usize>,
}

struct UncoveredKind {
    language: LanguageId,
    extension: String,
    reason: String,
    count: u64,
}

impl Uncovered {
    fn insert(&mut self, path: WorkspacePath, kind: usize) {
        self.kinds[kind].count += 1;
        if let Some(was) = self.files.insert(path, kind) {
            self.kinds[was].count -= 1;
        }
    }

    fn remove(&mut self, path: &WorkspacePath) {
        if let Some(was) = self.files.remove(path) {
            self.kinds[was].count -= 1;
        }
    }
}

/// What a pass's walk listed, with the settings it listed under: a base built from Git's
/// trees must list the same.
#[derive(Clone, Copy)]
struct Walk<'a> {
    summary: &'a WalkSummary,
    settings: &'a WalkSettings,
}

/// Changes to how a pass assigns files to bases. Part of every base key, so a build that
/// assigns them differently never reuses an older build's bases.
const INDEXER_VERSION: u32 = 1;

/// How often a waiter checks whether its request was cancelled.
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Most live workspaces of a repository whose bases a pass considers.
const SIBLING_LIMIT: u32 = 64;

/// What the indexer is composed of.
pub struct IndexerParts {
    pub walker: Arc<dyn TreeWalker>,
    pub reader: Arc<dyn SourceReader>,
    pub settings: Arc<dyn SettingsReader>,
    pub extractor: Arc<dyn FactExtractor>,
    pub facts: Arc<dyn FactStore>,
    pub views: Arc<dyn ViewStore>,
    pub hashes: Arc<dyn HashCacheStore>,
    pub registry: Arc<dyn RegistryStore>,
    pub symbols: Arc<dyn SymbolIndex>,
    pub plugins: Vec<Arc<dyn LanguagePlugin>>,
    pub clock: Arc<dyn Clock>,
    /// Watches each open checkout ([`Watches`]).
    pub watcher: Arc<dyn ChangeWatcher>,
}

#[derive(Clone, Debug)]
pub struct IndexerOptions {
    /// Files extracted at once across every pass.
    pub extraction_slots: usize,
    /// Most bytes of read files a pass keeps for extraction, so a file read to learn its
    /// content is not read again. Beyond it, files are read again when they are extracted.
    pub held_bytes: usize,
    /// How old a fact record or base must be before a sweep may delete it unreferenced, so
    /// what a running pass has written but not yet published is kept. Longer than a pass.
    pub sweep_grace: Duration,
}

impl Default for IndexerOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            extraction_slots: (cores / 2).max(1),
            held_bytes: 256 << 20,
            sweep_grace: Duration::from_secs(60 * 60),
        }
    }
}

pub struct Indexer {
    parts: IndexerParts,
    options: IndexerOptions,
    passes: Mutex<HashMap<WorkspaceId, Slot>>,
    /// One lock per base being built, so a base is built once.
    building: Mutex<HashMap<BaseMapKey, Arc<Mutex<()>>>>,
    /// Facts that could not be extracted or stored, so a pass does not try them again in this
    /// process. Equal keys mean equal bytes under equal rules, so trying again changes nothing.
    unextractable: Mutex<HashSet<FactKey>>,
    /// Per workspace, the files of its last pass that a plugin owns but whose rules it has
    /// none of or cannot use, as one gap per language and extension.
    uncovered: Mutex<HashMap<WorkspaceId, Uncovered>>,
    slots: Slots,
    stop: Arc<Stop>,
    /// The base key's share of what assigns files: the plugins, their rules and exclusions.
    /// Derived at the first pass, so building the indexer asks nothing of the extractor.
    assignment: OnceLock<[u8; 32]>,
    /// Whose structural rules can be used, derived when first asked like `assignment`.
    rules: OnceLock<RuleSupport>,
    /// The revisions readers hold, which no pass collects.
    revisions: Arc<Revisions>,
    /// The watch of every open checkout.
    watches: Watches,
    /// Where pass starts and ends go.
    changes: Notifier,
}

/// A snapshot for the first page of a checkout-scoped read, with what keeps it from the
/// promise of ADR 0006 §1, if anything.
pub struct Current {
    pub snapshot: StoreSnapshot,
    pub gaps: Vec<CoverageGap>,
}

/// Which plugins' structural rules the extractor can use.
#[derive(Clone, Debug, Default)]
pub struct RuleSupport {
    /// Per plugin, in composition order: available when the rules of at least one of its
    /// dialects can be used.
    pub languages: Vec<(LanguageId, Availability)>,
}

/// Where draining a retired workspace stands after one step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drain {
    /// Nothing is left: the record can be pruned.
    Done,
    /// More is left for another step.
    More,
    /// It was reopened, so it is live and keeps what it has.
    Live,
}

#[derive(Default)]
struct Slot {
    running: bool,
    /// The change sequence the running pass took, once it has.
    capture: Option<u64>,
    /// Whoever waits for the pass that is running.
    current: Option<Arc<Waiters>>,
    /// The next pass, with whoever waits for it.
    next: Option<Arc<Waiters>>,
    /// The record the next pass indexes: the latest a request named.
    record: Option<WorkspaceRecord>,
    last: Option<Result<IndexReport, DomainError>>,
    /// The running pass's progress, from when it began.
    progress: Option<Arc<Progress>>,
    /// When the pass that runs next was first asked for.
    asked: Option<Instant>,
}

/// A running pass's progress, written by the pass's own thread and read by status.
struct Progress {
    started: Instant,
    phase: AtomicU8,
    full: AtomicBool,
    walked: AtomicU64,
    read: AtomicU64,
    extracted: AtomicU64,
}

impl Progress {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            phase: AtomicU8::new(PassPhase::Walking as u8),
            full: AtomicBool::new(false),
            walked: AtomicU64::new(0),
            read: AtomicU64::new(0),
            extracted: AtomicU64::new(0),
        }
    }

    fn report(&self) -> PassProgress {
        const PHASES: [PassPhase; 6] = [
            PassPhase::Waiting,
            PassPhase::Walking,
            PassPhase::Reading,
            PassPhase::Publishing,
            PassPhase::Extracting,
            PassPhase::Posting,
        ];
        PassProgress {
            phase: PHASES
                .get(usize::from(self.phase.load(Ordering::Relaxed)))
                .copied()
                .unwrap_or(PassPhase::Walking),
            full: self.full.load(Ordering::Relaxed),
            elapsed: self.started.elapsed(),
            walked: self.walked.load(Ordering::Relaxed),
            read: self.read.load(Ordering::Relaxed),
            extracted: self.extracted.load(Ordering::Relaxed),
        }
    }
}

thread_local! {
    /// The running pass's progress, on the pass's own thread.
    static PASS_PROGRESS: std::cell::RefCell<Option<Arc<Progress>>> =
        const { std::cell::RefCell::new(None) };
}

/// Records progress of the pass running on this thread, if one is.
fn progress(record: impl FnOnce(&Progress)) {
    PASS_PROGRESS.with(|progress| {
        if let Some(progress) = progress.borrow().as_ref() {
            record(progress);
        }
    });
}

fn phase(phase: PassPhase) {
    progress(|p| p.phase.store(phase as u8, Ordering::Relaxed));
}

/// Sets the progress the pass on this thread records into.
struct ProgressGuard;

impl ProgressGuard {
    fn set(progress: Arc<Progress>) -> Self {
        PASS_PROGRESS.with(|current| *current.borrow_mut() = Some(progress));
        Self
    }
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        PASS_PROGRESS.with(|current| *current.borrow_mut() = None);
    }
}

#[derive(Default)]
struct Waiters {
    result: Mutex<Option<Result<IndexReport, DomainError>>>,
    done: Condvar,
    /// Someone asked for the whole root to be walked.
    full: AtomicBool,
    /// A call waits for this pass, so its extraction goes first.
    interactive: Arc<AtomicBool>,
}

impl Indexer {
    pub fn new(parts: IndexerParts, options: IndexerOptions) -> Arc<Self> {
        Arc::new_cyclic(|this: &std::sync::Weak<Indexer>| {
            let this = this.clone();
            let watches = Watches::new(
                parts.watcher.clone(),
                parts.reader.clone(),
                Box::new(move |workspace| {
                    if let Some(indexer) = this.upgrade() {
                        indexer.due(workspace);
                    }
                }),
            );
            Self {
                slots: Slots::new(options.extraction_slots.max(1)),
                parts,
                options,
                passes: Mutex::default(),
                building: Mutex::default(),
                unextractable: Mutex::default(),
                uncovered: Mutex::default(),
                stop: Arc::new(Stop::default()),
                assignment: OnceLock::new(),
                rules: OnceLock::new(),
                revisions: Arc::default(),
                watches,
                changes: Notifier::default(),
            }
        })
    }

    /// Watches `record`'s checkout for one more attached client, starting the watch when it
    /// is the first, before any pass of it begins its capture.
    pub fn watch(&self, cx: &RequestContext, record: &WorkspaceRecord) {
        let walk = self
            .parts
            .settings
            .read(cx, &record.root)
            .map(|settings| settings.walk)
            .unwrap_or_default();
        self.watches.attach(record, self.watch_rules(walk, None));
    }

    /// Releases one attached client's share of the workspace's watch.
    pub fn unwatch(&self, workspace: WorkspaceId) {
        self.watches.detach(workspace);
    }

    /// Why the workspace's checkout is not watched: `None` while it is.
    pub fn unwatched(&self, workspace: WorkspaceId) -> Option<Unwatched> {
        match self.watches.get(workspace) {
            Some(checkout) => checkout.unwatched(),
            None => Some(Unwatched::NotOpen),
        }
    }

    /// What a semantic view on the workspace's own checkout asks about the disk (ADR 0003
    /// §4): the watch's [`CheckoutActivity`](crosscut_contracts::semantic::CheckoutActivity).
    /// `None` while no client has the checkout open.
    pub fn activity(
        &self,
        workspace: WorkspaceId,
    ) -> Option<Arc<dyn crosscut_contracts::semantic::CheckoutActivity>> {
        self.watches
            .get(workspace)
            .map(|checkout| checkout.activity())
    }

    /// Keeps a cursor's revision for its grace period ([`Revisions::keep_cursor`]).
    pub fn keep_cursor(&self, revision: WorkspaceRevision) {
        self.revisions.keep_cursor(revision, self.parts.clock.now());
    }

    /// How many revisions of the workspace readers and cursors hold.
    pub fn held(&self, workspace: WorkspaceId) -> (usize, usize) {
        self.revisions.held(workspace)
    }

    /// The rules the watch classifies changes by: the walk's own, from the last full walk.
    /// The plugins' semantic inputs and generated roots join them with the semantic
    /// service, which discovers them; until then they are empty, so a change to a file only
    /// a backend reads does not count.
    fn watch_rules(
        &self,
        walk: crosscut_contracts::settings::WalkSettings,
        summary: Option<&WalkSummary>,
    ) -> WatchRules {
        let (nested, skipped) = summary.map_or_else(Default::default, |summary| {
            let nested = summary
                .checkouts
                .iter()
                .filter_map(|checkout| checkout.relative_root.clone())
                .collect();
            (nested, summary.skipped.clone())
        });
        WatchRules {
            plugins: self.parts.plugins.clone(),
            walk,
            inputs: Vec::new(),
            generated_roots: Vec::new(),
            nested,
            skipped,
        }
    }

    /// The debounce of `workspace`'s watch expired: a background pass, if it has work.
    fn due(self: &Arc<Self>, workspace: WorkspaceId) {
        let Some(checkout) = self.watches.get(workspace) else {
            return;
        };
        // A branch switch counts its files and moves `HEAD`: learning the move here makes
        // the background pass a full one that chooses the base again.
        self.watches.check_state(&checkout);
        if checkout.has_work() {
            self.join(checkout.record().clone(), false, false);
        }
    }

    /// A held snapshot for the first page of a checkout-scoped read that reflects every
    /// change completed before the call (ADR 0006 §1), or the latest with the gap that
    /// says why not. Waits for a barrier and any catch-up within the call's deadline and
    /// [`FRESHNESS_BOUND`]. A call cancelled meanwhile fails as cancelled.
    pub fn current(
        self: &Arc<Self>,
        cx: &RequestContext,
        record: WorkspaceRecord,
    ) -> Result<Current, DomainError> {
        let bounded = bounded(cx);
        let mut gaps = Vec::new();
        match self.watches.get(record.id) {
            None => gaps.push(unwatched_gap(&Unwatched::NotOpen, &record.root)),
            Some(checkout) => {
                if let Some(gap) = self.settle(cx, &bounded, &record, &checkout)? {
                    gaps.push(gap);
                }
            }
        }
        let snapshot = self.snapshot(cx, record, None)?;
        Ok(Current { snapshot, gaps })
    }

    /// The barrier, the state check and the catch-up of [`current`](Self::current).
    fn settle(
        self: &Arc<Self>,
        cx: &RequestContext,
        bounded: &RequestContext,
        record: &WorkspaceRecord,
        checkout: &Arc<Checkout>,
    ) -> Result<Option<CoverageGap>, DomainError> {
        if let Some(why) = checkout.unwatched() {
            return Ok(Some(unwatched_gap(&why, &record.root)));
        }
        match checkout.barrier(bounded) {
            // An overflow resolved the barrier into a rescan, which the catch-up runs.
            Ok(()) | Err(BarrierError::Lost) => {}
            Err(BarrierError::Timeout) => {
                return Ok(Some(changed_gap(
                    "the checkout's watch did not confirm its changes within a second, so \
                     the answer may be older than one; a rescan is pending",
                )));
            }
            Err(BarrierError::Unwatched(why)) => {
                return Ok(Some(unwatched_gap(&why, &record.root)));
            }
            Err(BarrierError::Interrupted(why)) => {
                cx.check()?;
                let _ = why;
                return Ok(Some(changed_gap(
                    "the checkout's watch did not confirm its changes within the call's bound",
                )));
            }
        }
        self.watches.check_state(checkout);
        let target = checkout.sequence();
        if checkout.reached(target) {
            return Ok(None);
        }
        match self.catch_up(bounded, record, checkout, target) {
            Ok(()) => Ok(None),
            Err(error) => {
                cx.check()?;
                Ok(Some(changed_gap(&match error {
                    DomainError::Cancelled | DomainError::DeadlineExceeded => format!(
                        "the pass catching up with the checkout's changes did not finish \
                         within {} s; it continues in the background",
                        FRESHNESS_BOUND.as_secs()
                    ),
                    other => {
                        format!("the pass catching up with the checkout's changes failed: {other}")
                    }
                })))
            }
        }
    }

    /// Brings the index up to files Crosscut just wrote (ADR 0006 §5): counts `paths` on the
    /// checkout's watch, then waits, under `cx` alone, for an interactive pass that read them,
    /// a path pass unless something else made a full one due. A checkout no client watches
    /// gets a full pass. Returns the latest revision after it.
    pub fn wrote(
        self: &Arc<Self>,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        paths: Vec<WorkspacePath>,
    ) -> Result<Option<WorkspaceRevision>, DomainError> {
        match self.watches.get(record.id) {
            Some(checkout) => {
                checkout.written(paths);
                let target = checkout.sequence();
                self.catch_up(cx, record, &checkout, target)?;
            }
            None => {
                self.index(cx, record.clone())?;
            }
        }
        Ok(self.parts.views.latest(cx, record.id)?.map(|r| r.revision))
    }

    /// Waits for a pass whose capture began at or after `target`: the running one if it
    /// has, else the next, which this asks for under the interactive class.
    fn catch_up(
        self: &Arc<Self>,
        bounded: &RequestContext,
        record: &WorkspaceRecord,
        checkout: &Checkout,
        target: u64,
    ) -> Result<(), DomainError> {
        while !checkout.reached(target) {
            // Released meanwhile, passes no longer advance this watch's watermark.
            if !self
                .watches
                .get(record.id)
                .is_some_and(|live| std::ptr::eq(&*live, checkout))
            {
                return Err(DomainError::Internal(
                    "the checkout's watch was released during the call".into(),
                ));
            }
            let waiters = {
                let passes = lock(&self.passes);
                passes.get(&record.id).and_then(|slot| {
                    let current = slot.current.clone()?;
                    // A running pass that has not taken its capture yet will take it after
                    // the target.
                    slot.capture
                        .is_none_or(|capture| capture >= target)
                        .then_some(current)
                })
            };
            let waiters = match waiters {
                Some(waiters) => {
                    waiters.interactive.store(true, Ordering::Relaxed);
                    waiters
                }
                None => self.join(record.clone(), false, true),
            };
            self.wait(bounded, &waiters)?;
        }
        Ok(())
    }

    /// Holds a revision of `record`'s workspace for a reader until the snapshot is dropped:
    /// `at`, or else the latest, after waiting for a pass when the workspace has none yet. A
    /// revision `at` that may have been collected is refused as
    /// [`DomainError::RevisionExpired`]. The caller has validated `record` and that `at` is
    /// one of its revisions.
    pub fn snapshot(
        self: &Arc<Self>,
        cx: &RequestContext,
        record: WorkspaceRecord,
        at: Option<WorkspaceRevision>,
    ) -> Result<StoreSnapshot, DomainError> {
        let mut waited = false;
        loop {
            let Some(latest) = self.parts.views.latest(cx, record.id)? else {
                if waited {
                    return Err(DomainError::Internal(
                        "the index pass published no revision".into(),
                    ));
                }
                self.indexed(cx, record.clone())?;
                waited = true;
                continue;
            };
            let wanted = at.unwrap_or(latest.revision);
            match self.revisions.hold(wanted, latest.revision.sequence) {
                Some(hold) => {
                    let base = self.parts.views.revision_base(cx, hold.revision())?;
                    return Ok(StoreSnapshot::new(
                        hold,
                        base,
                        record.root.clone(),
                        self.parts.views.clone(),
                        self.parts.reader.clone(),
                    ));
                }
                None if at.is_some() => {
                    return Err(DomainError::RevisionExpired {
                        requested: wanted,
                        current: latest.revision,
                    });
                }
                // A pass published and collected after `latest` was read: read it again.
                None => {}
            }
        }
    }

    /// What the indexer was composed of, for reads beside its passes.
    pub(crate) fn parts(&self) -> &IndexerParts {
        &self.parts
    }

    /// Which plugins' structural rules can be used. Waits for the extractor the first time.
    pub fn rules(&self) -> &RuleSupport {
        self.rules.get_or_init(|| rule_support(&self.parts))
    }

    /// The files of the workspace's last pass that no rules index: owned by a plugin with no
    /// rules for them, or with rules that cannot be used, one gap per language and extension.
    /// They have no facts, so the store's gap list does not hold them. `None` until a pass of
    /// the workspace ends in this process.
    pub fn uncovered(&self, workspace: WorkspaceId) -> Option<Vec<CoverageGap>> {
        let uncovered = lock(&self.uncovered);
        let tally = uncovered.get(&workspace)?;
        let gaps = tally
            .kinds
            .iter()
            .filter(|kind| kind.count > 0)
            .map(|kind| {
                let named = self
                    .parts
                    .plugins
                    .iter()
                    .find(|plugin| plugin.id() == kind.language)
                    .map_or_else(|| kind.language.0.clone(), |plugin| plugin.display_name());
                let count = kind.count;
                let files = if kind.extension.is_empty() {
                    format!("{count} {named} files without an extension")
                } else {
                    format!("{count} {named} files ending .{}", kind.extension)
                };
                CoverageGap {
                    reason: GapReason::Other,
                    path: None,
                    detail: format!("{files} are not indexed: {}", kind.reason),
                }
            })
            .collect();
        Some(gaps)
    }

    /// Starts a pass of `workspace` that walks the whole root, unless one is already
    /// waiting to start, and returns without waiting for it.
    pub fn request(self: &Arc<Self>, workspace: WorkspaceRecord) {
        self.join(workspace, true, false);
    }

    /// Runs a pass of `workspace` that starts after this call, and waits for it. Cancelling
    /// `cx` stops the wait, not the pass.
    pub fn index(
        self: &Arc<Self>,
        cx: &RequestContext,
        workspace: WorkspaceRecord,
    ) -> Result<IndexReport, DomainError> {
        let waiters = self.join(workspace, true, true);
        self.wait(cx, &waiters)
    }

    /// [`index`](Self::index), waiting at most [`FRESHNESS_BOUND`] within the call's own
    /// deadline: `Ok(false)` when the pass was still running then, which goes on in the
    /// background. A call cancelled meanwhile fails as cancelled.
    pub fn index_within_bound(
        self: &Arc<Self>,
        cx: &RequestContext,
        workspace: WorkspaceRecord,
    ) -> Result<bool, DomainError> {
        match self.index(&bounded(cx), workspace) {
            Ok(_) => Ok(true),
            Err(DomainError::Cancelled | DomainError::DeadlineExceeded) => {
                cx.check()?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Waits for a pass of `workspace`: the one running, else the one waiting to run, else a
    /// new one. What a reader that needs some revision, not the newest edits, waits for.
    pub fn indexed(
        self: &Arc<Self>,
        cx: &RequestContext,
        workspace: WorkspaceRecord,
    ) -> Result<IndexReport, DomainError> {
        let pending = lock(&self.passes)
            .get(&workspace.id)
            .and_then(|slot| slot.current.clone().or_else(|| slot.next.clone()));
        let waiters = match pending {
            Some(waiters) => waiters,
            None => self.join(workspace, true, true),
        };
        self.wait(cx, &waiters)
    }

    fn wait(&self, cx: &RequestContext, waiters: &Waiters) -> Result<IndexReport, DomainError> {
        let mut result = lock(&waiters.result);
        loop {
            if let Some(result) = result.as_ref() {
                return result.clone();
            }
            if let Some(interruption) = cx.interruption() {
                return Err(interruption.into());
            }
            result = waiters
                .done
                .wait_timeout(result, WAIT_SLICE)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Where the workspace's indexing stands: one map lookup, the latest revision and its
    /// totals, which are bounded by [`BATCH_LIMIT`] probes. A pass that publishes collects
    /// the revision before it, so totals asked of a revision that was just replaced are asked
    /// again of the new one.
    pub fn status(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<IndexStatus, DomainError> {
        self.status_of(cx, workspace, true)
    }

    /// The pass state and latest revision alone, without the totals: one map lookup and one
    /// store read, for a listing of many workspaces.
    pub fn pass_state(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<IndexStatus, DomainError> {
        self.status_of(cx, workspace, false)
    }

    fn status_of(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        totals: bool,
    ) -> Result<IndexStatus, DomainError> {
        let (running, last, progress) = lock(&self.passes)
            .get(&workspace)
            .map(|slot| {
                let progress = match (&slot.progress, slot.asked) {
                    (Some(progress), _) => Some(progress.report()),
                    (None, Some(asked)) if slot.running => Some(PassProgress {
                        phase: PassPhase::Waiting,
                        full: false,
                        elapsed: asked.elapsed(),
                        walked: 0,
                        read: 0,
                        extracted: 0,
                    }),
                    _ => None,
                };
                (slot.running, slot.last.clone(), progress)
            })
            .unwrap_or_default();
        let mut revision = self.parts.views.latest(cx, workspace)?.map(|r| r.revision);
        let counts = loop {
            let Some(asked) = revision.filter(|_| totals) else {
                break None;
            };
            match self.parts.symbols.counts(cx, asked) {
                Ok(counts) => break Some(counts),
                Err(error) => {
                    let now = self.parts.views.latest(cx, workspace)?.map(|r| r.revision);
                    if now == revision {
                        return Err(error.into());
                    }
                    revision = now;
                }
            }
        };
        Ok(IndexStatus {
            running,
            last,
            revision,
            counts,
            unwatched: self.unwatched(workspace).map(|why| why.to_string()),
            progress,
        })
    }

    /// Sends each pass's start and end to `sink`.
    pub fn notify_to(&self, sink: Arc<dyn ChangeSink>) {
        self.changes.set(sink);
    }

    /// Stops every pass at its next check. Later requests fail as cancelled.
    pub fn stop(&self) {
        self.stop.0.store(true, Ordering::Relaxed);
    }

    /// One bounded step of deleting what the store keeps for a retired workspace: its
    /// revisions with their overlay and postings, then its stat records, at most `limit`
    /// of each ([`ViewStore::forget_workspace`], [`HashCacheStore::forget_workspace`]).
    /// Repeat until it is [`Drain::Done`], after which the record can be pruned.
    pub fn drain(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> Result<Drain, DomainError> {
        // Both refuse a live workspace this way, but a constraint can fail for another reason:
        // only a record that is live now was reopened.
        let live = |error: StoreError| {
            if !matches!(error, StoreError::Constraint(_)) {
                return Err(DomainError::from(error));
            }
            let record = self
                .parts
                .registry
                .view(cx, move |registry| registry.workspace(workspace))?;
            match record {
                Some(record) if record.is_live() => Ok(Drain::Live),
                _ => Err(DomainError::from(error)),
            }
        };
        match self.parts.views.forget_workspace(cx, workspace, limit) {
            Ok(true) => {}
            Ok(false) => return Ok(Drain::More),
            Err(error) => return live(error),
        }
        match self.parts.hashes.forget_workspace(cx, workspace, limit) {
            Ok(true) => Ok(Drain::Done),
            Ok(false) => Ok(Drain::More),
            Err(error) => live(error),
        }
    }

    /// Drops what this process keeps for a workspace whose record was pruned.
    pub fn forget(&self, workspace: WorkspaceId) {
        lock(&self.passes).remove(&workspace);
        lock(&self.uncovered).remove(&workspace);
        self.revisions.forget(workspace);
    }

    /// One bounded step of the fact sweep: examines up to `limit` records after `after` and
    /// deletes those no file map refers to, older than [`IndexerOptions::sweep_grace`]
    /// ([`FactStore::collect_unreferenced`]).
    pub fn sweep_facts(
        &self,
        cx: &RequestContext,
        after: Option<SweepCursor>,
        limit: u32,
    ) -> Result<Sweep, DomainError> {
        let before = self.grace_cutoff();
        Ok(self
            .parts
            .facts
            .collect_unreferenced(cx, before, after, limit)?)
    }

    /// One bounded step of the base sweep: deletes up to `limit` entries of bases no revision
    /// refers to, older than [`IndexerOptions::sweep_grace`] ([`ViewStore::collect_bases`]).
    /// `true` when none are left.
    pub fn sweep_bases(&self, cx: &RequestContext, limit: u32) -> Result<bool, DomainError> {
        let before = self.grace_cutoff();
        Ok(self.parts.views.collect_bases(cx, before, limit)?)
    }

    fn grace_cutoff(&self) -> Timestamp {
        let grace = u64::try_from(self.options.sweep_grace.as_millis()).unwrap_or(u64::MAX);
        Timestamp(self.parts.clock.now().0.saturating_sub(grace))
    }

    /// Joins the next pass of `workspace`, asking it to walk the whole root if `full` and to
    /// extract first if `interactive`, and starts it if no pass is running.
    fn join(
        self: &Arc<Self>,
        workspace: WorkspaceRecord,
        full: bool,
        interactive: bool,
    ) -> Arc<Waiters> {
        let id = workspace.id;
        let mut passes = lock(&self.passes);
        let slot = passes.entry(id).or_default();
        slot.record = Some(workspace);
        slot.asked.get_or_insert_with(Instant::now);
        let waiters = slot.next.get_or_insert_with(Arc::default).clone();
        if full {
            waiters.full.store(true, Ordering::Relaxed);
        }
        if interactive {
            waiters.interactive.store(true, Ordering::Relaxed);
        }
        if !slot.running {
            slot.running = true;
            self.changes.send(Change::Index {
                workspace: id,
                running: true,
                revision: None,
            });
            let indexer = self.clone();
            let spawned = std::thread::Builder::new()
                .name("crosscut-index".into())
                .spawn(move || indexer.run(id));
            if let Err(error) = spawned {
                slot.running = false;
                let failed = Err(DomainError::Internal(format!(
                    "cannot start an index pass: {error}"
                )));
                slot.next = None;
                slot.last = Some(failed.clone());
                *lock(&waiters.result) = Some(failed);
            }
        }
        waiters
    }

    /// Runs passes of one workspace while requests keep arriving.
    fn run(&self, id: WorkspaceId) {
        loop {
            let (waiters, record) = {
                let mut passes = lock(&self.passes);
                let slot = passes.entry(id).or_default();
                match (slot.next.take(), slot.record.clone()) {
                    (Some(waiters), Some(record)) => {
                        slot.current = Some(waiters.clone());
                        slot.progress = Some(Arc::new(Progress::new()));
                        slot.asked = None;
                        (waiters, record)
                    }
                    _ => {
                        slot.running = false;
                        return;
                    }
                }
            };
            // A panic fails this pass, not the workspace's later ones.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.pass(&record, &waiters)
            }))
            .unwrap_or_else(|panic| {
                Err(DomainError::Internal(format!(
                    "the index pass panicked: {}",
                    panic_message(&*panic)
                )))
            });
            {
                let mut passes = lock(&self.passes);
                let slot = passes.entry(id).or_default();
                slot.last = Some(result.clone());
                slot.current = None;
                slot.capture = None;
                slot.progress = None;
                self.changes.send(Change::Index {
                    workspace: id,
                    running: slot.next.is_some(),
                    revision: result.as_ref().ok().and_then(|report| report.revision),
                });
            }
            *lock(&waiters.result) = Some(result);
            waiters.done.notify_all();
        }
    }

    fn context(&self, record: &WorkspaceRecord) -> RequestContext {
        let mut cx = RequestContext::background().for_repository(record.repository);
        cx.cancel = self.stop.clone();
        cx
    }

    /// One pass of `record`: takes what its watch counted, then walks the paths that
    /// changed or the whole root, and moves the watermark when it completes.
    fn pass(
        &self,
        record: &WorkspaceRecord,
        waiters: &Waiters,
    ) -> Result<IndexReport, DomainError> {
        let cx = self.context(record);
        let checkout = self.watches.get(record.id);
        let taken = checkout.as_ref().map(|checkout| {
            let taken = checkout.take();
            if let Some(slot) = lock(&self.passes).get_mut(&record.id) {
                slot.capture = Some(taken.sequence);
            }
            taken
        });
        let class = ClassGuard::set(waiters.interactive.clone());
        let tracked = lock(&self.passes)
            .get(&record.id)
            .and_then(|slot| slot.progress.clone())
            .map(ProgressGuard::set);
        let result = self.run_pass(
            &cx,
            record,
            waiters.full.load(Ordering::Relaxed),
            taken.as_ref(),
        );
        drop(tracked);
        drop(class);
        if let (Some(checkout), Some(taken)) = (checkout, taken) {
            match &result {
                Ok((report, full)) => checkout.complete(&taken, report.revision, full.clone()),
                Err(_) => checkout.restore(taken),
            }
        }
        result.map(|(report, _)| report)
    }

    /// Chooses the kind of pass and runs it. Returns what a whole walk found for the watch.
    fn run_pass(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        full: bool,
        taken: Option<&Taken>,
    ) -> Result<(IndexReport, Option<FullWalk>), DomainError> {
        let previous = self.parts.views.latest(cx, record.id)?;
        if let (false, Some(taken), Some(previous)) = (full, taken, previous)
            && !taken.full()
        {
            let mut report = IndexReport::default();
            if taken.paths.is_empty()
                || self.path_pass(cx, record, previous, &taken.paths, &mut report)?
            {
                if report.revision.is_none() {
                    report.revision = Some(previous.revision);
                    report.base = previous.base;
                    report.files = previous.files;
                    report.overlay_len = previous.overlay_len;
                }
                return Ok((report, None));
            }
        }
        let rechoose = taken.is_some_and(|taken| taken.head_moved);
        self.full_pass(cx, record, rechoose)
    }

    /// A pass that walks the whole root. `rechoose` when `HEAD`'s tree may have moved, so the
    /// base is chosen again rather than amended.
    fn full_pass(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        rechoose: bool,
    ) -> Result<(IndexReport, Option<FullWalk>), DomainError> {
        let cx = cx.clone();
        let mut report = IndexReport::default();
        let p = &self.parts;

        // 1. Settings, then the walk. A wrong file fails the pass, so the previous revision
        // keeps serving and status reports why.
        progress(|p| p.full.store(true, Ordering::Relaxed));
        let settings = p.settings.read(&cx, &record.root)?;
        self.check_settings(&settings)?;
        let mut walked = Vec::new();
        let summary = p.walker.walk(
            &cx,
            &record.root,
            Selection {
                plugins: &p.plugins,
                settings: &settings.walk,
            },
            &mut |event| match event {
                WalkEvent::File(file) => walked.push(file),
                WalkEvent::Gap(_) => report.gaps += 1,
            },
        )?;
        walked.sort_by(|a, b| a.path.cmp(&b.path));
        progress(|p| p.walked.store(walked.len() as u64, Ordering::Relaxed));
        phase(PassPhase::Reading);
        self.record_nested(&cx, record, &summary)?;

        self.tally_uncovered(record.id, &walked);

        // 2. Content.
        let mut held = Held::new(self.options.held_bytes);
        let mut stats = Vec::new();
        let entries = self.learn(&cx, record, &walked, &mut held, &mut stats, &mut report)?;

        // 3. Publish.
        let previous = p.views.latest(&cx, record.id)?;
        let published = self.publish(
            &cx,
            record,
            Walk {
                summary: &summary,
                settings: &settings.walk,
            },
            previous,
            &entries,
            rechoose,
            &mut report,
        )?;
        report.revision = Some(published.revision);
        report.base = published.base;
        report.files = published.files;
        report.overlay_len = published.overlay_len;

        // 4. Facts for every extracted file of the view.
        let before = previous.filter(|_| report.published).map(|r| r.revision);
        for chunk in entries.chunks(PAGE_LIMIT as usize) {
            let wanted: Vec<Wanted> = chunk
                .iter()
                .filter_map(|entry| {
                    Some(Wanted {
                        key: entry.fact_key()?,
                        path: entry.path.clone(),
                        source: Source::Disk(absolute(&record.root, &entry.path)),
                    })
                })
                .collect();
            self.ensure_facts(&cx, wanted, &mut held, before, &mut report)?;
        }

        // 5. Post, record stats, collect.
        if let Some(base) = published.base {
            self.post(&cx, IndexTarget::Base(base))?;
        }
        self.post(&cx, IndexTarget::Overlay(record.id))?;
        for chunk in stats.chunks(BATCH_LIMIT) {
            p.hashes
                .record_stats(&cx, record.id, chunk.to_vec(), Vec::new())?;
        }
        if report.published {
            let removed = self.removed_since(&cx, previous, &entries)?;
            for chunk in removed.chunks(BATCH_LIMIT) {
                p.hashes
                    .record_stats(&cx, record.id, Vec::new(), chunk.to_vec())?;
            }
            self.collect(&cx, record.id, published.revision.sequence)?;
        }
        let rules = self.watch_rules(settings.walk.clone(), Some(&summary));
        let state = summary
            .checkouts
            .iter()
            .filter_map(|checkout| checkout.git.as_ref())
            .flat_map(|git| git.state.iter().cloned())
            .collect();
        Ok((report, Some((rules, state))))
    }

    /// Collects every revision of the workspace that is neither held nor `newest`.
    fn collect(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        newest: u64,
    ) -> Result<(), DomainError> {
        let Some(keep) = self
            .revisions
            .keep(workspace, newest, self.parts.clock.now())
        else {
            return Ok(());
        };
        while !self
            .parts
            .views
            .collect_revisions(cx, workspace, &keep, PAGE_LIMIT)?
        {}
        Ok(())
    }

    /// Learns each walked file's content: from the stat cache when its stat is unchanged,
    /// otherwise by reading and hashing it, recording the new stat in `stats`.
    fn learn(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        walked: &[WalkedFile],
        held: &mut Held,
        stats: &mut Vec<StatRecord>,
        report: &mut IndexReport,
    ) -> Result<Vec<FileEntry>, DomainError> {
        let p = &self.parts;
        let mut entries = Vec::with_capacity(walked.len());
        for chunk in walked.chunks(PAGE_LIMIT as usize) {
            let paths: Vec<WorkspacePath> = chunk.iter().map(|f| f.path.clone()).collect();
            let cached = p.hashes.stats(cx, record.id, &paths)?;
            for (file, cached) in chunk.iter().zip(cached) {
                let extraction = self.profile(file.language.as_ref(), &file.path);
                let (content, size) = match cached {
                    Some(stat) if stat.proves(&file.stat) => (stat.content, stat.size),
                    _ => match p.reader.read(cx, &absolute(&record.root, &file.path)) {
                        Ok(Some(read)) => {
                            report.hashed += 1;
                            stats.push(StatRecord {
                                path: file.path.clone(),
                                size: read.stat.size,
                                modified_ticks: read.stat.modified_ticks,
                                changed_ticks: read.stat.changed_ticks,
                                taken_ticks: read.stat_taken_ticks,
                                content: read.content,
                            });
                            let size = read.bytes.len() as u64;
                            if extraction.is_some() {
                                held.keep(read.content, read.bytes);
                            }
                            (read.content, size)
                        }
                        // Deleted since the walk: absent, like any deleted file.
                        Ok(None) => continue,
                        Err(ProbeError::Interrupted(why)) => return Err(why.into()),
                        Err(_) => {
                            report.gaps += 1;
                            continue;
                        }
                    },
                };
                entries.push(FileEntry {
                    path: file.path.clone(),
                    content,
                    size,
                    extraction,
                });
                progress(|p| {
                    p.read.fetch_add(1, Ordering::Relaxed);
                });
            }
        }
        Ok(entries)
    }

    /// A pass of the paths the watch counted since the last pass: re-reads only them,
    /// amends the previous revision, and settles counted files outside the view by their
    /// stat records. `false` when the change is too large to amend, and a whole walk must
    /// run instead.
    fn path_pass(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        previous: PublishedRevision,
        paths: &[WorkspacePath],
        report: &mut IndexReport,
    ) -> Result<bool, DomainError> {
        let p = &self.parts;
        let settings = p.settings.read(cx, &record.root)?;
        self.check_settings(&settings)?;
        let mut walked = Vec::new();
        p.walker.walk_paths(
            cx,
            &record.root,
            Selection {
                plugins: &p.plugins,
                settings: &settings.walk,
            },
            paths,
            &mut |event| match event {
                WalkEvent::File(file) => walked.push(file),
                WalkEvent::Gap(_) => report.gaps += 1,
            },
        )?;
        walked.sort_by(|a, b| a.path.cmp(&b.path));
        walked.dedup_by(|a, b| a.path == b.path);
        progress(|p| p.walked.store(walked.len() as u64, Ordering::Relaxed));
        phase(PassPhase::Reading);
        if walked.len() > BATCH_LIMIT {
            return Ok(false);
        }

        // What the previous revision holds at and beneath each path.
        let mut old: BTreeMap<WorkspacePath, FileEntry> = BTreeMap::new();
        for path in paths {
            if let Some(entry) = p.views.entry(cx, previous.revision, path)? {
                old.insert(entry.path.clone(), entry);
            }
            let mut after: Option<WorkspacePath> = None;
            loop {
                let page = p.views.entries(
                    cx,
                    previous.revision,
                    Some(path),
                    after.as_ref(),
                    PAGE_LIMIT,
                )?;
                let full = page.len() == PAGE_LIMIT as usize;
                after = page.last().map(|entry| entry.path.clone());
                for entry in page {
                    old.insert(entry.path.clone(), entry);
                }
                if old.len() > BATCH_LIMIT {
                    return Ok(false);
                }
                if !full {
                    break;
                }
            }
        }

        let mut held = Held::new(self.options.held_bytes);
        let mut stats = Vec::new();
        let entries = self.learn(cx, record, &walked, &mut held, &mut stats, report)?;
        let new: BTreeMap<&WorkspacePath, &FileEntry> =
            entries.iter().map(|entry| (&entry.path, entry)).collect();
        let mut changes: Vec<FileChange> = Vec::new();
        let mut removed = Vec::new();
        for path in old.keys() {
            if !new.contains_key(path) {
                changes.push(FileChange::Remove(path.clone()));
                removed.push(path.clone());
            }
        }
        for (path, entry) in &new {
            if old.get(*path) != Some(*entry) {
                changes.push(FileChange::Upsert((*entry).clone()));
            }
        }
        changes.sort_by(|a, b| change_path(a).cmp(change_path(b)));

        // Counted files the view does not hold: their stat records settle equal bytes.
        let outside: Vec<WorkspacePath> = paths
            .iter()
            .filter(|path| !new.contains_key(path) && !old.contains_key(*path))
            .filter(|path| {
                p.reader
                    .stat(&absolute(&record.root, path))
                    .ok()
                    .flatten()
                    .is_some()
            })
            .cloned()
            .collect();
        for chunk in outside.chunks(PAGE_LIMIT as usize) {
            let cached = p.hashes.stats(cx, record.id, chunk)?;
            for (path, cached) in chunk.iter().zip(cached) {
                let at = absolute(&record.root, path);
                let Some(stat) = p.reader.stat(&at).ok().flatten() else {
                    continue;
                };
                if cached.as_ref().is_some_and(|cached| cached.proves(&stat)) {
                    continue;
                }
                match p.reader.read(cx, &at) {
                    Ok(Some(read)) => {
                        report.hashed += 1;
                        stats.push(StatRecord {
                            path: path.clone(),
                            size: read.stat.size,
                            modified_ticks: read.stat.modified_ticks,
                            changed_ticks: read.stat.changed_ticks,
                            taken_ticks: read.stat_taken_ticks,
                            content: read.content,
                        });
                    }
                    Ok(None) => {}
                    Err(ProbeError::Interrupted(why)) => return Err(why.into()),
                    Err(_) => report.gaps += 1,
                }
            }
        }

        if !changes.is_empty() {
            let sequence = (previous.revision.sequence + 1).max(p.clock.now().0);
            let amend = Publication {
                revision: WorkspaceRevision {
                    workspace_id: record.id,
                    sequence,
                },
                overlay: Overlay::Amend {
                    from: previous.revision.sequence,
                    changes,
                },
            };
            match p.views.publish(cx, amend) {
                Ok(()) => {}
                // The overlay would outgrow its bound: a whole walk chooses a base again.
                Err(StoreError::BatchTooLarge { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            let published = self.published(cx, record.id, report)?;
            report.revision = Some(published.revision);
            report.base = published.base;
            report.files = published.files;
            report.overlay_len = published.overlay_len;
            for chunk in entries.chunks(PAGE_LIMIT as usize) {
                let wanted: Vec<Wanted> = chunk
                    .iter()
                    .filter(|entry| old.get(&entry.path) != Some(*entry))
                    .filter_map(|entry| {
                        Some(Wanted {
                            key: entry.fact_key()?,
                            path: entry.path.clone(),
                            source: Source::Disk(absolute(&record.root, &entry.path)),
                        })
                    })
                    .collect();
                self.ensure_facts(cx, wanted, &mut held, Some(previous.revision), report)?;
            }
            self.post(cx, IndexTarget::Overlay(record.id))?;
        }
        for chunk in stats.chunks(BATCH_LIMIT) {
            p.hashes
                .record_stats(cx, record.id, chunk.to_vec(), Vec::new())?;
        }
        self.retally_uncovered(record.id, paths, &walked);
        if report.published {
            for chunk in removed.chunks(BATCH_LIMIT) {
                p.hashes
                    .record_stats(cx, record.id, Vec::new(), chunk.to_vec())?;
            }
            if let Some(revision) = report.revision {
                self.collect(cx, record.id, revision.sequence)?;
            }
        }
        Ok(true)
    }

    /// Refuses a settings file whose language tables name no plugin, or that their plugin
    /// finds wrong, naming every problem.
    fn check_settings(&self, settings: &ProjectSettings) -> Result<(), DomainError> {
        let mut problems = Vec::new();
        for (id, table) in &settings.languages {
            let at = format!("languages.{id}");
            match self.parts.plugins.iter().find(|plugin| plugin.id() == *id) {
                Some(plugin) => problems.extend(
                    plugin
                        .check_settings(table)
                        .into_iter()
                        .map(|problem| problem.under(&at).to_string()),
                ),
                None => {
                    let known: Vec<String> = self.parts.plugins.iter().map(|p| p.id().0).collect();
                    problems.push(format!(
                        "{at}: no language is named {id}; the languages are {}",
                        known.join(", ")
                    ));
                }
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(DomainError::InvalidArgument(format!(
            "{SETTINGS_FILE}: {}",
            problems.join("; ")
        )))
    }

    fn assignment(&self) -> &[u8; 32] {
        self.assignment.get_or_init(|| assignment(&self.parts))
    }

    /// Records [`Indexer::uncovered`] for the files a whole walk listed.
    fn tally_uncovered(&self, workspace: WorkspaceId, walked: &[WalkedFile]) {
        let mut tally = Uncovered::default();
        for file in walked {
            self.count_uncovered(&mut tally, file);
        }
        lock(&self.uncovered).insert(workspace, tally);
    }

    /// Brings [`Indexer::uncovered`] up to date with a walk of `paths` that listed `walked`:
    /// what was counted at or beneath each path is replaced by what the walk found there.
    fn retally_uncovered(
        &self,
        workspace: WorkspaceId,
        paths: &[WorkspacePath],
        walked: &[WalkedFile],
    ) {
        let mut uncovered = lock(&self.uncovered);
        // Unknown until a whole walk ends in this process; a walk of paths cannot know it.
        let Some(tally) = uncovered.get_mut(&workspace) else {
            return;
        };
        for path in paths {
            let beneath: Vec<WorkspacePath> = tally
                .files
                .range(path.clone()..)
                .map(|(at, _)| at)
                .take_while(|at| at.as_str().starts_with(path.as_str()))
                .filter(|at| {
                    at.as_str().len() == path.as_str().len()
                        || at.as_str().as_bytes()[path.as_str().len()] == b'/'
                })
                .cloned()
                .collect();
            for at in beneath {
                tally.remove(&at);
            }
        }
        for file in walked {
            self.count_uncovered(tally, file);
        }
    }

    /// Counts `file` in `tally` when no rules index it.
    fn count_uncovered(&self, tally: &mut Uncovered, file: &WalkedFile) {
        let Some(language) = &file.language else {
            return;
        };
        let reason = match self.parts.extractor.profile(language, &file.path) {
            ProfileChoice::Rules(_) => return,
            ProfileChoice::NoRules => "the language has no structural rules for them".into(),
            ProfileChoice::Unavailable(reason) => reason,
        };
        let name = file.path.as_str().rsplit('/').next().unwrap_or_default();
        let extension = name
            .rsplit_once('.')
            .map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase());
        let kind = match tally
            .kinds
            .iter()
            .position(|kind| kind.language == *language && kind.extension == extension)
        {
            Some(kind) => {
                tally.kinds[kind].reason = reason;
                kind
            }
            None => {
                tally.kinds.push(UncoveredKind {
                    language: language.clone(),
                    extension,
                    reason,
                    count: 0,
                });
                tally.kinds.len() - 1
            }
        };
        tally.insert(file.path.clone(), kind);
    }

    fn profile(
        &self,
        language: Option<&LanguageId>,
        path: &WorkspacePath,
    ) -> Option<ExtractionProfile> {
        match self.parts.extractor.profile(language?, path) {
            ProfileChoice::Rules(profile) => Some(profile),
            ProfileChoice::NoRules | ProfileChoice::Unavailable(_) => None,
        }
    }

    /// Records the independent repositories the walk found beneath the root, which is how
    /// status lists them. Submodules stay as the probe read them from `.gitmodules`, which
    /// also lists one that is not checked out and so is never walked.
    fn record_nested(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        summary: &WalkSummary,
    ) -> Result<(), DomainError> {
        let walked: Vec<NestedCheckout> = summary
            .checkouts
            .iter()
            .filter_map(|checkout| {
                Some(NestedCheckout {
                    relative_root: checkout.relative_root.clone()?,
                    kind: checkout.nested?,
                })
            })
            .filter(|checkout| checkout.kind == NestedKind::Repository)
            .collect();
        let id = record.id;
        self.parts.registry.update(cx, move |registry| {
            let Some(mut stored) = registry.workspace(id)? else {
                return Ok(());
            };
            let mut nested: Vec<NestedCheckout> = stored
                .nested
                .iter()
                .filter(|checkout| checkout.kind == NestedKind::Submodule)
                .cloned()
                .chain(walked)
                .collect();
            nested.sort_by(|a, b| a.relative_root.cmp(&b.relative_root));
            nested.dedup_by(|a, b| a.relative_root == b.relative_root);
            if stored.is_live() && stored.nested != nested {
                stored.nested = nested;
                registry.put_workspace(&stored)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Publishes the view `entries` describes, returning the workspace's latest revision.
    #[allow(clippy::too_many_arguments)]
    fn publish(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        walk: Walk<'_>,
        previous: Option<PublishedRevision>,
        entries: &[FileEntry],
        rechoose: bool,
        report: &mut IndexReport,
    ) -> Result<PublishedRevision, DomainError> {
        phase(PassPhase::Publishing);
        let views = &self.parts.views;
        let sequence = previous
            .map_or(0, |r| r.revision.sequence + 1)
            .max(self.parts.clock.now().0);
        let revision = WorkspaceRevision {
            workspace_id: record.id,
            sequence,
        };
        // After `HEAD` moved to another tree, the overlay must not keep carrying committed
        // changes against the old one: the base is chosen again, with `HEAD`'s built.
        let tree = self.tree_key(walk);
        let rechoose = rechoose && tree.is_some() && previous.and_then(|r| r.base) != tree;
        if let Some(previous) = previous.filter(|_| !rechoose) {
            let changes = diff(entries, BATCH_LIMIT, |after| {
                views.entries(cx, previous.revision, None, after, PAGE_LIMIT)
            })?;
            if let Some(changes) = changes {
                if changes.is_empty() {
                    return Ok(previous);
                }
                let amend = Publication {
                    revision,
                    overlay: Overlay::Amend {
                        from: previous.revision.sequence,
                        changes,
                    },
                };
                match views.publish(cx, amend) {
                    Ok(()) => return self.published(cx, record.id, report),
                    // The overlay would outgrow its bound: choose a base again.
                    Err(StoreError::BatchTooLarge { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        // The base sweep may collect a base no revision refers to between its choice and the
        // publication, which the store then refuses: choose again, building it anew if need be.
        let mut attempts = 0;
        loop {
            attempts += 1;
            let (base, overlay) =
                self.choose_base(cx, record, walk, previous, entries, rechoose, report)?;
            let publication = Publication {
                revision,
                overlay: Overlay::Replace {
                    base,
                    changes: overlay,
                },
            };
            match views.publish(cx, publication) {
                Ok(()) => return self.published(cx, record.id, report),
                Err(StoreError::Constraint(why)) if attempts < BASE_ATTEMPTS => match base {
                    Some(key) if views.base_state(cx, key)? != Some(BaseMapState::Sealed) => {}
                    _ => return Err(StoreError::Constraint(why).into()),
                },
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn published(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        report: &mut IndexReport,
    ) -> Result<PublishedRevision, DomainError> {
        report.published = true;
        self.parts
            .views
            .latest(cx, workspace)?
            .ok_or_else(|| DomainError::Internal("a published revision is not stored".into()))
    }

    /// The base that leaves the smallest overlay, building one when none leaves it within
    /// [`BATCH_LIMIT`], and the overlay against it. A workspace's first pass, like one after
    /// `HEAD` moved, builds its own tree's base first: a sibling's base at another commit may
    /// leave a small overlay, but one holding project inputs puts every semantic view of the
    /// workspace on its own checkout (ADR 0005 §3), unbuilt, though a base of its tree would
    /// serve it.
    #[allow(clippy::too_many_arguments)]
    fn choose_base(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        walk: Walk<'_>,
        previous: Option<PublishedRevision>,
        entries: &[FileEntry],
        head_moved: bool,
        report: &mut IndexReport,
    ) -> Result<(Option<BaseMapKey>, Vec<FileChange>), DomainError> {
        let views = &self.parts.views;
        let tree = self.tree_key(walk);
        if (head_moved || previous.is_none())
            && let Some(key) = tree
            && self.build_tree_base(cx, record, walk, key, report)?
        {
            report.built_base = Some(key);
        }
        let mut candidates: Vec<BaseMapKey> = previous.and_then(|r| r.base).into_iter().collect();
        candidates.extend(tree);
        candidates.extend(self.sibling_bases(cx, record)?);
        let mut seen = HashSet::new();
        candidates.retain(|key| seen.insert(*key));

        let mut best: Option<(BaseMapKey, Vec<FileChange>)> = None;
        for key in candidates {
            if views.base_state(cx, key)? != Some(BaseMapState::Sealed) {
                continue;
            }
            let bound = best
                .as_ref()
                .map_or(BATCH_LIMIT, |(_, overlay)| overlay.len());
            if let Some(overlay) = diff(entries, bound, |after| {
                views.base_entries(cx, key, after, PAGE_LIMIT)
            })? && best.as_ref().is_none_or(|(_, b)| overlay.len() < b.len())
            {
                best = Some((key, overlay));
            }
        }
        if let Some((key, overlay)) = best {
            return Ok((Some(key), overlay));
        }
        if let Some(key) = tree {
            if self.build_tree_base(cx, record, walk, key, report)? {
                report.built_base = Some(key);
            }
            if let Some(overlay) = diff(entries, BATCH_LIMIT, |after| {
                views.base_entries(cx, key, after, PAGE_LIMIT)
            })? {
                return Ok((Some(key), overlay));
            }
        }
        if entries.len() <= BATCH_LIMIT {
            let overlay = entries.iter().cloned().map(FileChange::Upsert).collect();
            return Ok((None, overlay));
        }
        let key = self.listing_key(entries);
        if self.build_listing_base(cx, key, entries)? {
            report.built_base = Some(key);
        }
        Ok((Some(key), Vec::new()))
    }

    /// The bases the repository's other live workspaces are published against.
    fn sibling_bases(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
    ) -> Result<Vec<BaseMapKey>, DomainError> {
        let repository = record.repository;
        let siblings = self.parts.registry.view(cx, move |registry| {
            registry.live_workspaces_in(repository, None, SIBLING_LIMIT)
        })?;
        let mut bases = Vec::new();
        for sibling in siblings.iter().filter(|w| w.id != record.id) {
            if let Some(base) = self
                .parts
                .views
                .latest(cx, sibling.id)?
                .and_then(|r| r.base)
            {
                bases.push(base);
            }
        }
        Ok(bases)
    }

    /// The key of the base built from the trees `HEAD` names in each checkout of the walk,
    /// with their conversion settings and the walk settings that decide what it lists. `None`
    /// when the root has no Git or no commit.
    fn tree_key(&self, walk: Walk<'_>) -> Option<BaseMapKey> {
        let root = walk.summary.checkouts.first()?.git.as_ref()?;
        root.head_tree.as_ref()?;
        let mut hasher = blake3::Hasher::new();
        part(&mut hasher, b"tree base", &INDEXER_VERSION.to_le_bytes());
        part(&mut hasher, b"assignment", self.assignment());
        let mut patterns = blake3::Hasher::new();
        walk.settings.hash_into(&mut |bytes| {
            patterns.update(bytes);
        });
        part(
            &mut hasher,
            b"walk settings",
            patterns.finalize().as_bytes(),
        );
        for checkout in &walk.summary.checkouts {
            let Some(git) = &checkout.git else { continue };
            let Some(tree) = &git.head_tree else { continue };
            let at = checkout
                .relative_root
                .as_ref()
                .map_or("", WorkspacePath::as_str);
            part(&mut hasher, b"checkout", at.as_bytes());
            part(&mut hasher, b"tree", tree.0.as_bytes());
            part(&mut hasher, b"conversion", &git.conversion);
        }
        Some(BaseMapKey(*hasher.finalize().as_bytes()))
    }

    /// The key of a base built from a listing itself, for a checkout no tree base fits.
    fn listing_key(&self, entries: &[FileEntry]) -> BaseMapKey {
        let mut hasher = blake3::Hasher::new();
        part(&mut hasher, b"listing base", &INDEXER_VERSION.to_le_bytes());
        part(&mut hasher, b"assignment", self.assignment());
        for entry in entries {
            part(&mut hasher, b"path", entry.path.as_str().as_bytes());
            part(&mut hasher, b"content", &entry.content.0);
            part(&mut hasher, b"size", &entry.size.to_le_bytes());
        }
        BaseMapKey(*hasher.finalize().as_bytes())
    }

    /// Builds the tree base `key`, once, unless it is sealed already. Returns whether this
    /// call built it.
    fn build_tree_base(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        walk: Walk<'_>,
        key: BaseMapKey,
        report: &mut IndexReport,
    ) -> Result<bool, DomainError> {
        let gate = self.gate(key);
        let _building = lock(&gate);
        if !self.prepare_base(cx, key)? {
            return Ok(false);
        }
        let origin = tree_origin(walk.summary);
        // Created before any entry, so a tree with no files still has a base to seal.
        self.parts.views.extend_base(cx, key, &origin, Vec::new())?;
        let mut batch = Batch::default();
        for checkout in &walk.summary.checkouts {
            let Some(tree) = checkout.git.as_ref().and_then(|g| g.head_tree.as_ref()) else {
                continue;
            };
            let root = match &checkout.relative_root {
                Some(at) => absolute(&record.root, at),
                None => record.root.clone(),
            };
            let mut failed: Option<DomainError> = None;
            let read = self.parts.reader.tree(
                cx,
                &root,
                tree,
                checkout.relative_root.as_ref(),
                Selection {
                    plugins: &self.parts.plugins,
                    settings: walk.settings,
                },
                &mut |event| {
                    let file = match event {
                        TreeEvent::File(file) => file,
                        TreeEvent::Gap(_) => {
                            report.gaps += 1;
                            return ControlFlow::Continue(());
                        }
                    };
                    let extraction = self.profile(file.language.as_ref(), &file.path);
                    batch.push(
                        FileEntry {
                            path: file.path,
                            content: file.content,
                            size: file.bytes.len() as u64,
                            extraction,
                        },
                        file.bytes,
                    );
                    if batch.full()
                        && let Err(error) = self.flush_base(cx, key, &origin, &mut batch, report)
                    {
                        failed = Some(error);
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                },
            );
            if let Some(error) = failed {
                return Err(error);
            }
            read?;
        }
        self.flush_base(cx, key, &origin, &mut batch, report)?;
        self.parts.views.seal_base(cx, key)?;
        Ok(true)
    }

    /// Builds a base of exactly `entries`, once, unless it is sealed already.
    fn build_listing_base(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        entries: &[FileEntry],
    ) -> Result<bool, DomainError> {
        let gate = self.gate(key);
        let _building = lock(&gate);
        if !self.prepare_base(cx, key)? {
            return Ok(false);
        }
        let origin = BaseOrigin {
            tree: None,
            conversion: [0; 32],
        };
        // Created before any entry, so a listing of no files still has a base to seal.
        self.parts.views.extend_base(cx, key, &origin, Vec::new())?;
        for chunk in entries.chunks(BATCH_LIMIT) {
            self.parts
                .views
                .extend_base(cx, key, &origin, chunk.to_vec())?;
        }
        self.parts.views.seal_base(cx, key)?;
        Ok(true)
    }

    /// Whether `key` must be built: not when it is sealed. A base being collected is
    /// collected to the end first, since it can never be used again.
    fn prepare_base(&self, cx: &RequestContext, key: BaseMapKey) -> Result<bool, DomainError> {
        loop {
            match self.parts.views.base_state(cx, key)? {
                Some(BaseMapState::Sealed) => return Ok(false),
                None | Some(BaseMapState::Building) => return Ok(true),
                Some(BaseMapState::Deleting) => {
                    // No cutoff: only the bases already being deleted are touched.
                    while !self.parts.views.collect_bases(
                        cx,
                        crosscut_contracts::scope::Timestamp(0),
                        PAGE_LIMIT,
                    )? {}
                }
            }
        }
    }

    fn gate(&self, key: BaseMapKey) -> Arc<Mutex<()>> {
        lock(&self.building).entry(key).or_default().clone()
    }

    /// Adds a batch of a base's entries, then the facts they lack, which needs the entries
    /// stored first.
    fn flush_base(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        origin: &BaseOrigin,
        batch: &mut Batch,
        report: &mut IndexReport,
    ) -> Result<(), DomainError> {
        if batch.entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut batch.entries);
        let mut held = Held::new(usize::MAX);
        for (content, bytes) in std::mem::take(&mut batch.bytes) {
            held.keep(content, bytes);
        }
        batch.held = 0;
        self.parts
            .views
            .extend_base(cx, key, origin, entries.clone())?;
        let wanted = entries
            .iter()
            .filter_map(|entry| {
                Some(Wanted {
                    key: entry.fact_key()?,
                    path: entry.path.clone(),
                    source: Source::Held,
                })
            })
            .collect();
        self.ensure_facts(cx, wanted, &mut held, None, report)
    }

    /// Stores the facts of `wanted` that are not stored yet. At most [`PAGE_LIMIT`] files.
    fn ensure_facts(
        &self,
        cx: &RequestContext,
        mut wanted: Vec<Wanted>,
        held: &mut Held,
        previous: Option<WorkspaceRevision>,
        report: &mut IndexReport,
    ) -> Result<(), DomainError> {
        let mut seen = HashSet::new();
        wanted.retain(|w| seen.insert(w.key.clone()));
        if wanted.is_empty() {
            return Ok(());
        }
        let keys: Vec<FactKey> = wanted.iter().map(|w| w.key.clone()).collect();
        let present = self.parts.facts.present(cx, &keys)?;
        let failed = lock(&self.unextractable).clone();
        let mut missing = Vec::new();
        for (want, present) in wanted.into_iter().zip(present) {
            if present {
                report.reused += 1;
            } else if failed.contains(&want.key) {
                report.unextracted += 1;
            } else {
                missing.push(want);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        // The content each path held before, for an incremental parse.
        let mut jobs = Vec::with_capacity(missing.len());
        for want in missing {
            let before = match previous {
                Some(revision) => self
                    .parts
                    .views
                    .entry(cx, revision, &want.path)?
                    .map(|e| e.content)
                    .filter(|content| *content != want.key.content),
                None => None,
            };
            // Cloned, not taken: equal bytes can be wanted under another profile.
            let bytes = held.get(&want.key.content);
            jobs.push(Job {
                want,
                bytes,
                previous: before,
            });
        }
        phase(PassPhase::Extracting);
        let results = self.extract_all(cx, jobs)?;
        let mut batch: Vec<(FactKey, FileFacts)> = Vec::new();
        let mut rows = 0;
        for (key, outcome) in results {
            match outcome {
                Some(facts) if fact_rows(&facts) <= FACT_ROW_LIMIT => {
                    report.extracted += 1;
                    progress(|p| {
                        p.extracted.fetch_add(1, Ordering::Relaxed);
                    });
                    let these = fact_rows(&facts);
                    if batch.len() == BATCH_LIMIT || rows + these > FACT_ROW_LIMIT {
                        self.parts.facts.put_many(cx, std::mem::take(&mut batch))?;
                        rows = 0;
                    }
                    rows += these;
                    batch.push((key, facts));
                }
                Some(_) => {
                    // More rows than one record may hold: a coverage gap for good.
                    report.unextracted += 1;
                    lock(&self.unextractable).insert(key);
                }
                None => report.unextracted += 1,
            }
        }
        if !batch.is_empty() {
            self.parts.facts.put_many(cx, batch)?;
        }
        Ok(())
    }

    /// Extracts each job on the shared worker slots. `None` for a file that could not be
    /// read as the content it is listed with, or could not be extracted.
    fn extract_all(
        &self,
        cx: &RequestContext,
        jobs: Vec<Job>,
    ) -> Result<Vec<(FactKey, Option<FileFacts>)>, DomainError> {
        let next = AtomicUsize::new(0);
        let interrupted = AtomicBool::new(false);
        let class = ClassGuard::current();
        let jobs = &jobs;
        let workers = self.options.extraction_slots.clamp(1, jobs.len().max(1));
        let mut results: Vec<(usize, FactKey, Option<FileFacts>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        let mut done = Vec::new();
                        loop {
                            let at = next.fetch_add(1, Ordering::Relaxed);
                            let Some(job) = jobs.get(at) else { break };
                            if cx.interruption().is_some() {
                                interrupted.store(true, Ordering::Relaxed);
                                break;
                            }
                            let Some(_slot) = self.slots.acquire(cx, class.clone()) else {
                                interrupted.store(true, Ordering::Relaxed);
                                break;
                            };
                            let extracted =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    self.extract_one(cx, job)
                                }))
                                .unwrap_or_else(|_| {
                                    // A file that panics the extractor would panic it again.
                                    lock(&self.unextractable).insert(job.want.key.clone());
                                    Ok(None)
                                });
                            let facts = match extracted {
                                Ok(facts) => facts,
                                Err(()) => {
                                    interrupted.store(true, Ordering::Relaxed);
                                    break;
                                }
                            };
                            done.push((at, job.want.key.clone(), facts));
                        }
                        done
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("an extraction worker catches its panics"))
                .collect()
        });
        if interrupted.load(Ordering::Relaxed) || cx.interruption().is_some() {
            return Err(cx
                .interruption()
                .unwrap_or(crosscut_contracts::resource::Interruption::Cancelled)
                .into());
        }
        results.sort_by_key(|(at, _, _)| *at);
        Ok(results
            .into_iter()
            .map(|(_, key, facts)| (key, facts))
            .collect())
    }

    /// `Err` only when the request was interrupted.
    fn extract_one(&self, cx: &RequestContext, job: &Job) -> Result<Option<FileFacts>, ()> {
        let read;
        let bytes: &[u8] = match (&job.bytes, &job.want.source) {
            (Some(bytes), _) => bytes,
            (None, Source::Disk(path)) => match self.parts.reader.read(cx, path) {
                Ok(Some(source)) if source.content == job.want.key.content => {
                    read = source.bytes;
                    &read
                }
                // Changed or gone since its content was learned: the next pass sees it.
                Ok(_) => return Ok(None),
                Err(ProbeError::Interrupted(_)) => return Err(()),
                Err(_) => return Ok(None),
            },
            (None, Source::Held) => return Ok(None),
        };
        let input = ExtractInput {
            content: job.want.key.content,
            bytes,
            previous: job.previous,
        };
        match self
            .parts
            .extractor
            .extract(cx, &job.want.key.profile, input)
        {
            Ok(facts) => Ok(Some(facts)),
            Err(ExtractError::Interrupted(_)) => Err(()),
            Err(_) => {
                lock(&self.unextractable).insert(job.want.key.clone());
                Ok(None)
            }
        }
    }

    /// Runs a posting pass of `target` to its end.
    fn post(&self, cx: &RequestContext, target: IndexTarget) -> StoreResult<()> {
        phase(PassPhase::Posting);
        let mut after = None;
        loop {
            after = self.parts.views.index_names(cx, target, after)?.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    /// Paths of the previous revision that the new view lacks, whose stats are no longer
    /// needed.
    fn removed_since(
        &self,
        cx: &RequestContext,
        previous: Option<PublishedRevision>,
        entries: &[FileEntry],
    ) -> Result<Vec<WorkspacePath>, DomainError> {
        let Some(previous) = previous else {
            return Ok(Vec::new());
        };
        let changes = diff(entries, usize::MAX, |after| {
            self.parts
                .views
                .entries(cx, previous.revision, None, after, PAGE_LIMIT)
        })?
        .unwrap_or_default();
        Ok(changes
            .into_iter()
            .filter_map(|change| match change {
                FileChange::Remove(path) => Some(path),
                FileChange::Upsert(_) => None,
            })
            .collect())
    }
}

/// Everything besides a tree that decides which files a base holds and with which profile:
/// each plugin, its exclusions and its rules, and the profile the extractor assigns them.
fn assignment(parts: &IndexerParts) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    for plugin in &parts.plugins {
        part(&mut hasher, b"plugin", plugin.id().0.as_bytes());
        part(
            &mut hasher,
            b"exclusions",
            format!("{:?}", plugin.walk_exclusions()).as_bytes(),
        );
        for rules in plugin.structural_rules() {
            for extension in &rules.extensions {
                let probe = WorkspacePath::new(&format!("probe.{extension}")).ok();
                let choice = probe.map(|path| parts.extractor.profile(&plugin.id(), &path));
                part(&mut hasher, b"extension", extension.as_bytes());
                part(&mut hasher, b"profile", format!("{choice:?}").as_bytes());
            }
        }
    }
    *hasher.finalize().as_bytes()
}

/// Probes the extractor with one path per extension of each plugin's rules.
fn rule_support(parts: &IndexerParts) -> RuleSupport {
    let mut support = RuleSupport::default();
    for plugin in &parts.plugins {
        let language = plugin.id();
        let mut usable = false;
        let mut reasons = Vec::new();
        for rules in plugin.structural_rules() {
            for extension in &rules.extensions {
                let Ok(probe) = WorkspacePath::new(&format!("probe.{extension}")) else {
                    continue;
                };
                match parts.extractor.profile(&language, &probe) {
                    ProfileChoice::Rules(_) => usable = true,
                    ProfileChoice::NoRules => {}
                    ProfileChoice::Unavailable(reason) => reasons.push(reason),
                }
            }
        }
        let availability = if usable {
            Availability::Available
        } else if reasons.is_empty() {
            Availability::Unavailable {
                reason: "the plugin has no structural rules".into(),
            }
        } else {
            Availability::Unavailable {
                reason: format!(
                    "its structural rules cannot be used: {}",
                    reasons.join("; ")
                ),
            }
        };
        support.languages.push((language, availability));
    }
    support
}

fn part(hasher: &mut blake3::Hasher, label: &[u8], bytes: &[u8]) {
    hasher.update(&(label.len() as u64).to_le_bytes());
    hasher.update(label);
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The changes that turn the view `old` pages into `new`, which is in path order, or `None`
/// when there are more than `limit`.
fn diff(
    new: &[FileEntry],
    limit: usize,
    mut old: impl FnMut(Option<&WorkspacePath>) -> StoreResult<Vec<FileEntry>>,
) -> Result<Option<Vec<FileChange>>, DomainError> {
    let mut changes = Vec::new();
    let mut new = new.iter().peekable();
    let mut after: Option<WorkspacePath> = None;
    let mut page = old(None)?.into_iter().peekable();
    let mut exhausted = false;
    loop {
        if page.peek().is_none() && !exhausted {
            let next = old(after.as_ref())?;
            exhausted = next.is_empty();
            page = next.into_iter().peekable();
        }
        let change = match (new.peek(), page.peek()) {
            (None, None) => break,
            (Some(_), None) => FileChange::Upsert(new.next().cloned().expect("peeked")),
            (None, Some(_)) => {
                let gone = page.next().expect("peeked");
                after = Some(gone.path.clone());
                FileChange::Remove(gone.path)
            }
            (Some(n), Some(o)) => match n.path.cmp(&o.path) {
                std::cmp::Ordering::Less => {
                    FileChange::Upsert(new.next().cloned().expect("peeked"))
                }
                std::cmp::Ordering::Greater => {
                    let gone = page.next().expect("peeked");
                    after = Some(gone.path.clone());
                    FileChange::Remove(gone.path)
                }
                std::cmp::Ordering::Equal => {
                    let n = new.next().expect("peeked");
                    let o = page.next().expect("peeked");
                    after = Some(o.path.clone());
                    if n == &o {
                        continue;
                    }
                    FileChange::Upsert(n.clone())
                }
            },
        };
        if changes.len() == limit {
            return Ok(None);
        }
        changes.push(change);
    }
    Ok(Some(changes))
}

/// What a tree base built from `summary`'s checkouts is made from: the root's tree when it
/// is the only checkout contributing one, since a checkout of that tree then writes every
/// file the base holds. A base that also holds nested checkouts' trees has no single tree.
fn tree_origin(summary: &WalkSummary) -> BaseOrigin {
    let root = summary.checkouts.first().and_then(|c| c.git.as_ref());
    let with_trees = summary
        .checkouts
        .iter()
        .filter(|c| c.git.as_ref().is_some_and(|git| git.head_tree.is_some()))
        .count();
    BaseOrigin {
        tree: root
            .and_then(|git| git.head_tree.clone())
            .filter(|_| with_trees == 1),
        conversion: root.map_or([0; 32], |git| git.conversion),
    }
}

fn absolute(root: &Path, path: &WorkspacePath) -> PathBuf {
    path.as_str()
        .split('/')
        .fold(root.to_path_buf(), |at, part| at.join(part))
}

fn fact_rows(facts: &FileFacts) -> usize {
    facts.definitions.len() + facts.references.len() + facts.error_ranges.len()
}

/// A file whose facts may need extracting.
struct Wanted {
    key: FactKey,
    path: WorkspacePath,
    source: Source,
}

/// Where a file's bytes are read from when the pass does not hold them.
enum Source {
    Disk(PathBuf),
    /// Only what the pass holds: a tree's bytes, which are not on disk.
    Held,
}

struct Job {
    want: Wanted,
    bytes: Option<Vec<u8>>,
    previous: Option<ContentId>,
}

/// Bytes a pass read and keeps for extraction, up to a bound.
struct Held {
    bytes: HashMap<ContentId, Vec<u8>>,
    total: usize,
    limit: usize,
}

impl Held {
    fn new(limit: usize) -> Self {
        Self {
            bytes: HashMap::new(),
            total: 0,
            limit,
        }
    }

    fn keep(&mut self, content: ContentId, bytes: Vec<u8>) {
        if self.bytes.contains_key(&content) || self.total.saturating_add(bytes.len()) > self.limit
        {
            return;
        }
        self.total += bytes.len();
        self.bytes.insert(content, bytes);
    }

    fn get(&self, content: &ContentId) -> Option<Vec<u8>> {
        self.bytes.get(content).cloned()
    }
}

/// A base's entries and bytes, gathered from a tree up to one write batch.
#[derive(Default)]
struct Batch {
    entries: Vec<FileEntry>,
    bytes: Vec<(ContentId, Vec<u8>)>,
    held: usize,
}

/// Most bytes of a tree a base build holds at once.
const BATCH_BYTES: usize = 64 << 20;

impl Batch {
    fn push(&mut self, entry: FileEntry, bytes: Vec<u8>) {
        if entry.extraction.is_some() {
            self.held += bytes.len();
            self.bytes.push((entry.content, bytes));
        }
        self.entries.push(entry);
    }

    fn full(&self) -> bool {
        self.entries.len() >= BATCH_LIMIT || self.held >= BATCH_BYTES
    }
}

thread_local! {
    /// The running pass's class flag, on the pass's own thread; extraction workers read it
    /// before they start.
    static PASS_CLASS: std::cell::RefCell<Option<Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Sets the pass's class flag for the extraction it runs on this thread.
struct ClassGuard;

impl ClassGuard {
    fn set(interactive: Arc<AtomicBool>) -> Self {
        PASS_CLASS.with(|class| *class.borrow_mut() = Some(interactive));
        Self
    }

    fn current() -> Arc<AtomicBool> {
        PASS_CLASS.with(|class| class.borrow().clone().unwrap_or_default())
    }
}

impl Drop for ClassGuard {
    fn drop(&mut self) {
        PASS_CLASS.with(|class| *class.borrow_mut() = None);
    }
}

fn change_path(change: &FileChange) -> &WorkspacePath {
    match change {
        FileChange::Upsert(entry) => &entry.path,
        FileChange::Remove(path) => path,
    }
}

/// The gap of a read whose checkout is not watched, naming the call that fixes it: a client
/// holding a workspace ID from an earlier connection opens the checkout again.
fn unwatched_gap(why: &Unwatched, root: &Path) -> CoverageGap {
    let detail = match why {
        Unwatched::NotOpen => format!(
            "{why}, so edits since its last pass may be missing; call workspace.open with \
             root `{}` to watch it, after which reads are current",
            root.display()
        ),
        _ => format!(
            "{why}, so nothing is known about the answer's freshness; workspace.index \
             brings the checkout up to date"
        ),
    };
    CoverageGap {
        reason: GapReason::CheckoutUnwatched,
        path: None,
        detail,
    }
}

fn changed_gap(detail: &str) -> CoverageGap {
    CoverageGap {
        reason: GapReason::CheckoutChanged,
        path: None,
        detail: detail.into(),
    }
}

/// Times a pass chooses a base for its publication when the one it chose is collected before
/// it publishes.
const BASE_ATTEMPTS: u32 = 3;

/// The indexer's own cancellation, set when the daemon stops.
#[derive(Default)]
struct Stop(AtomicBool);

impl CancelSignal for Stop {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            while !self.is_cancelled() {
                std::thread::sleep(WAIT_SLICE);
            }
        })
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".into())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
