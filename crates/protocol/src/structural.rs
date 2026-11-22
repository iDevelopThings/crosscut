//! Structural query requests and responses, with their domain conversions.

use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest,
};
use crosscut_contracts::graph::{CoverageReport, Symbol, SymbolKind, SymbolQuery};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{ByteRange, WorkspacePath};
use crosscut_contracts::store::NameMatch;
use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{WireWorkspaceRevision, WorkspaceIdStr};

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
    /// Only definitions of these kinds, such as `type`, `function` or `method`, or a kind a
    /// language declares. Every kind when empty or absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireSymbolKind>,
    /// Only definitions in files beneath this directory, a forward-slash path relative to
    /// the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Most symbols in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same search.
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

/// A half-open range of bytes in a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireSymbol {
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
    /// The file, a forward-slash path relative to the workspace root.
    pub path: String,
    /// Most symbols in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same outline.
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
}

fn path_param(name: &str, path: &str) -> Result<WorkspacePath, WireError> {
    WorkspacePath::new(path).map_err(|e| WireError::invalid_params(format!("{name}: {e:?}")))
}

/// A page request from a request's `limit` and `cursor`.
fn page_request(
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
    pub fn query(&self) -> Result<(WorkspacePath, PageRequest), WireError> {
        Ok((
            path_param("path", &self.path)?,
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
            .map(|under| path_param("under", under))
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

fn provenance<T>(answer: &Answer<T>) -> WireProvenance {
    WireProvenance {
        provider: answer.provenance.provider.name.clone(),
        version: answer.provenance.provider.version.clone(),
    }
}

fn symbol(symbol: &Symbol) -> WireSymbol {
    WireSymbol {
        name: symbol.name.clone(),
        qualified_name: symbol
            .containers
            .iter()
            .chain([&symbol.name])
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("."),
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
    }
}

impl From<&Answer<Page<Symbol>>> for SearchSymbolsResponse {
    fn from(answer: &Answer<Page<Symbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.items.iter().map(symbol).collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
        }
    }
}

impl From<&Answer<Page<Symbol>>> for FileOutlineResponse {
    fn from(answer: &Answer<Page<Symbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.items.iter().map(symbol).collect(),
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
