//! Anchors: what an item kept outside Crosscut (a task, a finding, a question) is about, and
//! whether it still is.
//!
//! An anchor names a file, a range of one, or a symbol, as it stood at a commit, with a hash
//! of its text. Resolving it in a workspace says where it is at the workspace's revision,
//! uncommitted edits included: still there ([`AnchorStatus::Live`]), elsewhere with the same
//! text ([`AnchorStatus::Moved`]), there with other text ([`AnchorStatus::Changed`]), nowhere
//! ([`AnchorStatus::Gone`]), in several places that cannot be told apart
//! ([`AnchorStatus::Ambiguous`]), or not placed at all ([`AnchorStatus::Unlocated`]), with a
//! coverage gap naming the anchor and why. The service computes every hash; a client never
//! does.

use crate::graph::{GraphResult, Symbol};
use crate::plugin::LanguageId;
use crate::resource::RequestContext;
use crate::scope::{RepositoryId, WorkspaceId};
use crate::source::{ByteRange, LineSpan, WorkspacePath};

/// Most anchors one resolution takes.
pub const MAX_ANCHORS: usize = 256;

/// The BLAKE3 hash of an anchor's text with every `\r\n` read as `\n`, so a checkout that
/// writes other line endings hashes the same text alike.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TextHash(pub [u8; 32]);

/// A commit, by its full object ID in lowercase hexadecimal.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CommitId(pub String);

/// What to anchor, in the workspace's latest revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnchorRequest {
    File {
        path: WorkspacePath,
    },
    /// Bytes of the working file as the revision holds it.
    Range {
        path: WorkspacePath,
        range: ByteRange,
    },
    /// A definition by qualified name in a language. When several share the name, `path`
    /// and then `ordinal` (its place among those of the name in that file, in file order)
    /// say which; without them the request is refused, naming each.
    Symbol {
        qualified_name: String,
        language: LanguageId,
        path: Option<WorkspacePath>,
        ordinal: Option<u32>,
    },
}

/// An anchor, as the client keeps it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Anchor {
    /// The repository it was made in; resolving it in a workspace of another repository
    /// places it nowhere ([`AnchorStatus::Unlocated`]).
    pub repository: RepositoryId,
    /// The commit `HEAD` named when it was made.
    pub commit: CommitId,
    /// The file, as it was then: the one a symbol was defined in.
    pub path: WorkspacePath,
    pub target: AnchorTarget,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnchorTarget {
    /// The file itself: live while the path exists.
    File,
    Range {
        /// In the commit's version of the file, unless `uncommitted`.
        range: ByteRange,
        /// Present when the text was not the commit's when the anchor was made: `range` is
        /// then in the working file as it stood then, and the anchor is found again by its
        /// text laid out in this shape.
        uncommitted: Option<RangeShape>,
        hash: TextHash,
    },
    Symbol {
        /// Its own name, by which the index finds it.
        name: String,
        qualified_name: String,
        language: LanguageId,
        /// Its place among the definitions of `qualified_name` in `path`, in file order.
        ordinal: u32,
        /// Of the definition's whole text.
        hash: TextHash,
    },
}

/// How a range's text lies on its lines, so it can be looked for on other lines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RangeShape {
    /// The byte column it starts at on its first line.
    pub column: u32,
    /// How many lines after the first it reaches onto.
    pub lines: u32,
    /// The byte column it ends at on its last line; `None` when it ends with that line's
    /// line break included.
    pub end_column: Option<u32>,
}

/// Where an anchor is at a revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnchorLocation {
    pub path: WorkspacePath,
    /// Absent for a file anchor.
    pub range: Option<ByteRange>,
    /// The zero-based lines of `range`.
    pub lines: Option<LineSpan>,
    /// The definition, for a symbol anchor.
    pub symbol: Option<Symbol>,
}

/// A new anchor and where its text is now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreatedAnchor {
    pub anchor: Anchor,
    pub location: AnchorLocation,
    /// For a symbol, how many definitions in the workspace share its qualified name and
    /// language: the anchor's `path` and `ordinal` say which of them it is.
    pub shared_by: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnchorStatus {
    /// Where the changes since its commit put it, its text unchanged.
    Live(AnchorLocation),
    /// Its text unchanged, somewhere the changes alone do not put it: a renamed file, a
    /// range found elsewhere in its file, a symbol now defined in another file.
    Moved(AnchorLocation),
    /// Where it is now, its text no longer the hashed one.
    Changed(AnchorLocation),
    Gone,
    /// Several places hold it and nothing tells which.
    Ambiguous(Vec<AnchorLocation>),
    /// It could not be placed: it belongs to another repository, its commit is unknown and
    /// its text is not where it was, or a bound stopped the search. A coverage gap names
    /// the anchor and the reason.
    Unlocated,
}

/// Anchors as transports see them, under the rules of
/// [`StructuralQueries`](crate::graph::StructuralQueries): the workspace's latest revision,
/// reflecting every change completed before the call.
pub trait AnchorQueries: Send + Sync {
    fn create_anchor(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        request: AnchorRequest,
    ) -> GraphResult<CreatedAnchor>;

    /// Each anchor's status, in order. More than [`MAX_ANCHORS`] is
    /// [`DomainError::InvalidArgument`](crate::error::DomainError::InvalidArgument).
    fn resolve_anchors(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        anchors: Vec<Anchor>,
    ) -> GraphResult<Vec<AnchorStatus>>;
}
