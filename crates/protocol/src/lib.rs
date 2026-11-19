//! The wire contract between Crosscut clients and the daemon.
//!
//! Depends only on the domain contracts. Identifiers and 64-bit revision sequences are strings
//! on the wire. Field names and enum values are snake_case. Language IDs are opaque strings.

pub mod dispatch;
pub mod error;
pub mod id;
pub mod message;

pub use dispatch::{METHOD_OPEN, METHOD_RELEASE, METHOD_STATUS, dispatch};
pub use error::{
    AmbiguousData, DetailData, ErrorData, InvalidRootData, RPC_INVALID_PARAMS,
    RPC_METHOD_NOT_FOUND, RPC_OPERATION_FAILED, ReplacedData, RevisionExpiredData, StoreData,
    UnavailableData, UnknownMethodData, WireCandidate, WireError, WorkspaceData, WrongScopeData,
};
pub use id::{
    AttachmentIdStr, ContextIdStr, IdKind, IdParseError, IdProblem, RepositoryIdStr, WireRevision,
    WireWorkspaceRevision, WorkspaceIdStr,
};
pub use message::*;

/// Version a client states in its [`Preamble`]. Bumped on an incompatible wire change.
pub const PROTOCOL_VERSION: u32 = 1;
