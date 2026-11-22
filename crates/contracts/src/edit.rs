//! Edit plans and their application. Only the edit service writes workspace source
//! (ADR 0001, ADR 0007).

use std::path::Path;

use crate::error::DomainError;
use crate::evidence::{Answer, Coverage, Provenance};
use crate::project::InputFingerprint;
use crate::resource::RequestContext;
use crate::scope::{ProjectContextId, WorkspaceId, WorkspaceRevision};
use crate::semantic::QueryPosition;
use crate::source::{ByteRange, CharSpan, ContentId, LineSpan, WorkspacePath};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct EditPlanId(pub u128);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextEdit {
    pub range: ByteRange,
    pub new_text: String,
}

/// One change to one file. `expected` is the content the change was computed against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileOperation {
    Modify {
        path: WorkspacePath,
        expected: ContentId,
        /// Non-overlapping, in the coordinates of the expected content.
        edits: Vec<TextEdit>,
    },
    Create {
        path: WorkspacePath,
        text: String,
    },
    Delete {
        path: WorkspacePath,
        expected: ContentId,
    },
    Rename {
        from: WorkspacePath,
        to: WorkspacePath,
        expected: ContentId,
    },
}

/// A previewed change bound to the scope that produced it (ADR 0007 §2). Applying it under
/// another workspace, a changed revision, a changed project configuration or changed file
/// content fails before any write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditPlan {
    pub id: EditPlanId,
    /// The revision the operations were computed at; its workspace owns the plan.
    pub revision: WorkspaceRevision,
    pub project: Option<ProjectContextId>,
    pub inputs: Option<InputFingerprint>,
    pub provenance: Provenance,
    /// The coverage of the answer the plan came from.
    pub coverage: Coverage,
    /// The file the plan was asked at, which selects its view again when it is applied.
    pub asked: WorkspacePath,
    pub operations: Vec<FileOperation>,
}

/// A rename to prepare: the symbol at a position, and its new name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameQuery {
    pub path: WorkspacePath,
    pub at: QueryPosition,
    pub new_name: String,
}

/// One edit of a preview, as a transport shows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreviewEdit {
    pub range: ByteRange,
    /// The lines of the expected content the range spans.
    pub lines: LineSpan,
    /// Where the range starts and ends in the expected content, in characters.
    pub span: CharSpan,
    /// The text the range holds now.
    pub old_text: String,
    pub new_text: String,
}

/// One file of a preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreviewFile {
    pub path: WorkspacePath,
    pub edits: Vec<PreviewEdit>,
}

/// A prepared plan as a transport returns it: the ID `edit.apply` takes, and what it would
/// change. The answer's revision, provenance and coverage are the plan's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedEdit {
    pub plan: EditPlanId,
    pub files: Vec<PreviewFile>,
}

/// What an application did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EditOutcome {
    pub applied: Vec<WorkspacePath>,
    /// Files an external editor changed during the application. Their content was preserved.
    pub conflicts: Vec<WorkspacePath>,
    /// The revision the indexer published from the written files (ADR 0006 §5).
    pub revision: Option<WorkspaceRevision>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JournalState {
    /// The record is written; replacement files are being written beside their targets.
    /// Nothing is visible yet.
    Staged,
    /// Every replacement is staged on disk. Some may be in place: recovery tells which by
    /// each target's content.
    Applying,
    /// Recovery put every replacement in place.
    Committed,
    /// Recovery found the plan still staging and deleted what it had staged.
    RolledBack,
    /// Stopped because these files changed underneath, or recovery could not reach the
    /// checkout. Their content was left as found.
    Conflicted { paths: Vec<WorkspacePath> },
}

/// One file of a journaled plan, with what recovery needs to recognise its own write.
///
/// After a stop between putting a file in place and finishing, the target holds either
/// `expected` (not applied), `replacement` (applied), or something else (an external edit,
/// which is preserved and reported). `None` is a file that is absent before or after.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalOperation {
    pub path: WorkspacePath,
    pub expected: Option<ContentId>,
    pub replacement: Option<ContentId>,
}

/// Durable progress of one application, so an interrupted edit can be recovered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalRecord {
    pub plan: EditPlanId,
    pub workspace: WorkspaceId,
    pub state: JournalState,
    pub operations: Vec<JournalOperation>,
}

/// Writes for the edit service (ADR 0007 §4). Paths are absolute. Reads go through the
/// indexer's [`SourceReader`](crate::walk::SourceReader).
pub trait SourceWriter: Send + Sync {
    /// Writes `bytes` to `path`, replacing whatever is there, and flushes it to disk before
    /// returning.
    fn stage(&self, path: &Path, bytes: &[u8]) -> Result<(), DomainError>;

    /// Moves `staged` over `target` atomically: a reader sees the old bytes or the new.
    fn replace(&self, staged: &Path, target: &Path) -> Result<(), DomainError>;

    /// Deletes `path` if it exists.
    fn discard(&self, path: &Path) -> Result<(), DomainError>;
}

/// The edit operations as transports see them.
pub trait EditOperations: Send + Sync {
    /// Prepares a rename through the file's compiler-backed provider and holds the plan
    /// (ADR 0007 §2).
    fn prepare_rename(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: RenameQuery,
    ) -> Result<Answer<PreparedEdit>, DomainError>;

    /// Verifies and applies a held plan (ADR 0007 §3).
    fn apply_edit(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        plan: EditPlanId,
    ) -> Result<EditOutcome, DomainError>;
}
