//! What a result is evidence of: which revision, which provider, how certain and how complete.

use crate::scope::{ProjectContextId, WorkspaceRevision};
use crate::source::WorkspacePath;

/// The implementation that produced a result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Provenance {
    pub provider: ProviderInfo,
    /// The semantic project the answer was interpreted in, when one applies.
    pub project: Option<ProjectContextId>,
}

/// A structural guess and a compiler-resolved fact carry different guarantees.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Confidence {
    Inferred,
    Resolved,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum GapReason {
    /// The backend had not finished loading, so the search was not exhaustive.
    BackendLoading,
    ParseError,
    FileUnreadable,
    /// The file belongs to no loaded project context.
    OutsideProject,
    /// The backend stopped early at a limit.
    LimitReached,
    /// The checkout changed on disk after the answer's revision, and the backend reads it
    /// from disk, so the answer may come from newer bytes than the revision describes.
    CheckoutChanged,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageGap {
    pub reason: GapReason,
    pub path: Option<WorkspacePath>,
    pub detail: String,
}

/// Separates a complete empty result from an incomplete search.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Coverage {
    Complete,
    Partial(Vec<CoverageGap>),
}

/// Every provider result travels in this envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Answer<T> {
    pub revision: WorkspaceRevision,
    pub provenance: Provenance,
    pub coverage: Coverage,
    pub value: T,
}

/// Continuation token bound to the revision that produced it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub revision: WorkspaceRevision,
    pub token: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageRequest {
    pub limit: u32,
    pub after: Option<Cursor>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<Cursor>,
}
