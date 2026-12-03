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
    /// The answer may be older or newer than the checkout: a change completed before the call
    /// was not caught up within its bound, or a backend reading the disk saw bytes newer than
    /// the answer's revision (ADR 0006). The detail names the cause; a retry can help.
    CheckoutChanged,
    /// The checkout cannot be watched, so nothing is known about its freshness. The detail
    /// gives the reason; `workspace.index` brings it up to date (ADR 0006 §3).
    CheckoutUnwatched,
    /// A part of the view the search could have reached but, by the build's own structure, did
    /// not: a project that uses the searched one as a built file, not a project reference
    /// (ADR 0005 §8).
    NotSearched,
    /// No language plugin owns the file, so its symbols and edges are not indexed.
    UnsupportedLanguage,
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
