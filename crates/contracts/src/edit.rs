//! Edit plans. Only the edit service writes workspace source.

use crate::evidence::Provenance;
use crate::project::InputFingerprint;
use crate::scope::{ProjectContextId, WorkspaceId, WorkspaceRevision};
use crate::source::{ByteRange, ContentId, WorkspacePath};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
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

/// A previewed change bound to the scope that produced it. Applying it under another
/// workspace, a changed project configuration or changed file content fails before any write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditPlan {
    pub id: EditPlanId,
    pub revision: WorkspaceRevision,
    pub project: Option<ProjectContextId>,
    pub inputs: Option<InputFingerprint>,
    pub provenance: Provenance,
    pub operations: Vec<FileOperation>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JournalState {
    /// Replacement files are written beside their targets. Nothing is visible yet.
    Staged,
    /// The first `completed` operations are in place.
    Applying {
        completed: u32,
    },
    Committed,
    RolledBack,
    /// Stopped because these files changed underneath. Their content was left as found.
    Conflicted {
        paths: Vec<WorkspacePath>,
    },
}

/// One operation of a journaled plan, with what recovery needs to recognise its own write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalOperation {
    pub operation: FileOperation,
    /// Content of the staged replacement: the result of a `Modify`, the text of a `Create`.
    /// `None` for `Delete` and `Rename`, which write no new bytes.
    ///
    /// After a stop between putting a file in place and recording it, the target holds
    /// either the operation's `expected` content (not applied), this content (applied), or
    /// something else (an external edit, which is preserved and reported). Without it the
    /// second and third cases are indistinguishable.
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditOutcome {
    pub applied: Vec<WorkspacePath>,
    /// Files an external editor changed. Their content was preserved.
    pub conflicts: Vec<WorkspacePath>,
    pub revision: Option<WorkspaceRevision>,
}
