//! Compiler-backed query requests and responses, with their domain conversions.

use crosscut_contracts::evidence::Answer;
use crosscut_contracts::semantic::{
    AnsweredLocation, DefinitionQuery, QueryPosition, ResolvedFile,
};
use crosscut_contracts::source::WorkspacePath;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{ContextIdStr, WireWorkspaceRevision, WorkspaceIdStr};
use crate::structural::{WireCoverage, WireLines, WireProvenance, WireRange, coverage, range};

/// `semantic.definition`: name the position by `offset`, or by `line` and optionally
/// `column`, not both.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The line, numbered from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// The character within `line`, numbered from 1; 1 when absent. A column past the end
    /// of the line is its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub column: Option<u32>,
    /// A byte offset in the file, such as a symbol's `name_range.start`, instead of `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// Where a definition is.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireLocation {
    /// A file of the workspace.
    Workspace {
        /// Forward-slash path relative to the workspace root.
        path: String,
        range: WireRange,
        /// The lines the range spans, numbered from 1, when the file could be read at the
        /// answer's revision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<WireLines>,
    },
    /// A file outside the workspace, such as an SDK's or a package's.
    External {
        /// The absolute path on this machine.
        path: String,
        range: WireRange,
    },
    /// A document a source generator produced, which exists on no disk: named by the
    /// project that ran the generator, the generator and the hint name it gave the document.
    Generated {
        /// The project's file, relative to the workspace root.
        project: String,
        generator: String,
        hint_name: String,
        range: WireRange,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    pub coverage: WireCoverage,
    /// Empty and complete means the position names nothing with a definition.
    pub definitions: Vec<WireLocation>,
}

impl DefinitionRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<DefinitionQuery, WireError> {
        let path = WorkspacePath::new(&self.path)
            .map_err(|e| WireError::invalid_params(format!("path: {e:?}")))?;
        let at = match (self.offset, self.line, self.column) {
            (Some(offset), None, None) => QueryPosition::Offset(offset),
            (None, Some(line), column) => {
                let column = column.unwrap_or(1);
                if line == 0 || column == 0 {
                    return Err(WireError::invalid_params(
                        "line and column are numbered from 1",
                    ));
                }
                QueryPosition::Line {
                    line: line - 1,
                    column: column - 1,
                }
            }
            (Some(_), _, _) => {
                return Err(WireError::invalid_params(
                    "name the position by offset or by line, not both",
                ));
            }
            (None, None, _) => {
                return Err(WireError::invalid_params(
                    "name the position by offset or by line",
                ));
            }
        };
        Ok(DefinitionQuery { path, at })
    }
}

fn location(location: &AnsweredLocation) -> WireLocation {
    let range = range(location.range);
    match &location.file {
        ResolvedFile::Workspace(path) => WireLocation::Workspace {
            path: path.as_str().to_owned(),
            range,
            lines: location.lines.map(|lines| WireLines {
                first: lines.first.saturating_add(1),
                last: lines.last.saturating_add(1),
            }),
        },
        ResolvedFile::External(path) => WireLocation::External {
            path: path.to_string_lossy().into_owned(),
            range,
        },
        ResolvedFile::Generated(document) => WireLocation::Generated {
            project: document.project.as_str().to_owned(),
            generator: document.generator.clone(),
            hint_name: document.hint_name.clone(),
            range,
        },
    }
}

impl From<&Answer<Vec<AnsweredLocation>>> for DefinitionResponse {
    fn from(answer: &Answer<Vec<AnsweredLocation>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: WireProvenance {
                provider: answer.provenance.provider.name.clone(),
                version: answer.provenance.provider.version.clone(),
            },
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            definitions: answer.value.iter().map(location).collect(),
        }
    }
}
