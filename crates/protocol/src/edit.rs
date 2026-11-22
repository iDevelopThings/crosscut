//! Edit requests and responses (ADR 0007 §6), with their domain conversions.

use crosscut_contracts::edit::{
    EditOutcome, JournalRecord, JournalState, PreparedEdit, RenameQuery,
};
use crosscut_contracts::evidence::Answer;
use crosscut_contracts::source::WorkspacePath;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{ContextIdStr, EditPlanIdStr, WireWorkspaceRevision, WorkspaceIdStr};
use crate::semantic::{position, workspace_path};
use crate::structural::{
    WireCoverage, WireLines, WireProvenance, WireRange, WireSpan, coverage, range, span,
};

/// `semantic.prepare_rename`: the position as `semantic.definition` names it, and the new
/// name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrepareRenameRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The line, numbered from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// The character within `line`, numbered from 1 and counted as a location's `span`
    /// counts them; 1 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub column: Option<u32>,
    /// A byte offset in the file, instead of `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    /// The symbol's new name.
    pub new_name: String,
}

/// One edit a plan would make.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePreviewEdit {
    /// The bytes it replaces, in the file as the plan's revision holds it.
    pub range: WireRange,
    /// The lines the range spans, numbered from 1.
    pub lines: WireLines,
    /// Where the range starts and ends, in lines and characters.
    pub span: WireSpan,
    pub old_text: String,
    pub new_text: String,
}

/// The edits a plan would make to one file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePreviewFile {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    pub edits: Vec<WirePreviewEdit>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrepareRenameResponse {
    /// The revision the plan was computed at. `edit.apply` refuses it once the workspace
    /// has moved on.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    /// Whether the rename found every use. A plan from an answer still loading is refused
    /// by `edit.apply`; a `not_searched` project is not renamed.
    pub coverage: WireCoverage,
    /// Pass it to `edit.apply` with the same workspace.
    pub plan_id: EditPlanIdStr,
    pub files: Vec<WirePreviewFile>,
}

/// `edit.apply`: a plan from `semantic.prepare_rename`, in the workspace it was prepared for.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ApplyEditRequest {
    pub workspace_id: WorkspaceIdStr,
    pub plan_id: EditPlanIdStr,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ApplyEditResponse {
    /// Files written, forward-slash paths relative to the workspace root.
    pub applied: Vec<String>,
    /// Files an editor changed while the plan was applied, left as found.
    pub conflicts: Vec<String>,
    /// The revision indexed from the written files, which every later read starts from.
    /// Absent when that pass did not complete; the next read catches up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<WireWorkspaceRevision>,
}

/// How recovery left an application the daemon found unfinished when it started.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireRecoveredState {
    /// Every file is written.
    Committed,
    /// It stopped before any file was written; nothing was.
    RolledBack,
    /// The files in `conflicts` were changed by someone else and left as found; the rest
    /// are written.
    Conflicted,
}

/// An edit application recovery finished after a stop.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRecoveredEdit {
    pub plan_id: EditPlanIdStr,
    pub state: WireRecoveredState,
    /// Every file of the plan.
    pub files: Vec<String>,
    pub conflicts: Vec<String>,
}

impl PrepareRenameRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<RenameQuery, WireError> {
        if self.new_name.is_empty() {
            return Err(WireError::invalid_params("new_name is empty"));
        }
        Ok(RenameQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
            new_name: self.new_name.clone(),
        })
    }
}

fn paths(paths: &[WorkspacePath]) -> Vec<String> {
    paths.iter().map(|path| path.as_str().to_owned()).collect()
}

impl From<&Answer<PreparedEdit>> for PrepareRenameResponse {
    fn from(answer: &Answer<PreparedEdit>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: WireProvenance {
                provider: answer.provenance.provider.name.clone(),
                version: answer.provenance.provider.version.clone(),
            },
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            plan_id: EditPlanIdStr(answer.value.plan),
            files: answer
                .value
                .files
                .iter()
                .map(|file| WirePreviewFile {
                    path: file.path.as_str().to_owned(),
                    edits: file
                        .edits
                        .iter()
                        .map(|edit| WirePreviewEdit {
                            range: range(edit.range),
                            lines: WireLines {
                                first: edit.lines.first.saturating_add(1),
                                last: edit.lines.last.saturating_add(1),
                            },
                            span: span(edit.span),
                            old_text: edit.old_text.clone(),
                            new_text: edit.new_text.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

impl From<&EditOutcome> for ApplyEditResponse {
    fn from(outcome: &EditOutcome) -> Self {
        Self {
            applied: paths(&outcome.applied),
            conflicts: paths(&outcome.conflicts),
            revision: outcome.revision.map(Into::into),
        }
    }
}

/// A finished record's wire form; `None` for one still staging or applying, which status
/// never lists.
pub fn recovered_edit(record: &JournalRecord) -> Option<WireRecoveredEdit> {
    let (state, conflicts) = match &record.state {
        JournalState::Committed => (WireRecoveredState::Committed, Vec::new()),
        JournalState::RolledBack => (WireRecoveredState::RolledBack, Vec::new()),
        JournalState::Conflicted { paths: conflicted } => {
            (WireRecoveredState::Conflicted, paths(conflicted))
        }
        JournalState::Staged | JournalState::Applying => return None,
    };
    Some(WireRecoveredEdit {
        plan_id: EditPlanIdStr(record.plan),
        state,
        files: record
            .operations
            .iter()
            .map(|operation| operation.path.as_str().to_owned())
            .collect(),
        conflicts,
    })
}
