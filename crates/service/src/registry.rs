//! The workspace registry. Repository and workspace identity is durable in the injected store,
//! which is the only copy: every lookup is one of its indexed reads. Memory holds only the
//! live connections and their attachments, which end with their connection or the process.
//!
//! **No registry lock around I/O.** Registration is serialized by the store's single writer
//! alone: a find-or-create is one [`RegistryStore::transact`] job that reads and writes, so
//! one repository's `open` never waits for another's except for its turn at the writer, which
//! the request context bounds. Git and filesystem queries run with nothing held.
//!
//! The two mutexes below guard in-memory maps only and are never held across a store, probe
//! or clock call:
//!
//! - `connections` guards connected connections, their attachments and the per-workspace
//!   counts. Checking that a connection is still connected and recording its attachment
//!   happen under one acquisition, so an `open` that finishes after `disconnect` acquires
//!   nothing.
//! - `maintenance_cursor` guards where the next maintenance pass continues.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use crate::edit::Edits;
use crate::indexer::{Drain, Indexer};
use crate::links::{LinkSlot, PagedLinks};
use crate::maintenance::Maintenance;
use crate::semantic::Semantic;
use crosscut_contracts::analysis::{
    AnalysisQueries, Architecture, ArchitectureQuery, ChangeImpact, FanQuery, GraphAnalysis,
    ImpactQuery, Ranked, UnreferencedQuery,
};
use crosscut_contracts::capability::{Availability, Operation};
use crosscut_contracts::edit::{
    EditOperations, EditOutcome, EditPlanId, PreparedEdit, RenameQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, CoverageGap, GapReason, Page, PageRequest};
use crosscut_contracts::graph::{
    CoverageReport, GraphProvider, GraphResult, NeighborQuery, Neighbors, RankQuery, RankedSymbol,
    Sources, StructuralQueries, Symbol, SymbolKind, SymbolQuery, SymbolRef, TextMatch, TextQuery,
    TraceQuery, Traces,
};
use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::manage::{
    AttachmentInfo, Change, ChangeSink, MAX_LISTED_RETIRED, MAX_LISTED_WORKSPACES,
    MaintenanceStatus, Management, Notifier, RetiredWorkspace, WarmReport, WorkerNumber,
    WorkerState, WorkspaceCursor, WorkspaceEntry, WorkspacePage,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::resource::{RequestContext, Share};
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::{
    AttachmentId, CheckoutKind, Clock, ConnectionId, IdSource, NestedCheckout, NestedKind,
    RepositoryId, RepositoryKind, RootIdentity, Timestamp, WorkspaceId, WorkspaceRevision,
};
use crosscut_contracts::semantic::{
    AnsweredCallHierarchy, AnsweredDiagnostics, AnsweredHover, AnsweredLocation,
    CallHierarchyQuery, DefinitionQuery, DiagnosticsQuery, GeneratedTextQuery, HoverQuery,
    ImplementationsQuery, ReferencesQuery, SemanticQueries, SemanticResult,
};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, OpenedCursor, PAGE_LIMIT, RegistryRead, RegistryStore, RegistryTransaction,
    RepositoryRecord, StoreError, StoreResult, WorkspaceRecord, root_key,
};
use crosscut_contracts::workspace::{
    IndexReport, LanguageStatus, MaintenanceReport, OpenedWorkspace, SemanticViewStatus,
    WorkspaceDescription, WorkspaceLifecycle, WorkspaceStatus,
};

/// A probe that reports an endless superproject chain is broken; stop instead of looping.
const MAX_SUPERPROJECT_DEPTH: usize = 32;

/// Most probes one `open` makes of a checkout whose directory keeps changing under it before
/// it gives up with [`DomainError::Busy`].
const MAX_PROBES: usize = 3;

#[derive(Clone, Debug)]
pub struct RegistryOptions {
    /// How long a live workspace whose checkout is gone may go unopened before maintenance
    /// retires it, and how long a retired record is then kept so its old ID gets a precise
    /// error. After that the ID is unknown.
    pub retention: Duration,
    /// Most live workspaces one maintenance pass checks on disk. Clamped to
    /// `1..PAGE_LIMIT`.
    pub maintenance_checks: u32,
    /// Most retired workspaces one maintenance pass deletes. Clamped to `1..=PAGE_LIMIT`,
    /// and lowered further in a pass whose retirements leave less of the transaction's
    /// [`BATCH_LIMIT`] writes.
    pub maintenance_prunes: u32,
    /// Most steps one maintenance pass spends deleting what the store keeps for retired
    /// workspaces ([`Indexer::drain`]), each bounded by `maintenance_drain_limit`. At least
    /// one.
    pub maintenance_drains: u32,
    /// Revisions, overlay files and stat records one drain step deletes of each. Clamped to
    /// `1..=PAGE_LIMIT`.
    pub maintenance_drain_limit: u32,
}

impl Default for RegistryOptions {
    fn default() -> Self {
        Self {
            retention: Duration::from_secs(30 * 24 * 60 * 60),
            maintenance_checks: 64,
            maintenance_prunes: 256,
            maintenance_drains: 16,
            maintenance_drain_limit: PAGE_LIMIT,
        }
    }
}

/// Implements [`WorkspaceLifecycle`] over injected host, store, ID and clock interfaces.
pub struct Registry {
    pub(crate) probe: Arc<dyn CheckoutProbe>,
    pub(crate) store: Arc<dyn RegistryStore>,
    ids: Arc<dyn IdSource>,
    clock: Arc<dyn Clock>,
    pub(crate) plugins: Vec<Arc<dyn LanguagePlugin>>,
    options: RegistryOptions,
    connections: Mutex<Connections>,
    /// Where the next maintenance pass continues in the order of
    /// [`RegistryRead::live_workspaces_opened_before`], so checkouts that are present but
    /// long unopened cannot keep a pass from ever reaching the ones after them.
    maintenance_cursor: Mutex<Option<OpenedCursor>>,
    /// Indexes each workspace an `open` registers. `None` in a composition that does not
    /// index, whose status says so and whose `index` is refused.
    indexer: Option<Arc<Indexer>>,
    /// Answers structural queries over the indexer's revisions. `None`, or no indexer, and
    /// they are refused as unavailable.
    graph: Option<Arc<dyn GraphProvider>>,
    /// Answers the whole-view analyses beside `graph`. `None`, and they are refused as
    /// unavailable.
    analysis: Option<Arc<dyn GraphAnalysis>>,
    /// Routes compiler-backed queries to workers. `None`, or no indexer, and they are
    /// refused as unavailable.
    semantic: Option<Arc<Semantic>>,
    /// Prepares and applies edit plans. `None` and they are refused as unavailable.
    edits: Option<Arc<Edits>>,
    /// The share each workspace opened or resolved since the daemon started is admitted
    /// under, so a transport admits a call naming it without waiting. A record never
    /// changes repository, so an entry never goes stale; bounded by the workspaces opened.
    shares: Mutex<HashMap<WorkspaceId, Share>>,
    /// The scheduler that maintains this registry, once the daemon has started it. Weak, as
    /// the scheduler holds the registry.
    scheduler: Mutex<Option<Weak<Maintenance>>>,
    /// Where attachment changes go.
    changes: Notifier,
    /// What each workspace a client has open links, once its graph was asked.
    pub(crate) links: Mutex<HashMap<WorkspaceId, LinkSlot>>,
    /// What the pages after a first one read of its links.
    pub(crate) paged: Mutex<PagedLinks>,
}

/// Connected connections and their attachments, indexed so connect, release, disconnect and
/// the per-workspace count touch only what they name. Bounded by live connections and their
/// attachments: `disconnect` forgets the connection.
#[derive(Default)]
struct Connections {
    /// Distinguishes two connections that reuse one ID, so an `open` started by the first
    /// cannot attach to the second.
    next_epoch: u64,
    live: HashMap<ConnectionId, Connection>,
    attachments: HashMap<AttachmentId, Attachment>,
    per_workspace: HashMap<WorkspaceId, u32>,
}

struct Connection {
    epoch: u64,
    /// The name its client gave.
    client: String,
    owned: HashSet<AttachmentId>,
}

#[derive(Clone, Copy)]
struct Attachment {
    workspace: WorkspaceId,
    connection: ConnectionId,
}

impl Connections {
    fn connect(&mut self, connection: ConnectionId, client: &str) {
        if self.live.contains_key(&connection) {
            return;
        }
        self.next_epoch += 1;
        self.live.insert(
            connection,
            Connection {
                epoch: self.next_epoch,
                client: client.to_owned(),
                owned: HashSet::new(),
            },
        );
    }

    /// The live attachments of `workspace`, oldest connection first. A scan of the live
    /// attachments, which number what the clients hold.
    fn of_workspace(&self, workspace: WorkspaceId) -> Vec<AttachmentInfo> {
        let mut found: Vec<(u64, AttachmentInfo)> = self
            .attachments
            .iter()
            .filter(|(_, attachment)| attachment.workspace == workspace)
            .filter_map(|(id, attachment)| {
                let live = self.live.get(&attachment.connection)?;
                Some((
                    live.epoch,
                    AttachmentInfo {
                        attachment: *id,
                        connection: attachment.connection,
                        client: live.client.clone(),
                    },
                ))
            })
            .collect();
        found.sort_by_key(|(epoch, info)| (*epoch, info.attachment.0));
        found.into_iter().map(|(_, info)| info).collect()
    }

    fn epoch(&self, connection: ConnectionId) -> Option<u64> {
        self.live.get(&connection).map(|live| live.epoch)
    }

    /// Records the attachment if the connection that started the `open` is still connected.
    fn attach(
        &mut self,
        connection: ConnectionId,
        epoch: u64,
        id: AttachmentId,
        workspace: WorkspaceId,
    ) -> bool {
        match self.live.get_mut(&connection) {
            Some(live) if live.epoch == epoch => {
                live.owned.insert(id);
            }
            _ => return false,
        }
        self.attachments.insert(
            id,
            Attachment {
                workspace,
                connection,
            },
        );
        *self.per_workspace.entry(workspace).or_default() += 1;
        true
    }

    /// Releases one attachment. Each released attachment's workspace is pushed to
    /// `released`, for the caller to release its watch with nothing held.
    fn release(&mut self, id: AttachmentId, released: &mut Vec<WorkspaceId>) -> bool {
        let Some(attachment) = self.attachments.remove(&id) else {
            return false;
        };
        if let Some(live) = self.live.get_mut(&attachment.connection) {
            live.owned.remove(&id);
        }
        self.uncount(attachment.workspace);
        released.push(attachment.workspace);
        true
    }

    fn disconnect(&mut self, connection: ConnectionId, released: &mut Vec<WorkspaceId>) -> u32 {
        let Some(live) = self.live.remove(&connection) else {
            return 0;
        };
        let mut count = 0u32;
        for id in live.owned {
            if let Some(attachment) = self.attachments.remove(&id) {
                self.uncount(attachment.workspace);
                released.push(attachment.workspace);
                count = count.saturating_add(1);
            }
        }
        count
    }

    fn uncount(&mut self, workspace: WorkspaceId) {
        if let Some(count) = self.per_workspace.get_mut(&workspace) {
            *count -= 1;
            if *count == 0 {
                self.per_workspace.remove(&workspace);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Neither guarded value is left half-updated by a panic: each update is a few map
    // operations that complete before anything that could panic.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The probe's submodules, with the nested independent repositories the indexer's last walk
/// recorded, which only a walk can find.
fn nested(probed: &[NestedCheckout], existing: Option<&WorkspaceRecord>) -> Vec<NestedCheckout> {
    let mut nested = probed.to_vec();
    if let Some(existing) = existing {
        nested.extend(
            existing
                .nested
                .iter()
                .filter(|n| n.kind == NestedKind::Repository && !probed.contains(n))
                .cloned(),
        );
    }
    nested.sort_by(|a, b| a.relative_root.cmp(&b.relative_root));
    nested
}

fn earlier(at: Timestamp, by: Duration) -> Timestamp {
    let by = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
    Timestamp(at.0.saturating_sub(by))
}

fn describe(record: &WorkspaceRecord, repository_kind: RepositoryKind) -> WorkspaceDescription {
    WorkspaceDescription {
        repository: record.repository,
        repository_kind,
        workspace: record.id,
        checkout_kind: record.kind,
        root: record.root.clone(),
        nested: record.nested.clone(),
    }
}

/// The kind of the repository a stored workspace belongs to. The store's foreign key makes a
/// missing repository damage, not a race.
fn repository_kind(
    registry: &(impl RegistryRead + ?Sized),
    record: &WorkspaceRecord,
) -> StoreResult<RepositoryKind> {
    repository_of(registry, record).map(|repository| repository.kind)
}

/// The repository a workspace record names.
fn repository_of(
    registry: &(impl RegistryRead + ?Sized),
    record: &WorkspaceRecord,
) -> StoreResult<RepositoryRecord> {
    registry.repository(record.repository)?.ok_or_else(|| {
        StoreError::Corrupt(format!(
            "workspace {:?} names a missing repository",
            record.id
        ))
    })
}

/// The live workspace registered at `root`, other than `except`, with the identity of the
/// directory it was registered for.
fn live_other_at(
    registry: &(impl RegistryRead + ?Sized),
    root: &Path,
    except: WorkspaceId,
) -> StoreResult<Option<(WorkspaceId, RootIdentity)>> {
    Ok(registry
        .live_workspaces_at(root)?
        .into_iter()
        .find(|record| record.id != except)
        .map(|record| (record.id, record.identity)))
}

/// A registered plain root above the opened path, verified on disk before the transaction.
struct PlainReuse {
    workspace: WorkspaceId,
    repository: RepositoryId,
    root: PathBuf,
    identity: RootIdentity,
}

/// What `open` reads in its one snapshot before it registers a probed checkout.
struct Known {
    /// Live plain records at the checkout's ancestors, nearest first, for a plain checkout.
    plain_ancestors: Vec<WorkspaceRecord>,
    /// The registered repository of the probed checkout, if any.
    repository: Option<RepositoryId>,
    /// Live records at the checkout's root when the snapshot was taken.
    occupants: Vec<WorkspaceId>,
}

impl Known {
    fn read(registry: &dyn RegistryRead, checkout: &ProbedCheckout) -> StoreResult<Self> {
        let mut plain_ancestors = Vec::new();
        if checkout.checkout_kind == CheckoutKind::Plain {
            for ancestor in checkout.root.ancestors().skip(1) {
                plain_ancestors.extend(
                    registry
                        .live_workspaces_at(ancestor)?
                        .into_iter()
                        .filter(|record| record.kind == CheckoutKind::Plain),
                );
            }
        }
        let repository = registry
            .repository_by_anchor(
                checkout.repository_kind,
                &checkout.repository_anchor_identity,
            )?
            .map(|record| record.id);
        let occupants = registry
            .live_workspaces_at(&checkout.root)?
            .into_iter()
            .map(|record| record.id)
            .collect();
        Ok(Self {
            plain_ancestors,
            repository,
            occupants,
        })
    }
}

/// What a registration transaction did.
enum Registered {
    Workspace(WorkspaceRecord, RepositoryKind),
    /// A different directory was registered at the root after the snapshot, so the probe's
    /// answer may be older than it. Nothing was written; the caller probes again.
    Stale,
}

/// Everything one `open` writes, decided inside one store transaction. Built outside it with
/// every value the job needs, so the job touches only the transaction.
struct Registration {
    /// The probed checkout followed by its superproject chain, outermost last. Not empty.
    chain: Vec<ProbedCheckout>,
    reuse: Option<PlainReuse>,
    /// One fresh ID per link of the chain, in the chain's order, used for a repository that
    /// is not registered yet.
    repository_ids: Vec<RepositoryId>,
    /// Used if the checkout's directory has no record yet.
    workspace_id: WorkspaceId,
    /// Live records at the root in the snapshot `open` read before it re-checked the
    /// directory on disk.
    occupants: Vec<WorkspaceId>,
    now: Timestamp,
}

impl Registration {
    fn run(self, registry: &mut dyn RegistryTransaction) -> StoreResult<Registered> {
        if let Some(reuse) = &self.reuse
            && let Some((record, kind)) = Self::reuse(registry, reuse, self.now)?
        {
            return Ok(Registered::Workspace(record, kind));
        }
        let Some(checkout) = self.chain.first() else {
            return Err(StoreError::Internal("an empty checkout chain".into()));
        };

        // `open` saw this directory on disk after its snapshot. A record for another
        // directory at the root that is not in that snapshot was registered since, possibly
        // after the check: the probe's answer can no longer be trusted to be the newer one.
        // Checked before any write, so a stale attempt writes nothing.
        let occupants = registry.live_workspaces_at(&checkout.root)?;
        if occupants.iter().any(|record| {
            record.identity != checkout.root_identity && !self.occupants.contains(&record.id)
        }) {
            return Ok(Registered::Stale);
        }

        let mut parent = None;
        for (link, spare) in self.chain.iter().zip(&self.repository_ids).rev() {
            parent = Some(Self::repository(registry, link, parent, *spare, self.now)?);
        }
        let Some(repository) = parent else {
            return Err(StoreError::Internal("an empty checkout chain".into()));
        };

        // One record per directory incarnation: live, or the most recently retired one,
        // which is revived (a moved checkout, or one that was gone and is back).
        let existing = registry
            .workspaces_by_identity(repository, &checkout.root_identity)?
            .into_iter()
            .next();
        let workspace = WorkspaceRecord {
            id: existing.as_ref().map_or(self.workspace_id, |w| w.id),
            repository,
            kind: checkout.checkout_kind,
            root: checkout.root.clone(),
            identity: checkout.root_identity,
            nested: nested(&checkout.nested, existing.as_ref()),
            created_at: existing.as_ref().map_or(self.now, |w| w.created_at),
            last_opened_at: self.now,
            retired_at: None,
        };
        // Another directory now occupies this path: its record is replaced.
        for stale in occupants {
            if stale.id != workspace.id {
                registry.put_workspace(&WorkspaceRecord {
                    retired_at: Some(self.now),
                    ..stale
                })?;
            }
        }
        registry.put_workspace(&workspace)?;
        Ok(Registered::Workspace(workspace, checkout.repository_kind))
    }

    /// The plain ancestor verified on disk, if its record is still live with the identity
    /// that was verified. Otherwise the caller registers the path normally.
    fn reuse(
        registry: &mut dyn RegistryTransaction,
        reuse: &PlainReuse,
        now: Timestamp,
    ) -> StoreResult<Option<(WorkspaceRecord, RepositoryKind)>> {
        let Some(record) = registry.workspace(reuse.workspace)? else {
            return Ok(None);
        };
        let unchanged = record.is_live()
            && record.kind == CheckoutKind::Plain
            && record.repository == reuse.repository
            && record.identity == reuse.identity
            && root_key(&record.root) == root_key(&reuse.root);
        if !unchanged {
            return Ok(None);
        }
        let kind = repository_kind(registry, &record)?;
        let record = WorkspaceRecord {
            last_opened_at: now,
            ..record
        };
        registry.put_workspace(&record)?;
        Ok(Some((record, kind)))
    }

    fn repository(
        registry: &mut dyn RegistryTransaction,
        link: &ProbedCheckout,
        parent: Option<RepositoryId>,
        spare: RepositoryId,
        now: Timestamp,
    ) -> StoreResult<RepositoryId> {
        let existing = registry
            .repository_by_anchor(link.repository_kind, &link.repository_anchor_identity)?;
        let record = match existing {
            Some(r) if r.anchor == link.repository_anchor && r.parent == parent => {
                return Ok(r.id);
            }
            Some(r) => RepositoryRecord {
                anchor: link.repository_anchor.clone(),
                parent,
                ..r
            },
            None => RepositoryRecord {
                id: spare,
                kind: link.repository_kind,
                anchor: link.repository_anchor.clone(),
                anchor_identity: link.repository_anchor_identity,
                parent,
                created_at: now,
            },
        };
        registry.put_repository(&record)?;
        Ok(record.id)
    }
}

/// What `resolve`'s retirement transaction found.
enum Retirement {
    /// Retired now or already: replaced by this live workspace at the root, if any.
    Replaced(Option<WorkspaceId>),
    /// Reopened at another path after `resolve` read it; that `open` verified its identity.
    Moved(WorkspaceRecord, RepositoryKind),
    /// Pruned after `resolve` read it.
    Pruned,
}

/// A live workspace maintenance found gone or replaced, as it was when checked.
struct Doomed {
    id: WorkspaceId,
    root: PathBuf,
    identity: RootIdentity,
    last_opened_at: Timestamp,
}

impl Registry {
    /// Serves from the store. Does no I/O: construction neither reads nor prunes, so a
    /// damaged or busy store cannot stop the daemon from starting. `plugins` is the
    /// registration order `status` reports.
    pub fn new(
        probe: Arc<dyn CheckoutProbe>,
        store: Arc<dyn RegistryStore>,
        ids: Arc<dyn IdSource>,
        clock: Arc<dyn Clock>,
        plugins: Vec<Arc<dyn LanguagePlugin>>,
        options: RegistryOptions,
    ) -> Self {
        Self {
            probe,
            store,
            ids,
            clock,
            plugins,
            options,
            connections: Mutex::new(Connections::default()),
            maintenance_cursor: Mutex::new(None),
            indexer: None,
            graph: None,
            analysis: None,
            semantic: None,
            edits: None,
            shares: Mutex::new(HashMap::new()),
            scheduler: Mutex::default(),
            links: Mutex::default(),
            paged: Mutex::default(),
            changes: Notifier::default(),
        }
    }

    /// Indexes every workspace an `open` registers, in the background.
    pub fn with_indexer(mut self, indexer: Arc<Indexer>) -> Self {
        self.indexer = Some(indexer);
        self
    }

    /// Answers structural queries over the indexer's revisions.
    pub fn with_graph(mut self, graph: Arc<dyn GraphProvider>) -> Self {
        self.graph = Some(graph);
        self
    }

    /// Answers change impact, architecture, fan and unreferenced symbols over the indexer's
    /// revisions.
    pub fn with_analysis(mut self, analysis: Arc<dyn GraphAnalysis>) -> Self {
        self.analysis = Some(analysis);
        self
    }

    /// Routes compiler-backed queries over the indexer's revisions.
    pub fn with_semantic(mut self, semantic: Arc<Semantic>) -> Self {
        self.semantic = Some(semantic);
        self
    }

    /// Sends the changes of this registry, its indexer and its semantic service to `sink`.
    pub fn notify_to(&self, sink: Arc<dyn ChangeSink>) {
        if let Some(indexer) = &self.indexer {
            indexer.notify_to(sink.clone());
        }
        if let Some(semantic) = &self.semantic {
            semantic.notify_to(sink.clone());
        }
        self.changes.set(sink);
    }

    /// Names the scheduler that maintains this registry, which management reports and runs.
    pub fn scheduled_by(&self, maintenance: &Arc<Maintenance>) {
        *lock(&self.scheduler) = Some(Arc::downgrade(maintenance));
    }

    /// Prepares and applies edit plans through `edits` (ADR 0007).
    pub fn with_edits(mut self, edits: Arc<Edits>) -> Self {
        self.edits = Some(edits);
        self
    }

    /// Finishes every edit application the journal holds unfinished (ADR 0007 §4). The
    /// daemon calls it once at startup, before it serves. A record whose workspace cannot
    /// be validated is marked conflicted with nothing touched. Returns how many records it
    /// finished, and the failures, which leave their records for the next start.
    pub fn recover_edits(&self, cx: &RequestContext) -> (usize, Vec<DomainError>) {
        let Some(edits) = &self.edits else {
            return (0, Vec::new());
        };
        let (mut finished, mut failures) = (0, Vec::new());
        let mut after = None;
        loop {
            let page = match edits.unfinished(cx, after) {
                Ok(page) => page,
                Err(error) => {
                    failures.push(error);
                    break;
                }
            };
            let Some(last) = page.last() else { break };
            after = Some(last.plan);
            for journal in page {
                let workspace = journal.workspace;
                let outcome = match self
                    .resolve(cx, workspace)
                    .and_then(|_| self.record(cx, workspace))
                {
                    Ok(record) => edits.recover(cx, &record, journal).map(drop),
                    Err(_) => edits.abandon(cx, journal),
                };
                match outcome {
                    Ok(()) => finished += 1,
                    Err(error) => failures.push(error),
                }
            }
        }
        (finished, failures)
    }

    /// Refuses a kind no language defines, which would answer a complete empty list.
    fn known_kinds(&self, kinds: &[SymbolKind]) -> Result<(), DomainError> {
        match kinds.iter().find(|kind| !self.defines_kind(kind)) {
            None => Ok(()),
            Some(unknown) => Err(DomainError::InvalidArgument(format!(
                "no language defines symbols of kind `{}`; the common kinds are {}",
                unknown.word(),
                SymbolKind::BUILT_IN
                    .map(|kind| kind.word().to_owned())
                    .join(", ")
            ))),
        }
    }

    /// Whether a search for `kind` could find anything: a common kind, or one a plugin's
    /// rules capture as `@definition.<word>`. A kind nothing defines would answer a complete
    /// empty page, which reads as "there is none".
    fn defines_kind(&self, kind: &SymbolKind) -> bool {
        let SymbolKind::Other(word) = kind else {
            return true;
        };
        let capture = format!("@definition.{word}");
        self.plugins.iter().any(|plugin| {
            plugin.structural_rules().iter().any(|rules| {
                rules.tags_query.match_indices(&capture).any(|(at, _)| {
                    let next = rules.tags_query[at + capture.len()..].chars().next();
                    !next.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-')
                })
            })
        })
    }

    /// Releases each released attachment's share of its workspace's watch, and closes the
    /// semantic views of a workspace no client is attached to any longer.
    fn unwatch(&self, released: Vec<WorkspaceId>) {
        for workspace in &released {
            self.changes.send(Change::Workspace(*workspace));
        }
        if let Some(semantic) = &self.semantic {
            let detached: Vec<WorkspaceId> = {
                let connections = lock(&self.connections);
                released
                    .iter()
                    .filter(|workspace| !connections.per_workspace.contains_key(workspace))
                    .copied()
                    .collect()
            };
            for workspace in detached {
                semantic.release(workspace);
            }
        }
        for workspace in &released {
            if !self.attached(*workspace) {
                self.release_links(*workspace);
            }
        }
        if let Some(indexer) = &self.indexer {
            for workspace in released {
                indexer.unwatch(workspace);
            }
        }
    }

    /// Whether a client has the workspace open.
    pub(crate) fn attached(&self, workspace: WorkspaceId) -> bool {
        lock(&self.connections)
            .per_workspace
            .contains_key(&workspace)
    }

    /// The indexer and provider structural queries need, when both are composed.
    pub(crate) fn structure(&self) -> Option<(&Arc<Indexer>, &Arc<dyn GraphProvider>)> {
        self.indexer.as_ref().zip(self.graph.as_ref())
    }

    /// One store snapshot for a registered workspace's record.
    fn record(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceRecord, DomainError> {
        self.store
            .view(cx, |registry| registry.workspace(workspace))?
            .ok_or(DomainError::UnknownWorkspace(workspace))
    }

    /// The probed checkout followed by its superproject chain, outermost last. One Git probe
    /// per link, each bounded by `cx`, which is also checked between links.
    fn probe_chain(
        &self,
        cx: &RequestContext,
        path: &Path,
    ) -> Result<Vec<ProbedCheckout>, DomainError> {
        let mut chain = vec![self.probe.probe(cx, path)?];
        while let Some(superproject) = chain.last().and_then(|c| c.superproject_root.clone()) {
            if chain.len() > MAX_SUPERPROJECT_DEPTH {
                return Err(DomainError::InvalidRoot(ProbeError::Git(
                    "superproject chain does not end".into(),
                )));
            }
            cx.check()?;
            chain.push(self.probe.probe(cx, &superproject)?);
        }
        Ok(chain)
    }

    /// Current identity of a registered root. `None` when it is gone, including when the
    /// path is now a file. A refusal by the filesystem is [`DomainError::Io`]: it says
    /// nothing about the path being a usable root, so it is never `InvalidRoot`.
    fn identity_of(&self, root: &Path) -> Result<Option<RootIdentity>, DomainError> {
        match self.probe.identity(root) {
            Ok(identity) => Ok(identity),
            Err(ProbeError::NotFound | ProbeError::NotADirectory) => Ok(None),
            Err(ProbeError::Io(detail)) => Err(DomainError::Io(detail)),
            Err(ProbeError::Interrupted(why)) => Err(why.into()),
            Err(other) => Err(DomainError::Io(format!("{other:?}"))),
        }
    }

    /// For a plain checkout: the nearest registered live plain root strictly above it whose
    /// directory is still the same incarnation. One filesystem query per candidate read in
    /// [`Known`], nearest first; usually none or one.
    fn enclosing_plain(
        &self,
        candidates: Vec<WorkspaceRecord>,
    ) -> Result<Option<PlainReuse>, DomainError> {
        for record in candidates {
            if self.identity_of(&record.root)? == Some(record.identity) {
                return Ok(Some(PlainReuse {
                    workspace: record.id,
                    repository: record.repository,
                    root: record.root,
                    identity: record.identity,
                }));
            }
        }
        Ok(None)
    }

    /// The record of the checkout at `path`, registered or brought up to date, probing again
    /// while its directory is replaced meanwhile.
    /// With `alone`, of the directory itself ([`CheckoutProbe::probe_alone`]).
    pub(crate) fn registered(
        &self,
        cx: &RequestContext,
        path: &Path,
        alone: bool,
    ) -> Result<(WorkspaceRecord, RepositoryKind), DomainError> {
        for attempt in 0..MAX_PROBES {
            if attempt > 0 {
                cx.check()?;
            }
            if let Some((workspace, kind, share)) = self.register(cx, path, alone)? {
                lock(&self.shares).insert(workspace.id, share);
                return Ok((workspace, kind));
            }
        }
        Err(DomainError::Busy(
            "the checkout kept being replaced while it was opened".into(),
        ))
    }

    /// One probe-and-register attempt: the Git probes of the path and its superproject
    /// chain, one store snapshot, the filesystem queries of any plain ancestors, one more of
    /// the checkout's root, then one store transaction. `None` when the probe's answer
    /// turned out to be out of date, before the transaction or inside it; nothing was
    /// written and the caller may probe again.
    fn register(
        &self,
        cx: &RequestContext,
        path: &Path,
        alone: bool,
    ) -> Result<Option<(WorkspaceRecord, RepositoryKind, Share)>, DomainError> {
        let chain = if alone {
            vec![self.probe.probe_alone(path)?]
        } else {
            self.probe_chain(cx, path)?
        };
        let Some(checkout) = chain.first() else {
            return Err(DomainError::Internal("an empty checkout chain".into()));
        };
        cx.check()?;
        // The first read of the operation, before the repository is known: machine-wide.
        let known = self
            .store
            .view(cx, |registry| Known::read(registry, checkout))?;
        let reuse = self.enclosing_plain(known.plain_ancestors)?;
        // The probe took tens of milliseconds; the worktree may have been removed and added
        // again meanwhile. A directory that is no longer the one the probe described makes
        // the whole answer stale. Checked after the snapshot, so a registration of the new
        // directory that the snapshot missed is caught inside the transaction instead.
        if self.identity_of(&checkout.root)? != Some(checkout.root_identity) {
            return Ok(None);
        }

        // Spare IDs are cheap; minting them here keeps the job free of anything but the store.
        let repository_ids: Vec<RepositoryId> = chain
            .iter()
            .map(|_| RepositoryId(self.ids.next_id()))
            .collect();
        // The write queues under the repository it registers into: the reused plain root's,
        // the registered one's, or the ID it will be created with.
        let origin = match (&reuse, known.repository) {
            (Some(reuse), _) => reuse.repository,
            (None, Some(repository)) => repository,
            (None, None) => repository_ids[0],
        };
        // A plain repository's anchor is its root.
        let share = Share::Repository(match &reuse {
            Some(reuse) => reuse.identity,
            None => checkout.repository_anchor_identity,
        });
        let registration = Registration {
            workspace_id: WorkspaceId(self.ids.next_id()),
            now: self.clock.now(),
            occupants: known.occupants,
            repository_ids,
            reuse,
            chain,
        };

        // The last point at which stopping leaves no trace.
        cx.check()?;
        let registered = self
            .store
            .update(&cx.for_repository(origin), move |registry| {
                registration.run(registry)
            })?;
        Ok(match registered {
            Registered::Workspace(record, kind) => Some((record, kind, share)),
            Registered::Stale => None,
        })
    }

    /// Retires a live workspace whose root now holds another directory, in one transaction
    /// that re-reads the record and retires it only if it is still live at the root and
    /// with the identity that was compared.
    fn retire_replaced(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
    ) -> Result<WorkspaceDescription, DomainError> {
        let (id, root, identity) = (record.id, record.root, record.identity);
        let now = self.clock.now();
        let outcome =
            self.store
                .update(&cx.for_repository(record.repository), move |registry| {
                    let Some(current) = registry.workspace(id)? else {
                        return Ok(Retirement::Pruned);
                    };
                    if current.is_live() {
                        // A record's identity never changes; its root changes only when an
                        // `open` found the same directory at another path.
                        if current.identity != identity
                            || root_key(&current.root) != root_key(&root)
                        {
                            let kind = repository_kind(registry, &current)?;
                            return Ok(Retirement::Moved(current, kind));
                        }
                        registry.put_workspace(&WorkspaceRecord {
                            retired_at: Some(now),
                            ..current
                        })?;
                    }
                    Ok(Retirement::Replaced(
                        live_other_at(registry, &root, id)?.map(|(current, _)| current),
                    ))
                })?;
        match outcome {
            Retirement::Replaced(current) => Err(DomainError::WorkspaceReplaced {
                requested: id,
                current,
            }),
            Retirement::Moved(record, kind) => Ok(describe(&record, kind)),
            Retirement::Pruned => Err(DomainError::UnknownWorkspace(id)),
        }
    }
}

impl WorkspaceLifecycle for Registry {
    /// Map operations only; never waits. Connecting again while connected changes nothing.
    fn connect(&self, connection: ConnectionId, client: &str) {
        lock(&self.connections).connect(connection, client);
    }

    /// Cost: the Git probes of the path and its superproject chain (one or more processes);
    /// one store snapshot; one filesystem query per registered plain ancestor of a plain
    /// directory; one filesystem query of the checkout's root; then exactly one store
    /// transaction, queued under the checkout's repository. No lock is held across any of
    /// them.
    ///
    /// When the checkout's directory was replaced after the probe described it, the answer
    /// is discarded and the whole attempt repeats, at most [`MAX_PROBES`] attempts in all;
    /// a checkout replaced faster than that is [`DomainError::Busy`].
    ///
    /// `cx` bounds the probes and the wait for the store's writer, and is checked on entry,
    /// between superproject probes, before the snapshot, before the write, between attempts
    /// and before the attachment is recorded. A connection that is not connected is refused
    /// as `Cancelled` before any work, and one that disconnects while the `open` runs gets
    /// `Cancelled` and no attachment; the durable record written meanwhile stays, as a later
    /// `open` would write it too.
    fn open(
        &self,
        cx: &RequestContext,
        connection: ConnectionId,
        path: &Path,
    ) -> Result<OpenedWorkspace, DomainError> {
        cx.check()?;
        let epoch = lock(&self.connections)
            .epoch(connection)
            .ok_or(DomainError::Cancelled)?;

        let (workspace, repository_kind) = self.registered(cx, path, false)?;

        // The caller will not receive an attachment it gave up on, so record none.
        cx.check()?;
        let attachment = AttachmentId(self.ids.next_id());
        // Watched before it is attached, and before its first pass begins its capture, so
        // no edit falls between the two (ADR 0006 §3).
        if let Some(indexer) = &self.indexer {
            indexer.watch(cx, &workspace);
        }
        if !lock(&self.connections).attach(connection, epoch, attachment, workspace.id) {
            if let Some(indexer) = &self.indexer {
                indexer.unwatch(workspace.id);
            }
            return Err(DomainError::Cancelled);
        }
        if let Some(indexer) = &self.indexer {
            indexer.request(workspace.clone());
        }
        self.changes.send(Change::Workspace(workspace.id));
        Ok(OpenedWorkspace {
            description: describe(&workspace, repository_kind),
            attachment,
        })
    }

    /// [`WorkspaceLifecycle::resolve`] plus a map lookup for the attachment count.
    fn status(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceStatus, DomainError> {
        let description = self.resolve(cx, workspace)?;
        let cx = &cx.for_repository(description.repository);
        let attachments = lock(&self.connections)
            .per_workspace
            .get(&workspace)
            .copied()
            .unwrap_or(0);
        let index = match &self.indexer {
            Some(indexer) => Some(indexer.status(cx, workspace)?),
            None => None,
        };
        // The structural operations are answered from the index, whatever the plugin's own
        // backend can do.
        let rules = self.structure().map(|(indexer, _)| indexer.rules());
        let recovered_edits = match &self.edits {
            Some(edits) => edits.recovered(cx, workspace)?,
            None => Vec::new(),
        };
        let mut views = self
            .semantic
            .as_ref()
            .map(|semantic| semantic.views(workspace))
            .unwrap_or_default();
        Ok(WorkspaceStatus {
            description,
            attachments,
            index,
            recovered_edits,
            links: self.link_status(workspace),
            languages: self
                .plugins
                .iter()
                .map(|plugin| {
                    let id = plugin.id();
                    let mut capabilities = plugin.capabilities();
                    let indexed = match rules {
                        Some(rules) => rules
                            .languages
                            .iter()
                            .find(|(language, _)| *language == id)
                            .map_or_else(
                                || Availability::Unavailable {
                                    reason: "the plugin has no structural rules".into(),
                                },
                                |(_, availability)| availability.clone(),
                            ),
                        None => Availability::Unavailable {
                            reason: "this daemon was composed without an index".into(),
                        },
                    };
                    for operation in [
                        Operation::SearchSymbols,
                        Operation::FileOutline,
                        Operation::IndexCoverage,
                        Operation::GraphNeighbors,
                        Operation::TracePaths,
                        Operation::SymbolSource,
                        Operation::RankSymbols,
                    ] {
                        capabilities.set(operation, indexed.clone());
                    }
                    // The analyses read the index, so its absence is the reason first.
                    let analysed = match &self.analysis {
                        Some(_) => indexed.clone(),
                        None if indexed != Availability::Available => indexed.clone(),
                        None => Availability::Unavailable {
                            reason: "this daemon was composed without graph analysis".into(),
                        },
                    };
                    for operation in [
                        Operation::ChangeImpact,
                        Operation::Architecture,
                        Operation::Fan,
                        Operation::Unreferenced,
                    ] {
                        capabilities.set(operation, analysed.clone());
                    }
                    // Text is searched in every file of the view, whatever its rules.
                    capabilities.set(
                        Operation::SearchText,
                        match rules {
                            Some(_) => Availability::Available,
                            None => Availability::Unavailable {
                                reason: "this daemon was composed without an index".into(),
                            },
                        },
                    );
                    // A worker given up for this workspace's views makes the operation
                    // unavailable here, with the reason.
                    if let Some(reason) = self
                        .semantic
                        .as_ref()
                        .and_then(|semantic| semantic.failure(workspace, &id))
                    {
                        capabilities
                            .set(Operation::Definition, Availability::Unavailable { reason });
                    }
                    let (own, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut views)
                        .into_iter()
                        .partition(|(language, _)| *language == id);
                    views = rest;
                    let mut own: Vec<SemanticViewStatus> =
                        own.into_iter().map(|(_, view)| view).collect();
                    own.sort_by(|a, b| a.project.key.cmp(&b.project.key));
                    LanguageStatus {
                        id,
                        display_name: plugin.display_name(),
                        capabilities,
                        views: own,
                    }
                })
                .collect(),
        })
    }

    /// [`WorkspaceLifecycle::resolve`], one store snapshot for the record, then the pass.
    fn index(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<IndexReport, DomainError> {
        let Some(indexer) = &self.indexer else {
            return Err(DomainError::Internal(
                "this daemon was composed without an indexer".into(),
            ));
        };
        let cx = &cx.for_repository(self.resolve(cx, workspace)?.repository);
        let record = self.record(cx, workspace)?;
        indexer.index(cx, record)
    }

    /// Map operations only; never touches the store or the checkout.
    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError> {
        let mut released = Vec::new();
        let outcome = {
            let mut connections = lock(&self.connections);
            match connections.attachments.get(&attachment) {
                Some(live) if live.workspace != workspace => Err(DomainError::WrongScope {
                    expected: live.workspace,
                    actual: workspace,
                }),
                Some(_) => Ok(connections.release(attachment, &mut released)),
                None => Ok(false),
            }
        };
        self.unwatch(released);
        outcome
    }

    /// Map operations, then the release of each released attachment's share of its watch.
    /// Forgets the connection, so memory is bounded by live ones.
    fn disconnect(&self, connection: ConnectionId) -> u32 {
        let mut released = Vec::new();
        let count = lock(&self.connections).disconnect(connection, &mut released);
        self.unwatch(released);
        count
    }

    /// The probe's filesystem-only anchor of the path.
    fn share_of_root(&self, path: &Path) -> Option<Share> {
        self.probe
            .anchor(path)
            .ok()
            .flatten()
            .map(Share::Repository)
    }

    /// A map lookup, filled by every `open` and `resolve`.
    fn share_of_workspace(&self, workspace: WorkspaceId) -> Option<Share> {
        lock(&self.shares).get(&workspace).copied()
    }

    /// Cost: one store snapshot (the record, its repository and, for a retired record, the
    /// live workspace at its root) plus one filesystem query. Only when the root now holds
    /// another directory does it add one store transaction, which retires the record. `cx`
    /// bounds the waits for a store reader and for the writer. Takes no registry lock.
    ///
    /// A retired record is gone when its root is missing, or holds its own directory with
    /// nothing else registered for it (reopening revives it). It is replaced when the
    /// directory there is registered as another workspace (named as `current`, even when it
    /// is the record's own directory now in another repository), or is a directory not yet
    /// opened (no `current`).
    fn resolve(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceDescription, DomainError> {
        let seen = self.store.view(cx, |registry| {
            let Some(record) = registry.workspace(workspace)? else {
                return Ok(None);
            };
            let repository = repository_of(registry, &record)?;
            let current = if record.is_live() {
                None
            } else {
                live_other_at(registry, &record.root, record.id)?
            };
            Ok(Some((record, repository, current)))
        })?;
        let Some((record, repository, current)) = seen else {
            return Err(DomainError::UnknownWorkspace(workspace));
        };
        let kind = repository.kind;
        lock(&self.shares).insert(workspace, Share::Repository(repository.anchor_identity));

        let on_disk = self.identity_of(&record.root)?;
        if !record.is_live() {
            // Retired as replaced, or as gone by maintenance.
            return Err(match (on_disk, current) {
                (None, _) => DomainError::WorkspaceGone(workspace),
                // The directory there is registered as another workspace, even when it is
                // this record's own directory (now in another repository, after `git init`
                // or a deleted `.git`): reopening returns that workspace, never this ID.
                (Some(identity), Some((current, registered))) if registered == identity => {
                    DomainError::WorkspaceReplaced {
                        requested: workspace,
                        current: Some(current),
                    }
                }
                // The record's own directory is back at its root (restored, or a remounted
                // drive) and nothing else is registered for it: reopening revives this ID.
                (Some(identity), _) if identity == record.identity => {
                    DomainError::WorkspaceGone(workspace)
                }
                // Another directory that has not been opened yet.
                (Some(_), _) => DomainError::WorkspaceReplaced {
                    requested: workspace,
                    current: None,
                },
            });
        }
        match on_disk {
            Some(identity) if identity == record.identity => Ok(describe(&record, kind)),
            // Gone does not retire here: maintenance does, once it has been unused for the
            // retention period, and a move is revived by reopening at the new path.
            None => Err(DomainError::WorkspaceGone(workspace)),
            Some(_) => self.retire_replaced(cx, record),
        }
    }

    /// Cost: one store snapshot reading at most `maintenance_checks + 1` records, one
    /// filesystem query per checked record (with `cx` checked before each); with an indexer,
    /// one snapshot listing at most `maintenance_prunes` retired workspaces and at most
    /// `maintenance_drains` drain steps over them, oldest first; and one store transaction
    /// that retires what was found gone or replaced and prunes the retired records drained
    /// to the end, at most `maintenance_prunes`. `cx` bounds every store wait. A root the
    /// filesystem refuses to describe is left for a later pass.
    ///
    /// A record is pruned only once nothing else is stored for it, and the store refuses a
    /// prune that would leave rows, so a pass stopped anywhere leaves a retired record naming
    /// what remains, and the next pass continues draining it.
    fn maintain(&self, cx: &RequestContext) -> Result<MaintenanceReport, DomainError> {
        let now = self.clock.now();
        let cutoff = earlier(now, self.options.retention);
        let checks = self.options.maintenance_checks.clamp(1, PAGE_LIMIT - 1);
        let prunes = self.options.maintenance_prunes.clamp(1, PAGE_LIMIT);
        let Drained {
            drained,
            left: drains_left,
            failed,
        } = self.drain_retired(cx, cutoff, prunes)?;

        let start = *lock(&self.maintenance_cursor);
        let mut page = self.store.view(cx, |registry| {
            registry.live_workspaces_opened_before(cutoff, start, checks + 1)
        })?;
        let more_live = page.len() > checks as usize;
        page.truncate(checks as usize);

        let mut doomed = Vec::new();
        for record in &page {
            cx.check()?;
            match self.identity_of(&record.root) {
                Ok(Some(identity)) if identity == record.identity => {}
                Ok(_) => doomed.push(Doomed {
                    id: record.id,
                    root: record.root.clone(),
                    identity: record.identity,
                    last_opened_at: record.last_opened_at,
                }),
                Err(DomainError::Io(_)) => {}
                Err(other) => return Err(other),
            }
        }

        let (retired, pruned, prune_limit) = self.store.update(cx, move |registry| {
            let mut retired = 0u32;
            for doomed in doomed {
                // Opened, moved or retired since it was checked: leave it.
                let Some(record) = registry.workspace(doomed.id)? else {
                    continue;
                };
                if record.is_live()
                    && record.last_opened_at == doomed.last_opened_at
                    && record.identity == doomed.identity
                    && root_key(&record.root) == root_key(&doomed.root)
                {
                    registry.put_workspace(&WorkspaceRecord {
                        retired_at: Some(now),
                        ..record
                    })?;
                    retired += 1;
                }
            }
            // Retirements and deletions share the transaction's batch of `BATCH_LIMIT` writes.
            // `retired` is below `PAGE_LIMIT` by the clamp on checks, so at least one remains.
            let room = u32::try_from(BATCH_LIMIT)
                .unwrap_or(u32::MAX)
                .saturating_sub(retired);
            let prune_limit = prunes.min(room).max(1);
            let pruned = match &drained {
                // Without an indexer nothing else is stored for a workspace.
                None => registry.prune_retired(cutoff, prune_limit)?,
                Some(drained) => {
                    // The workspaces the prune would take, in its order, as far as they are
                    // drained. One revived since they were listed is no longer among them.
                    let listed = registry.retired_workspaces_before(cutoff, prune_limit)?;
                    let ready = listed
                        .iter()
                        .zip(drained)
                        .take_while(|(listed, drained)| listed == drained)
                        .count();
                    match u32::try_from(ready) {
                        Ok(0) | Err(_) => Vec::new(),
                        Ok(ready) => registry.prune_retired(cutoff, ready)?,
                    }
                }
            };
            Ok((retired, pruned, prune_limit))
        })?;
        if let Some(indexer) = &self.indexer {
            for workspace in &pruned {
                indexer.forget(*workspace);
            }
        }
        for workspace in &pruned {
            self.changes.send(Change::Workspace(*workspace));
        }

        *lock(&self.maintenance_cursor) = if more_live {
            page.last().map(|record| OpenedCursor {
                last_opened_at: record.last_opened_at,
                workspace: record.id,
            })
        } else {
            None
        };
        // What the transaction did stands; the drain that failed is tried again next pass.
        if let Some(error) = failed {
            return Err(error);
        }
        Ok(MaintenanceReport {
            retired,
            more: more_live || drains_left || pruned.len() >= prune_limit as usize,
            pruned,
        })
    }
}

impl Registry {
    /// Drains the retired workspaces a prune at `cutoff` would take, oldest first, within
    /// the pass's drain steps. A failed workspace is left for the next pass and the others
    /// are drained meanwhile; the prune stops at it.
    fn drain_retired(
        &self,
        cx: &RequestContext,
        cutoff: Timestamp,
        prunes: u32,
    ) -> Result<Drained, DomainError> {
        let Some(indexer) = &self.indexer else {
            return Ok(Drained {
                drained: None,
                left: false,
                failed: None,
            });
        };
        let retired = self.store.view(cx, |registry| {
            registry.retired_workspaces_before(cutoff, prunes)
        })?;
        let limit = self.options.maintenance_drain_limit.clamp(1, PAGE_LIMIT);
        let mut steps = self.options.maintenance_drains.max(1);
        let mut drained = Vec::new();
        let mut failed = None;
        for workspace in retired {
            loop {
                cx.check()?;
                if steps == 0 {
                    return Ok(Drained {
                        drained: Some(drained),
                        left: true,
                        failed,
                    });
                }
                steps -= 1;
                match indexer.drain(cx, workspace, limit) {
                    Ok(Drain::Done) => {
                        drained.push(workspace);
                        break;
                    }
                    Ok(Drain::More) => {}
                    // Reopened: the prune no longer takes it.
                    Ok(Drain::Live) => break,
                    Err(error @ DomainError::Cancelled) => return Err(error),
                    Err(error) => {
                        failed.get_or_insert(error);
                        break;
                    }
                }
            }
        }
        Ok(Drained {
            drained: Some(drained),
            left: false,
            failed,
        })
    }
}

/// What [`Registry::drain_retired`] did.
struct Drained {
    /// The workspaces drained to the end, oldest first. `None` without an indexer, which
    /// stores nothing for a workspace.
    drained: Option<Vec<WorkspaceId>>,
    /// Whether a workspace is left with more to drain.
    left: bool,
    /// The first drain that failed.
    failed: Option<DomainError>,
}

/// Which workspace-wide gaps a structural answer carries beside the provider's own.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Reach {
    /// The whole workspace, or a directory of it: also the languages no rules index.
    Workspace,
    /// One file, or every file's text whether or not rules index it: the provider reports
    /// every gap.
    Own,
}

/// The operations that read what a workspace links (ADR 0009 §3).
fn reads_links(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::SearchSymbols
            | Operation::RankSymbols
            | Operation::FileOutline
            | Operation::GraphNeighbors
            | Operation::TracePaths
            | Operation::SymbolSource
            | Operation::SearchText
            | Operation::ChangeImpact
    )
}

impl Registry {
    /// What every structural query does around its provider call:
    /// [`WorkspaceLifecycle::resolve`], `check`, the cursor's workspace, one store snapshot
    /// for the record, a held revision, `call`, then the gaps the provider cannot see. A
    /// cursor is checked against the workspace before the revision it names is held. `next`
    /// is the answer's continuation, whose revision stays held for later pages.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn structural<T>(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        operation: Operation,
        page: &PageRequest,
        reach: Reach,
        check: impl FnOnce() -> Result<(), DomainError>,
        call: impl FnOnce(&RequestContext, &dyn GraphProvider, Arc<dyn Snapshot>) -> GraphResult<T>,
        next: impl FnOnce(&T) -> Option<WorkspaceRevision>,
    ) -> GraphResult<T> {
        let Some((indexer, graph)) = self.structure() else {
            return Err(DomainError::Unavailable {
                operation,
                reason: "this daemon was composed without an index".into(),
            });
        };
        let cx = &cx.for_repository(self.resolve(cx, workspace)?.repository);
        check()?;
        let at = page.after.as_ref().map(|cursor| cursor.revision);
        if let Some(at) = at
            && at.workspace_id != workspace
        {
            return Err(DomainError::WrongScope {
                expected: workspace,
                actual: at.workspace_id,
            });
        }
        let record = self.record(cx, workspace)?;
        // A first page reflects every change completed before the call, or says why not; a
        // later page continues at its first page's revision (ADR 0006 §1).
        let (snapshot, mut fresh) = match at {
            None => {
                let current = indexer.current(cx, record.clone())?;
                (current.snapshot, current.gaps)
            }
            Some(at) => (indexer.snapshot(cx, record.clone(), Some(at))?, Vec::new()),
        };
        let mut snapshot: Arc<dyn Snapshot> = Arc::new(snapshot);
        let mut resolved = None;
        if reads_links(operation) {
            let again = match at {
                Some(_) => self.linked_again(cx, &snapshot)?,
                None => None,
            };
            match again {
                Some(again) => snapshot = again,
                None => {
                    let whole = reach == Reach::Workspace;
                    let linked = self.linked(cx, &record, snapshot, whole)?;
                    snapshot = linked.snapshot;
                    fresh.extend(linked.gaps);
                    resolved = Some(linked.links);
                }
            }
        }
        let held = snapshot.clone();
        let mut answer = call(cx, &**graph, snapshot)?;
        // Kept while the snapshot still holds the revision, so no pass collects it between.
        if let Some(next) = next(&answer.value) {
            indexer.keep_cursor(next);
            if let Some(links) = &resolved {
                self.keep_links(&*held, links);
            }
        }
        drop(held);
        // Files no rules index have no facts, so the provider cannot see them.
        let mut gaps = match reach {
            Reach::Own => Vec::new(),
            Reach::Workspace => indexer.uncovered(workspace).unwrap_or_else(|| {
                vec![CoverageGap {
                    reason: GapReason::BackendLoading,
                    path: None,
                    detail: "which files no structural rules index is known once this \
                             daemon's first pass of the workspace ends"
                        .into(),
                }]
            }),
        };
        gaps.append(&mut fresh);
        if !gaps.is_empty() {
            match &mut answer.coverage {
                Coverage::Complete => answer.coverage = Coverage::Partial(gaps),
                Coverage::Partial(found) => found.extend(gaps),
            }
        }
        Ok(answer)
    }
}

// The provider answers from the store without waiting on anything else, so its future is
// driven on the calling thread, which the transport already runs off its runtime.
impl StructuralQueries for Registry {
    fn search_symbols(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: SymbolQuery,
    ) -> GraphResult<Page<Symbol>> {
        let page = query.page.clone();
        let kinds = query.kinds.clone();
        let check = move || self.known_kinds(&kinds);
        self.structural(
            cx,
            workspace,
            Operation::SearchSymbols,
            &page,
            Reach::Workspace,
            check,
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.search_symbols(cx, snapshot, query))
            },
            |page| page.next.as_ref().map(|next| next.revision),
        )
    }

    fn file_outline(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        path: WorkspacePath,
        page: PageRequest,
    ) -> GraphResult<Page<Symbol>> {
        self.structural(
            cx,
            workspace,
            Operation::FileOutline,
            &page.clone(),
            Reach::Own,
            || Ok(()),
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.file_outline(cx, snapshot, path, page))
            },
            |page| page.next.as_ref().map(|next| next.revision),
        )
    }

    fn coverage(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        under: Option<WorkspacePath>,
        gaps: PageRequest,
    ) -> GraphResult<CoverageReport> {
        self.structural(
            cx,
            workspace,
            Operation::IndexCoverage,
            &gaps.clone(),
            Reach::Workspace,
            || Ok(()),
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.coverage(cx, snapshot, under, gaps))
            },
            |report| report.gaps.next.as_ref().map(|next| next.revision),
        )
    }

    fn neighbors(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: NeighborQuery,
    ) -> GraphResult<Neighbors> {
        let owners: Vec<WorkspaceId> = query.symbol.owner().into_iter().collect();
        self.structural(
            cx,
            workspace,
            Operation::GraphNeighbors,
            &query.page.clone(),
            Reach::Workspace,
            || in_scope(workspace, &owners),
            |cx, graph, snapshot| futures_executor::block_on(graph.neighbors(cx, snapshot, query)),
            |found| {
                found
                    .answers
                    .iter()
                    .find_map(|answer| answer.edges.next.as_ref().map(|next| next.revision))
            },
        )
    }

    fn trace_paths(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: TraceQuery,
    ) -> GraphResult<Traces> {
        let owners: Vec<WorkspaceId> = [query.from.owner(), query.to.owner()]
            .into_iter()
            .flatten()
            .collect();
        let page = PageRequest {
            limit: 1,
            after: None,
        };
        self.structural(
            cx,
            workspace,
            Operation::TracePaths,
            &page,
            Reach::Workspace,
            || in_scope(workspace, &owners),
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.trace_paths(cx, snapshot, query))
            },
            |_| None,
        )
    }

    fn symbol_source(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        symbol: SymbolRef,
        full: bool,
    ) -> GraphResult<Sources> {
        let page = PageRequest {
            limit: 1,
            after: None,
        };
        let owners: Vec<WorkspaceId> = symbol.owner().into_iter().collect();
        // A name may be defined in any file, so its answer carries the workspace's gaps; a
        // handle or a location names its file.
        let reach = match symbol {
            SymbolRef::Named(_) => Reach::Workspace,
            SymbolRef::Handle(_) | SymbolRef::At { .. } => Reach::Own,
        };
        self.structural(
            cx,
            workspace,
            Operation::SymbolSource,
            &page,
            reach,
            || in_scope(workspace, &owners),
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.symbol_source(cx, snapshot, symbol, full))
            },
            |_| None,
        )
    }

    fn search_text(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: TextQuery,
    ) -> GraphResult<Page<TextMatch>> {
        let page = query.page.clone();
        let pattern = crate::reads::text_pattern(&query).map(drop);
        let check = move || pattern;
        self.structural(
            cx,
            workspace,
            Operation::SearchText,
            &page,
            Reach::Own,
            check,
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.search_text(cx, snapshot, query))
            },
            |page| page.next.as_ref().map(|next| next.revision),
        )
    }

    fn rank_symbols(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: RankQuery,
    ) -> GraphResult<Page<RankedSymbol>> {
        let page = query.page.clone();
        let kinds = query.kinds.clone();
        let empty = query.name.is_empty();
        let check = move || {
            if empty {
                return Err(DomainError::InvalidArgument(
                    "name must not be empty".into(),
                ));
            }
            self.known_kinds(&kinds)
        };
        self.structural(
            cx,
            workspace,
            Operation::RankSymbols,
            &page,
            Reach::Workspace,
            check,
            |cx, graph, snapshot| {
                futures_executor::block_on(graph.rank_symbols(cx, snapshot, query))
            },
            |page| page.next.as_ref().map(|next| next.revision),
        )
    }
}

impl Registry {
    /// The analysis provider, or the operation refused as unavailable.
    fn analysis(&self, operation: Operation) -> Result<&Arc<dyn GraphAnalysis>, DomainError> {
        self.analysis
            .as_ref()
            .ok_or_else(|| DomainError::Unavailable {
                operation,
                reason: "this daemon was composed without graph analysis".into(),
            })
    }
}

/// A first page: the analyses that page by their own bounds take no cursor.
const FIRST: PageRequest = PageRequest {
    limit: 1,
    after: None,
};

impl AnalysisQueries for Registry {
    fn change_impact(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ImpactQuery,
    ) -> GraphResult<ChangeImpact> {
        let analysis = self.analysis(Operation::ChangeImpact)?;
        self.structural(
            cx,
            workspace,
            Operation::ChangeImpact,
            &FIRST,
            Reach::Workspace,
            || Ok(()),
            |cx, _, snapshot| {
                let Some(indexer) = &self.indexer else {
                    return Err(DomainError::Internal("no indexer".into()));
                };
                let changes = indexer.changes(cx, &*snapshot, &query.base)?;
                futures_executor::block_on(analysis.change_impact(cx, snapshot, changes, query))
            },
            |_| None,
        )
    }

    fn architecture(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ArchitectureQuery,
    ) -> GraphResult<Architecture> {
        let analysis = self.analysis(Operation::Architecture)?;
        self.structural(
            cx,
            workspace,
            Operation::Architecture,
            &FIRST,
            Reach::Workspace,
            || Ok(()),
            |cx, _, snapshot| {
                futures_executor::block_on(analysis.architecture(cx, snapshot, query))
            },
            |_| None,
        )
    }

    fn fan(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: FanQuery,
    ) -> GraphResult<Vec<Ranked>> {
        let analysis = self.analysis(Operation::Fan)?;
        let kinds = query.kinds.clone();
        self.structural(
            cx,
            workspace,
            Operation::Fan,
            &FIRST,
            Reach::Workspace,
            || self.known_kinds(&kinds),
            |cx, _, snapshot| futures_executor::block_on(analysis.fan(cx, snapshot, query)),
            |_| None,
        )
    }

    fn unreferenced(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: UnreferencedQuery,
    ) -> GraphResult<Page<Symbol>> {
        let analysis = self.analysis(Operation::Unreferenced)?;
        let kinds = query.kinds.clone();
        self.structural(
            cx,
            workspace,
            Operation::Unreferenced,
            &query.page.clone(),
            Reach::Workspace,
            || self.known_kinds(&kinds),
            |cx, _, snapshot| {
                futures_executor::block_on(analysis.unreferenced(cx, snapshot, query))
            },
            |page| page.next.as_ref().map(|next| next.revision),
        )
    }
}

/// Refuses a handle of another workspace than the call's, before any revision is held.
fn in_scope(workspace: WorkspaceId, handles: &[WorkspaceId]) -> Result<(), DomainError> {
    match handles.iter().find(|actual| **actual != workspace) {
        None => Ok(()),
        Some(actual) => Err(DomainError::WrongScope {
            expected: workspace,
            actual: *actual,
        }),
    }
}

impl Registry {
    /// The router and the record of a workspace a semantic call names: after
    /// [`WorkspaceLifecycle::resolve`], one store snapshot for the record. The router settles
    /// freshness before it routes.
    fn semantic_call(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        operation: Operation,
    ) -> Result<(&Semantic, WorkspaceRecord), DomainError> {
        let (Some(_), Some(semantic)) = (&self.indexer, &self.semantic) else {
            return Err(DomainError::Unavailable {
                operation,
                reason: "this daemon was composed without compiler-backed providers".into(),
            });
        };
        let cx = &cx.for_repository(self.resolve(cx, workspace)?.repository);
        Ok((semantic, self.record(cx, workspace)?))
    }
}

impl SemanticQueries for Registry {
    fn compiler_backed(
        &self,
        workspace: WorkspaceId,
        language: &LanguageId,
        operation: Operation,
    ) -> bool {
        let (Some(_), Some(semantic)) = (&self.indexer, &self.semantic) else {
            return false;
        };
        self.plugins.iter().any(|plugin| {
            plugin.id() == *language
                && plugin.capabilities().get(operation) == Availability::Available
        }) && semantic.failure(workspace, language).is_none()
    }

    fn definition(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: DefinitionQuery,
    ) -> SemanticResult<Vec<AnsweredLocation>> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::Definition)?;
        semantic.definition(cx, record, query)
    }

    fn references(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ReferencesQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::References)?;
        semantic.references(cx, record, query)
    }

    fn diagnostics(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: DiagnosticsQuery,
    ) -> SemanticResult<AnsweredDiagnostics> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::Diagnostics)?;
        semantic.diagnostics(cx, record, query)
    }

    fn hover(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: HoverQuery,
    ) -> SemanticResult<Option<AnsweredHover>> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::Hover)?;
        semantic.hover(cx, record, query)
    }

    fn implementations(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ImplementationsQuery,
    ) -> SemanticResult<Page<AnsweredLocation>> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::Implementations)?;
        semantic.implementations(cx, record, query)
    }

    fn call_hierarchy(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: CallHierarchyQuery,
    ) -> SemanticResult<AnsweredCallHierarchy> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::CallHierarchy)?;
        semantic.call_hierarchy(cx, record, query)
    }

    fn generated_text(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: GeneratedTextQuery,
    ) -> SemanticResult<String> {
        let (semantic, record) = self.semantic_call(cx, workspace, Operation::Definition)?;
        semantic.generated_text(cx, record, query)
    }
}

impl EditOperations for Registry {
    fn prepare_rename(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: RenameQuery,
    ) -> Result<Answer<PreparedEdit>, DomainError> {
        let edits = self.edits(Operation::PrepareRename)?;
        let (_, record) = self.semantic_call(cx, workspace, Operation::PrepareRename)?;
        edits.prepare_rename(cx, record, query)
    }

    fn apply_edit(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        plan: EditPlanId,
    ) -> Result<EditOutcome, DomainError> {
        let edits = self.edits(Operation::PrepareRename)?;
        // The plan's owner first: another workspace's plan is refused before this one is
        // resolved (ADR 0007 §3.1).
        let plan = edits.plan_of(workspace, plan)?;
        let (_, record) = self.semantic_call(cx, workspace, Operation::PrepareRename)?;
        edits.apply(cx, record, plan)
    }
}

impl Registry {
    fn edits(&self, operation: Operation) -> Result<&Arc<Edits>, DomainError> {
        self.edits.as_ref().ok_or_else(|| DomainError::Unavailable {
            operation,
            reason: "this daemon was composed without the edit service".into(),
        })
    }
}

impl Registry {
    fn scheduler(&self) -> Option<Arc<Maintenance>> {
        lock(&self.scheduler).as_ref().and_then(Weak::upgrade)
    }

    /// The scheduler's state with the retired records, from one store snapshot.
    fn maintenance_status(
        &self,
        cx: &RequestContext,
        state: crate::maintenance::SchedulerState,
        interval: Duration,
    ) -> Result<MaintenanceStatus, DomainError> {
        let retention = self.options.retention;
        let retired = self.store.view(cx, move |registry| {
            // One more than listed, to tell whether the listing is all of them.
            let mut ids = registry.retired_workspaces_before(
                Timestamp(i64::MAX.unsigned_abs()),
                MAX_LISTED_RETIRED + 1,
            )?;
            let truncated = ids.len() > MAX_LISTED_RETIRED as usize;
            ids.truncate(MAX_LISTED_RETIRED as usize);
            let mut retired = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(record) = registry.workspace(id)? else {
                    continue;
                };
                let Some(retired_at) = record.retired_at else {
                    continue;
                };
                let after = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
                retired.push(RetiredWorkspace {
                    workspace: record.id,
                    repository: record.repository,
                    root: record.root,
                    retired_at,
                    drain_after: Timestamp(retired_at.0.saturating_add(after)),
                });
            }
            Ok((retired, truncated))
        })?;
        let (retired, retired_truncated) = retired;
        Ok(MaintenanceStatus {
            scheduled: state.running,
            cycle_running: state.in_cycle,
            cycles: state.cycles,
            last: state.last,
            last_ended_at: state.last_ended_at,
            interval,
            retired,
            retired_truncated,
        })
    }

    fn semantic_service(&self) -> Result<&Arc<Semantic>, DomainError> {
        match (&self.indexer, &self.semantic) {
            (Some(_), Some(semantic)) => Ok(semantic),
            _ => Err(DomainError::Unavailable {
                operation: Operation::Definition,
                reason: "this daemon was composed without compiler-backed providers".into(),
            }),
        }
    }
}

impl Management for Registry {
    /// One store snapshot for the page, reading one record more than it lists to tell
    /// whether another page follows, and the repositories it passes, which maintenance
    /// prunes once nothing is registered in them. Then per entry a map lookup for its
    /// attachments and its pass state.
    fn workspaces(
        &self,
        cx: &RequestContext,
        after: Option<WorkspaceCursor>,
        limit: u32,
    ) -> Result<WorkspacePage, DomainError> {
        let limit = limit.clamp(1, MAX_LISTED_WORKSPACES) as usize;
        let want = limit + 1;
        let mut records = self.store.view(cx, |registry| {
            let mut found: Vec<(WorkspaceRecord, RepositoryKind)> = Vec::with_capacity(want);
            // The rest of the cursor's repository first, if it is still registered.
            if let Some(cursor) = after
                && let Some(repository) = registry.repository(cursor.repository)?
            {
                let page = registry.live_workspaces_in(
                    repository.id,
                    Some(cursor.workspace),
                    u32::try_from(want).unwrap_or(PAGE_LIMIT),
                )?;
                found.extend(page.into_iter().map(|record| (record, repository.kind)));
            }
            let mut after_repository = after.map(|cursor| cursor.repository);
            'pages: while found.len() < want {
                let repositories = registry.repositories(after_repository, PAGE_LIMIT)?;
                for repository in &repositories {
                    let left = u32::try_from(want - found.len()).unwrap_or(PAGE_LIMIT);
                    let page = registry.live_workspaces_in(repository.id, None, left)?;
                    found.extend(page.into_iter().map(|record| (record, repository.kind)));
                    if found.len() >= want {
                        break 'pages;
                    }
                }
                if repositories.len() < PAGE_LIMIT as usize {
                    break;
                }
                after_repository = repositories.last().map(|repository| repository.id);
            }
            Ok(found)
        })?;
        let next = if records.len() > limit {
            records.truncate(limit);
            records.last().map(|(record, _)| WorkspaceCursor {
                repository: record.repository,
                workspace: record.id,
            })
        } else {
            None
        };
        let mut entries = Vec::with_capacity(records.len());
        for (record, kind) in records {
            cx.check()?;
            let attachments = lock(&self.connections).of_workspace(record.id);
            let index = match &self.indexer {
                Some(indexer) => {
                    Some(indexer.pass_state(&cx.for_repository(record.repository), record.id)?)
                }
                None => None,
            };
            entries.push(WorkspaceEntry {
                description: describe(&record, kind),
                last_opened_at: record.last_opened_at,
                attachments,
                index,
            });
        }
        Ok(WorkspacePage { entries, next })
    }

    fn maintenance(&self, cx: &RequestContext) -> Result<MaintenanceStatus, DomainError> {
        let (state, interval) = match self.scheduler() {
            Some(scheduler) => (scheduler.state(), scheduler.interval()),
            None => Default::default(),
        };
        self.maintenance_status(cx, state, interval)
    }

    fn run_maintenance(&self, cx: &RequestContext) -> Result<MaintenanceStatus, DomainError> {
        let scheduler = self.scheduler().ok_or_else(|| {
            DomainError::Internal("this daemon runs no maintenance scheduler".into())
        })?;
        let state = scheduler.run_now(cx)?;
        self.maintenance_status(cx, state, scheduler.interval())
    }

    fn workers(
        &self,
        cx: &RequestContext,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<WorkerState>, DomainError> {
        if let Some(workspace) = workspace {
            self.resolve(cx, workspace)?;
        }
        match &self.semantic {
            Some(semantic) => Ok(semantic.workers(workspace)),
            None => Ok(Vec::new()),
        }
    }

    fn restart_worker(
        &self,
        cx: &RequestContext,
        worker: WorkerNumber,
    ) -> Result<WorkerState, DomainError> {
        self.semantic_service()?.restart_worker(cx, worker)
    }

    fn warm(&self, cx: &RequestContext, workspace: WorkspaceId) -> Result<WarmReport, DomainError> {
        let semantic = self.semantic_service()?;
        let cx = &cx.for_repository(self.resolve(cx, workspace)?.repository);
        let record = self.record(cx, workspace)?;
        semantic.warm(cx, record)
    }
}
