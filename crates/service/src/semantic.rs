//! Semantic routing (ADR 0003 §1, §3, §4): which view of which worker answers a
//! compiler-backed call, and the workers' lifetimes.
//!
//! A call names a workspace and a file. The service settles the workspace's freshness first
//! ([`Indexer::current`]), then builds the file's **view**: its plugin's project for the file
//! ([`ProjectDiscovery::contexts_for`]), that project's [`SemanticInputs`] fingerprinted with
//! their contents and the plugin's table ([`inputs::fingerprint`]), and the snapshot's base
//! with whether any of the view's differences is a semantic input
//! ([`ViewBase::inputs_changed`]). The backend places it ([`SemanticBackend::place`]): on its
//! own checkout, which the worker reads with the checkout's [`CheckoutActivity`], or on a
//! base checkout the service acquires ([`BaseCheckouts::acquire`]).
//!
//! **Workers** are keyed by [`WorkerKey`] and started at the first call that needs one, so
//! graph-only traffic starts none. Each holds at most its policy's views: a call whose view
//! is not open takes a free place, or closes the view used longest ago that no request is
//! using, or waits. Its requests take one of the policy's concurrent slots, interactive first
//! and in turn by repository ([`Slots`]). A view on an older revision is synced on the same
//! base; a changed base, map or input is a close and reopen. A worker that has served
//! nothing and held no busy view for its `idle_stop` is shut down; its base checkouts stay
//! prepared, since the store's grace is raised to that `idle_stop` as the worker starts.
//!
//! **Failures.** A worker that stops is started again and its views reopened, after a
//! backoff that doubles. A view that fails to open is opened again within the call, after
//! the same backoff. Both count against the worker's consecutive failures; past
//! [`SemanticOptions::restarts`] the worker is given up: every view of it reads
//! [`Readiness::Failed`] with the reason, and every call is [`DomainError::Unavailable`] with
//! it. Once [`SemanticOptions::retry_given_up`] has passed, doubling with each give-up in a
//! row, the next call tries one start again, so a server installed or mended meanwhile serves
//! without a daemon restart. An answer resets both counts.
//!
//! **Threads.** Calls arrive on blocking threads, as structural queries do. Workers'
//! futures run on the daemon's runtime through [`tokio::runtime::Handle::block_on`], and the
//! one task per worker that waits for it to stop or idle runs there too. The two mutexes
//! guard maps only and are never held across a worker, store or checkout call.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crosscut_contracts::capability::{Availability, Operation};
use crosscut_contracts::edit::{FileOperation, RenameQuery};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, CoverageGap, GapReason, Page, PageRequest};
use crosscut_contracts::graph::EdgeKind;
use crosscut_contracts::host::{BaseCheckoutRequest, BaseCheckouts};
use crosscut_contracts::manage::{
    Change, ChangeSink, MAX_WARMED, Notifier, ViewCheckout, ViewState, WarmOutcome, WarmReport,
    WarmedView, WorkerNumber, WorkerRun, WorkerState,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::project::{InputFingerprint, ProjectCandidate, SemanticInputs};
use crosscut_contracts::resource::{NeverCancelled, ProcessHost, RequestContext, WorkClass};
use crosscut_contracts::revision::{FileChange, RevisionDelta, Snapshot, SnapshotError};
use crosscut_contracts::scope::{ProjectContextId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{
    AnsweredCall, AnsweredCallHierarchy, AnsweredCallItem, AnsweredDiagnostic, AnsweredDiagnostics,
    AnsweredHover, AnsweredLocation, CallHierarchyQuery, CallItem, CheckoutActivity,
    CheckoutChoice, DefinitionQuery, DiagnosticScope, DiagnosticsQuery, GeneratedTextQuery,
    HoverQuery, ImplementationsQuery, Placement, QueryPosition, Readiness, ReferencesQuery,
    ResolvedFile, ResolvedLocation, SemanticResult, SemanticWorker, ViewBase, ViewId, ViewSource,
    ViewSpec, WorkerKey, WorkerPolicy,
};
use crosscut_contracts::settings::{SettingValue, SettingsReader};
use crosscut_contracts::source::{CharPosition, LineIndex, SourcePosition, WorkspacePath};
use crosscut_contracts::store::SymbolIndex;
use crosscut_contracts::store::{BaseMapKey, PAGE_LIMIT, WorkspaceRecord};
use crosscut_contracts::workspace::{SemanticViewStatus, ViewPhase};

use crate::indexer::Indexer;
use crate::inputs;
use crate::slots::Slots;

/// What semantic routing is composed of.
pub struct SemanticParts {
    pub indexer: Arc<Indexer>,
    /// In the walk's order. Only those with both a semantic backend and project discovery
    /// serve semantic calls.
    pub plugins: Vec<Arc<dyn LanguagePlugin>>,
    pub settings: Arc<dyn SettingsReader>,
    pub bases: Arc<dyn BaseCheckouts>,
    /// Every worker's processes come from here.
    pub host: Arc<dyn ProcessHost>,
    /// The daemon's runtime, which the workers' futures need.
    pub runtime: tokio::runtime::Handle,
}

#[derive(Clone, Debug)]
pub struct SemanticOptions {
    /// Consecutive failures (a stop, or a view that would not open) after which a worker is
    /// given up. Restarts happen this many times.
    pub restarts: u32,
    /// The wait before the first restart; it doubles with each further failure.
    pub restart_backoff: Duration,
    /// How often a worker with an idle stop is checked for idleness.
    pub idle_check: Duration,
    /// How long a given-up worker stays given up before a call tries it once again. It
    /// doubles with each give-up in a row, up to sixteen times.
    pub retry_given_up: Duration,
    /// The longest a call waits for a view that is still opening (its base checkout
    /// preparing, its server loading) before it answers `Busy` saying how far along the open
    /// is. The open itself continues without the call.
    pub open_wait: Duration,
}

impl Default for SemanticOptions {
    fn default() -> Self {
        Self {
            restarts: 3,
            restart_backoff: Duration::from_millis(250),
            idle_check: Duration::from_secs(5),
            retry_given_up: Duration::from_secs(30),
            open_wait: Duration::from_secs(20),
        }
    }
}

/// The project context and inputs fingerprint of the view a call was answered in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewBinding {
    pub project: ProjectContextId,
    pub inputs: InputFingerprint,
}

/// A prepared rename: the operations, the view they came from, and the snapshot at the
/// answer's revision when the service still holds it.
pub struct Renamed {
    pub answer: Answer<Vec<FileOperation>>,
    pub binding: ViewBinding,
    pub snapshot: Option<Arc<dyn Snapshot>>,
}

/// Routes semantic calls to workers. See the module documentation.
pub struct Semantic {
    parts: SemanticParts,
    options: SemanticOptions,
    workers: Mutex<HashMap<WorkerKey, Arc<Entry>>>,
    /// The number the next worker key gets.
    next_number: AtomicU64,
    /// Where worker and view changes go.
    changes: Notifier,
    this: Weak<Semantic>,
}

/// One worker key's worker, its views and its failures.
struct Entry {
    /// Its number in this daemon, which management names it by.
    number: WorkerNumber,
    key: WorkerKey,
    plugin: Arc<dyn LanguagePlugin>,
    state: Mutex<EntryState>,
    changed: Condvar,
}

#[derive(Default)]
struct EntryState {
    running: Option<Arc<Running>>,
    /// A start or restart is under way; callers wait for it.
    starting: bool,
    /// Bumped whenever the running worker is replaced or stopped, so work begun on an older
    /// one does not install anything.
    generation: u64,
    failures: u32,
    /// The reason the worker was given up, once it has been.
    failed: Option<String>,
    /// When a call may try a given-up worker again.
    retry_at: Option<Instant>,
    /// Give-ups since the last answer, which double the wait before a retry.
    give_ups: u32,
    views: HashMap<ViewKey, OpenView>,
    /// Views being opened, which count against `max_views`. A caller wanting one of them
    /// waits for it rather than opening it a second time.
    opening: HashMap<ViewKey, Opening>,
    /// Views whose open failed, with the worker generation they were opened on, until a call
    /// takes the failure up (counting it, backing off, giving up). The open runs on a thread
    /// of its own, so no call is there to return the error when it ends.
    open_failures: HashMap<ViewKey, (u64, DomainError)>,
    /// The views a restart is opening again on a new worker, until it installs or gives
    /// up, as status reports them.
    reopening: Vec<(ViewKey, Opening)>,
    /// Requests running on the worker.
    in_flight: usize,
    /// The views that were open, or asked for, when the worker was given up.
    failed_views: Vec<FailedView>,
    last_used: Option<Instant>,
}

/// One started worker.
struct Running {
    worker: Arc<dyn SemanticWorker>,
    policy: WorkerPolicy,
    requests: Slots,
    generation: u64,
}

#[derive(Clone)]
struct FailedView {
    key: ViewKey,
    project: ProjectCandidate,
}

/// A view a call is opening, as status reports it.
struct Opening {
    project: ProjectCandidate,
    since: Instant,
    /// The shared base it is being opened on, whose preparation status reports.
    base: Option<BaseCheckoutRequest>,
    fallback: Option<String>,
}

/// A view is one project of one workspace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ViewKey {
    workspace: WorkspaceId,
    project: ProjectContextId,
}

/// What a view was opened with that a sync cannot change.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Identity {
    inputs: [u8; 32],
    base_map: Option<BaseMapKey>,
    base: Option<(crosscut_contracts::revision::TreeId, [u8; 32])>,
    checkout: CheckoutChoice,
}

struct OpenView {
    id: ViewId,
    generation: u64,
    identity: Identity,
    spec: ViewSpec,
    source: ViewSource,
    snapshot: Arc<dyn Snapshot>,
    busy: usize,
    syncing: bool,
    last_used: Instant,
    /// Why it reads the workspace's own checkout: its shared base failed to prepare.
    fallback: Option<String>,
}

/// An open view as [`Semantic::views`] reports it.
type ViewRow = (ViewId, ProjectCandidate, ViewCheckout, Option<String>);

/// The view a call needs, before any worker is involved.
#[derive(Clone)]
struct Plan {
    /// What the call asks, which a refusal names.
    operation: Operation,
    key: ViewKey,
    spec: ViewSpec,
    placement: Placement,
    identity: Identity,
    record: WorkspaceRecord,
    /// Set when the view's shared base failed to prepare, so the view reads the workspace's
    /// own checkout instead: the gap every answer of it carries.
    fallback: Option<CoverageGap>,
}

/// How many revisions a call on a file that keeps changing on disk is computed from before
/// it answers busy.
const SUPERSEDED_ATTEMPTS: u32 = 3;

impl Semantic {
    pub fn new(parts: SemanticParts, options: SemanticOptions) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            parts,
            options,
            workers: Mutex::default(),
            next_number: AtomicU64::new(1),
            changes: Notifier::default(),
            this: this.clone(),
        })
    }

    /// The definition at `query`, for a workspace the caller has validated.
    pub fn definition(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: DefinitionQuery,
    ) -> SemanticResult<Vec<AnsweredLocation>> {
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let routed = self.routed(
            &cx,
            record,
            Operation::Definition,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                Box::pin(
                    async move { worker.definition(cx_ref, view, at.expect("asked at")).await },
                )
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let value = routed
            .answer
            .value
            .iter()
            .cloned()
            .map(|location| lines.locate(location))
            .collect();
        Ok(routed.finish(value))
    }

    /// The references at `query`, a page at a time, for a workspace the caller has validated.
    pub fn references(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: ReferencesQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        owned_cursor(record.id, &query.page)?;
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let (include, page) = (query.include_declaration, &query.page);
        let routed = self.routed(
            &cx,
            record,
            Operation::References,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                let page = page.clone();
                Box::pin(async move {
                    worker
                        .references(cx_ref, view, at.expect("asked at"), include, page)
                        .await
                })
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let found = &routed.answer.value;
        let value = Page {
            items: found
                .items
                .iter()
                .cloned()
                .map(|location| lines.locate(location))
                .collect(),
            next: found.next.clone(),
        };
        Ok(routed.finish(value))
    }

    /// The diagnostics `query` asks for, a page at a time, for a workspace the caller has
    /// validated.
    pub fn diagnostics(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: DiagnosticsQuery,
    ) -> SemanticResult<AnsweredDiagnostics> {
        owned_cursor(record.id, &query.page)?;
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let scope = if query.whole_project {
            DiagnosticScope::Project
        } else {
            DiagnosticScope::File(query.path.clone())
        };
        let (scope_ref, page) = (&scope, &query.page);
        let routed = self.routed(
            &cx,
            record,
            Operation::Diagnostics,
            &query.path,
            None,
            |worker, view, _| {
                let (scope, page) = (scope_ref.clone(), page.clone());
                Box::pin(async move { worker.diagnostics(cx_ref, view, scope, page).await })
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let report = &routed.answer.value;
        let value = AnsweredDiagnostics {
            analyzed: report.analyzed.clone(),
            diagnostics: Page {
                items: report
                    .diagnostics
                    .items
                    .iter()
                    .map(|diagnostic| AnsweredDiagnostic {
                        location: lines.locate(diagnostic.location.clone()),
                        severity: diagnostic.severity,
                        code: diagnostic.code.clone(),
                        message: diagnostic.message.clone(),
                    })
                    .collect(),
                next: report.diagnostics.next.clone(),
            },
        };
        Ok(routed.finish(value))
    }

    /// What the backend says about the symbol at `query`, for a workspace the caller has
    /// validated.
    pub fn hover(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: HoverQuery,
    ) -> SemanticResult<Option<AnsweredHover>> {
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let routed = self.routed(
            &cx,
            record,
            Operation::Hover,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                Box::pin(async move { worker.hover(cx_ref, view, at.expect("asked at")).await })
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let value = routed.answer.value.clone().map(|hover| AnsweredHover {
            signature: hover.signature,
            documentation: hover.documentation,
            range: hover.range.map(|range| lines.locate(range)),
        });
        Ok(routed.finish(value))
    }

    /// The implementations at `query`, a page at a time, for a workspace the caller has
    /// validated.
    pub fn implementations(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: ImplementationsQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        owned_cursor(record.id, &query.page)?;
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let page = &query.page;
        let routed = self.routed(
            &cx,
            record,
            Operation::Implementations,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                let page = page.clone();
                Box::pin(async move {
                    worker
                        .implementations(cx_ref, view, at.expect("asked at"), page)
                        .await
                })
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let found = &routed.answer.value;
        let value = Page {
            items: found
                .items
                .iter()
                .cloned()
                .map(|location| lines.locate(location))
                .collect(),
            next: found.next.clone(),
        };
        Ok(routed.finish(value))
    }

    /// The function at `query` and a page of its calls in the direction asked, for a
    /// workspace the caller has validated.
    pub fn call_hierarchy(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: CallHierarchyQuery,
    ) -> SemanticResult<AnsweredCallHierarchy> {
        owned_cursor(record.id, &query.page)?;
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let (direction, page) = (query.direction, &query.page);
        let routed = self.routed(
            &cx,
            record,
            Operation::CallHierarchy,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                let page = page.clone();
                Box::pin(async move {
                    worker
                        .call_hierarchy(cx_ref, view, at.expect("asked at"), direction, page)
                        .await
                })
            },
        )?;
        let mut lines = Lines::new(&cx, routed.lines.clone());
        let found = &routed.answer.value;
        let item = found
            .item
            .as_ref()
            .map(|item| answered_item(&mut lines, item));
        let calls = found
            .calls
            .items
            .iter()
            .map(|call| AnsweredCall {
                item: answered_item(&mut lines, &call.item),
                sites: call
                    .sites
                    .iter()
                    .cloned()
                    .map(|site| lines.locate(site))
                    .collect(),
            })
            .collect();
        let value = AnsweredCallHierarchy {
            item,
            calls: Page {
                items: calls,
                next: found.calls.next.clone(),
            },
        };
        Ok(routed.finish(value))
    }

    /// A generated document's text at the revision `query` names, for a workspace the caller
    /// has validated. The view is moved to the latest revision first, as for every call, so
    /// a revision the workspace has moved past is [`DomainError::RevisionExpired`].
    pub fn generated_text(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: GeneratedTextQuery,
    ) -> SemanticResult<String> {
        if query.revision.workspace_id != record.id {
            return Err(DomainError::InvalidArgument(
                "the revision is another workspace's".into(),
            ));
        }
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let (document, revision) = (&query.document, query.revision);
        let routed = self.routed(
            &cx,
            record,
            Operation::Definition,
            &query.path,
            None,
            |worker, view, _| {
                Box::pin(async move {
                    worker
                        .generated_text(cx_ref, view, document, revision)
                        .await
                })
            },
        )?;
        let text = routed.answer.value.clone();
        Ok(routed.finish(text))
    }

    /// A rename's file operations at `query`, for a workspace the caller has validated, with
    /// the view they were computed in and the snapshot at the answer's revision, if the
    /// service still holds it (ADR 0007 §2).
    pub fn prepare_rename(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: &RenameQuery,
    ) -> Result<Renamed, DomainError> {
        let cx = cx.for_repository(record.repository);
        let cx_ref = &cx;
        let new_name = &query.new_name;
        let routed = self.routed(
            &cx,
            record,
            Operation::PrepareRename,
            &query.path,
            Some(&query.at),
            |worker, view, at| {
                let new_name = new_name.clone();
                Box::pin(async move {
                    worker
                        .prepare_rename(cx_ref, view, at.expect("asked at"), new_name)
                        .await
                })
            },
        )?;
        let (lines, binding) = (routed.lines.clone(), routed.binding);
        let operations = routed.answer.value.operations.clone();
        Ok(Renamed {
            answer: routed.finish(operations),
            binding,
            snapshot: lines,
        })
    }

    /// The project and inputs `path`'s view would have in `snapshot`, without routing
    /// anything: what an edit plan is checked against when it is applied (ADR 0007 §3).
    pub fn binding(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        snapshot: &Arc<dyn Snapshot>,
        path: &WorkspacePath,
    ) -> Result<ViewBinding, DomainError> {
        let plugin = self.plugin_for(Operation::PrepareRename, path)?;
        let plan = self.plan(
            cx,
            &plugin,
            Operation::PrepareRename,
            record,
            snapshot,
            path,
        )?;
        Ok(ViewBinding {
            project: plan.key.project,
            inputs: plan.spec.inputs,
        })
    }

    /// Runs `call` on the view of `path`'s project: settles the workspace's freshness first
    /// (ADR 0006 §1), checks `at` against the file's bytes at that revision, then routes.
    /// `cx` is already scoped to the workspace's repository.
    fn routed<'c, T>(
        &self,
        cx: &'c RequestContext,
        record: WorkspaceRecord,
        operation: Operation,
        path: &WorkspacePath,
        at: Option<&QueryPosition>,
        call: impl Fn(
            Arc<dyn SemanticWorker>,
            ViewId,
            Option<SourcePosition>,
        ) -> crosscut_contracts::BoxFuture<'c, SemanticResult<T>>,
    ) -> Result<Routed<T>, DomainError> {
        let plugin = self.plugin_for(operation, path)?;
        let mut attempt = 0;
        let (freshness, snapshot, (answer, used), plan) = loop {
            // Every change completed before the call, or the gap that says why not (ADR 0006
            // §1).
            let current = self.parts.indexer.current(cx, record.clone())?;
            let snapshot: Arc<dyn Snapshot> = Arc::new(current.snapshot);
            let at = at
                .map(|at| {
                    let symbols = self.parts.indexer.parts().symbols.as_ref();
                    position(cx, snapshot.as_ref(), symbols, path, at)
                })
                .transpose()?;
            let plan = self.plan(cx, &plugin, operation, record.clone(), &snapshot, path)?;
            let routed = self.on_plan(
                plan,
                || self.plan(cx, &plugin, operation, record.clone(), &snapshot, path),
                |plan| {
                    self.route(cx, &plugin, plan, &snapshot, |worker, view| {
                        call(worker, view, at.clone())
                    })
                },
            );
            match routed {
                // A file changed on disk after this revision: the next one, settled again,
                // holds the change. Where freshness could not be settled (a checkout
                // nothing watches, or a catch-up that ran out of time) nothing else
                // indexes the change, and every open or sync of a view that reads the
                // file would fail again, so the proof of a stale index asks for a pass.
                Err(DomainError::Superseded(detail)) if attempt + 1 < SUPERSEDED_ATTEMPTS => {
                    attempt += 1;
                    // Waits no longer than catch-up does; a pass still running goes on in
                    // the background, so the next call finds it done, and this one answers
                    // as it did before.
                    if !current.gaps.is_empty()
                        && !self.parts.indexer.index_within_bound(cx, record.clone())?
                    {
                        return Err(DomainError::Superseded(detail));
                    }
                }
                routed => {
                    let (answered, plan) = routed?;
                    break (current.gaps, snapshot, answered, plan);
                }
            }
        };
        let mut gaps = freshness;
        gaps.extend(plan.fallback.clone());
        let lines = [&snapshot, &used]
            .into_iter()
            .find(|candidate| candidate.revision() == answer.revision)
            .cloned();
        Ok(Routed {
            answer,
            lines,
            gaps,
            binding: ViewBinding {
                project: plan.key.project,
                inputs: plan.spec.inputs,
            },
        })
    }

    /// Why `language`'s worker for views of `workspace` was given up, if it was.
    pub fn failure(&self, workspace: WorkspaceId, language: &LanguageId) -> Option<String> {
        let entries: Vec<Arc<Entry>> = lock(&self.workers).values().cloned().collect();
        entries.into_iter().find_map(|entry| {
            if entry.key.language != *language {
                return None;
            }
            let state = lock(&entry.state);
            let failed = state.failed.clone()?;
            state
                .failed_views
                .iter()
                .any(|view| view.key.workspace == workspace)
                .then_some(failed)
        })
    }

    /// Every view of `workspace` the service holds, is opening or gave up, by language, with
    /// how far it is: what `workspace.status` reports.
    pub fn views(&self, workspace: WorkspaceId) -> Vec<(LanguageId, SemanticViewStatus)> {
        let entries: Vec<Arc<Entry>> = lock(&self.workers).values().cloned().collect();
        let mut reports = Vec::new();
        for entry in entries {
            let language = entry.key.language.clone();
            let (running, views, opening): (Option<Arc<Running>>, Vec<ViewRow>, Vec<Opening>) = {
                let state = lock(&entry.state);
                let views = state
                    .views
                    .iter()
                    .filter(|(key, _)| key.workspace == workspace)
                    .map(|(_, view)| {
                        (
                            view.id,
                            view.spec.project.clone(),
                            checkout_of(&view.identity.checkout),
                            view.fallback.clone(),
                        )
                    })
                    .collect();
                let opening = state
                    .opening
                    .iter()
                    .chain(state.reopening.iter().map(|(key, opening)| (key, opening)))
                    .filter(|(key, _)| key.workspace == workspace)
                    .map(|(_, opening)| Opening {
                        project: opening.project.clone(),
                        since: opening.since,
                        base: opening.base.clone(),
                        fallback: opening.fallback.clone(),
                    })
                    .collect();
                if let Some(reason) = &state.failed {
                    for failed in state
                        .failed_views
                        .iter()
                        .filter(|view| view.key.workspace == workspace)
                    {
                        reports.push((
                            language.clone(),
                            SemanticViewStatus {
                                project: failed.project.clone(),
                                checkout: None,
                                phase: ViewPhase::Open(Readiness::Failed {
                                    reason: reason.clone(),
                                }),
                                fallback: None,
                            },
                        ));
                    }
                }
                (state.running.clone(), views, opening)
            };
            for (id, project, checkout, fallback) in views {
                let readiness = running
                    .as_ref()
                    .map_or(Readiness::Loading, |running| running.worker.readiness(id));
                reports.push((
                    language.clone(),
                    SemanticViewStatus {
                        project,
                        checkout: Some(checkout),
                        phase: ViewPhase::Open(readiness),
                        fallback,
                    },
                ));
            }
            for opening in opening {
                let preparation = opening
                    .base
                    .as_ref()
                    .and_then(|request| self.parts.bases.preparing(request));
                reports.push((
                    language.clone(),
                    SemanticViewStatus {
                        project: opening.project,
                        checkout: None,
                        phase: ViewPhase::Opening {
                            for_: opening.since.elapsed(),
                            preparation,
                        },
                        fallback: opening.fallback,
                    },
                ));
            }
        }
        reports
    }

    /// Sends each worker's changes to `sink`.
    pub fn notify_to(&self, sink: Arc<dyn ChangeSink>) {
        self.changes.set(sink);
    }

    fn changed(&self, entry: &Entry) {
        self.changes.send(Change::Worker(entry.number));
    }

    /// Every worker with its views, by number: those of `workspace` alone when it is named,
    /// and then only the workers holding or having given up one of them.
    pub fn workers(&self, workspace: Option<WorkspaceId>) -> Vec<WorkerState> {
        let mut entries: Vec<Arc<Entry>> = lock(&self.workers).values().cloned().collect();
        entries.sort_by_key(|entry| entry.number);
        entries
            .iter()
            .filter_map(|entry| {
                let worker = self.worker_state(entry, workspace);
                (workspace.is_none() || !worker.views.is_empty()).then_some(worker)
            })
            .collect()
    }

    fn worker_state(&self, entry: &Entry, workspace: Option<WorkspaceId>) -> WorkerState {
        let wanted = |key: &ViewKey| workspace.is_none_or(|w| key.workspace == w);
        let state = lock(&entry.state);
        let run = match (&state.failed, state.starting, &state.running) {
            (Some(reason), _, _) => WorkerRun::GivenUp {
                reason: reason.clone(),
                retry_in: state
                    .retry_at
                    .map(|at| at.saturating_duration_since(Instant::now())),
            },
            (None, true, _) => WorkerRun::Starting,
            (None, false, Some(_)) => WorkerRun::Running,
            (None, false, None) => WorkerRun::Stopped,
        };
        let running = state.running.clone();
        let mut views: Vec<(ViewState, Option<ViewId>)> = state
            .views
            .iter()
            .filter(|(key, _)| wanted(key))
            .map(|(key, view)| {
                let current = running
                    .as_ref()
                    .is_some_and(|running| running.generation == view.generation);
                (
                    ViewState {
                        workspace: key.workspace,
                        language: entry.key.language.clone(),
                        project: view.spec.project.clone(),
                        revision: Some(view.snapshot.revision()),
                        readiness: Readiness::Loading,
                        checkout: Some(checkout_of(&view.identity.checkout)),
                        busy: u32::try_from(view.busy).unwrap_or(u32::MAX),
                    },
                    current.then_some(view.id),
                )
            })
            .collect();
        if let Some(reason) = &state.failed {
            for failed in state.failed_views.iter().filter(|view| wanted(&view.key)) {
                views.push((
                    ViewState {
                        workspace: failed.key.workspace,
                        language: entry.key.language.clone(),
                        project: failed.project.clone(),
                        revision: None,
                        readiness: Readiness::Failed {
                            reason: reason.clone(),
                        },
                        checkout: None,
                        busy: 0,
                    },
                    None,
                ));
            }
        }
        let policy = running.as_ref().map(|running| running.policy);
        let worker = WorkerState {
            number: entry.number,
            language: entry.key.language.clone(),
            sharing_key: entry.key.sharing.0.clone(),
            run,
            failures: state.failures,
            in_flight: u32::try_from(state.in_flight).unwrap_or(u32::MAX),
            max_views: policy.map(|policy| policy.max_views),
            max_concurrent_requests: policy.map(|policy| policy.max_concurrent_requests),
            idle_stop: policy.and_then(|policy| policy.idle_stop),
            views: Vec::new(),
        };
        drop(state);
        views.sort_by(|a, b| {
            (a.0.workspace.0, &a.0.project.key).cmp(&(b.0.workspace.0, &b.0.project.key))
        });
        // Readiness is the worker's to say, asked with nothing held.
        WorkerState {
            views: views
                .into_iter()
                .map(|(mut view, id)| {
                    if let (Some(id), Some(running)) = (id, &running) {
                        view.readiness = running.worker.readiness(id);
                    }
                    view
                })
                .collect(),
            ..worker
        }
    }

    /// Stops the numbered worker and starts it again with its views reopened, clearing its
    /// failures and any give-up. A worker not running is started. Waits first for a start
    /// already under way.
    pub fn restart_worker(
        &self,
        cx: &RequestContext,
        number: WorkerNumber,
    ) -> Result<WorkerState, DomainError> {
        let entry = lock(&self.workers)
            .values()
            .find(|entry| entry.number == number)
            .cloned()
            .ok_or_else(|| {
                DomainError::InvalidArgument(format!(
                    "no worker {} in this daemon; list the workers again",
                    number.0
                ))
            })?;
        let (old, views) = {
            let mut state = lock(&entry.state);
            while state.starting {
                cx.check()?;
                state = wait(&entry.changed, state);
            }
            let old = state.running.take();
            // Work begun on the old worker installs nothing, and its supervisor leaves the
            // restart to this call.
            state.generation += 1;
            state.starting = true;
            state.failed = None;
            state.retry_at = None;
            state.failures = 0;
            state.give_ups = 0;
            state.failed_views.clear();
            entry.changed.notify_all();
            let views: Vec<(ViewKey, OpenView)> = state.views.drain().collect();
            (old, views)
        };
        if let Some(old) = old {
            self.parts.runtime.block_on(old.worker.shutdown());
        }
        let started = self.parts.runtime.block_on(async {
            let (worker, policy) = self.start(cx, &entry).await?;
            let (reopened, _) = reopen(cx, &worker, views).await;
            Ok::<_, DomainError>((worker, policy, reopened))
        });
        let running = {
            let mut state = lock(&entry.state);
            state.starting = false;
            entry.changed.notify_all();
            match started {
                Ok((worker, policy, reopened)) => {
                    let running = state.install((worker, policy));
                    for (key, mut view) in reopened {
                        view.generation = running.generation;
                        state.views.insert(key, view);
                    }
                    running
                }
                Err(error) => {
                    if counts(&error) {
                        state.failures += 1;
                    }
                    return Err(error);
                }
            }
        };
        self.changed(&entry);
        self.supervise(entry.clone(), running);
        Ok(self.worker_state(&entry, None))
    }

    /// Opens the views of the workspace's projects at its current revision, as each
    /// semantic plugin's discovery lists them, up to [`MAX_WARMED`] in all.
    pub fn warm(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
    ) -> Result<WarmReport, DomainError> {
        let current = self.parts.indexer.current(cx, record.clone())?;
        let snapshot: Arc<dyn Snapshot> = Arc::new(current.snapshot);
        let revision = snapshot.revision();
        let mut views = Vec::new();
        let mut complete = true;
        let mut left = MAX_WARMED;
        for plugin in &self.parts.plugins {
            let (Some(discovery), Some(_)) = (plugin.projects(), plugin.semantic()) else {
                continue;
            };
            let settings = self.settings_of(cx, plugin, &record)?;
            let mut after: Option<String> = None;
            loop {
                if left == 0 {
                    complete = false;
                    break;
                }
                let asked = left.min(PAGE_LIMIT);
                let page = discovery.discover(
                    cx,
                    snapshot.as_ref(),
                    &settings,
                    after.as_deref(),
                    asked,
                )?;
                let full = page.len() >= asked as usize;
                after = page.last().map(|project| project.key.clone());
                for project in page {
                    left -= 1;
                    let outcome = self.warm_one(
                        cx,
                        plugin,
                        record.clone(),
                        &snapshot,
                        settings.clone(),
                        project.clone(),
                    );
                    if let WarmOutcome::Failed(error @ DomainError::Cancelled) = outcome {
                        return Err(error);
                    }
                    views.push(WarmedView {
                        language: plugin.id(),
                        project,
                        outcome,
                    });
                }
                if !full {
                    break;
                }
            }
        }
        Ok(WarmReport {
            workspace: record.id,
            revision,
            views,
            complete,
        })
    }

    fn warm_one(
        &self,
        cx: &RequestContext,
        plugin: &Arc<dyn LanguagePlugin>,
        record: WorkspaceRecord,
        snapshot: &Arc<dyn Snapshot>,
        settings: SettingValue,
        project: ProjectCandidate,
    ) -> WarmOutcome {
        let warmed = (|| {
            let planned = || {
                self.plan_project(
                    cx,
                    plugin,
                    Operation::Definition,
                    record.clone(),
                    snapshot,
                    settings.clone(),
                    project.clone(),
                )
            };
            let (open, _) = self.on_plan(planned()?, planned, |plan| {
                let entry = self.entry(
                    WorkerKey {
                        language: plugin.id(),
                        sharing: plan.placement.sharing_key.clone(),
                    },
                    plugin,
                );
                let open = {
                    let state = lock(&entry.state);
                    state.views.get(&plan.key).is_some_and(|view| {
                        view.identity == plan.identity
                            && view.snapshot.revision().sequence >= snapshot.revision().sequence
                            && state
                                .running
                                .as_ref()
                                .is_some_and(|running| running.generation == view.generation)
                    })
                };
                let (_running, lease) = self.hold(cx, &entry, plan, snapshot)?;
                drop(lease);
                Ok(open)
            })?;
            Ok::<_, DomainError>(open)
        })();
        match warmed {
            Ok(true) => WarmOutcome::AlreadyOpen,
            Ok(false) => WarmOutcome::Opened,
            Err(error) => WarmOutcome::Failed(error),
        }
    }

    /// Closes every view of a workspace no client has attached any longer (ADR 0003 §3).
    pub fn release(&self, workspace: WorkspaceId) {
        let entries: Vec<Arc<Entry>> = lock(&self.workers).values().cloned().collect();
        for entry in entries {
            let (running, closed) = {
                let mut state = lock(&entry.state);
                let keys: Vec<ViewKey> = state
                    .views
                    .keys()
                    .filter(|key| key.workspace == workspace)
                    .copied()
                    .collect();
                let closed: Vec<OpenView> = keys
                    .iter()
                    .filter_map(|key| state.views.remove(key))
                    .collect();
                state
                    .failed_views
                    .retain(|view| view.key.workspace != workspace);
                entry.changed.notify_all();
                (state.running.clone(), closed)
            };
            if !closed.is_empty() {
                self.changed(&entry);
            }
            if let Some(running) = running {
                for view in closed {
                    let worker = running.worker.clone();
                    self.parts.runtime.spawn(async move {
                        worker.close_view(view.id).await;
                    });
                }
            }
        }
    }

    /// The plugin that owns `path` and can answer semantic calls for it.
    fn plugin_for(
        &self,
        operation: Operation,
        path: &WorkspacePath,
    ) -> Result<Arc<dyn LanguagePlugin>, DomainError> {
        let owner = self
            .parts
            .plugins
            .iter()
            .find(|plugin| plugin.recognizes(path))
            .ok_or_else(|| DomainError::Unavailable {
                operation,
                reason: format!("no language owns {}", path.as_str()),
            })?;
        if owner.semantic().is_none() || owner.projects().is_none() {
            return Err(DomainError::Unavailable {
                operation,
                reason: format!(
                    "{} has no compiler-backed provider in this daemon",
                    owner.display_name()
                ),
            });
        }
        // An operation the plugin does not offer never reaches its backend.
        if let Availability::Unavailable { reason } = owner.capabilities().get(operation) {
            return Err(DomainError::Unavailable { operation, reason });
        }
        Ok(owner.clone())
    }

    /// The view of `path`'s project in `snapshot`, placed by its backend.
    fn plan(
        &self,
        cx: &RequestContext,
        plugin: &Arc<dyn LanguagePlugin>,
        operation: Operation,
        record: WorkspaceRecord,
        snapshot: &Arc<dyn Snapshot>,
        path: &WorkspacePath,
    ) -> Result<Plan, DomainError> {
        let discovery = plugin.projects().expect("checked by plugin_for");
        let settings = self.settings_of(cx, plugin, &record)?;
        let project = discovery
            .contexts_for(cx, snapshot.as_ref(), &settings, path)?
            .into_iter()
            .next()
            .ok_or_else(|| DomainError::Unavailable {
                operation,
                reason: format!(
                    "no {} project in the workspace interprets {}",
                    plugin.display_name(),
                    path.as_str()
                ),
            })?;
        self.plan_project(cx, plugin, operation, record, snapshot, settings, project)
    }

    /// The plugin's table of the workspace's `crosscut.toml`.
    fn settings_of(
        &self,
        cx: &RequestContext,
        plugin: &Arc<dyn LanguagePlugin>,
        record: &WorkspaceRecord,
    ) -> Result<SettingValue, DomainError> {
        Ok(self
            .parts
            .settings
            .read(cx, &record.root)?
            .languages
            .remove(&plugin.id())
            .unwrap_or_else(SettingValue::empty_table))
    }

    /// The view of `project` in `snapshot`, placed by its backend.
    #[allow(clippy::too_many_arguments)]
    fn plan_project(
        &self,
        cx: &RequestContext,
        plugin: &Arc<dyn LanguagePlugin>,
        operation: Operation,
        record: WorkspaceRecord,
        snapshot: &Arc<dyn Snapshot>,
        settings: SettingValue,
        project: ProjectCandidate,
    ) -> Result<Plan, DomainError> {
        let discovery = plugin.projects().expect("checked by the caller");
        let backend = plugin.semantic().expect("checked by the caller");
        let language = plugin.id();
        let semantic_inputs = discovery.inputs(cx, snapshot.as_ref(), &settings, &project)?;
        let mut contents = Vec::with_capacity(semantic_inputs.files.len());
        for file in &semantic_inputs.files {
            let entry = snapshot.entry(cx, file).map_err(snapshot_error)?;
            contents.push((file.clone(), entry.map(|entry| entry.content)));
        }
        let fingerprint = inputs::fingerprint(&semantic_inputs, &contents, &settings);
        let snapshot_base = snapshot.base();
        let base = match snapshot_base
            .as_ref()
            .and_then(|base| base.tree.clone().map(|tree| (tree, base.conversion)))
        {
            Some((tree, conversion)) => Some(ViewBase {
                tree,
                conversion,
                inputs_changed: inputs_differ(cx, snapshot.as_ref(), &semantic_inputs)?,
            }),
            None => None,
        };
        let key = ViewKey {
            workspace: record.id,
            project: project_id(record.id, &language, &project.key),
        };
        let spec = ViewSpec {
            repository: record.repository,
            workspace: record.id,
            root: record.root.clone(),
            project_id: key.project,
            project,
            inputs: fingerprint,
            settings,
            base,
        };
        let mut spec = spec;
        let mut placement = backend.place(&spec);
        copy_into_base(&mut placement, self.parts.bases.as_ref(), &record.root)?;
        // A base that failed to prepare (a commit that does not build) is not waited on
        // again: the view reads the workspace's own checkout, as one whose inputs changed
        // does, and every answer says why.
        let mut fallback = None;
        if let (CheckoutChoice::SharedBase(base_spec), Some(base)) =
            (&placement.checkout, spec.base.as_ref())
            && let Some(reason) = self.parts.bases.failed(&BaseCheckoutRequest {
                repository: record.repository,
                source: record.root.clone(),
                tree: base.tree.clone(),
                conversion: base.conversion,
                spec: base_spec.clone(),
            })
        {
            let tree = base.tree.clone();
            if let Some(base) = spec.base.as_mut() {
                base.inputs_changed = true;
            }
            placement = backend.place(&spec);
            if let CheckoutChoice::SharedBase(_) = &placement.checkout {
                return Err(DomainError::Unavailable {
                    operation,
                    reason: format!(
                        "the base checkout of {} did not prepare: {reason}",
                        plugin.display_name()
                    ),
                });
            }
            fallback = Some(CoverageGap {
                reason: GapReason::Other,
                path: None,
                detail: format!(
                    "the base checkout of the committed tree {} did not prepare, so this \
                     answer comes from the workspace's own files, which can resolve less than \
                     a prepared base: {reason}",
                    tree.0
                ),
            });
        }
        if let CheckoutChoice::SharedBase(_) = &placement.checkout
            && !spec.base.as_ref().is_some_and(|base| !base.inputs_changed)
        {
            return Err(DomainError::Internal(format!(
                "{} placed a view on a shared base checkout although {}",
                plugin.display_name(),
                if spec.base.is_none() {
                    "its snapshot has no base tree"
                } else {
                    "its semantic inputs differ from the base's"
                }
            )));
        }
        let identity = Identity {
            inputs: fingerprint.0,
            base_map: snapshot_base.as_ref().map(|base| base.map),
            base: spec
                .base
                .as_ref()
                .map(|base| (base.tree.clone(), base.conversion)),
            checkout: placement.checkout.clone(),
        };
        Ok(Plan {
            operation,
            key,
            spec,
            placement,
            identity,
            record,
            fallback,
        })
    }

    /// Runs `run` on `plan`; when that fails because the plan's shared base failed to prepare
    /// meanwhile, plans again (the view then reads the workspace's own checkout) and runs it
    /// on the new plan. Returns the result and the plan it came from, whose `fallback` gap
    /// the answer carries.
    fn on_plan<T>(
        &self,
        plan: Plan,
        replan: impl FnOnce() -> Result<Plan, DomainError>,
        mut run: impl FnMut(&Plan) -> Result<T, DomainError>,
    ) -> Result<(T, Plan), DomainError> {
        match run(&plan) {
            Err(_)
                if plan.fallback.is_none()
                    && matches!(plan.placement.checkout, CheckoutChoice::SharedBase(_))
                    && self.base_failure(&plan).is_some() =>
            {
                let plan = replan()?;
                let value = run(&plan)?;
                Ok((value, plan))
            }
            other => other.map(|value| (value, plan)),
        }
    }

    /// Why the shared base `plan` places its view on failed to prepare, while that stands.
    fn base_failure(&self, plan: &Plan) -> Option<String> {
        self.parts.bases.failed(&base_request(plan)?)
    }

    fn entry(&self, key: WorkerKey, plugin: &Arc<dyn LanguagePlugin>) -> Arc<Entry> {
        lock(&self.workers)
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Entry {
                    number: WorkerNumber(self.next_number.fetch_add(1, Ordering::Relaxed)),
                    key,
                    plugin: plugin.clone(),
                    state: Mutex::default(),
                    changed: Condvar::new(),
                })
            })
            .clone()
    }

    /// Runs `call` on the plan's view, opening, syncing and restarting as needed. Returns
    /// the answer with the snapshot the view held when the call started.
    fn route<'c, T>(
        &self,
        cx: &'c RequestContext,
        plugin: &Arc<dyn LanguagePlugin>,
        plan: &Plan,
        snapshot: &Arc<dyn Snapshot>,
        call: impl Fn(
            Arc<dyn SemanticWorker>,
            ViewId,
        ) -> crosscut_contracts::BoxFuture<'c, SemanticResult<T>>,
    ) -> Result<(Answer<T>, Arc<dyn Snapshot>), DomainError> {
        let entry = self.entry(
            WorkerKey {
                language: plugin.id(),
                sharing: plan.placement.sharing_key.clone(),
            },
            plugin,
        );
        loop {
            let (running, lease) = self.hold(cx, &entry, plan, snapshot)?;
            let interactive = Arc::new(AtomicBool::new(cx.class == WorkClass::Interactive));
            let Some(slot) = running.requests.acquire(cx, interactive) else {
                return Err(cx.interruption().map_or(DomainError::Cancelled, Into::into));
            };
            let result = self
                .parts
                .runtime
                .block_on(call(running.worker.clone(), lease.view));
            drop(slot);
            let used = lease.snapshot.clone();
            drop(lease);
            match result {
                Ok(answer) => {
                    let mut state = lock(&entry.state);
                    if state.generation == running.generation {
                        state.failures = 0;
                        state.give_ups = 0;
                        state.failed_views.clear();
                    }
                    return Ok((answer, used));
                }
                // A worker that stopped under the call is restarted by its supervisor; the
                // call goes again on its successor.
                Err(_) if lock(&entry.state).generation != running.generation => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// The plan's view held open on the entry's running worker, starting the worker and
    /// opening the view as needed.
    fn hold<'e>(
        &self,
        cx: &RequestContext,
        entry: &'e Arc<Entry>,
        plan: &Plan,
        snapshot: &Arc<dyn Snapshot>,
    ) -> Result<(Arc<Running>, Lease<'e>), DomainError> {
        loop {
            let running = self.running(cx, entry, plan)?;
            match self.lease(cx, entry, &running, plan, snapshot) {
                Ok(Some(lease)) => return Ok((running, lease)),
                // The worker was replaced meanwhile: start over on its successor.
                Ok(None) => {}
                Err(Failure::Plain(error)) => return Err(error),
                Err(Failure::Open(error)) => self.failed_open(cx, entry, plan, &error)?,
            }
        }
    }

    /// The entry's running worker, started when there is none. Waits for a start or restart
    /// another caller or the supervisor began.
    fn running(
        &self,
        cx: &RequestContext,
        entry: &Arc<Entry>,
        plan: &Plan,
    ) -> Result<Arc<Running>, DomainError> {
        let mut state = lock(&entry.state);
        loop {
            state.retry_if_due(self.options.restarts);
            if let Some(reason) = &state.failed {
                let reason = reason.clone();
                state.remember(plan.key, &plan.spec.project);
                return Err(given_up(&entry.plugin, plan.operation, &reason));
            }
            if let Some(running) = &state.running {
                return Ok(running.clone());
            }
            if !state.starting {
                break;
            }
            cx.check()?;
            state = wait(&entry.changed, state);
        }
        state.starting = true;
        drop(state);
        let started = self.parts.runtime.block_on(self.start(cx, entry));
        let mut state = lock(&entry.state);
        state.starting = false;
        entry.changed.notify_all();
        match started {
            Ok(running) => {
                let running = state.install(running);
                drop(state);
                self.changed(entry);
                self.supervise(entry.clone(), running.clone());
                Ok(running)
            }
            Err(error) => {
                if counts(&error) {
                    state.failures += 1;
                    if state.failures > self.options.restarts {
                        state.give_up(error.to_string(), self.options.retry_given_up);
                        state.remember(plan.key, &plan.spec.project);
                        drop(state);
                        self.changed(entry);
                        return Err(given_up(&entry.plugin, plan.operation, &error.to_string()));
                    }
                }
                Err(for_call(error, plan.operation))
            }
        }
    }

    /// Starts a worker for the entry's key and raises the base checkouts' grace to its idle
    /// stop. Installs nothing.
    async fn start(
        &self,
        cx: &RequestContext,
        entry: &Entry,
    ) -> Result<(Arc<dyn SemanticWorker>, WorkerPolicy), DomainError> {
        let backend = entry
            .plugin
            .semantic()
            .expect("only semantic plugins get entries");
        let worker = backend
            .start_worker(cx, entry.key.sharing.clone(), self.parts.host.clone())
            .await?;
        let policy = worker.policy();
        if let Some(idle) = policy.idle_stop {
            self.parts.bases.grace_at_least(idle);
        }
        Ok((worker, policy))
    }

    /// A view that would not open counts as a failure of its worker. Past the bound the
    /// worker is given up; otherwise the call waits out the backoff and tries again.
    fn failed_open(
        &self,
        cx: &RequestContext,
        entry: &Entry,
        plan: &Plan,
        error: &DomainError,
    ) -> Result<(), DomainError> {
        if !counts(error) {
            return Err(for_call(error.clone(), plan.operation));
        }
        let failures = {
            let mut state = lock(&entry.state);
            state.failures += 1;
            if state.failures > self.options.restarts {
                let reason = error.to_string();
                state.give_up(reason.clone(), self.options.retry_given_up);
                state.remember(plan.key, &plan.spec.project);
                entry.changed.notify_all();
                drop(state);
                self.changed(entry);
                return Err(given_up(&entry.plugin, plan.operation, &reason));
            }
            state.failures
        };
        let until = Instant::now() + self.backoff(failures);
        while Instant::now() < until {
            cx.check()?;
            std::thread::sleep(RequestContext::POLL);
        }
        Ok(())
    }

    fn backoff(&self, failures: u32) -> Duration {
        self.options
            .restart_backoff
            .saturating_mul(1 << failures.saturating_sub(1).min(16))
    }

    /// Holds the plan's view on `running`, open and at `snapshot`'s revision or newer.
    /// `None` when the worker was replaced meanwhile.
    fn lease<'e>(
        &self,
        cx: &RequestContext,
        entry: &'e Arc<Entry>,
        running: &Arc<Running>,
        plan: &Plan,
        snapshot: &Arc<dyn Snapshot>,
    ) -> Result<Option<Lease<'e>>, Failure> {
        let mut state = lock(&entry.state);
        // When this call began waiting for the view's open, which it gives up at `open_wait`.
        let mut waiting_since: Option<Instant> = None;
        loop {
            cx.check().map_err(|why| Failure::Plain(why.into()))?;
            if let Some(reason) = &state.failed {
                return Err(Failure::Plain(given_up(
                    &entry.plugin,
                    plan.operation,
                    reason,
                )));
            }
            if state.generation != running.generation {
                return Ok(None);
            }
            let wanted = snapshot.revision().sequence;
            if !state.views.contains_key(&plan.key) {
                // An open that failed with nobody there to see it: this call takes it up.
                if let Some((generation, error)) = state.open_failures.remove(&plan.key)
                    && generation == running.generation
                {
                    return Err(Failure::Open(error));
                }
                // The view is being opened, by this call a moment ago or by another: wait for
                // it, but not past `open_wait`.
                if let Some(opening) = state.opening.get(&plan.key) {
                    let since = *waiting_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= self.options.open_wait {
                        let (opened_for, base) = (opening.since.elapsed(), opening.base.clone());
                        drop(state);
                        return Err(Failure::Plain(DomainError::Busy(
                            self.still_opening(entry, plan, opened_for, base),
                        )));
                    }
                    state = wait(&entry.changed, state);
                    continue;
                }
            }
            match state.views.get_mut(&plan.key) {
                Some(view)
                    if view.generation == running.generation && view.identity == plan.identity =>
                {
                    if view.syncing {
                        state = wait(&entry.changed, state);
                        continue;
                    }
                    if view.snapshot.revision().sequence >= wanted {
                        view.busy += 1;
                        view.last_used = Instant::now();
                        let lease = Lease {
                            entry,
                            key: plan.key,
                            view: view.id,
                            generation: running.generation,
                            snapshot: view.snapshot.clone(),
                        };
                        state.in_flight += 1;
                        return Ok(Some(lease));
                    }
                    // A newer revision on the same base: the worker reconciles its documents.
                    view.syncing = true;
                    let (id, previous) = (view.id, view.snapshot.clone());
                    drop(state);
                    let synced = self.sync(cx, running, id, &previous, snapshot);
                    state = lock(&entry.state);
                    let failed = match state.views.get_mut(&plan.key) {
                        Some(view) if view.id == id && view.generation == running.generation => {
                            view.syncing = false;
                            match synced {
                                Ok(()) => {
                                    view.snapshot = snapshot.clone();
                                    false
                                }
                                Err(_) => true,
                            }
                        }
                        _ => false,
                    };
                    entry.changed.notify_all();
                    if failed {
                        // Reopened below at the revision wanted.
                        let removed = state.views.remove(&plan.key);
                        drop(state);
                        if let Some(view) = removed {
                            self.close(running, view);
                        }
                        state = lock(&entry.state);
                    }
                    if let Err(error) = synced
                        && !counts(&error)
                    {
                        return Err(Failure::Plain(error));
                    }
                }
                Some(view) => {
                    // Opened on another worker, or with another base or inputs: closed once
                    // no request uses it, then opened again.
                    if view.busy > 0 || view.syncing {
                        state = wait(&entry.changed, state);
                        continue;
                    }
                    let removed = state.views.remove(&plan.key).expect("present");
                    drop(state);
                    if removed.generation == running.generation {
                        self.close(running, removed);
                    }
                    state = lock(&entry.state);
                }
                None => {
                    let held = state
                        .views
                        .values()
                        .filter(|view| view.generation == running.generation)
                        .count()
                        + state.opening.len();
                    if held >= running.policy.max_views as usize {
                        // Make room by closing the view used longest ago that nothing uses.
                        let victim = state
                            .views
                            .iter()
                            .filter(|(_, view)| view.busy == 0 && !view.syncing)
                            .min_by_key(|(_, view)| view.last_used)
                            .map(|(key, _)| *key);
                        let Some(victim) = victim else {
                            state = wait(&entry.changed, state);
                            continue;
                        };
                        let removed = state.views.remove(&victim).expect("present");
                        drop(state);
                        if removed.generation == running.generation {
                            self.close(running, removed);
                        }
                        state = lock(&entry.state);
                        continue;
                    }
                    state.opening.insert(
                        plan.key,
                        Opening {
                            project: plan.spec.project.clone(),
                            since: Instant::now(),
                            base: base_request(plan),
                            fallback: plan.fallback.as_ref().map(|gap| gap.detail.clone()),
                        },
                    );
                    drop(state);
                    // The open runs on a thread of its own and no call cancels it: a call
                    // that gives up waiting leaves it going, and the next one finds it open.
                    let Some(this) = self.this.upgrade() else {
                        return Err(Failure::Plain(DomainError::Unavailable {
                            operation: plan.operation,
                            reason: "the semantic service is shutting down".into(),
                        }));
                    };
                    let background = RequestContext {
                        deadline: None,
                        cancel: Arc::new(NeverCancelled),
                        ..cx.clone()
                    };
                    let (opened_on, running, plan, snapshot) = (
                        entry.clone(),
                        running.clone(),
                        plan.clone(),
                        snapshot.clone(),
                    );
                    std::thread::Builder::new()
                        .name("semantic-open".into())
                        .spawn(move || {
                            this.finish_open(&background, &opened_on, &running, &plan, &snapshot);
                        })
                        .expect("a thread to open the view on");
                    state = lock(&entry.state);
                }
            }
        }
    }

    /// Opens the plan's view and records the outcome for the calls waiting on it: the view
    /// installed, or the failure for the first call that comes to take it up.
    fn finish_open(
        &self,
        cx: &RequestContext,
        entry: &Entry,
        running: &Arc<Running>,
        plan: &Plan,
        snapshot: &Arc<dyn Snapshot>,
    ) {
        let opened = self.open(cx, running, plan, snapshot);
        let mut state = lock(&entry.state);
        state.opening.remove(&plan.key);
        let current = state.generation == running.generation;
        match opened {
            Ok((id, source)) if current => {
                state.views.insert(
                    plan.key,
                    OpenView {
                        id,
                        generation: running.generation,
                        identity: plan.identity.clone(),
                        spec: plan.spec.clone(),
                        source,
                        snapshot: snapshot.clone(),
                        busy: 0,
                        syncing: false,
                        last_used: Instant::now(),
                        fallback: plan.fallback.as_ref().map(|gap| gap.detail.clone()),
                    },
                );
                entry.changed.notify_all();
                drop(state);
                self.changed(entry);
            }
            Err(error) if current => {
                state
                    .open_failures
                    .insert(plan.key, (running.generation, error));
                entry.changed.notify_all();
            }
            _ => entry.changed.notify_all(),
        }
    }

    /// What a call that stopped waiting for a view's open tells its caller: the phase and how
    /// long it has taken, in the words `workspace.status` uses.
    fn still_opening(
        &self,
        entry: &Entry,
        plan: &Plan,
        opened_for: Duration,
        base: Option<BaseCheckoutRequest>,
    ) -> String {
        let phase = match base.and_then(|request| self.parts.bases.preparing(&request)) {
            Some(preparation) => format!(
                "preparing the base checkout ({}, {} s)",
                preparation.activity,
                preparation.running_for.as_secs()
            ),
            None => "opening the view on the server".into(),
        };
        format!(
            "the {} view of {} is still opening: {phase}, {} s so far; retry shortly",
            entry.plugin.id(),
            plan.spec.project.display_name,
            opened_for.as_secs()
        )
    }

    /// Where the view reads, then the view opened on `running`.
    fn open(
        &self,
        cx: &RequestContext,
        running: &Running,
        plan: &Plan,
        snapshot: &Arc<dyn Snapshot>,
    ) -> Result<(ViewId, ViewSource), DomainError> {
        let source = match base_request(plan) {
            None => ViewSource::Own(self.activity(plan.record.id)),
            Some(request) => {
                // A base that fails to prepare is the tree's failure, not the worker's: it does
                // not count toward giving the worker up, and the call plans again.
                let acquired = self
                    .parts
                    .runtime
                    .block_on(self.parts.bases.acquire(cx, request.clone()));
                match acquired {
                    Ok(base) => ViewSource::Base(base),
                    Err(error) => {
                        return Err(match self.parts.bases.failed(&request) {
                            Some(reason) => DomainError::Unavailable {
                                operation: plan.operation,
                                reason,
                            },
                            None => error,
                        });
                    }
                }
            }
        };
        let id = self.parts.runtime.block_on(running.worker.open_view(
            cx,
            plan.spec.clone(),
            snapshot.clone(),
            source.clone(),
        ))?;
        Ok((id, source))
    }

    /// What a view on its own checkout asks about the disk. A checkout no client has open
    /// has no watch: its answers already carry the `checkout_unwatched` gap, so this reports
    /// no change of its own.
    fn activity(&self, workspace: WorkspaceId) -> Arc<dyn CheckoutActivity> {
        self.parts
            .indexer
            .activity(workspace)
            .unwrap_or_else(|| Arc::new(Unknown))
    }

    fn sync(
        &self,
        cx: &RequestContext,
        running: &Running,
        id: ViewId,
        previous: &Arc<dyn Snapshot>,
        next: &Arc<dyn Snapshot>,
    ) -> Result<(), DomainError> {
        let delta = delta(cx, previous.as_ref(), next.as_ref())?;
        self.parts
            .runtime
            .block_on(running.worker.sync_view(cx, id, delta, next.clone()))
    }

    fn close(&self, running: &Running, view: OpenView) {
        self.parts
            .runtime
            .block_on(running.worker.close_view(view.id));
    }

    /// One task per running worker: it waits for the worker to stop, then restarts it and
    /// reopens its views, or for it to be idle, then shuts it down.
    fn supervise(&self, entry: Arc<Entry>, running: Arc<Running>) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        self.parts.runtime.spawn(async move {
            let stopped = running.worker.stopped();
            tokio::pin!(stopped);
            let reason = loop {
                match running.policy.idle_stop {
                    None => break (&mut stopped).await,
                    Some(idle) => {
                        tokio::select! {
                            reason = &mut stopped => break reason,
                            () = tokio::time::sleep(this.options.idle_check.min(idle)) => {
                                if this.stop_if_idle(&entry, &running, idle).await {
                                    return;
                                }
                            }
                        }
                    }
                }
            };
            this.restart(&entry, &running, reason).await;
        });
    }

    /// Shuts the worker down when it has served nothing and held no busy view for `idle`.
    async fn stop_if_idle(&self, entry: &Entry, running: &Running, idle: Duration) -> bool {
        {
            let mut state = lock(&entry.state);
            if state.generation != running.generation {
                return true;
            }
            let quiet = state.in_flight == 0
                && state.opening.is_empty()
                && state
                    .views
                    .values()
                    .all(|view| view.busy == 0 && !view.syncing)
                && state.last_used.is_none_or(|at| at.elapsed() >= idle);
            if !quiet || state.starting {
                return false;
            }
            state.running = None;
            state.generation += 1;
            // Dropping the views releases their base checkouts, which the store keeps
            // prepared for its grace period.
            state.views.clear();
            entry.changed.notify_all();
        }
        self.changed(entry);
        running.worker.shutdown().await;
        true
    }

    /// Starts a new worker for a stopped one and reopens its views, backing off between
    /// failures and giving up past the bound.
    async fn restart(&self, entry: &Arc<Entry>, stopped: &Running, mut reason: String) {
        let mut views: Vec<(ViewKey, OpenView)> = {
            let mut state = lock(&entry.state);
            if state.generation != stopped.generation {
                return;
            }
            state.running = None;
            state.generation += 1;
            state.starting = true;
            entry.changed.notify_all();
            let views: Vec<(ViewKey, OpenView)> = state.views.drain().collect();
            let since = Instant::now();
            state.reopening = views
                .iter()
                .map(|(key, view)| {
                    (
                        *key,
                        Opening {
                            project: view.spec.project.clone(),
                            since,
                            base: None,
                            fallback: view.fallback.clone(),
                        },
                    )
                })
                .collect();
            views
        };
        loop {
            let failures = {
                let mut state = lock(&entry.state);
                state.failures += 1;
                if state.failures > self.options.restarts {
                    state.give_up(reason.clone(), self.options.retry_given_up);
                    for (key, view) in &views {
                        state.remember(*key, &view.spec.project);
                    }
                    state.starting = false;
                    state.reopening.clear();
                    entry.changed.notify_all();
                    drop(state);
                    self.changed(entry);
                    return;
                }
                state.failures
            };
            tokio::time::sleep(self.backoff(failures)).await;
            let cx = RequestContext::background();
            let (worker, policy) = match self.start(&cx, entry).await {
                Ok(started) => started,
                Err(error) => {
                    reason = error.to_string();
                    continue;
                }
            };
            let (reopened, failed) = reopen(&cx, &worker, std::mem::take(&mut views)).await;
            if let Some(why) = failed
                && reopened.is_empty()
            {
                worker.shutdown().await;
                reason = why;
                views = reopened;
                continue;
            }
            let running = {
                let mut state = lock(&entry.state);
                state.starting = false;
                state.reopening.clear();
                let running = state.install((worker, policy));
                for (key, mut view) in reopened {
                    view.generation = running.generation;
                    state.views.insert(key, view);
                }
                entry.changed.notify_all();
                running
            };
            self.changed(entry);
            self.supervise(entry.clone(), running);
            return;
        }
    }
}

/// Opens `views` again on a new worker. Returns those that opened, and the first failure;
/// a view that failed is opened again by the next call that needs it.
async fn reopen(
    cx: &RequestContext,
    worker: &Arc<dyn SemanticWorker>,
    views: Vec<(ViewKey, OpenView)>,
) -> (Vec<(ViewKey, OpenView)>, Option<String>) {
    let mut reopened = Vec::with_capacity(views.len());
    let mut failed = None;
    for (key, view) in views {
        let cx = cx.for_repository(view.spec.repository);
        match worker
            .open_view(
                &cx,
                view.spec.clone(),
                view.snapshot.clone(),
                view.source.clone(),
            )
            .await
        {
            // The generation is set as the worker is installed.
            Ok(id) => reopened.push((
                key,
                OpenView {
                    id,
                    busy: 0,
                    syncing: false,
                    ..view
                },
            )),
            Err(error) => {
                failed.get_or_insert(error.to_string());
            }
        }
    }
    (reopened, failed)
}

/// A call's answer from its worker, with the snapshot whose bytes its locations are read
/// against (the one at the answer's revision, if the service still holds it) and the gaps
/// freshness left.
struct Routed<T> {
    answer: Answer<T>,
    lines: Option<Arc<dyn Snapshot>>,
    gaps: Vec<CoverageGap>,
    binding: ViewBinding,
}

impl<T> Routed<T> {
    /// The answer carrying `value`, with the freshness gaps joined to its coverage.
    fn finish<U>(self, value: U) -> Answer<U> {
        let mut coverage = self.answer.coverage;
        if !self.gaps.is_empty() {
            match &mut coverage {
                Coverage::Complete => coverage = Coverage::Partial(self.gaps),
                Coverage::Partial(gaps) => gaps.extend(self.gaps),
            }
        }
        Answer {
            revision: self.answer.revision,
            provenance: self.answer.provenance,
            coverage,
            value,
        }
    }
}

/// A file's bytes at the answer's revision, with its lines.
type Read = (Arc<[u8]>, LineIndex);

/// Gives locations the lines they span, reading each workspace file once at the answer's
/// revision. A file outside the workspace, a generated document, or a revision the service
/// no longer holds has none.
struct Lines<'c> {
    cx: &'c RequestContext,
    snapshot: Option<Arc<dyn Snapshot>>,
    texts: HashMap<WorkspacePath, Option<Read>>,
}

impl<'c> Lines<'c> {
    fn new(cx: &'c RequestContext, snapshot: Option<Arc<dyn Snapshot>>) -> Self {
        Self {
            cx,
            snapshot,
            texts: HashMap::new(),
        }
    }

    fn locate(&mut self, location: ResolvedLocation) -> AnsweredLocation {
        let read = match (&location.file, &self.snapshot) {
            (ResolvedFile::Workspace(path), Some(snapshot)) => self
                .texts
                .entry(path.clone())
                .or_insert_with(|| {
                    let bytes = snapshot.read(self.cx, path).ok()?;
                    let index = LineIndex::of_bytes(&bytes)?;
                    Some((bytes, index))
                })
                .as_ref(),
            _ => None,
        };
        AnsweredLocation {
            lines: read.map(|(_, index)| index.span(location.range)),
            span: read.and_then(|(bytes, index)| index.char_span(bytes, location.range)),
            file: location.file,
            range: location.range,
        }
    }
}

fn answered_item(lines: &mut Lines<'_>, item: &CallItem) -> AnsweredCallItem {
    AnsweredCallItem {
        name: item.name.clone(),
        kind: item.kind.clone(),
        detail: item.detail.clone(),
        location: lines.locate(item.location.clone()),
    }
}

/// A cursor names the workspace it was issued for; another workspace's is refused before
/// anything is routed.
fn owned_cursor(workspace: WorkspaceId, page: &PageRequest) -> Result<(), DomainError> {
    match &page.after {
        Some(cursor) if cursor.revision.workspace_id != workspace => Err(
            DomainError::InvalidArgument("the cursor was issued for another workspace".into()),
        ),
        _ => Ok(()),
    }
}

/// Why a lease failed: a view that would not open counts against the worker.
enum Failure {
    Plain(DomainError),
    Open(DomainError),
}

/// A view held for one request; dropping it lets the view be closed or evicted.
struct Lease<'e> {
    entry: &'e Entry,
    key: ViewKey,
    view: ViewId,
    /// A restarted worker may reuse the view's ID, so the generation tells them apart.
    generation: u64,
    snapshot: Arc<dyn Snapshot>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.entry.state);
        state.in_flight -= 1;
        state.last_used = Some(Instant::now());
        if let Some(view) = state.views.get_mut(&self.key)
            && view.id == self.view
            && view.generation == self.generation
        {
            view.busy -= 1;
            view.last_used = Instant::now();
        }
        self.entry.changed.notify_all();
    }
}

impl EntryState {
    /// Gives the worker up with `reason` until a retry is due after `wait`, doubled for each
    /// give-up since the last answer.
    fn give_up(&mut self, reason: String, wait: Duration) {
        self.failed = Some(reason);
        self.retry_at = Some(Instant::now() + wait.saturating_mul(1 << self.give_ups.min(4)));
        self.give_ups += 1;
    }

    /// Lifts a give-up whose retry is due, leaving the worker one failure from the next: the
    /// call that finds it tries one start.
    fn retry_if_due(&mut self, restarts: u32) {
        if self.failed.is_some()
            && !self.starting
            && self.retry_at.is_some_and(|at| Instant::now() >= at)
        {
            self.failed = None;
            self.retry_at = None;
            self.failures = restarts;
        }
    }

    fn remember(&mut self, key: ViewKey, project: &ProjectCandidate) {
        if !self.failed_views.iter().any(|view| view.key == key) {
            self.failed_views.push(FailedView {
                key,
                project: project.clone(),
            });
        }
    }

    fn install(
        &mut self,
        (worker, policy): (Arc<dyn SemanticWorker>, WorkerPolicy),
    ) -> Arc<Running> {
        self.generation += 1;
        let running = Arc::new(Running {
            worker,
            policy,
            requests: Slots::new(policy.max_concurrent_requests.max(1) as usize),
            generation: self.generation,
        });
        self.running = Some(running.clone());
        running
    }
}

/// A checkout with no watch: nothing is known, and the unwatched gap says so.
struct Unknown;

impl CheckoutActivity for Unknown {
    fn changed_after(&self, _revision: WorkspaceRevision) -> bool {
        false
    }
}

/// The shared base `plan` places its view on, as the store is asked for it; `None` for a
/// view on the workspace's own checkout.
fn base_request(plan: &Plan) -> Option<BaseCheckoutRequest> {
    let (CheckoutChoice::SharedBase(spec), Some(base)) =
        (&plan.placement.checkout, plan.spec.base.as_ref())
    else {
        return None;
    };
    Some(BaseCheckoutRequest {
        repository: plan.record.repository,
        source: plan.record.root.clone(),
        tree: base.tree.clone(),
        conversion: base.conversion,
        spec: spec.clone(),
    })
}

fn checkout_of(choice: &CheckoutChoice) -> ViewCheckout {
    match choice {
        CheckoutChoice::Own => ViewCheckout::Own,
        CheckoutChoice::SharedBase(_) => ViewCheckout::SharedBase,
    }
}

/// Whether an error says something about the worker, so it counts towards giving it up. A
/// worker or view that is unavailable, such as a server the checkout has not installed, is a
/// fact about the checkout that holds until it changes, not a failure, so every call says so
/// with its reason.
fn counts(error: &DomainError) -> bool {
    !matches!(
        error,
        DomainError::Cancelled
            | DomainError::DeadlineExceeded
            | DomainError::Busy(_)
            | DomainError::Superseded(_)
            | DomainError::OverBudget { .. }
            | DomainError::RevisionExpired { .. }
            | DomainError::Unavailable { .. }
    )
}

/// `error` as the answer to a call of `operation`: a backend that could not start or open a
/// view does not know which operation asked.
fn for_call(error: DomainError, operation: Operation) -> DomainError {
    match error {
        DomainError::Unavailable { reason, .. } => DomainError::Unavailable { operation, reason },
        other => other,
    }
}

fn given_up(plugin: &Arc<dyn LanguagePlugin>, operation: Operation, reason: &str) -> DomainError {
    DomainError::Unavailable {
        operation,
        reason: format!(
            "the {} worker failed too often and was given up: {reason}",
            plugin.display_name()
        ),
    }
}

/// The project's ID within its workspace, from the workspace, the language and the
/// plugin's key, so it is the same in every call and every daemon.
fn project_id(workspace: WorkspaceId, language: &LanguageId, key: &str) -> ProjectContextId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&workspace.0.to_le_bytes());
    hasher.update(&(language.0.len() as u64).to_le_bytes());
    hasher.update(language.0.as_bytes());
    hasher.update(key.as_bytes());
    let bytes = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&bytes.as_bytes()[..16]);
    ProjectContextId(u128::from_le_bytes(id))
}

/// Whether any file in which the snapshot differs from its base is a semantic input: one of
/// its files, beneath a generated root, or matching a `read_from_disk` pattern.
fn inputs_differ(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    inputs: &SemanticInputs,
) -> Result<bool, DomainError> {
    let disk = DiskPatterns::new(&inputs.read_from_disk);
    let mut after: Option<WorkspacePath> = None;
    loop {
        let page = snapshot
            .differences(cx, after.as_ref(), PAGE_LIMIT)
            .map_err(snapshot_error)?;
        for change in &page {
            let path = changed_path(change);
            let text = path.as_str();
            if inputs.files.contains(path)
                || inputs.generated_roots.iter().any(|root| {
                    text.len() > root.as_str().len()
                        && text.starts_with(root.as_str())
                        && text.as_bytes()[root.as_str().len()] == b'/'
                })
                || disk.matches(text)
            {
                return Ok(true);
            }
        }
        match page.last() {
            Some(last) if page.len() as u32 == PAGE_LIMIT => {
                after = Some(changed_path(last).clone());
            }
            _ => return Ok(false),
        }
    }
}

/// `read_from_disk` patterns, in gitignore syntax as the walk reads its own, compared
/// without regard to case. The host's walk compiles the same syntax with the same crate; the
/// service cannot depend on the host, so this is its own small matcher.
struct DiskPatterns(Option<gix_ignore::Search>);

impl DiskPatterns {
    fn new(patterns: &[String]) -> Self {
        Self((!patterns.is_empty()).then(|| {
            gix_ignore::Search::from_overrides(
                patterns.iter().map(String::as_str),
                gix_ignore::search::Ignore::default(),
            )
        }))
    }

    /// Whether the file, or a directory above it, matches; the nearest match decides.
    fn matches(&self, path: &str) -> bool {
        let Some(search) = &self.0 else {
            return false;
        };
        let mut candidate = path;
        let mut is_dir = false;
        loop {
            if let Some(found) = search.pattern_matching_relative_path(
                candidate.into(),
                Some(is_dir),
                gix_glob::pattern::Case::Fold,
            ) {
                return !found.pattern.is_negative();
            }
            match candidate.rsplit_once('/') {
                Some((parent, _)) => {
                    candidate = parent;
                    is_dir = true;
                }
                None => return false,
            }
        }
    }
}

/// What changed between two snapshots on one base map: every path in either's differences
/// whose entry changed, as the newer snapshot holds it.
fn delta(
    cx: &RequestContext,
    previous: &dyn Snapshot,
    next: &dyn Snapshot,
) -> Result<RevisionDelta, DomainError> {
    let before = all_differences(cx, previous)?;
    let after = all_differences(cx, next)?;
    let mut changes = Vec::new();
    let mut paths: Vec<&WorkspacePath> = before.keys().chain(after.keys()).collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        if before.get(path) == after.get(path) {
            continue;
        }
        changes.push(match next.entry(cx, path).map_err(snapshot_error)? {
            Some(entry) => FileChange::Upsert(entry),
            None => FileChange::Remove(path.clone()),
        });
    }
    Ok(RevisionDelta {
        from: previous.revision(),
        to: next.revision(),
        changes,
    })
}

fn all_differences(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
) -> Result<HashMap<WorkspacePath, FileChange>, DomainError> {
    let mut all = HashMap::new();
    let mut after: Option<WorkspacePath> = None;
    loop {
        let page = snapshot
            .differences(cx, after.as_ref(), PAGE_LIMIT)
            .map_err(snapshot_error)?;
        let full = page.len() as u32 == PAGE_LIMIT;
        after = page.last().map(|change| changed_path(change).clone());
        for change in page {
            all.insert(changed_path(&change).clone(), change);
        }
        if !full {
            return Ok(all);
        }
    }
}

fn changed_path(change: &FileChange) -> &WorkspacePath {
    match change {
        FileChange::Upsert(entry) => &entry.path,
        FileChange::Remove(path) => path,
    }
}

/// The byte offset a query names, checked against the file's bytes at the revision.
fn position(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    symbols: &dyn SymbolIndex,
    path: &WorkspacePath,
    at: &QueryPosition,
) -> Result<SourcePosition, DomainError> {
    let bytes = snapshot.read(cx, path).map_err(|error| match error {
        SnapshotError::NotInRevision(path) => DomainError::InvalidArgument(format!(
            "{} is not a file of the workspace's latest revision",
            path.as_str()
        )),
        other => snapshot_error(other),
    })?;
    let len = u32::try_from(bytes.len())
        .map_err(|_| DomainError::InvalidArgument("the file is too large".into()))?;
    let offset = match *at {
        QueryPosition::Offset(offset) => {
            if offset > len {
                return Err(DomainError::InvalidArgument(format!(
                    "offset {offset} is past the end of {}, which has {len} bytes",
                    path.as_str()
                )));
            }
            offset
        }
        QueryPosition::Line { line, column } => LineIndex::of_bytes(&bytes)
            .ok_or_else(|| DomainError::InvalidArgument("the file is too large".into()))?
            .char_offset(&bytes, CharPosition { line, column })
            .ok_or_else(|| {
                DomainError::InvalidArgument(format!(
                    "line {} is past the end of {}",
                    line + 1,
                    path.as_str()
                ))
            })?,
        QueryPosition::Named { line } => named(cx, snapshot, symbols, path, &bytes, line)?,
    };
    Ok(SourcePosition {
        path: path.clone(),
        offset,
    })
}

/// The start of the symbol named on `line`, from the file's structural facts at the
/// revision: the one definition the line declares (one inside another declared on the same
/// line, such as a field of a one-line type, counts as part of it), or else the one
/// reference on it. A line naming several, or none, is refused with what is on it.
fn named(
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    symbols: &dyn SymbolIndex,
    path: &WorkspacePath,
    bytes: &[u8],
    line: u32,
) -> Result<u32, DomainError> {
    let lines = LineIndex::of_bytes(bytes)
        .ok_or_else(|| DomainError::InvalidArgument("the file is too large".into()))?;
    let place = format!("line {} of {}", line + 1, path.as_str());
    if lines
        .char_offset(bytes, CharPosition { line, column: 0 })
        .is_none()
    {
        return Err(DomainError::InvalidArgument(format!(
            "line {} is past the end of {}",
            line + 1,
            path.as_str()
        )));
    }
    let facts = match symbols.file_facts(cx, snapshot.revision(), path)? {
        Some((_, Some(facts))) => facts,
        _ => {
            return Err(DomainError::InvalidArgument(format!(
                "{place} has no indexed symbols to choose from; give a column"
            )));
        }
    };
    let on_line = |at: Option<u32>| {
        at.and_then(|at| facts.definitions.get(at as usize))
            .is_some_and(|d| d.name_line == line)
    };
    let mut named: Vec<(&str, u32)> = facts
        .definitions
        .iter()
        .filter(|d| d.name_line == line && !on_line(d.container))
        .map(|d| (d.name.as_str(), d.name_range.start))
        .collect();
    if named.is_empty() {
        named = facts
            .references
            .iter()
            // A `Contains` reference names the container of a definition, which is on the
            // line already when there is one.
            .filter(|r| r.line == line && r.kind != EdgeKind::Contains)
            .map(|r| (r.name.as_str(), r.range.start))
            .collect();
        named.sort_by_key(|&(_, start)| start);
        named.dedup_by_key(|&mut (_, start)| start);
    }
    match named.as_slice() {
        [(_, start)] => Ok(*start),
        [] => Err(DomainError::InvalidArgument(format!(
            "{place} names no symbol; give a column"
        ))),
        several => {
            let listed: Vec<String> = several
                .iter()
                .map(|&(name, start)| match lines.char_position(bytes, start) {
                    Some(at) => format!("{name} at column {}", at.column + 1),
                    None => name.to_owned(),
                })
                .collect();
            Err(DomainError::InvalidArgument(format!(
                "{place} names more than one symbol: {}; give a column",
                listed.join(", ")
            )))
        }
    }
}

pub(crate) fn snapshot_error(error: SnapshotError) -> DomainError {
    match error {
        SnapshotError::Interrupted(why) => why.into(),
        SnapshotError::Store(error) => error.into(),
        SnapshotError::NotInRevision(path) => {
            DomainError::InvalidArgument(format!("{} is not in the revision", path.as_str()))
        }
        SnapshotError::Superseded(path) => DomainError::Io(format!(
            "{} changed on disk while it was read",
            path.as_str()
        )),
        SnapshotError::Io(detail) => DomainError::Io(detail),
    }
}

fn wait<'m, T>(condvar: &Condvar, guard: MutexGuard<'m, T>) -> MutexGuard<'m, T> {
    condvar
        .wait_timeout(guard, RequestContext::POLL)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the untracked files a shared base's `copy` names from the requesting checkout
/// (ADR 0005 §4). They go into the base as read, and their digest into the sharing key: a
/// checkout whose copies differ, or that gains one, gets its own base and worker rather than
/// the one a checkout without them prepared.
fn copy_into_base(
    placement: &mut Placement,
    bases: &dyn crosscut_contracts::host::BaseCheckouts,
    root: &std::path::Path,
) -> Result<(), DomainError> {
    let CheckoutChoice::SharedBase(spec) = &mut placement.checkout else {
        return Ok(());
    };
    if spec.copy.is_empty() {
        return Ok(());
    }
    spec.copied = bases.copies(root, &spec.copy)?;
    if spec.copied.is_empty() {
        return Ok(());
    }
    let mut hasher = blake3::Hasher::new();
    for file in &spec.copied {
        for part in [file.path.as_str().as_bytes(), &file.bytes] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    let digest = hasher.finalize().to_hex();
    placement.sharing_key = crosscut_contracts::semantic::SharingKey(format!(
        "{}:copy={digest}",
        placement.sharing_key.0
    ));
    Ok(())
}
