//! Routes a JSON-RPC method to the operation it names.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use crate::id::ContextIdStr;
use crate::semantic::{WireAnalyzed, WireBatchError, WireBatchItem};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, CoverageGap, Cursor, GapReason, Page};
use crosscut_contracts::graph::{Matched, Sources};
use crosscut_contracts::manage::{DEFAULT_LISTED_WORKSPACES, MAX_LISTED_WORKSPACES, WorkerNumber};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{ConnectionId, WorkspaceId};
use crosscut_contracts::semantic::AnsweredDiagnostics;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::workspace::Operations;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::analysis::{
    ArchitectureRequest, ArchitectureResponse, ChangeImpactRequest, ChangeImpactResponse,
    FanRequest, FanResponse, UnreferencedRequest, UnreferencedResponse,
};
use crate::anchor::{
    CreateAnchorRequest, CreateAnchorResponse, ResolveAnchorsRequest, ResolveAnchorsResponse,
};
use crate::edit::{
    ApplyEditRequest, ApplyEditResponse, PrepareRenameRequest, PrepareRenameResponse,
};
use crate::error::WireError;
use crate::manage::{
    MaintenanceRequest, MaintenanceResponse, RestartWorkerRequest, RestartWorkerResponse,
    WarmRequest, WarmResponse, WorkersRequest, WorkersResponse, WorkspaceListRequest,
    WorkspaceListResponse,
};
use crate::message::{
    IndexRequest, IndexResponse, OpenRequest, OpenResponse, ReleaseRequest, ReleaseResponse,
    StatusRequest, StatusResponse,
};
use crate::resolve::{self, resolve_with};
use crate::semantic::{
    CallHierarchyRequest, CallHierarchyResponse, DefinitionRequest, DefinitionResponse,
    DiagnosticsRequest, DiagnosticsResponse, GeneratedTextRequest, GeneratedTextResponse,
    HoverRequest, HoverResponse, ImplementationsRequest, ImplementationsResponse,
    ReferencesRequest, ReferencesResponse,
};
use crate::structural::{
    FileOutlineRequest, FileOutlineResponse, IndexCoverageRequest, IndexCoverageResponse,
    NeighborsRequest, NeighborsResponse, RankSymbolsRequest, RankSymbolsResponse,
    SearchSymbolsRequest, SearchSymbolsResponse, SearchTextRequest, SearchTextResponse,
    SymbolSourceRequest, SymbolSourceResponse, TracePathsRequest, TracePathsResponse, WireMatched,
    WireSourceEach,
};

// The wire methods. `connect`, `disconnect` and `maintain` of the lifecycle are deliberately
// absent: the transport announces and closes connections, and the daemon schedules maintenance,
// so no client can call them.
pub const METHOD_OPEN: &str = "workspace.open";
pub const METHOD_STATUS: &str = "workspace.status";
pub const METHOD_RELEASE: &str = "workspace.release";
pub const METHOD_INDEX: &str = "workspace.index";
pub const METHOD_SEARCH_SYMBOLS: &str = "graph.search_symbols";
pub const METHOD_FILE_OUTLINE: &str = "graph.file_outline";
pub const METHOD_INDEX_COVERAGE: &str = "graph.index_coverage";
pub const METHOD_NEIGHBORS: &str = "graph.neighbors";
pub const METHOD_TRACE_PATHS: &str = "graph.trace_paths";
pub const METHOD_CHANGE_IMPACT: &str = "graph.change_impact";
pub const METHOD_ARCHITECTURE: &str = "graph.architecture";
pub const METHOD_FAN: &str = "graph.fan";
pub const METHOD_UNREFERENCED: &str = "graph.unreferenced";
pub const METHOD_SYMBOL_SOURCE: &str = "graph.symbol_source";
pub const METHOD_SEARCH_TEXT: &str = "graph.search_text";
pub const METHOD_RANK_SYMBOLS: &str = "graph.rank_symbols";
pub const METHOD_DEFINITION: &str = "semantic.definition";
pub const METHOD_REFERENCES: &str = "semantic.references";
pub const METHOD_DIAGNOSTICS: &str = "semantic.diagnostics";
pub const METHOD_GENERATED_TEXT: &str = "semantic.generated_text";
pub const METHOD_HOVER: &str = "semantic.hover";
pub const METHOD_IMPLEMENTATIONS: &str = "semantic.implementations";
pub const METHOD_CALL_HIERARCHY: &str = "semantic.call_hierarchy";
pub const METHOD_PREPARE_RENAME: &str = "semantic.prepare_rename";
pub const METHOD_APPLY_EDIT: &str = "edit.apply";
pub const METHOD_CREATE_ANCHOR: &str = "anchor.create";
pub const METHOD_RESOLVE_ANCHORS: &str = "anchor.resolve";

// The management methods, on `visit_management`: the direct client's, never MCP tools.
pub const METHOD_WORKSPACE_LIST: &str = "workspace.list";
pub const METHOD_MAINTENANCE_STATUS: &str = "maintenance.status";
pub const METHOD_MAINTENANCE_RUN: &str = "maintenance.run";
pub const METHOD_WORKERS: &str = "semantic.workers";
pub const METHOD_RESTART_WORKER: &str = "semantic.restart_worker";
pub const METHOD_WARM: &str = "semantic.warm";

/// Whether `method` only reads: it changes no registration, attachment or index, so a client
/// may run several such calls at once on one connection. An MCP client learns this as the
/// tool's `readOnlyHint`; Claude Code runs a batch of read-only tools concurrently and the
/// rest one at a time.
pub fn reads_only(method: &str) -> bool {
    matches!(
        method,
        METHOD_STATUS
            | METHOD_SEARCH_SYMBOLS
            | METHOD_FILE_OUTLINE
            | METHOD_INDEX_COVERAGE
            | METHOD_NEIGHBORS
            | METHOD_TRACE_PATHS
            | METHOD_CHANGE_IMPACT
            | METHOD_ARCHITECTURE
            | METHOD_FAN
            | METHOD_UNREFERENCED
            | METHOD_SYMBOL_SOURCE
            | METHOD_SEARCH_TEXT
            | METHOD_RANK_SYMBOLS
            | METHOD_DEFINITION
            | METHOD_REFERENCES
            | METHOD_DIAGNOSTICS
            | METHOD_GENERATED_TEXT
            | METHOD_HOVER
            | METHOD_IMPLEMENTATIONS
            | METHOD_CALL_HIERARCHY
            | METHOD_PREPARE_RENAME
            | METHOD_CREATE_ANCHOR
            | METHOD_RESOLVE_ANCHORS
            | METHOD_WORKSPACE_LIST
            | METHOD_MAINTENANCE_STATUS
            | METHOD_WORKERS
    )
}

/// Receives each public operation with its request and response types, so every transport
/// derives its tools, methods and schemas from this one list.
pub trait OperationVisitor {
    fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
    where
        Request: JsonSchema + 'static,
        Response: JsonSchema + 'static;
}

/// Visits every operation [`dispatch`] serves, in a stable order: the MCP catalog's tools and
/// the direct client's methods alike. With [`visit_management`] this list is authoritative:
/// `dispatch` refuses a method that is on neither, so no transport serves a method another
/// does not list. The anchor methods are here, so an agent anchors directly; the caller keeps
/// the records, and the tools store nothing.
pub fn visit_operations(visitor: &mut impl OperationVisitor) {
    visitor.operation::<OpenRequest, OpenResponse>(
        METHOD_OPEN,
        "Register the Git checkout containing an absolute path and attach to it. Returns the \
         workspace ID that every other call names, its repository and canonical root, and an \
         attachment that lasts until workspace.release or until this connection closes.",
    );
    visitor.operation::<StatusRequest, StatusResponse>(
        METHOD_STATUS,
        "Describe a registered workspace: its checkout, live attachments and which \
         operations each language supports, with the reason when one is unavailable.",
    );
    visitor.operation::<ReleaseRequest, ReleaseResponse>(
        METHOD_RELEASE,
        "Release an attachment acquired by workspace.open. Releasing twice is not an error.",
    );
    visitor.operation::<IndexRequest, IndexResponse>(
        METHOD_INDEX,
        "Index a workspace now and wait for the pass: walk its checkout, publish a revision \
         and store the facts its files lack. workspace.open already starts a pass without \
         waiting; this one starts after the call, so it sees every edit made before it.",
    );
    visitor.operation::<SearchSymbolsRequest, SearchSymbolsResponse>(
        METHOD_SEARCH_SYMBOLS,
        "Find definitions by exact name or case-insensitive prefix, optionally of some kinds \
         or beneath a directory. The way to locate a symbol before reading or tracing it. \
         Also searches the checkouts this one links (an engine beside it, what its build \
         uses; workspace.status lists them), whose files are named by their path from here, \
         such as `../Engine/Core.h`.",
    );
    visitor.operation::<FileOutlineRequest, FileOutlineResponse>(
        METHOD_FILE_OUTLINE,
        "List a file's declarations with their kinds, qualified names and lines: a file's \
         shape without reading it. For several files, pass `paths` (up to 16) in one call \
         rather than calling once per file.",
    );
    visitor.operation::<IndexCoverageRequest, IndexCoverageResponse>(
        METHOD_INDEX_COVERAGE,
        "Report what a workspace's latest indexed revision covers: how many files it holds, \
         how many are indexed and how many did not parse throughout, the files beneath an \
         optional directory that a structural answer may miss and why, and workspace-wide \
         gaps such as a language no rules index. Page the gaps with next_cursor.",
    );
    visitor.operation::<NeighborsRequest, NeighborsResponse>(
        METHOD_NEIGHBORS,
        "A symbol's edges: incoming (callers, references, its container) or outgoing \
         (callees, references, its members), implements edges included. Edges are matched \
         by name, so `candidates` above 1 means the target is ambiguous; for \
         compiler-resolved callers use semantic_references.",
    );
    visitor.operation::<TracePathsRequest, TracePathsResponse>(
        METHOD_TRACE_PATHS,
        "Find call and reference paths from one symbol to another, shortest first, each at \
         most max_depth edges, in the workspace's latest revision. Name each end as \
         graph.neighbors takes a symbol, by a listed symbol's `at` or a name; ends matching \
         several definitions trace each pair, up to 8, each labelled. \
         Edges are name-matched candidates, as graph.neighbors gives them, but for a method's \
         implements edge to an interface method, which a trace does not follow. A trace cut \
         short by max_depth, max_paths or its own budget is incomplete with one \
         limit_reached gap per bound, saying how much it cut, so no paths and complete means \
         none exist within the depth.",
    );
    visitor.operation::<ChangeImpactRequest, ChangeImpactResponse>(
        METHOD_CHANGE_IMPACT,
        "What a workspace's changes touch: against Git's index (base unstaged, the default, \
         untracked files included), HEAD against the index (staged), or a commit, branch or \
         tag (base commit with commit, everything since it). Lists each changed file, the \
         symbols added, removed or modified (a changed line of their own, not only of a \
         definition inside them), and their callers to depth edges in the workspace's \
         latest revision, breadth first, each site once. Callers are matched by name, each \
         a candidate edge with its count of same-named definitions, or resolved; a removed \
         symbol's callers are the sites still naming it. A modified or added symbol carries \
         its handle. Bounded by max_callers and 256 files, each cut stated as a \
         limit_reached gap.",
    );
    visitor.operation::<ArchitectureRequest, ArchitectureResponse>(
        METHOD_ARCHITECTURE,
        "Overview of a workspace's latest revision: its packages or projects as each \
         language groups files (most files first), the dependencies between them found by \
         name (sites whose name only the other package defines, so a floor), the cycles \
         among them, the entry points by each language's conventions (main, tests), and the \
         most connected symbols by fan-in plus fan-out. Every list is bounded and says so \
         when cut; coverage states what name matching cannot see.",
    );
    visitor.operation::<FanRequest, FanResponse>(
        METHOD_FAN,
        "Rank a workspace's symbols by fan-in (reference sites that may name them), fan-out \
         (sites inside them whose name the workspace defines) or both, optionally of some \
         kinds. Counts are of name-matched candidates; sole_fan_in counts the sites at \
         which the symbol is the only candidate. Coverage states what is not seen: \
         reflection, dynamic dispatch, other repositories.",
    );
    visitor.operation::<UnreferencedRequest, UnreferencedResponse>(
        METHOD_UNREFERENCED,
        "List symbols nothing in the workspace refers to by name, in path order, optionally \
         of some kinds or beneath a directory: candidates for dead code. Namespaces and \
         what holds an entry point are left out; entry points, members whose name an \
         interface declares and kinds whose bare-name uses the language's rules do not \
         capture are left out and counted. The answer is never complete: coverage says it \
         cannot see uses through reflection, dynamic dispatch, generated code or other \
         repositories. Page with next_cursor.",
    );
    visitor.operation::<SymbolSourceRequest, SymbolSourceResponse>(
        METHOD_SYMBOL_SOURCE,
        "Read a symbol's full source with its lines, instead of reading its file. For \
         several symbols, pass `symbols` (up to 16) in one call rather than calling once per \
         symbol. A name matching several definitions reads each, up to 8. A definition over \
         150 lines answers its head and its members; read a member by its line, or pass \
         full: true for its whole text.",
    );
    visitor.operation::<SearchTextRequest, SearchTextResponse>(
        METHOD_SEARCH_TEXT,
        "Search the workspace's files (untracked included, ignored left out) for a literal \
         or a regular expression. Each match gives its line, a preview and the symbol it is \
         in. A page reads at most 4096 files, so follow next_cursor before concluding there \
         are no more matches.",
    );
    visitor.operation::<RankSymbolsRequest, RankSymbolsResponse>(
        METHOD_RANK_SYMBOLS,
        "Find definitions by a name that need not be exact: part of it, the starts of its \
         camel-case words or a misspelling. Ranks every definition name of the workspace's \
         latest revision, ignoring case: exact, then prefix, then substring, then \
         subsequence (its characters in order, scored higher at word starts), then within a \
         few edits; each symbol states its basis. Optionally only some kinds or beneath one \
         directory. Says whether it is complete, as graph.search_symbols does. Page with \
         next_cursor.",
    );
    visitor.operation::<DefinitionRequest, DefinitionResponse>(
        METHOD_DEFINITION,
        "Go to the definition of the symbol at a position, resolved by the language's \
         compiler-backed provider for this workspace: name the file and the line (and \
         column), or a byte offset such as a symbol's name_range.start. The answer reflects \
         every edit made before the call, names its revision, provider and project, and says \
         whether it is complete; an incomplete one says why, such as a server still loading \
         or a checkout that changed while it answered. A location is a workspace file, a \
         file outside the workspace, or a generated document named by its project, generator \
         and hint name.",
    );
    visitor.operation::<ReferencesRequest, ReferencesResponse>(
        METHOD_REFERENCES,
        "Compiler-resolved references to the symbol at a position (a path and line, or a \
         byte offset), its declarations included unless include_declaration is false. For \
         several symbols, pass `positions` (up to 16) in one call rather than parallel \
         calls: parallel calls compete for the repository's few running slots, a batch \
         takes one.",
    );
    visitor.operation::<DiagnosticsRequest, DiagnosticsResponse>(
        METHOD_DIAGNOSTICS,
        "Compiler and analyzer diagnostics for a file, or with scope `project` for its \
         project, as the files stand now. For several files, pass `paths` (up to 16) in one \
         call rather than parallel calls.",
    );
    visitor.operation::<GeneratedTextRequest, GeneratedTextResponse>(
        METHOD_GENERATED_TEXT,
        "Read the text of a generated location's document, which exists on no disk: name \
         the file the locating answer was asked about, the location's project, generator and \
         hint_name, and the answer's revision. Its range is a byte range in this text. Once \
         the workspace has moved past that revision the call answers revision_expired; ask \
         the locating query again.",
    );
    visitor.operation::<HoverRequest, HoverResponse>(
        METHOD_HOVER,
        "What the language's compiler-backed provider says about the symbol at a position: \
         its declaration, type or signature as `signature`, and its documentation as markdown, \
         with the range it is about. Name the position as semantic.definition does. The answer \
         reflects every edit made before the call; no hover, complete, means the provider has \
         nothing to say there.",
    );
    visitor.operation::<ImplementationsRequest, ImplementationsResponse>(
        METHOD_IMPLEMENTATIONS,
        "Find the implementations of the interface, abstract or virtual member, or type, at a \
         position, resolved by the language's compiler-backed provider for this workspace: the \
         types that implement an interface and the members that implement or override a \
         member. Name the position as semantic.definition does. Exact, unlike the graph's \
         candidate implements edges; a project the search did not reach is a gap. Page with \
         next_cursor while the revision holds.",
    );
    visitor.operation::<CallHierarchyRequest, CallHierarchyResponse>(
        METHOD_CALL_HIERARCHY,
        "List the exact calls into (incoming: its callers) or out of (outgoing: its callees) \
         the function at a position, one level deep, as the language's compiler-backed \
         provider resolves them for this workspace: each call names the function at its other \
         end, where it is declared, and the call sites. graph.neighbors gives the index's \
         candidate calls edges instead, quickly and without a provider. Name the position as \
         semantic.definition does; ask again at a call's item location to go a level on. Page \
         with next_cursor while the revision holds.",
    );
    visitor.operation::<PrepareRenameRequest, PrepareRenameResponse>(
        METHOD_PREPARE_RENAME,
        "Preview renaming the symbol at a position, as the language's compiler-backed \
         provider for this workspace resolves it: name the position as semantic.definition \
         does, and the new name. Writes nothing. Returns every edit per file, with its lines, \
         the text it replaces and the new text, and a plan_id bound to this workspace, its \
         revision and the bytes of each file. Apply it with edit.apply. The answer says \
         whether the rename found every use; an incomplete one says why.",
    );
    visitor.operation::<ApplyEditRequest, ApplyEditResponse>(
        METHOD_APPLY_EDIT,
        "Apply a plan from semantic.prepare_rename in the workspace it was prepared for. \
         Checks before writing anything that every file still holds the bytes the plan was \
         computed from and that the workspace has not moved past the plan's revision; \
         otherwise answers plan_stale, naming the files that changed, and writes nothing: \
         prepare it again. Keeps each file's encoding and line endings. Returns the files \
         written, any an editor changed meanwhile (left as found), and the revision indexed \
         from the written files, so the next search already sees the new name.",
    );
    visitor.operation::<CreateAnchorRequest, CreateAnchorResponse>(
        METHOD_CREATE_ANCHOR,
        "Anchor an item to a file, a byte range of one, or a symbol (qualified name and \
         language) in the workspace's latest revision, uncommitted edits included. Returns the \
         anchor to keep: the commit HEAD names, the hash of its text as Crosscut computes it \
         (BLAKE3 with CR LF read as LF; a client never hashes), and for a symbol which of the \
         definitions sharing its name it is. A range of text the commit also holds is kept in \
         the commit's coordinates.",
    );
    visitor.operation::<ResolveAnchorsRequest, ResolveAnchorsResponse>(
        METHOD_RESOLVE_ANCHORS,
        "Say where each of up to 256 anchors, as anchor.create returned them, is at the \
         workspace's latest revision, uncommitted edits included: live, moved (its text \
         elsewhere: a renamed file, another place in its file, another file for a symbol), \
         changed (its text differs from its hash), gone, or ambiguous (several places). A \
         range is mapped from its commit through the line changes since and confirmed by its \
         hash; a symbol is found again by name.",
    );
}

/// Visits every management method [`dispatch`] serves, in a stable order: what an
/// application managing Crosscut calls through the direct client. Not model tools, so the MCP
/// catalog leaves them out: releasing, restarting or warming what other sessions use is the
/// user's decision, and a model's tool list is better without them.
pub fn visit_management(visitor: &mut impl OperationVisitor) {
    visitor.operation::<WorkspaceListRequest, WorkspaceListResponse>(
        METHOD_WORKSPACE_LIST,
        "List every live registered workspace with its attachments, each with the connection \
         and client name that holds it, and its index's progress and coverage. Release an \
         attachment for the user with workspace.release.",
    );
    visitor.operation::<MaintenanceRequest, MaintenanceResponse>(
        METHOD_MAINTENANCE_STATUS,
        "Report the maintenance scheduler: whether a cycle runs, the last cycle's report and \
         the retired workspaces still awaiting draining.",
    );
    visitor.operation::<MaintenanceRequest, MaintenanceResponse>(
        METHOD_MAINTENANCE_RUN,
        "Run a maintenance cycle now and wait for it to end, then report as \
         maintenance.status does. A cycle already running finishes first.",
    );
    visitor.operation::<WorkersRequest, WorkersResponse>(
        METHOD_WORKERS,
        "List the semantic workers (language servers and Crosscut workers) with their state \
         and each view: its workspace, project, revision, readiness and checkout. Name a \
         workspace for its views alone.",
    );
    visitor.operation::<RestartWorkerRequest, RestartWorkerResponse>(
        METHOD_RESTART_WORKER,
        "Stop a semantic worker and start it again with its views reopened, clearing a \
         give-up, and answer with its state.",
    );
    visitor.operation::<WarmRequest, WarmResponse>(
        METHOD_WARM,
        "Open a workspace's semantic views ahead of its first query, one per project its \
         languages discover, at its current revision, and wait for them to open.",
    );
}

/// What a call names, before anything resolves it: the path an open names, or the workspace
/// a status or release names. The daemon admits the call under the repository this names
/// (`WorkspaceLifecycle::share_of_root` and `share_of_workspace`), so two spellings of one
/// path, two worktrees of one repository, or an open and a status of one checkout take turns
/// as one repository.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CallScope {
    Root(String),
    Workspace(WorkspaceId),
    /// A management call that spans repositories, admitted under its own share.
    Management,
}

/// The scope `method` names in `params`, or `None` when they do not parse, a call that fails
/// at once. Parses the same request types [`dispatch`] does.
pub fn scope_of(method: &str, params: &Value) -> Option<CallScope> {
    match method {
        METHOD_OPEN => OpenRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Root(request.root)),
        // A status reports what the workspace is doing, so it never waits behind the
        // repository's own long calls (KI #6360: ten compiler-backed references held every thread).
        METHOD_STATUS => StatusRequest::deserialize(params)
            .ok()
            .map(|_| CallScope::Management),
        METHOD_RELEASE => ReleaseRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_INDEX => IndexRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_SEARCH_SYMBOLS => SearchSymbolsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_FILE_OUTLINE => FileOutlineRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_INDEX_COVERAGE => IndexCoverageRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_NEIGHBORS => NeighborsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_TRACE_PATHS => TracePathsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_CHANGE_IMPACT => ChangeImpactRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_ARCHITECTURE => ArchitectureRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_FAN => FanRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_UNREFERENCED => UnreferencedRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_SYMBOL_SOURCE => SymbolSourceRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_SEARCH_TEXT => SearchTextRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_RANK_SYMBOLS => RankSymbolsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_DEFINITION => DefinitionRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_REFERENCES => ReferencesRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_DIAGNOSTICS => DiagnosticsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_HOVER => HoverRequest::deserialize(params)
            .ok()
            .map(|r| CallScope::Workspace(r.workspace_id.0)),
        METHOD_IMPLEMENTATIONS => ImplementationsRequest::deserialize(params)
            .ok()
            .map(|r| CallScope::Workspace(r.workspace_id.0)),
        METHOD_CALL_HIERARCHY => CallHierarchyRequest::deserialize(params)
            .ok()
            .map(|r| CallScope::Workspace(r.workspace_id.0)),
        METHOD_GENERATED_TEXT => GeneratedTextRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_PREPARE_RENAME => PrepareRenameRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_APPLY_EDIT => ApplyEditRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_WARM => WarmRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_WORKERS => optional::<WorkersRequest>(params).map(|request| {
            request
                .workspace_id
                .map_or(CallScope::Management, |workspace| {
                    CallScope::Workspace(workspace.0)
                })
        }),
        METHOD_WORKSPACE_LIST => {
            optional::<WorkspaceListRequest>(params).map(|_| CallScope::Management)
        }
        METHOD_MAINTENANCE_STATUS | METHOD_MAINTENANCE_RUN => {
            optional::<MaintenanceRequest>(params).map(|_| CallScope::Management)
        }
        METHOD_RESTART_WORKER => RestartWorkerRequest::deserialize(params)
            .ok()
            .map(|_| CallScope::Management),
        METHOD_CREATE_ANCHOR => CreateAnchorRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        METHOD_RESOLVE_ANCHORS => ResolveAnchorsRequest::deserialize(params)
            .ok()
            .map(|request| CallScope::Workspace(request.workspace_id.0)),
        _ => None,
    }
}

/// The calls of one connection, as a transport runs them. Dropping the returned future
/// cancels the call; the transport's other calls carry on.
pub trait Calls: Send + Sync {
    fn call(
        &self,
        method: &str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, WireError>> + Send + 'static>>;
}

/// Whether `method` is on the operation list.
fn listed(method: &str) -> bool {
    struct Find<'a>(&'a str, bool);
    impl OperationVisitor for Find<'_> {
        fn operation<Request, Response>(&mut self, method: &'static str, _summary: &'static str)
        where
            Request: JsonSchema + 'static,
            Response: JsonSchema + 'static,
        {
            self.1 |= method == self.0;
        }
    }
    let mut find = Find(method, false);
    visit_operations(&mut find);
    visit_management(&mut find);
    find.1
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, WireError> {
    serde_json::from_value(params).map_err(WireError::invalid_params)
}

/// A management method's params, where no params means none of its optional ones.
fn parse_optional<T: DeserializeOwned + Default>(params: Value) -> Result<T, WireError> {
    if params.is_null() {
        return Ok(T::default());
    }
    parse(params)
}

/// The request of params that may be absent, or `None` when they do not parse.
fn optional<T: DeserializeOwned + Default>(params: &Value) -> Option<T> {
    if params.is_null() {
        return Some(T::default());
    }
    T::deserialize(params).ok()
}

fn encode<T: Serialize>(response: &T) -> Result<Value, WireError> {
    serde_json::to_value(response).map_err(|e| DomainError::Internal(e.to_string()).into())
}

/// Runs one call on behalf of `connection` under the caller's cancellation and deadline.
/// Malformed params and unknown methods are typed wire errors, never panics.
pub fn dispatch(
    operations: &dyn Operations,
    cx: &RequestContext,
    connection: ConnectionId,
    method: &str,
    params: Value,
) -> Result<Value, WireError> {
    if !listed(method) {
        return Err(WireError::unknown_method(method));
    }
    match method {
        METHOD_OPEN => {
            let request: OpenRequest = parse(params)?;
            let opened = operations.open(cx, connection, Path::new(&request.root))?;
            encode(&OpenResponse::from(&opened))
        }
        METHOD_STATUS => {
            let request: StatusRequest = parse(params)?;
            let status = operations.status(cx, request.workspace_id.0)?;
            encode(&StatusResponse::from(&status))
        }
        METHOD_RELEASE => {
            let request: ReleaseRequest = parse(params)?;
            let released = operations.release(request.workspace_id.0, request.attachment_id.0)?;
            encode(&ReleaseResponse { released })
        }
        METHOD_INDEX => {
            let request: IndexRequest = parse(params)?;
            let report = operations.index(cx, request.workspace_id.0)?;
            encode(&IndexResponse::from(&report))
        }
        METHOD_SEARCH_SYMBOLS => {
            let request: SearchSymbolsRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.search_symbols(cx, request.workspace_id.0, query)?;
            encode(&SearchSymbolsResponse::from(&answer))
        }
        METHOD_FILE_OUTLINE => {
            let request: FileOutlineRequest = parse(params)?;
            let (paths, page) = request.query()?;
            let workspace = request.workspace_id.0;
            let outcomes = at_one_revision(paths.len(), |i| {
                operations
                    .file_outline(cx, workspace, paths[i].clone(), page.clone())
                    .map_err(WireError::from)
            })?;
            let mut gaps = failure_gaps(&outcomes, |i| Some(paths[i].clone()));
            let (mut answers, paths) = successes(outcomes, paths);
            if request.paths.is_none() {
                return encode(&FileOutlineResponse::from(&answers[0]));
            }
            for (answer, (_, path)) in answers.iter_mut().zip(&paths) {
                if answer.value.next.take().is_some() {
                    gaps.push(CoverageGap {
                        reason: GapReason::LimitReached,
                        path: Some(path.clone()),
                        detail: format!(
                            "{} has more than {} symbols; outline it alone with `path` to page \
                             through them",
                            path.as_str(),
                            page.limit
                        ),
                    });
                }
            }
            let value = Page {
                items: answers
                    .iter_mut()
                    .flat_map(|answer| std::mem::take(&mut answer.value.items))
                    .collect(),
                next: None,
            };
            encode(&FileOutlineResponse::from(&joined(answers, value, gaps)))
        }
        METHOD_INDEX_COVERAGE => {
            let request: IndexCoverageRequest = parse(params)?;
            let (under, page) = request.query()?;
            let answer = operations.coverage(cx, request.workspace_id.0, under, page)?;
            encode(&IndexCoverageResponse::from(&answer))
        }
        METHOD_NEIGHBORS => {
            let request: NeighborsRequest = parse(params)?;
            let query = request.query()?;
            let direction = query.direction;
            let workspace = request.workspace_id.0;
            let answer = operations.neighbors(cx, workspace, query)?;
            let mut response = NeighborsResponse::from(&answer);
            response.resolve_with = resolve_with(
                operations,
                workspace,
                resolve::neighbors(&answer.value, direction),
            );
            encode(&response)
        }
        METHOD_TRACE_PATHS => {
            let request: TracePathsRequest = parse(params)?;
            let query = request.query()?;
            let workspace = request.workspace_id.0;
            let answer = operations.trace_paths(cx, workspace, query)?;
            let mut response = TracePathsResponse::from(&answer);
            response.resolve_with =
                resolve_with(operations, workspace, resolve::traces(&answer.value));
            encode(&response)
        }
        METHOD_CHANGE_IMPACT => {
            let request: ChangeImpactRequest = parse(params)?;
            let query = request.query()?;
            let workspace = request.workspace_id.0;
            let answer = operations.change_impact(cx, workspace, query)?;
            let mut response = ChangeImpactResponse::from(&answer);
            response.resolve_with =
                resolve_with(operations, workspace, resolve::change_impact(&answer.value));
            encode(&response)
        }
        METHOD_ARCHITECTURE => {
            let request: ArchitectureRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.architecture(cx, request.workspace_id.0, query)?;
            encode(&ArchitectureResponse::from(&answer))
        }
        METHOD_FAN => {
            let request: FanRequest = parse(params)?;
            let query = request.query()?;
            let workspace = request.workspace_id.0;
            let answer = operations.fan(cx, workspace, query)?;
            let mut response = FanResponse::from(&answer);
            response.resolve_with =
                resolve_with(operations, workspace, resolve::fan(&answer.value));
            encode(&response)
        }
        METHOD_UNREFERENCED => {
            let request: UnreferencedRequest = parse(params)?;
            let query = request.query()?;
            let workspace = request.workspace_id.0;
            let answer = operations.unreferenced(cx, workspace, query)?;
            let mut response = UnreferencedResponse::from(&answer);
            response.resolve_with =
                resolve_with(operations, workspace, resolve::unreferenced(&answer.value));
            encode(&response)
        }
        METHOD_SYMBOL_SOURCE => {
            let request: SymbolSourceRequest = parse(params)?;
            let symbols = request.query()?;
            let workspace = request.workspace_id.0;
            let outcomes = at_one_revision(symbols.len(), |i| {
                operations
                    .symbol_source(cx, workspace, symbols[i].clone(), request.full)
                    .map_err(WireError::from)
            })?;
            let mut gaps = failure_gaps(&outcomes, |_| None);
            let failed = outcomes
                .iter()
                .enumerate()
                .filter(|(_, outcome)| outcome.is_err())
                .map(|(i, _)| i);
            for (gap, i) in gaps.iter_mut().zip(failed) {
                gap.detail = format!("symbol {} of `symbols`: {}", i + 1, gap.detail);
            }
            let each: Vec<WireSourceEach> = outcomes
                .iter()
                .map(|outcome| match outcome {
                    Ok(answer) => WireSourceEach {
                        matched: answer.value.matched.into(),
                        error: None,
                    },
                    Err(error) => WireSourceEach {
                        matched: WireMatched {
                            total: 0,
                            answered: 0,
                            total_exact: false,
                        },
                        error: Some(WireBatchError::from(error)),
                    },
                })
                .collect();
            let (answers, _) = successes(outcomes, symbols);
            if request.symbols.is_none() {
                return encode(&SymbolSourceResponse::from(&answers[0]));
            }
            let matched: Vec<Matched> = answers.iter().map(|answer| answer.value.matched).collect();
            let value = Sources {
                matched: Matched {
                    total: matched.iter().map(|m| m.total).sum(),
                    answered: matched.iter().map(|m| m.answered).sum(),
                    total_exact: matched.iter().all(|m| m.total_exact),
                },
                answers: answers
                    .iter()
                    .flat_map(|answer| answer.value.answers.iter().cloned())
                    .collect(),
            };
            let mut response = SymbolSourceResponse::from(&joined(answers, value, gaps));
            response.each = Some(each);
            encode(&response)
        }
        METHOD_SEARCH_TEXT => {
            let request: SearchTextRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.search_text(cx, request.workspace_id.0, query)?;
            encode(&SearchTextResponse::from(&answer))
        }
        METHOD_RANK_SYMBOLS => {
            let request: RankSymbolsRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.rank_symbols(cx, request.workspace_id.0, query)?;
            encode(&RankSymbolsResponse::from(&answer))
        }
        METHOD_DEFINITION => {
            let request: DefinitionRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.definition(cx, request.workspace_id.0, query)?;
            encode(&DefinitionResponse::from(&answer))
        }
        METHOD_REFERENCES => {
            let request: ReferencesRequest = parse(params)?;
            let queries = request.query()?;
            let workspace = request.workspace_id.0;
            let outcomes = at_one_revision_together(queries.len(), |i| {
                operations
                    .references(cx, workspace, queries[i].clone())
                    .map_err(WireError::from)
            })?;
            let each = batch_items(&outcomes, |answer| answer.value.items.len());
            let mut gaps = failure_gaps(&outcomes, |i| Some(queries[i].path.clone()));
            let (mut answers, paths) =
                successes(outcomes, queries.iter().map(|q| q.path.clone()).collect());
            if request.positions.is_none() {
                return encode(&ReferencesResponse::from(&answers[0]));
            }
            gaps.extend(cut_items(
                &mut answers,
                |answer| &mut answer.value.next,
                |i| format!("position {} of `positions`", i + 1),
                paths,
            ));
            let value = Page {
                items: answers
                    .iter_mut()
                    .flat_map(|answer| std::mem::take(&mut answer.value.items))
                    .collect(),
                next: None,
            };
            let mut response = ReferencesResponse::from(&joined(answers, value, gaps));
            response.each = Some(each);
            encode(&response)
        }
        METHOD_DIAGNOSTICS => {
            let request: DiagnosticsRequest = parse(params)?;
            let queries = request.query()?;
            let workspace = request.workspace_id.0;
            let outcomes = at_one_revision_together(queries.len(), |i| {
                operations
                    .diagnostics(cx, workspace, queries[i].clone())
                    .map_err(WireError::from)
            })?;
            let each = batch_items(&outcomes, |answer| answer.value.diagnostics.items.len());
            let mut gaps = failure_gaps(&outcomes, |i| Some(queries[i].path.clone()));
            let (mut answers, paths) =
                successes(outcomes, queries.iter().map(|q| q.path.clone()).collect());
            if request.paths.is_none() {
                return encode(&DiagnosticsResponse::from(&answers[0]));
            }
            gaps.extend(cut_items(
                &mut answers,
                |answer| &mut answer.value.diagnostics.next,
                |_| "this file".to_owned(),
                paths,
            ));
            let analyzed = answers[0].value.analyzed.clone();
            let value = AnsweredDiagnostics {
                analyzed,
                diagnostics: Page {
                    items: answers
                        .iter_mut()
                        .flat_map(|answer| std::mem::take(&mut answer.value.diagnostics.items))
                        .collect(),
                    next: None,
                },
            };
            let mut response = DiagnosticsResponse::from(&joined(answers, value, gaps));
            response.analyzed = WireAnalyzed::Files {
                paths: queries.iter().map(|q| q.path.as_str().to_owned()).collect(),
            };
            response.each = Some(each);
            encode(&response)
        }
        METHOD_GENERATED_TEXT => {
            let request: GeneratedTextRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.generated_text(cx, request.workspace_id.0, query)?;
            encode(&GeneratedTextResponse::from(&answer))
        }
        METHOD_HOVER => {
            let request: HoverRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.hover(cx, request.workspace_id.0, query)?;
            encode(&HoverResponse::from(&answer))
        }
        METHOD_IMPLEMENTATIONS => {
            let request: ImplementationsRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.implementations(cx, request.workspace_id.0, query)?;
            encode(&ImplementationsResponse::from(&answer))
        }
        METHOD_CALL_HIERARCHY => {
            let request: CallHierarchyRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.call_hierarchy(cx, request.workspace_id.0, query)?;
            encode(&CallHierarchyResponse::from(&answer))
        }
        METHOD_PREPARE_RENAME => {
            let request: PrepareRenameRequest = parse(params)?;
            let query = request.query()?;
            let answer = operations.prepare_rename(cx, request.workspace_id.0, query)?;
            encode(&PrepareRenameResponse::from(&answer))
        }
        METHOD_APPLY_EDIT => {
            let request: ApplyEditRequest = parse(params)?;
            let outcome = operations.apply_edit(cx, request.workspace_id.0, request.plan_id.0)?;
            encode(&ApplyEditResponse::from(&outcome))
        }
        METHOD_WORKSPACE_LIST => {
            let request: WorkspaceListRequest = parse_optional(params)?;
            let limit = request.limit.unwrap_or(DEFAULT_LISTED_WORKSPACES);
            if !(1..=MAX_LISTED_WORKSPACES).contains(&limit) {
                return Err(WireError::invalid_params("limit must be from 1 to 256"));
            }
            let page = operations.workspaces(cx, request.cursor.map(Into::into), limit)?;
            encode(&WorkspaceListResponse::from(&page))
        }
        METHOD_MAINTENANCE_STATUS => {
            let MaintenanceRequest {} = parse_optional(params)?;
            encode(&MaintenanceResponse::from(&operations.maintenance(cx)?))
        }
        METHOD_MAINTENANCE_RUN => {
            let MaintenanceRequest {} = parse_optional(params)?;
            encode(&MaintenanceResponse::from(&operations.run_maintenance(cx)?))
        }
        METHOD_WORKERS => {
            let request: WorkersRequest = parse_optional(params)?;
            let workers = operations.workers(cx, request.workspace_id.map(|id| id.0))?;
            encode(&WorkersResponse::from(workers.as_slice()))
        }
        METHOD_RESTART_WORKER => {
            let request: RestartWorkerRequest = parse(params)?;
            let worker = operations.restart_worker(cx, WorkerNumber(request.worker))?;
            encode(&RestartWorkerResponse {
                worker: (&worker).into(),
            })
        }
        METHOD_WARM => {
            let request: WarmRequest = parse(params)?;
            encode(&WarmResponse::from(
                &operations.warm(cx, request.workspace_id.0)?,
            ))
        }
        METHOD_CREATE_ANCHOR => {
            let request: CreateAnchorRequest = parse(params)?;
            let target = request.query()?;
            let answer = operations.create_anchor(cx, request.workspace_id.0, target)?;
            encode(&CreateAnchorResponse::from(&answer))
        }
        METHOD_RESOLVE_ANCHORS => {
            let request: ResolveAnchorsRequest = parse(params)?;
            let anchors = request.query()?;
            let answer = operations.resolve_anchors(cx, request.workspace_id.0, anchors)?;
            encode(&ResolveAnchorsResponse::from(&answer))
        }
        other => Err(WireError::unknown_method(other)),
    }
}

/// How many times a batch is computed before a workspace that keeps changing refuses it.
const BATCH_ATTEMPTS: u32 = 2;

/// One batch item's outcome: its answer, or the error that failed it.
type Outcome<T> = Result<Answer<T>, WireError>;

/// The outcomes of `items` calls, the answered ones at one revision: computed again when the
/// workspace moved while they were. An item that failed is kept as its error, so the others
/// still answer; when every item failed, the first item's error is the call's. An error that
/// stops the whole call, such as a cancellation, is the call's at once.
fn at_one_revision<T>(
    items: usize,
    mut each: impl FnMut(usize) -> Outcome<T>,
) -> Result<Vec<Outcome<T>>, WireError> {
    for _ in 0..BATCH_ATTEMPTS {
        let outcomes = (0..items).map(&mut each).collect();
        if let Some(settled) = settled(outcomes)? {
            return Ok(settled);
        }
    }
    Err(DomainError::Busy("the workspace kept changing while the batch was answered".into()).into())
}

/// `outcomes` when they can be answered: `None` when the answered items are at different
/// revisions.
fn settled<T>(outcomes: Vec<Outcome<T>>) -> Result<Option<Vec<Outcome<T>>>, WireError> {
    if let Some(error) = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .find(|error| error.stops_the_call())
    {
        return Err(error.clone());
    }
    if outcomes.iter().all(Result::is_err) {
        return Err(outcomes
            .into_iter()
            .find_map(Result::err)
            .expect("a batch has an item"));
    }
    let mut revisions = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok())
        .map(|answer| answer.revision);
    let first = revisions.next();
    Ok(revisions
        .all(|revision| Some(revision) == first)
        .then_some(outcomes))
}

/// The answered items, each with the request position and the entry of `of` it answers;
/// failed items are left out.
fn successes<T, O>(outcomes: Vec<Outcome<T>>, of: Vec<O>) -> (Vec<Answer<T>>, Vec<(usize, O)>) {
    outcomes
        .into_iter()
        .zip(of)
        .enumerate()
        .filter_map(|(i, (outcome, of))| outcome.ok().map(|answer| (answer, (i, of))))
        .unzip()
}

/// A coverage gap for each failed item, naming its path where it has one.
fn failure_gaps<T>(
    outcomes: &[Outcome<T>],
    path: impl Fn(usize) -> Option<WorkspacePath>,
) -> Vec<CoverageGap> {
    outcomes
        .iter()
        .enumerate()
        .filter_map(|(i, outcome)| {
            outcome.as_ref().err().map(|error| CoverageGap {
                reason: GapReason::Other,
                path: path(i),
                detail: error.message.clone(),
            })
        })
        .collect()
}

/// One answer of `value` for a batch: the first answer's revision and provenance, and every
/// answer's gaps with `extra`.
fn joined<T, U>(answers: Vec<Answer<T>>, value: U, extra: Vec<CoverageGap>) -> Answer<U> {
    let mut gaps = Vec::new();
    for answer in &answers {
        if let Coverage::Partial(more) = &answer.coverage {
            for gap in more {
                if !gaps.contains(gap) {
                    gaps.push(gap.clone());
                }
            }
        }
    }
    gaps.extend(extra);
    let first = answers.into_iter().next().expect("a batch has an item");
    Answer {
        revision: first.revision,
        provenance: first.provenance,
        coverage: if gaps.is_empty() {
            Coverage::Complete
        } else {
            Coverage::Partial(gaps)
        },
        value,
    }
}

/// [`at_one_revision`] for calls that wait on a language server: the items run at once, on
/// threads of this call, so a batch takes about as long as its slowest item while it holds
/// one turn of its repository's share.
fn at_one_revision_together<T: Send>(
    items: usize,
    each: impl Fn(usize) -> Outcome<T> + Sync,
) -> Result<Vec<Outcome<T>>, WireError> {
    for _ in 0..BATCH_ATTEMPTS {
        let outcomes = std::thread::scope(|scope| {
            let running: Vec<_> = (0..items)
                .map(|i| {
                    let each = &each;
                    scope.spawn(move || each(i))
                })
                .collect();
            running
                .into_iter()
                .map(|thread| {
                    thread.join().unwrap_or_else(|_| {
                        Err(DomainError::Internal("a batch item panicked".into()).into())
                    })
                })
                .collect()
        });
        if let Some(settled) = settled(outcomes)? {
            return Ok(settled);
        }
    }
    Err(DomainError::Busy("the workspace kept changing while the batch was answered".into()).into())
}

/// Each item's share of a batch's results, and the project it was interpreted in.
fn batch_items<T>(
    outcomes: &[Outcome<T>],
    count: impl Fn(&Answer<T>) -> usize,
) -> Vec<WireBatchItem> {
    outcomes
        .iter()
        .map(|outcome| match outcome {
            Ok(answer) => WireBatchItem {
                count: u32::try_from(count(answer)).unwrap_or(u32::MAX),
                project_id: answer.provenance.project.map(ContextIdStr),
                error: None,
            },
            Err(error) => WireBatchItem {
                count: 0,
                project_id: None,
                error: Some(WireBatchError::from(error)),
            },
        })
        .collect()
}

/// Drops each item's cursor and names, as a gap, every item that had more than its page.
/// `paths` pairs each answer with its position in the request.
fn cut_items<T>(
    answers: &mut [Answer<T>],
    next: impl Fn(&mut Answer<T>) -> &mut Option<Cursor>,
    item: impl Fn(usize) -> String,
    paths: Vec<(usize, WorkspacePath)>,
) -> Vec<CoverageGap> {
    let mut gaps = Vec::new();
    for (answer, (i, path)) in answers.iter_mut().zip(paths) {
        if next(answer).take().is_some() {
            gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                detail: format!(
                    "{} in {} has more than `limit`; ask for it alone to page through it",
                    item(i),
                    path.as_str()
                ),
                path: Some(path),
            });
        }
    }
    gaps
}
