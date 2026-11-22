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
    /// The character within `line`, numbered from 1 and counted as a location's `span`
    /// counts them; 1 when absent. A column past the end of the line is its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub column: Option<u32>,
    /// A byte offset in the file, such as a symbol's `name_range.start`, instead of `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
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
    /// Whether the symbol's own declarations are listed too; true when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_declaration: Option<bool>,
    /// Most locations in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same query, valid while the workspace
    /// stays at its revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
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
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// `file` when absent.
    #[serde(default)]
    pub scope: WireDiagnosticsScope,
    /// Most diagnostics in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same query, valid while the workspace
    /// stays at its revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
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
    /// Most locations in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same query, valid while the workspace
    /// stays at its revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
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
    pub direction: WireCallDirection,
    /// Most calls in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same query, valid while the workspace
    /// stays at its revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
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

/// A position named by `offset`, or by `line` and optionally `column`, not both.
pub(crate) fn position(
    offset: Option<u32>,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<QueryPosition, WireError> {
    match (offset, line, column) {
        (Some(offset), None, None) => Ok(QueryPosition::Offset(offset)),
        (None, Some(line), column) => {
            let column = column.unwrap_or(1);
            if line == 0 || column == 0 {
                return Err(WireError::invalid_params(
                    "line and column are numbered from 1",
                ));
            }
            Ok(QueryPosition::Line {
                line: line - 1,
                column: column - 1,
            })
        }
        (Some(_), _, _) => Err(WireError::invalid_params(
            "name the position by offset or by line, not both",
        )),
        (None, None, _) => Err(WireError::invalid_params(
            "name the position by offset or by line",
        )),
    }
}

fn page(limit: Option<u32>, cursor: Option<&String>) -> Result<PageRequest, WireError> {
    let limit = limit.unwrap_or(DEFAULT_SEMANTIC_LIMIT);
    if !(1..=crosscut_contracts::store::PAGE_LIMIT).contains(&limit) {
        return Err(WireError::invalid_params("limit must be from 1 to 1024"));
    }
    Ok(PageRequest {
        limit,
        after: cursor.map(|cursor| decode_cursor(cursor)).transpose()?,
    })
}

impl DefinitionRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<DefinitionQuery, WireError> {
        Ok(DefinitionQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
        })
    }
}

impl ReferencesRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<ReferencesQuery, WireError> {
        Ok(ReferencesQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
            include_declaration: self.include_declaration.unwrap_or(true),
            page: page(self.limit, self.cursor.as_ref())?,
        })
    }
}

impl DiagnosticsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<DiagnosticsQuery, WireError> {
        Ok(DiagnosticsQuery {
            path: workspace_path("path", &self.path)?,
            whole_project: self.scope == WireDiagnosticsScope::Project,
            page: page(self.limit, self.cursor.as_ref())?,
        })
    }
}

impl HoverRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<HoverQuery, WireError> {
        Ok(HoverQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
        })
    }
}

impl ImplementationsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<ImplementationsQuery, WireError> {
        Ok(ImplementationsQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
            page: page(self.limit, self.cursor.as_ref())?,
        })
    }
}

impl CallHierarchyRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<CallHierarchyQuery, WireError> {
        Ok(CallHierarchyQuery {
            path: workspace_path("path", &self.path)?,
            at: position(self.offset, self.line, self.column)?,
            direction: match self.direction {
                WireCallDirection::Incoming => CallDirection::Incoming,
                WireCallDirection::Outgoing => CallDirection::Outgoing,
            },
            page: page(self.limit, self.cursor.as_ref())?,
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
