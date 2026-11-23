//! The wire contract between Crosscut clients and the daemon.
//!
//! Depends only on the domain contracts. Identifiers and 64-bit revision sequences are strings
//! on the wire. Field names and enum values are snake_case. Language IDs are opaque strings.

pub mod analysis;
pub mod anchor;
pub mod dispatch;
pub mod edit;
pub mod endpoint;
pub mod error;
pub mod id;
pub mod manage;
pub mod message;
pub mod resolve;
pub mod rpc;
pub mod schema;
pub mod semantic;
pub mod structural;

pub use analysis::*;
pub use anchor::*;
pub use dispatch::{
    CallScope, Calls, METHOD_DEFINITION, METHOD_DIAGNOSTICS, METHOD_GENERATED_TEXT, METHOD_INDEX,
    METHOD_NEIGHBORS, METHOD_OPEN, METHOD_REFERENCES, METHOD_RELEASE, METHOD_SEARCH_SYMBOLS,
    METHOD_STATUS, METHOD_TRACE_PATHS, OperationVisitor, dispatch, reads_only, scope_of,
    visit_operations,
};
pub use dispatch::{
    METHOD_APPLY_EDIT, METHOD_CALL_HIERARCHY, METHOD_FILE_OUTLINE, METHOD_HOVER,
    METHOD_IMPLEMENTATIONS, METHOD_INDEX_COVERAGE, METHOD_PREPARE_RENAME, METHOD_RANK_SYMBOLS,
    METHOD_SEARCH_TEXT, METHOD_SYMBOL_SOURCE,
};
pub use dispatch::{METHOD_ARCHITECTURE, METHOD_CHANGE_IMPACT, METHOD_FAN, METHOD_UNREFERENCED};
pub use dispatch::{
    METHOD_CREATE_ANCHOR, METHOD_MAINTENANCE_RUN, METHOD_MAINTENANCE_STATUS,
    METHOD_RESOLVE_ANCHORS, METHOD_RESTART_WORKER, METHOD_WARM, METHOD_WORKERS,
    METHOD_WORKSPACE_LIST, visit_management,
};
pub use edit::*;
pub use error::{
    AmbiguousData, DetailData, ErrorData, InvalidRootData, PlanData, PlanStaleData,
    RPC_INVALID_PARAMS, RPC_INVALID_REQUEST, RPC_METHOD_NOT_FOUND, RPC_OPERATION_FAILED,
    RPC_PARSE_ERROR, ReplacedData, RevisionExpiredData, StoreData, UnavailableData,
    UnknownMethodData, WireCandidate, WireError, WorkspaceData, WrongScopeData,
};
pub use id::{
    AttachmentIdStr, ContextIdStr, EditPlanIdStr, IdKind, IdParseError, IdProblem, RepositoryIdStr,
    WireRevision, WireWorkspaceRevision, WorkspaceIdStr,
};
pub use manage::*;
pub use message::*;
pub use resolve::WireResolver;
pub use schema::wire_schema;
pub use semantic::*;
pub use structural::*;

/// Version a client states in its [`Preamble`]. Bumped on an incompatible wire change.
pub const PROTOCOL_VERSION: u32 = 1;
