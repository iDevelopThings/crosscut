//! Structural query requests and responses, with their domain conversions.

use crosscut_contracts::evidence::{
    Answer, Confidence, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest,
};
use crosscut_contracts::graph::{
    CoverageReport, Direction, Edge, EdgeKind, EdgeTarget, Matched, NeighborQuery, Neighbors,
    RankBasis, RankQuery, RankedSymbol, SiteLocation, Sources, Symbol, SymbolHandle, SymbolKind,
    SymbolQuery, SymbolRef, TextMatch, TextQuery, TraceQuery, Traces, UnsupportedFiles,
};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{ByteRange, CharPosition, CharSpan, WorkspacePath};
use crosscut_contracts::store::NameMatch;
use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::WireError;
use crate::id::{WireWorkspaceRevision, WorkspaceIdStr};
use crate::resolve::WireResolver;
use crate::semantic::WireBatchError;

/// Symbols per page when a request names no limit.
pub const DEFAULT_SYMBOL_LIMIT: u32 = 100;

/// Gaps per page of a coverage report when a request names no limit.
pub const DEFAULT_GAP_LIMIT: u32 = 100;

/// How a search matches `name`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireNameMatch {
    /// The name exactly, case included.
    #[default]
    Exact,
    /// Names that start with it, ignoring case.
    Prefix,
}

/// `graph.search_symbols`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchSymbolsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The name to find. Not empty.
    pub name: String,
    /// How `name` is matched; `exact` when absent.
    #[serde(default)]
    pub matching: WireNameMatch,
    /// Only these kinds, such as `type`, `function` or `method`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireSymbolKind>,
    /// Only beneath this directory, relative to the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Page size, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// A kind of symbol: one every language shares, or one a language declares.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WireSymbolKind(pub String);

impl JsonSchema for WireSymbolKind {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("WireSymbolKind")
    }

    /// The built-in words are listed, so a client can offer them; any other word is a kind
    /// a language declares.
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let built_in: Vec<&str> = SymbolKind::BUILT_IN.iter().map(SymbolKind::word).collect();
        json_schema!({
            "description": "A kind every language shares, or one a language declares.",
            "anyOf": [
                { "type": "string", "enum": built_in },
                { "type": "string" }
            ]
        })
    }
}

impl From<&str> for WireSymbolKind {
    fn from(word: &str) -> Self {
        Self(word.to_owned())
    }
}

impl From<&SymbolKind> for WireSymbolKind {
    fn from(kind: &SymbolKind) -> Self {
        Self(kind.word().to_owned())
    }
}

/// Lines of a file, numbered from 1, first and last included.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireLines {
    #[schemars(range(min = 1))]
    pub first: u32,
    #[schemars(range(min = 1))]
    pub last: u32,
}

/// A line and a column, both numbered from 1. The column counts characters (Unicode scalar
/// values), as a request's `column` does: a surrogate pair or a combining mark is one, and a
/// leading byte-order mark is none.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePoint {
    #[schemars(range(min = 1))]
    pub line: u32,
    #[schemars(range(min = 1))]
    pub column: u32,
}

/// Where a range starts and where it ends, the end being the position just after its last
/// character.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSpan {
    pub start: WirePoint,
    pub end: WirePoint,
}

/// The wire form of a [`CharSpan`].
pub(crate) fn span(span: CharSpan) -> WireSpan {
    let point = |at: CharPosition| WirePoint {
        line: at.line.saturating_add(1),
        column: at.column.saturating_add(1),
    };
    WireSpan {
        start: point(span.start),
        end: point(span.end),
    }
}

/// A half-open range of bytes in a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSymbol {
    /// Opaque: names this symbol to graph.neighbors, graph.trace_paths and
    /// graph.symbol_source, at this revision and, while the same file still defines it under
    /// the same qualified name, at later ones. Its `path` and `line`, or its `qualified_name`,
    /// name it too, at the latest revision.
    pub handle: String,
    pub name: String,
    /// The names of the definitions it is inside, outermost first, then its own, joined by
    /// `.` whatever the language's own notation: `Widget.Size`.
    pub qualified_name: String,
    pub kind: WireSymbolKind,
    /// Opaque identifier of the language whose rules found it.
    pub language: String,
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The line the name is on, numbered from 1.
    #[schemars(range(min = 1))]
    pub line: u32,
    /// The lines the whole definition spans, numbered from 1.
    pub body_lines: WireLines,
    /// Where the name is, in bytes, which identifies the symbol within the answer's
    /// revision.
    pub name_range: WireRange,
    /// The whole definition, in bytes.
    pub body: WireRange,
    /// Present and true when it only declares what is defined elsewhere, such as a function
    /// in a header. An operation given it answers for the definition where the workspace has
    /// one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declaration: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireGapReason {
    /// Not indexed yet, or its facts could not be extracted.
    BackendLoading,
    ParseError,
    FileUnreadable,
    OutsideProject,
    /// More gaps than are listed.
    LimitReached,
    /// The answer may predate a change to the checkout; a retry can help.
    CheckoutChanged,
    /// The checkout is not watched, so its freshness is unknown; `workspace.index` updates it.
    CheckoutUnwatched,
    /// Reachable by the search but not searched, by the build's own structure.
    NotSearched,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireGap {
    pub reason: WireGapReason,
    /// The file, when the gap is one file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub detail: String,
}

/// Whether the answer covers every file it was asked about. An empty, complete answer means
/// nothing matches; an incomplete one lists what the search may have missed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCoverage {
    pub complete: bool,
    /// Empty exactly when `complete`.
    pub gaps: Vec<WireGap>,
}

/// What produced an answer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireProvenance {
    pub provider: String,
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchSymbolsResponse {
    /// The revision every symbol belongs to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    pub symbols: Vec<WireSymbol>,
    /// Present when the search may have more symbols: pass it as `cursor` to continue. A
    /// page that examined its share of candidates stops early, so it can hold fewer symbols
    /// than `limit`, even none, and still have a cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `graph.file_outline`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FileOutlineRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The file, relative to the workspace root. Give this or `paths`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Several files at once, up to 16, outlined at one revision; their symbols follow in
    /// this order, each with its `path`. `limit` is per file, and a file with more symbols
    /// says so in `coverage` instead of a cursor: outline it alone to page through it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Page size, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FileOutlineResponse {
    /// The revision every symbol belongs to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Incomplete when the file did not parse throughout or has no facts, so an empty
    /// outline is never a file without declarations by mistake.
    pub coverage: WireCoverage,
    /// The file's definitions, in the order its facts record them.
    pub symbols: Vec<WireSymbol>,
    /// Present when the outline has more symbols: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `graph.index_coverage`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexCoverageRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Only gaps in files beneath this directory, a forward-slash path relative to the
    /// workspace root. The totals are always the whole workspace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Most gaps in the page, 1 to 1024; 100 when absent. A page holds at most 1023.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexCoverageResponse {
    /// The revision the report describes.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Gaps of the whole workspace rather than of one file: languages whose files no rules
    /// index, or a change to the checkout not yet caught up.
    pub coverage: WireCoverage,
    /// Every file in the revision, whether or not structural rules apply to it.
    pub files: u64,
    /// Files whose definitions are findable.
    pub files_indexed: u64,
    /// Indexed files the parser could not read throughout.
    pub files_with_parse_errors: u64,
    /// Files beneath `under` that rules apply to but a lookup may miss, in path order.
    pub gaps: Vec<WireGap>,
    /// Present when there are more gaps: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Files Crosscut has no language for: not indexed, use text search. By extension beneath
    /// `under`, most files first, at most 20 extensions; on a first page only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<WireUnsupportedFiles>,
    /// Present and true when the scan for unsupported files stopped at its bound of 100000
    /// files, so `unsupported` counts only the files before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsupported_scan_cut: bool,
}

/// The files of one extension that Crosscut has no language for.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireUnsupportedFiles {
    /// The extension with its dot, lower case; empty for files with none.
    pub extension: String,
    pub files: u64,
    /// The first of them in path order.
    pub example: String,
}

impl From<&UnsupportedFiles> for WireUnsupportedFiles {
    fn from(u: &UnsupportedFiles) -> Self {
        Self {
            extension: u.extension.clone(),
            files: u.files,
            example: u.example.as_str().to_owned(),
        }
    }
}

pub(crate) fn path_param(name: &str, path: &str) -> Result<WorkspacePath, WireError> {
    WorkspacePath::new(path).map_err(|e| WireError::invalid_params(format!("{name}: {e:?}")))
}

/// [`path_param`] where a file of a linked checkout can be named (ADR 0009 §2).
fn reaching_param(name: &str, path: &str) -> Result<WorkspacePath, WireError> {
    WorkspacePath::reaching(path).map_err(|e| WireError::invalid_params(format!("{name}: {e:?}")))
}

/// A page request from a request's `limit` and `cursor`.
pub(crate) fn page_request(
    limit: Option<u32>,
    default: u32,
    cursor: Option<&str>,
) -> Result<PageRequest, WireError> {
    let limit = limit.unwrap_or(default);
    if !(1..=crosscut_contracts::store::PAGE_LIMIT).contains(&limit) {
        return Err(WireError::invalid_params("limit must be from 1 to 1024"));
    }
    let after = cursor.map(decode_cursor).transpose()?;
    Ok(PageRequest { limit, after })
}

impl FileOutlineRequest {
    /// The file and the page, after checking every field.
    pub fn query(&self) -> Result<(Vec<WorkspacePath>, PageRequest), WireError> {
        let paths = match (&self.path, &self.paths) {
            (Some(path), None) => vec![reaching_param("path", path)?],
            (None, Some(paths)) => {
                if self.cursor.is_some() {
                    return Err(WireError::invalid_params(
                        "cursor pages one file's outline: give it with `path`, not `paths`",
                    ));
                }
                batch_len("paths", paths.len())?;
                paths
                    .iter()
                    .map(|path| reaching_param("paths", path))
                    .collect::<Result<_, _>>()?
            }
            _ => {
                return Err(WireError::invalid_params(
                    "give exactly one of path and paths",
                ));
            }
        };
        Ok((
            paths,
            page_request(self.limit, DEFAULT_SYMBOL_LIMIT, self.cursor.as_deref())?,
        ))
    }
}

impl IndexCoverageRequest {
    /// The directory and the page of gaps, after checking every field.
    pub fn query(&self) -> Result<(Option<WorkspacePath>, PageRequest), WireError> {
        Ok((
            self.under
                .as_deref()
                .map(|under| path_param("under", under))
                .transpose()?,
            page_request(self.limit, DEFAULT_GAP_LIMIT, self.cursor.as_deref())?,
        ))
    }
}

impl SearchSymbolsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<SymbolQuery, WireError> {
        if self.name.is_empty() {
            return Err(WireError::invalid_params("name must not be empty"));
        }
        let name = match self.matching {
            WireNameMatch::Exact => NameMatch::Exact(self.name.clone()),
            WireNameMatch::Prefix => NameMatch::Prefix(self.name.clone()),
        };
        let under = self
            .under
            .as_deref()
            .map(|under| reaching_param("under", under))
            .transpose()?;
        let page = page_request(self.limit, DEFAULT_SYMBOL_LIMIT, self.cursor.as_deref())?;
        Ok(SymbolQuery {
            name,
            kinds: self
                .kinds
                .iter()
                .map(|kind| SymbolKind::from_word(&kind.0))
                .collect(),
            under,
            page,
        })
    }
}

/// A cursor on the wire: the workspace, the revision's sequence and the provider's token,
/// joined by `.`. Opaque to clients.
pub(crate) fn encode_cursor(cursor: &Cursor) -> String {
    format!(
        "{}.{}.{}",
        WorkspaceIdStr(cursor.revision.workspace_id),
        cursor.revision.sequence,
        cursor.token
    )
}

pub(crate) fn decode_cursor(text: &str) -> Result<Cursor, WireError> {
    let bad = || WireError::invalid_params("cursor was not issued by this daemon");
    let mut parts = text.splitn(3, '.');
    let (Some(workspace), Some(sequence), Some(token)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let workspace: WorkspaceIdStr = workspace.parse().map_err(|_| bad())?;
    if sequence.is_empty() || !sequence.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let sequence: u64 = sequence.parse().map_err(|_| bad())?;
    Ok(Cursor {
        revision: WorkspaceRevision {
            workspace_id: workspace.0,
            sequence,
        },
        token: token.to_owned(),
    })
}

pub(crate) fn range(range: ByteRange) -> WireRange {
    WireRange {
        start: range.start,
        end: range.end,
    }
}

fn gap(gap: &CoverageGap) -> WireGap {
    WireGap {
        reason: match gap.reason {
            GapReason::BackendLoading => WireGapReason::BackendLoading,
            GapReason::ParseError => WireGapReason::ParseError,
            GapReason::FileUnreadable => WireGapReason::FileUnreadable,
            GapReason::OutsideProject => WireGapReason::OutsideProject,
            GapReason::LimitReached => WireGapReason::LimitReached,
            GapReason::CheckoutChanged => WireGapReason::CheckoutChanged,
            GapReason::CheckoutUnwatched => WireGapReason::CheckoutUnwatched,
            GapReason::NotSearched => WireGapReason::NotSearched,
            GapReason::Other => WireGapReason::Other,
        },
        path: gap.path.as_ref().map(|path| path.as_str().to_owned()),
        detail: gap.detail.clone(),
    }
}

/// An answer's coverage on the wire.
pub(crate) fn coverage(coverage: &Coverage) -> WireCoverage {
    let gaps: Vec<WireGap> = match coverage {
        Coverage::Complete => Vec::new(),
        Coverage::Partial(gaps) => gaps.iter().map(gap).collect(),
    };
    WireCoverage {
        complete: gaps.is_empty(),
        gaps,
    }
}

impl From<&Answer<Page<Symbol>>> for SearchSymbolsResponse {
    fn from(answer: &Answer<Page<Symbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.items.iter().map(WireSymbol::from).collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
        }
    }
}

impl From<&Symbol> for WireSymbol {
    fn from(symbol: &Symbol) -> Self {
        Self {
            handle: encode_handle(&symbol.handle),
            name: symbol.name.clone(),
            qualified_name: symbol.handle.qualified_name.clone(),
            kind: (&symbol.kind).into(),
            language: symbol.language.0.clone(),
            path: symbol.handle.path.as_str().to_owned(),
            line: symbol.name_line.saturating_add(1),
            body_lines: WireLines {
                first: symbol.body_lines.first.saturating_add(1),
                last: symbol.body_lines.last.saturating_add(1),
            },
            name_range: range(symbol.handle.name_range),
            body: range(symbol.body),
            declaration: symbol.signature.declares,
        }
    }
}

pub(crate) fn provenance<T>(answer: &Answer<T>) -> WireProvenance {
    WireProvenance {
        provider: answer.provenance.provider.name.clone(),
        version: answer.provenance.provider.version.clone(),
    }
}

/// A symbol's handle on the wire: the workspace, the revision's sequence, the name's byte
/// range and the path's length in bytes, joined by `.`, then the path and the qualified name,
/// so neither needs escaping. Opaque to clients.
pub(crate) fn encode_handle(handle: &SymbolHandle) -> String {
    format!(
        "{}.{}.{}.{}.{}.{}{}",
        WorkspaceIdStr(handle.revision.workspace_id),
        handle.revision.sequence,
        handle.name_range.start,
        handle.name_range.end,
        handle.path.as_str().len(),
        handle.path.as_str(),
        handle.qualified_name
    )
}

pub(crate) fn decode_handle(text: &str) -> Result<SymbolHandle, WireError> {
    let bad = || WireError::invalid_params("symbol handle was not issued by this daemon");
    let mut parts = text.splitn(6, '.');
    let mut next = || parts.next().ok_or_else(bad);
    let (workspace, sequence, start, end, length, rest) =
        (next()?, next()?, next()?, next()?, next()?, next()?);
    let number = |text: &str| -> Result<u64, WireError> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        text.parse().map_err(|_| bad())
    };
    let workspace: WorkspaceIdStr = workspace.parse().map_err(|_| bad())?;
    let sequence = number(sequence)?;
    let start = u32::try_from(number(start)?).map_err(|_| bad())?;
    let end = u32::try_from(number(end)?).map_err(|_| bad())?;
    let length = usize::try_from(number(length)?).map_err(|_| bad())?;
    if length >= rest.len() || !rest.is_char_boundary(length) {
        return Err(bad());
    }
    let (path, qualified_name) = rest.split_at(length);
    Ok(SymbolHandle {
        revision: WorkspaceRevision {
            workspace_id: workspace.0,
            sequence,
        },
        path: WorkspacePath::reaching(path).map_err(|_| bad())?,
        name_range: ByteRange::new(start, end).ok_or_else(bad)?,
        qualified_name: qualified_name.to_owned(),
    })
}

/// A symbol: a handle, a location or a name. A location or a name may match several
/// definitions, each answered.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum WireSymbolRef {
    /// A symbol's `handle`, from an earlier answer. A string that is not one is read as a
    /// qualified name.
    Handle(String),
    At(WireSymbolAt),
    Name(WireSymbolName),
}

/// The definition whose name starts on a line, as a listed symbol's `at` gives it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireSymbolAt {
    /// The path of a listed symbol's `at`.
    pub path: String,
    /// The first line of a listed symbol's `at`, from 1.
    #[schemars(range(min = 1))]
    pub line: u32,
    /// Only to tell apart two definitions on the line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The definitions of a qualified name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireSymbolName {
    /// A qualified name such as `Widget.render`, or its last parts such as `render`. Every
    /// match is answered, up to 8.
    pub name: String,
}

const SYMBOL_FORMS: &str = "a symbol is a qualified name or a `handle` as a string, {\"path\", \
     \"line\"} from a listed symbol's `at` (with \"name\" to choose between two on one line), or \
     {\"name\"} for a qualified name";

impl<'de> Deserialize<'de> for WireSymbolRef {
    /// By shape, so a malformed reference is told which forms there are.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let shaped =
            |error: serde_json::Error| D::Error::custom(format!("{error}; {SYMBOL_FORMS}"));
        match value {
            // A string that is not a handle is a qualified name, the form agents reach for.
            serde_json::Value::String(text) if decode_handle(&text).is_err() => {
                Ok(Self::Name(WireSymbolName { name: text }))
            }
            serde_json::Value::String(handle) => Ok(Self::Handle(handle)),
            serde_json::Value::Object(ref map)
                if map.contains_key("path") || map.contains_key("line") =>
            {
                serde_json::from_value(value).map(Self::At).map_err(shaped)
            }
            serde_json::Value::Object(_) => serde_json::from_value(value)
                .map(Self::Name)
                .map_err(shaped),
            _ => Err(D::Error::custom(SYMBOL_FORMS)),
        }
    }
}

impl WireSymbolRef {
    /// The domain reference, after checking it. `field` names it in an error.
    pub fn to_domain(&self, field: &str) -> Result<SymbolRef, WireError> {
        match self {
            Self::Handle(handle) => decode_handle(handle).map(SymbolRef::Handle),
            Self::At(at) => {
                if at.line == 0 {
                    return Err(WireError::invalid_params(format!(
                        "{field}.line is numbered from 1"
                    )));
                }
                if at.name.as_deref() == Some("") {
                    return Err(WireError::invalid_params(format!(
                        "{field}.name must not be empty"
                    )));
                }
                Ok(SymbolRef::At {
                    path: reaching_param(&format!("{field}.path"), &at.path)?,
                    line: at.line - 1,
                    name: at.name.clone(),
                })
            }
            Self::Name(named) if named.name.is_empty() => Err(WireError::invalid_params(format!(
                "{field}.name must not be empty"
            ))),
            Self::Name(named) => Ok(SymbolRef::Named(named.name.clone())),
        }
    }
}

/// How many definitions a symbol reference matched, and how many the answer is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireMatched {
    /// Definitions that matched; at least this many when not `total_exact`.
    pub total: u32,
    /// Answered, at most 8; each `answers` item is one. A coverage gap names the rest.
    pub answered: u32,
    /// Whether `total` counts every match; a name with thousands of definitions is counted
    /// only as far as a bounded scan, which coverage then says.
    pub total_exact: bool,
}

impl From<Matched> for WireMatched {
    fn from(matched: Matched) -> Self {
        Self {
            total: matched.total,
            answered: matched.answered,
            total_exact: matched.total_exact,
        }
    }
}

/// One symbol of a `symbols` call: what it matched, or why it failed. A failed symbol matched
/// nothing and contributes no answers; `coverage` has a gap for it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSourceEach {
    #[serde(flatten)]
    pub matched: WireMatched,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireBatchError>,
}

/// Sites per page when a neighbors request names no limit.
pub const DEFAULT_EDGE_LIMIT: u32 = 100;

/// Longest path a trace looks for when a request names none.
pub const DEFAULT_TRACE_DEPTH: u32 = 4;

/// Longest path a trace may be asked for.
pub const MAX_TRACE_DEPTH: u32 = 16;

/// Paths a trace returns when a request names no limit.
pub const DEFAULT_TRACE_PATHS: u32 = 8;

/// Most paths a trace may be asked for.
pub const MAX_TRACE_PATHS: u32 = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireDirection {
    /// Edges into the symbol: what calls, references or contains it.
    Incoming,
    /// Edges out of the symbol: what it calls, references or contains.
    Outgoing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireEdgeKind {
    Calls,
    References,
    Imports,
    Inherits,
    Implements,
    /// A definition directly inside another.
    Contains,
}

impl From<WireEdgeKind> for EdgeKind {
    fn from(kind: WireEdgeKind) -> Self {
        match kind {
            WireEdgeKind::Calls => Self::Calls,
            WireEdgeKind::References => Self::References,
            WireEdgeKind::Imports => Self::Imports,
            WireEdgeKind::Inherits => Self::Inherits,
            WireEdgeKind::Implements => Self::Implements,
            WireEdgeKind::Contains => Self::Contains,
        }
    }
}

impl From<EdgeKind> for WireEdgeKind {
    fn from(kind: EdgeKind) -> Self {
        match kind {
            EdgeKind::Calls => Self::Calls,
            EdgeKind::References => Self::References,
            EdgeKind::Imports => Self::Imports,
            EdgeKind::Inherits => Self::Inherits,
            EdgeKind::Implements => Self::Implements,
            EdgeKind::Contains => Self::Contains,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireConfidence {
    /// Matched by name alone: the target is one of `candidates` definitions of that name.
    Candidate,
    /// A fact of the parse itself, such as one definition containing another.
    Resolved,
}

/// Where an edge was found.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSite {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    pub range: WireRange,
    /// The line `range` starts on, numbered from 1, so the site can be cited without reading
    /// the file.
    #[schemars(range(min = 1))]
    pub line: u32,
}

impl From<&SiteLocation> for WireSite {
    fn from(site: &SiteLocation) -> Self {
        Self {
            path: site.path.as_str().to_owned(),
            range: range(site.range),
            line: site.line.saturating_add(1),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireEdge {
    /// The definition the site is inside; absent at file level, outside every definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<WireSymbol>,
    /// The definition referred to; absent when the workspace defines no `name` in a
    /// language the referring file's references name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<WireSymbol>,
    /// The name the site refers to.
    pub name: String,
    pub kind: WireEdgeKind,
    pub confidence: WireConfidence,
    /// How many definitions `name` matched, each an edge of its own from the same site: more
    /// than 1 means the edge is ambiguous, 0 that `to` is absent.
    pub candidates: u32,
    pub site: WireSite,
}

impl From<&Edge> for WireEdge {
    fn from(edge: &Edge) -> Self {
        let (to, name) = match &edge.to {
            EdgeTarget::Symbol(symbol) => (Some(WireSymbol::from(symbol)), symbol.name.clone()),
            EdgeTarget::Unresolved(name) => (None, name.clone()),
        };
        Self {
            from: edge.from.as_ref().map(WireSymbol::from),
            to,
            name,
            kind: edge.kind.into(),
            confidence: match edge.confidence {
                Confidence::Inferred => WireConfidence::Candidate,
                Confidence::Resolved => WireConfidence::Resolved,
            },
            candidates: edge.candidates,
            site: WireSite::from(&edge.site),
        }
    }
}

/// `graph.neighbors`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NeighborsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// A qualified name or a `handle` as a string, `{"path", "line"}` from a listed symbol's
    /// `at`, or `{"name"}`.
    pub symbol: WireSymbolRef,
    pub direction: WireDirection,
    /// Only these edge kinds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireEdgeKind>,
    /// Page size per definition, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`, with the same `symbol`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One answered definition's page of edges.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSymbolEdges {
    /// The definition, at the answer's revision.
    pub symbol: WireSymbol,
    pub edges: Vec<WireEdge>,
    /// Present when the definition may have more edges: pass it as `cursor` with the same
    /// `symbol` to continue. A page can hold fewer sites than `limit` and still have a
    /// cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NeighborsResponse {
    /// The revision every edge belongs to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    /// What `symbol` matched.
    pub matched: WireMatched,
    /// One per definition answered, by qualified name, then path and line; empty when a
    /// name matched none.
    pub answers: Vec<WireSymbolEdges>,
    /// Compiler-backed operations that resolve what this answer matched by name, for the
    /// languages a provider serves in this workspace; absent when nothing is inferred or
    /// nothing serves it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_with: Vec<WireResolver>,
}

impl NeighborsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<NeighborQuery, WireError> {
        let limit = self.limit.unwrap_or(DEFAULT_EDGE_LIMIT);
        if !(1..=crosscut_contracts::store::PAGE_LIMIT).contains(&limit) {
            return Err(WireError::invalid_params("limit must be from 1 to 1024"));
        }
        let after = match &self.cursor {
            None => None,
            Some(cursor) => Some(decode_cursor(cursor)?),
        };
        Ok(NeighborQuery {
            symbol: self.symbol.to_domain("symbol")?,
            direction: match self.direction {
                WireDirection::Incoming => Direction::Incoming,
                WireDirection::Outgoing => Direction::Outgoing,
            },
            kinds: self.kinds.iter().map(|kind| (*kind).into()).collect(),
            page: PageRequest { limit, after },
        })
    }
}

impl From<&Answer<Neighbors>> for NeighborsResponse {
    fn from(answer: &Answer<Neighbors>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            matched: answer.value.matched.into(),
            answers: answer
                .value
                .answers
                .iter()
                .map(|found| WireSymbolEdges {
                    symbol: WireSymbol::from(&found.symbol),
                    edges: found.edges.items.iter().map(WireEdge::from).collect(),
                    next_cursor: found.edges.next.as_ref().map(encode_cursor),
                })
                .collect(),
            resolve_with: Vec::new(),
        }
    }
}

/// `graph.trace_paths`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TracePathsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The symbol the paths start at, in any form `graph.neighbors` takes: a qualified name
    /// or a `handle` as a string, `{"path", "line"}` from a listed symbol's `at`, or
    /// `{"name"}`. Of several matches, each is traced.
    pub from: WireSymbolRef,
    /// The symbol the paths end at, in the same forms.
    pub to: WireSymbolRef,
    /// Most edges in a path, 1 to 16; 4 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// Most paths returned, 1 to 64; 8 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_paths: Option<u32>,
}

/// One path of a trace: edges from `from` to `to`, each starting where the one before ends.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePath {
    pub edges: Vec<WireEdge>,
}

/// What a trace's two ends matched.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireTraceMatched {
    pub from: WireMatched,
    pub to: WireMatched,
}

/// The paths between one pair of the definitions a trace's ends matched.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireTracePair {
    pub from: WireSymbol,
    pub to: WireSymbol,
    /// Shortest first.
    pub paths: Vec<WirePath>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TracePathsResponse {
    /// The revision every edge belongs to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Incomplete, with a `limit_reached` gap, when a bound stopped a trace: more paths may
    /// exist than are listed, even when none are. Of several pairs, a gap of one pair's trace
    /// starts with the pair it is of.
    pub coverage: WireCoverage,
    /// What `from` and `to` matched.
    pub matched: WireTraceMatched,
    /// One per pair traced, every `from` with every `to` in order, at most 8; a coverage gap
    /// names the pairs left out.
    pub answers: Vec<WireTracePair>,
    /// Compiler-backed operations that resolve what this answer matched by name, for the
    /// languages a provider serves in this workspace; absent when nothing is inferred or
    /// nothing serves it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_with: Vec<WireResolver>,
}

impl TracePathsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<TraceQuery, WireError> {
        let max_depth = self.max_depth.unwrap_or(DEFAULT_TRACE_DEPTH);
        if !(1..=MAX_TRACE_DEPTH).contains(&max_depth) {
            return Err(WireError::invalid_params("max_depth must be from 1 to 16"));
        }
        let max_paths = self.max_paths.unwrap_or(DEFAULT_TRACE_PATHS);
        if !(1..=MAX_TRACE_PATHS).contains(&max_paths) {
            return Err(WireError::invalid_params("max_paths must be from 1 to 64"));
        }
        Ok(TraceQuery {
            from: self.from.to_domain("from")?,
            to: self.to.to_domain("to")?,
            max_depth,
            max_paths,
        })
    }
}

impl From<&Answer<Traces>> for TracePathsResponse {
    fn from(answer: &Answer<Traces>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            matched: WireTraceMatched {
                from: answer.value.from.into(),
                to: answer.value.to.into(),
            },
            answers: answer
                .value
                .answers
                .iter()
                .map(|pair| WireTracePair {
                    from: WireSymbol::from(&pair.from),
                    to: WireSymbol::from(&pair.to),
                    paths: pair
                        .paths
                        .iter()
                        .map(|path| WirePath {
                            edges: path.iter().map(WireEdge::from).collect(),
                        })
                        .collect(),
                })
                .collect(),
            resolve_with: Vec::new(),
        }
    }
}

impl From<&Answer<Page<Symbol>>> for FileOutlineResponse {
    fn from(answer: &Answer<Page<Symbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.items.iter().map(WireSymbol::from).collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
        }
    }
}

impl From<&Answer<CoverageReport>> for IndexCoverageResponse {
    fn from(answer: &Answer<CoverageReport>) -> Self {
        let report = &answer.value;
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            files: report.files,
            files_indexed: report.files_indexed,
            files_with_parse_errors: report.files_with_parse_errors,
            gaps: report.gaps.items.iter().map(gap).collect(),
            next_cursor: report.gaps.next.as_ref().map(encode_cursor),
            unsupported: report
                .unsupported
                .iter()
                .map(WireUnsupportedFiles::from)
                .collect(),
            unsupported_scan_cut: report.unsupported_scan_cut,
        }
    }
}

/// Items one batched call (`symbols`, `paths`) may name.
pub const MAX_BATCH: usize = 16;

fn batch_len(field: &str, len: usize) -> Result<(), WireError> {
    if len == 0 || len > MAX_BATCH {
        return Err(WireError::invalid_params(format!(
            "{field} names 1 to {MAX_BATCH} items"
        )));
    }
    Ok(())
}

/// Matches per page of a text search when a request names no limit.
pub const DEFAULT_MATCH_LIMIT: u32 = 100;

/// `graph.symbol_source`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolSourceRequest {
    pub workspace_id: WorkspaceIdStr,
    /// A qualified name or a `handle` as a string, `{"path", "line"}` from a listed symbol's
    /// `at`, or `{"name"}`. Give this or `symbols`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<WireSymbolRef>,
    /// Several symbols at once, up to 16, in any form `symbol` takes, answered at one
    /// revision: `answers` follow in this order, and `each` says how many each matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Vec<WireSymbolRef>>,
    /// The whole text of a definition over 150 lines, instead of its head and members;
    /// false by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
}

/// One answered definition's declaration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSymbolText {
    /// The definition at the answer's revision; its `body` and `body_lines` are where `text`
    /// is in the file.
    pub symbol: WireSymbol,
    /// The declaration's text, its whole `body` range, any bytes that are not UTF-8
    /// replaced by U+FFFD; beside `members`, only its head. Absent only when `coverage` says
    /// why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// For a definition over 150 lines with members, unless `full` was asked: the
    /// definitions directly inside it, in file order, and `text` is only its head. Read one
    /// by its `line`, or the whole with `full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<WireSourceMember>>,
}

/// A member of a long definition.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSourceMember {
    pub name: String,
    pub kind: WireSymbolKind,
    /// The line its name is on, numbered from 1.
    #[schemars(range(min = 1))]
    pub line: u32,
    /// The lines it spans, numbered from 1.
    pub lines: WireLines,
    /// The line its name is on, trimmed; a long one is cut, ending in `…`.
    pub signature: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolSourceResponse {
    /// The revision the symbols and their text belong to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Incomplete when a declaration did not parse throughout, or when a file changed on
    /// disk since the revision so its text is absent; for a name, also when files a lookup
    /// may miss are not indexed.
    pub coverage: WireCoverage,
    /// What `symbol` matched; for `symbols`, the sum.
    pub matched: WireMatched,
    /// For `symbols`: what each matched, or why it failed, in order. Its first `answered` answers are the
    /// first symbol's, the next the second's, and so on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each: Option<Vec<WireSourceEach>>,
    /// One per definition answered, by qualified name, then path and line; empty when a
    /// name matched none.
    pub answers: Vec<WireSymbolText>,
    /// When an answer is a long definition's head and members, how to read the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<String>,
}

/// What a source answer with members says about the rest.
pub const SOURCE_MORE: &str = "a long definition's text is its head and its members; read a \
                               member by its path and line, or call again with full: true for \
                               the whole text";

impl SymbolSourceRequest {
    /// The symbols, after checking them.
    pub fn query(&self) -> Result<Vec<SymbolRef>, WireError> {
        match (&self.symbol, &self.symbols) {
            (Some(symbol), None) => Ok(vec![symbol.to_domain("symbol")?]),
            (None, Some(symbols)) => {
                batch_len("symbols", symbols.len())?;
                symbols
                    .iter()
                    .map(|symbol| symbol.to_domain("symbols"))
                    .collect()
            }
            _ => Err(WireError::invalid_params(
                "give exactly one of symbol and symbols",
            )),
        }
    }
}

impl From<&Answer<Sources>> for SymbolSourceResponse {
    fn from(answer: &Answer<Sources>) -> Self {
        let more = answer
            .value
            .answers
            .iter()
            .any(|source| source.members.is_some())
            .then(|| SOURCE_MORE.to_owned());
        Self {
            more,
            each: None,
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            matched: answer.value.matched.into(),
            answers: answer
                .value
                .answers
                .iter()
                .map(|source| WireSymbolText {
                    symbol: WireSymbol::from(&source.symbol),
                    text: source.text.clone(),
                    members: source.members.as_ref().map(|members| {
                        members
                            .iter()
                            .map(|member| WireSourceMember {
                                name: member.name.clone(),
                                kind: (&member.kind).into(),
                                line: member.name_line.saturating_add(1),
                                lines: WireLines {
                                    first: member.body_lines.first.saturating_add(1),
                                    last: member.body_lines.last.saturating_add(1),
                                },
                                signature: member.signature.clone(),
                            })
                            .collect()
                    }),
                })
                .collect(),
        }
    }
}

fn case_sensitive_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// `graph.search_text`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchTextRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The text, or with `regex` a Rust regular expression whose `^` and `$` match at line
    /// ends.
    pub pattern: String,
    /// Whether `pattern` is a regular expression; false by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub regex: bool,
    /// Whether case must match; true by default.
    #[serde(default = "case_sensitive_default", skip_serializing_if = "is_true")]
    pub case_sensitive: bool,
    /// Only beneath this directory, relative to the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Page size, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One match of a text search.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireTextMatch {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The match, in bytes.
    pub range: WireRange,
    /// Where the match starts and ends.
    pub span: WireSpan,
    /// The line the match starts on from its first non-blank character (or the match, if
    /// it starts in the indentation), without its line ending; of a long line, a window of
    /// at most 240 characters around the match.
    pub preview: String,
    /// The column, numbered from 1, of the first character of `preview`.
    #[schemars(range(min = 1))]
    pub preview_column: u32,
    /// The innermost definition the match starts inside; absent at file level and in files
    /// no structural rules index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<WireSymbol>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchTextResponse {
    /// The revision whose files were searched.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Incomplete when a file could not be read at the revision, or a match's file has no
    /// facts yet to name its symbol.
    pub coverage: WireCoverage,
    /// In path order, then by position.
    pub matches: Vec<WireTextMatch>,
    /// Present when the search has more files to read: pass it as `cursor` to continue. A
    /// page reads at most 4096 files or 64 MiB, so it can hold fewer matches than `limit`,
    /// even none, and still have a cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl SearchTextRequest {
    /// The domain query, after checking every field but the pattern's syntax.
    pub fn query(&self) -> Result<TextQuery, WireError> {
        if self.pattern.is_empty() {
            return Err(WireError::invalid_params("pattern must not be empty"));
        }
        Ok(TextQuery {
            pattern: self.pattern.clone(),
            regex: self.regex,
            case_sensitive: self.case_sensitive,
            under: self
                .under
                .as_deref()
                .map(|under| reaching_param("under", under))
                .transpose()?,
            page: page_request(self.limit, DEFAULT_MATCH_LIMIT, self.cursor.as_deref())?,
        })
    }
}

impl From<&TextMatch> for WireTextMatch {
    fn from(found: &TextMatch) -> Self {
        Self {
            path: found.path.as_str().to_owned(),
            range: range(found.range),
            span: span(found.span),
            preview: found.preview.clone(),
            preview_column: found.preview_column.saturating_add(1),
            symbol: found.symbol.as_ref().map(WireSymbol::from),
        }
    }
}

impl From<&Answer<Page<TextMatch>>> for SearchTextResponse {
    fn from(answer: &Answer<Page<TextMatch>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            matches: answer.value.items.iter().map(WireTextMatch::from).collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
        }
    }
}

/// `graph.rank_symbols`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RankSymbolsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// The name as far as it is known: part of it, the starts of its words, or misspelt.
    /// Not empty.
    pub name: String,
    /// Only definitions of these kinds. Every kind when empty or absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireSymbolKind>,
    /// Only beneath this directory, relative to the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Page size, 1 to 1024; 100 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Why a symbol's name ranked where it did, ignoring case. Every name of a basis earlier in
/// this list ranks before every name of a later one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireRankBasis {
    /// The name itself; spelt with the same case first.
    Exact,
    /// Starts with it; shorter names first.
    Prefix,
    /// Holds it; earlier, then shorter, first.
    Substring,
    /// Holds its characters in order, such as the starts of camel-case words; scored higher
    /// at word starts and for adjacent characters.
    Subsequence,
    /// Within `edits` insertions, deletions, substitutions or swaps of neighbours; fewest
    /// first.
    Misspelling,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRankedSymbol {
    pub symbol: WireSymbol,
    pub basis: WireRankBasis,
    /// Edits from the name asked for, for a `misspelling`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RankSymbolsResponse {
    /// The revision every symbol belongs to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    /// Closest first; the symbols of one name together.
    pub symbols: Vec<WireRankedSymbol>,
    /// Present when more symbols may rank: pass it as `cursor` to continue. A page can hold
    /// fewer symbols than `limit` and still have a cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl RankSymbolsRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<RankQuery, WireError> {
        if self.name.is_empty() {
            return Err(WireError::invalid_params("name must not be empty"));
        }
        Ok(RankQuery {
            name: self.name.clone(),
            kinds: self
                .kinds
                .iter()
                .map(|kind| SymbolKind::from_word(&kind.0))
                .collect(),
            under: self
                .under
                .as_deref()
                .map(|under| reaching_param("under", under))
                .transpose()?,
            page: page_request(self.limit, DEFAULT_SYMBOL_LIMIT, self.cursor.as_deref())?,
        })
    }
}

impl From<&RankedSymbol> for WireRankedSymbol {
    fn from(ranked: &RankedSymbol) -> Self {
        let (basis, edits) = match ranked.basis {
            RankBasis::Exact => (WireRankBasis::Exact, None),
            RankBasis::Prefix => (WireRankBasis::Prefix, None),
            RankBasis::Substring => (WireRankBasis::Substring, None),
            RankBasis::Subsequence => (WireRankBasis::Subsequence, None),
            RankBasis::Misspelling { edits } => (WireRankBasis::Misspelling, Some(edits)),
        };
        Self {
            symbol: WireSymbol::from(&ranked.symbol),
            basis,
            edits,
        }
    }
}

impl From<&Answer<Page<RankedSymbol>>> for RankSymbolsResponse {
    fn from(answer: &Answer<Page<RankedSymbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer
                .value
                .items
                .iter()
                .map(WireRankedSymbol::from)
                .collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_round_trips_and_a_malformed_one_is_refused() {
        let handle = SymbolHandle {
            revision: WorkspaceRevision {
                workspace_id: crosscut_contracts::scope::WorkspaceId(7),
                sequence: 3,
            },
            path: WorkspacePath::new("src/a.b/Größe.toy").unwrap(),
            name_range: ByteRange::new(4, 9).unwrap(),
            qualified_name: "Demo.Shapes.Circle.Area".into(),
        };
        let good = encode_handle(&handle);
        assert_eq!(decode_handle(&good).unwrap(), handle);
        let ws = "ws_00000000000000000000000000000007";
        for bad in [
            String::new(),
            format!("{ws}.3.4.9"),
            format!("{ws}.3.9.4.9.src/a.toyX"),
            format!("{ws}.3.4.9.99.src/a.toyX"),
            format!("{ws}.3.4.9.9.src/a.toy"),
            format!("{ws}.3.4.9.11.src/a.b/GrößeX"),
            good.replacen(".3.", ".x.", 1),
        ] {
            assert!(decode_handle(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_cursor_round_trips_and_a_malformed_one_is_refused() {
        let cursor = Cursor {
            revision: WorkspaceRevision {
                workspace_id: crosscut_contracts::scope::WorkspaceId(7),
                sequence: u64::MAX,
            },
            token: "00ff.x".into(),
        };
        assert_eq!(decode_cursor(&encode_cursor(&cursor)).unwrap(), cursor);
        for bad in [
            "",
            "ws_00000000000000000000000000000007",
            "ws_00000000000000000000000000000007.+1.ab",
            "ws_00000000000000000000000000000007.18446744073709551616.ab",
            "repo_00000000000000000000000000000007.1.ab",
        ] {
            assert!(decode_cursor(bad).is_err(), "{bad:?}");
        }
    }
}
