//! Compiler-backed query requests and responses, with their domain conversions.

use crosscut_contracts::evidence::{Answer, Page, PageRequest, Provenance};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::semantic::{
    AnsweredCallHierarchy, AnsweredCallItem, AnsweredDiagnostics, AnsweredHover, AnsweredLocation,
    CallDirection, CallHierarchyQuery, DefinitionQuery, DiagnosticScope, DiagnosticsQuery,
    GeneratedDocument, GeneratedTextQuery, HoverQuery, ImplementationsQuery, QueryPosition,
    ReferencesQuery, ResolvedFile, Severity,
};
use crosscut_contracts::source::WorkspacePath;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{ContextIdStr, WireWorkspaceRevision, WorkspaceIdStr};
use crate::structural::{
    WireCoverage, WireLines, WireProvenance, WireRange, WireSpan, WireSymbolKind, coverage,
    decode_cursor, encode_cursor, range, span,
};

/// Locations or diagnostics per page when a request names no limit.
pub const DEFAULT_SEMANTIC_LIMIT: u32 = 100;

/// A position in a file: by `offset`, or by `line` and optionally `column`, not both.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireFilePosition {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The line, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// The column within `line`, from 1. Without it, the symbol named on the line: the one it
    /// declares, or else the one it uses; a line naming several or none is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub column: Option<u32>,
    /// A byte offset instead of `line`, such as a symbol's `name_range.start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// One page of a query's answer.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePageRequest {
    /// Page size, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `semantic.definition`: name the position by `offset`, or by `line` and optionally
/// `column`, not both.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionRequest {
    pub workspace_id: WorkspaceIdStr,
    #[serde(flatten)]
    pub at: WireFilePosition,
}

/// Where a definition, a reference or a diagnostic is.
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
        /// Where the range starts and ends, in lines and characters, when the file could be
        /// read at the answer's revision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span: Option<WireSpan>,
    },
    /// A file outside the workspace, such as an SDK's or a package's.
    External {
        /// The absolute path on this machine.
        path: String,
        range: WireRange,
    },
    /// A document a source generator produced, which exists on no disk: named by the
    /// project that ran the generator, the generator and the hint name it gave the document.
    /// `semantic.generated_text` reads it at the answer's revision.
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

/// `semantic.references`: the position as `semantic.definition` names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReferencesRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The position, by `path` with `line` (and `column`) or `offset`. Give this or
    /// `positions`.
    #[serde(flatten)]
    pub at: Option<WireFilePosition>,
    /// Several positions at once, up to 16, each as the single form takes it, answered at
    /// one revision on one call's turn: `references` follow position by position, and
    /// `each` says how many each has. `limit` is per position, and a position with more says
    /// so in `coverage` instead of a cursor: ask for it alone to page through it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub positions: Option<Vec<WireFilePosition>>,
    /// Whether its declarations are listed too; true by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_declaration: Option<bool>,
    #[serde(flatten)]
    pub page: WirePageRequest,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReferencesResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    /// What the search reached. A project it did not search, such as one using the
    /// symbol's project as a built file, is a `not_searched` gap.
    pub coverage: WireCoverage,
    pub references: Vec<WireLocation>,
    /// Present when there are more: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// For `positions`: each position's share of `references`, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each: Option<Vec<WireBatchItem>>,
}

/// One item of a batched semantic call: how many of the answer's results are its own,
/// which follow the earlier items' results, and the project it was interpreted in.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireBatchItem {
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    /// Present when this item failed: it contributed no results, and `coverage` has a gap for
    /// it. The other items are answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireBatchError>,
}

/// Why one item of a batched call failed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireBatchError {
    /// The failure's `data.code`, such as `unavailable`.
    pub code: String,
    pub message: String,
}

impl From<&WireError> for WireBatchError {
    fn from(error: &WireError) -> Self {
        Self {
            code: error.reason(),
            message: error.message.clone(),
        }
    }
}

/// What `semantic.diagnostics` analyzes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireDiagnosticsScope {
    /// The file named.
    #[default]
    File,
    /// The project the file is interpreted in.
    Project,
}

/// `semantic.diagnostics`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Forward-slash path relative to the workspace root. Give this or `paths`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Several files at once, up to 16, answered at one revision on one call's turn, with
    /// `scope` `file` only: `diagnostics` follow file by file, and `each` says how many each
    /// has. `limit` is per file, and a file with more says so in `coverage` instead of a
    /// cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// `file` when absent.
    #[serde(default)]
    pub scope: WireDiagnosticsScope,
    #[serde(flatten)]
    pub page: WirePageRequest,
}

/// What was analyzed. An empty answer for open files only does not show a project clean.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireAnalyzed {
    File {
        /// Forward-slash path relative to the workspace root.
        path: String,
    },
    Project,
    /// The files of a `paths` call, in order.
    Files {
        paths: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireDiagnostic {
    pub location: WireLocation,
    pub severity: WireSeverity,
    /// The provider's code, such as `CS0103`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    pub coverage: WireCoverage,
    pub analyzed: WireAnalyzed,
    pub diagnostics: Vec<WireDiagnostic>,
    /// Present when there are more: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// For `paths`: each file's share of `diagnostics`, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each: Option<Vec<WireBatchItem>>,
}

/// `semantic.generated_text`: a `generated` location's document, at the revision of the
/// answer that located it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GeneratedTextRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The file the locating answer was asked about, which selects the project.
    pub path: String,
    /// The location's `project`, `generator` and `hint_name`.
    pub project: String,
    pub generator: String,
    pub hint_name: String,
    /// The locating answer's `revision`. A workspace that has moved past it answers
    /// `revision_expired`: ask the query again.
    pub revision: WireWorkspaceRevision,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GeneratedTextResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    /// The document's text, against which the location's byte range is read.
    pub text: String,
}

/// `semantic.hover`: the position as `semantic.definition` names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HoverRequest {
    pub workspace_id: WorkspaceIdStr,
    #[serde(flatten)]
    pub at: WireFilePosition,
}

/// What the provider says about a symbol.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireHover {
    /// The symbol's declaration, type or signature, as the provider writes it: the code
    /// blocks its text begins with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// The rest of its text, the symbol's documentation, as markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    /// The source the text is about, when the provider names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<WireLocation>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HoverResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    pub coverage: WireCoverage,
    /// Absent, with complete coverage, when the provider says nothing about the position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover: Option<WireHover>,
}

/// `semantic.implementations`: the position as `semantic.definition` names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementationsRequest {
    pub workspace_id: WorkspaceIdStr,
    #[serde(flatten)]
    pub at: WireFilePosition,
    #[serde(flatten)]
    pub page: WirePageRequest,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementationsResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    /// What the search reached, as for `semantic.references`.
    pub coverage: WireCoverage,
    /// Each implementation's name where it is declared.
    pub implementations: Vec<WireLocation>,
    /// Present when there are more: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Which calls `semantic.call_hierarchy` lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireCallDirection {
    /// The functions that call it.
    Incoming,
    /// The functions it calls.
    Outgoing,
}

/// `semantic.call_hierarchy`: the position as `semantic.definition` names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CallHierarchyRequest {
    pub workspace_id: WorkspaceIdStr,
    #[serde(flatten)]
    pub at: WireFilePosition,
    pub direction: WireCallDirection,
    #[serde(flatten)]
    pub page: WirePageRequest,
}

/// A function in a call hierarchy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCallItem {
    pub name: String,
    pub kind: WireSymbolKind,
    /// What the provider adds to the name, such as its container or signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Its name where it is declared: ask `semantic.call_hierarchy` here to go a level on.
    pub location: WireLocation,
}

/// One function at the other end of the calls, and where they are.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCall {
    pub item: WireCallItem,
    /// The calls: for incoming ones in `item`, the caller; for outgoing ones in the
    /// function asked about.
    pub sites: Vec<WireLocation>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CallHierarchyResponse {
    /// The revision the answer is for.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// The project the file was interpreted in, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ContextIdStr>,
    pub coverage: WireCoverage,
    /// The function at the position. Absent, with no calls and complete coverage, when
    /// nothing callable is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<WireCallItem>,
    pub calls: Vec<WireCall>,
    /// Present when there are more: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

pub(crate) fn workspace_path(name: &str, text: &str) -> Result<WorkspacePath, WireError> {
    WorkspacePath::new(text).map_err(|e| WireError::invalid_params(format!("{name}: {e:?}")))
}

impl WireFilePosition {
    pub(crate) fn path(&self) -> Result<WorkspacePath, WireError> {
        workspace_path("path", &self.path)
    }

    pub(crate) fn position(&self) -> Result<QueryPosition, WireError> {
        position(self.offset, self.line, self.column)
    }
}

impl WirePageRequest {
    pub(crate) fn request(&self) -> Result<PageRequest, WireError> {
        let limit = self.limit.unwrap_or(DEFAULT_SEMANTIC_LIMIT);
        if !(1..=crosscut_contracts::store::PAGE_LIMIT).contains(&limit) {
            return Err(WireError::invalid_params("limit must be from 1 to 1024"));
        }
        Ok(PageRequest {
            limit,
            after: self.cursor.as_deref().map(decode_cursor).transpose()?,
        })
    }
}

fn position(
    offset: Option<u32>,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<QueryPosition, WireError> {
    match (offset, line, column) {
        (Some(offset), None, None) => Ok(QueryPosition::Offset(offset)),
        (None, Some(0), _) | (None, Some(_), Some(0)) => Err(WireError::invalid_params(
            "line and column are numbered from 1",
        )),
        (None, Some(line), None) => Ok(QueryPosition::Named { line: line - 1 }),
        (None, Some(line), Some(column)) => Ok(QueryPosition::Line {
            line: line - 1,
            column: column - 1,
        }),
        (Some(_), _, _) => Err(WireError::invalid_params(
            "name the position by offset or by line, not both",
        )),
        (None, None, _) => Err(WireError::invalid_params(
            "name the position by offset or by line",
        )),
    }
}

impl DefinitionRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<DefinitionQuery, WireError> {
        Ok(DefinitionQuery {
            path: self.at.path()?,
            at: self.at.position()?,
        })
    }
}

impl ReferencesRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<Vec<ReferencesQuery>, WireError> {
        let positions: Vec<&WireFilePosition> = match (&self.at, &self.positions) {
            (Some(at), None) => vec![at],
            (None, Some(positions)) => {
                batch_len("positions", positions.len())?;
                no_cursor(&self.page, "positions")?;
                positions.iter().collect()
            }
            _ => {
                return Err(WireError::invalid_params(
                    "give exactly one of a position (path with line or offset) and positions",
                ));
            }
        };
        positions
            .into_iter()
            .map(|at| {
                Ok(ReferencesQuery {
                    path: at.path()?,
                    at: at.position()?,
                    include_declaration: self.include_declaration.unwrap_or(true),
                    page: self.page.request()?,
                })
            })
            .collect()
    }
}

impl DiagnosticsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<Vec<DiagnosticsQuery>, WireError> {
        let whole_project = self.scope == WireDiagnosticsScope::Project;
        let paths: Vec<WorkspacePath> = match (&self.path, &self.paths) {
            (Some(path), None) => vec![workspace_path("path", path)?],
            (None, Some(paths)) => {
                batch_len("paths", paths.len())?;
                no_cursor(&self.page, "paths")?;
                if whole_project {
                    return Err(WireError::invalid_params(
                        "paths takes scope file: a project's diagnostics are one call",
                    ));
                }
                paths
                    .iter()
                    .map(|path| workspace_path("paths", path))
                    .collect::<Result<_, _>>()?
            }
            _ => {
                return Err(WireError::invalid_params(
                    "give exactly one of path and paths",
                ));
            }
        };
        paths
            .into_iter()
            .map(|path| {
                Ok(DiagnosticsQuery {
                    path,
                    whole_project,
                    page: self.page.request()?,
                })
            })
            .collect()
    }
}

impl HoverRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<HoverQuery, WireError> {
        Ok(HoverQuery {
            path: self.at.path()?,
            at: self.at.position()?,
        })
    }
}

impl ImplementationsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<ImplementationsQuery, WireError> {
        Ok(ImplementationsQuery {
            path: self.at.path()?,
            at: self.at.position()?,
            page: self.page.request()?,
        })
    }
}

impl CallHierarchyRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<CallHierarchyQuery, WireError> {
        Ok(CallHierarchyQuery {
            path: self.at.path()?,
            at: self.at.position()?,
            direction: match self.direction {
                WireCallDirection::Incoming => CallDirection::Incoming,
                WireCallDirection::Outgoing => CallDirection::Outgoing,
            },
            page: self.page.request()?,
        })
    }
}

impl GeneratedTextRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<GeneratedTextQuery, WireError> {
        Ok(GeneratedTextQuery {
            path: workspace_path("path", &self.path)?,
            document: GeneratedDocument {
                project: workspace_path("project", &self.project)?,
                generator: self.generator.clone(),
                hint_name: self.hint_name.clone(),
            },
            revision: WorkspaceRevision {
                workspace_id: self.revision.workspace_id.0,
                sequence: self.revision.sequence.0,
            },
        })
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
            span: location.span.map(span),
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

fn provenance(provenance: &Provenance) -> WireProvenance {
    WireProvenance {
        provider: provenance.provider.name.clone(),
        version: provenance.provider.version.clone(),
    }
}

fn next_cursor<T>(page: &Page<T>) -> Option<String> {
    page.next.as_ref().map(encode_cursor)
}

impl From<&Answer<Vec<AnsweredLocation>>> for DefinitionResponse {
    fn from(answer: &Answer<Vec<AnsweredLocation>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            definitions: answer.value.iter().map(location).collect(),
        }
    }
}

impl From<&Answer<Page<AnsweredLocation>>> for ReferencesResponse {
    fn from(answer: &Answer<Page<AnsweredLocation>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            references: answer.value.items.iter().map(location).collect(),
            next_cursor: next_cursor(&answer.value),
            each: None,
        }
    }
}

impl From<&Answer<AnsweredDiagnostics>> for DiagnosticsResponse {
    fn from(answer: &Answer<AnsweredDiagnostics>) -> Self {
        let report = &answer.value;
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            analyzed: match &report.analyzed {
                DiagnosticScope::File(path) => WireAnalyzed::File {
                    path: path.as_str().to_owned(),
                },
                DiagnosticScope::Project => WireAnalyzed::Project,
            },
            diagnostics: report
                .diagnostics
                .items
                .iter()
                .map(|diagnostic| WireDiagnostic {
                    location: location(&diagnostic.location),
                    severity: match diagnostic.severity {
                        Severity::Error => WireSeverity::Error,
                        Severity::Warning => WireSeverity::Warning,
                        Severity::Information => WireSeverity::Information,
                        Severity::Hint => WireSeverity::Hint,
                    },
                    code: diagnostic.code.clone(),
                    message: diagnostic.message.clone(),
                })
                .collect(),
            next_cursor: next_cursor(&report.diagnostics),
            each: None,
        }
    }
}

impl From<&Answer<Option<AnsweredHover>>> for HoverResponse {
    fn from(answer: &Answer<Option<AnsweredHover>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            hover: answer.value.as_ref().map(|hover| WireHover {
                signature: hover.signature.clone(),
                documentation: hover.documentation.clone(),
                range: hover.range.as_ref().map(location),
            }),
        }
    }
}

impl From<&Answer<Page<AnsweredLocation>>> for ImplementationsResponse {
    fn from(answer: &Answer<Page<AnsweredLocation>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            implementations: answer.value.items.iter().map(location).collect(),
            next_cursor: next_cursor(&answer.value),
        }
    }
}

fn call_item(item: &AnsweredCallItem) -> WireCallItem {
    WireCallItem {
        name: item.name.clone(),
        kind: (&item.kind).into(),
        detail: item.detail.clone(),
        location: location(&item.location),
    }
}

impl From<&Answer<AnsweredCallHierarchy>> for CallHierarchyResponse {
    fn from(answer: &Answer<AnsweredCallHierarchy>) -> Self {
        let found = &answer.value;
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            project_id: answer.provenance.project.map(ContextIdStr),
            coverage: coverage(&answer.coverage),
            item: found.item.as_ref().map(call_item),
            calls: found
                .calls
                .items
                .iter()
                .map(|call| WireCall {
                    item: call_item(&call.item),
                    sites: call.sites.iter().map(location).collect(),
                })
                .collect(),
            next_cursor: next_cursor(&found.calls),
        }
    }
}

impl From<&Answer<String>> for GeneratedTextResponse {
    fn from(answer: &Answer<String>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(&answer.provenance),
            coverage: coverage(&answer.coverage),
            text: answer.value.clone(),
        }
    }
}

fn batch_len(field: &str, len: usize) -> Result<(), WireError> {
    if len == 0 || len > crate::structural::MAX_BATCH {
        return Err(WireError::invalid_params(format!(
            "{field} names 1 to {} items",
            crate::structural::MAX_BATCH
        )));
    }
    Ok(())
}

fn no_cursor(page: &WirePageRequest, field: &str) -> Result<(), WireError> {
    if page.cursor.is_some() {
        return Err(WireError::invalid_params(format!(
            "cursor pages one answer: give it without `{field}`"
        )));
    }
    Ok(())
}
