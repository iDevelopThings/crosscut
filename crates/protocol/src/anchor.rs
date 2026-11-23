//! The anchor methods, with their domain conversions: `anchor.create` and `anchor.resolve`.
//! They are on [`crate::visit_operations`], so MCP and the direct client both serve them.
//!
//! An anchor is plain data the client keeps and hands back. Its `hash` is Crosscut's:
//! `blake3:` and the 64 hex digits of BLAKE3 over the anchored bytes with each CR LF read as
//! LF. A client never computes one.

use crosscut_contracts::anchor::{
    Anchor, AnchorLocation, AnchorRequest, AnchorStatus, AnchorTarget, CommitId, CreatedAnchor,
    RangeShape, TextHash,
};
use crosscut_contracts::evidence::Answer;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::source::{ByteRange, WorkspacePath};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{RepositoryIdStr, WireWorkspaceRevision, WorkspaceIdStr};
use crate::structural::{
    WireCoverage, WireLines, WireProvenance, WireRange, WireSymbol, coverage, path_param,
    provenance, range,
};

/// What to anchor, in the workspace's latest revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireAnchorTarget {
    /// A file: live while its path exists, moved when Git would see it renamed.
    File { path: String },
    /// Bytes of a working file, as `body` and `name_range` count them: half open, not empty.
    Range { path: String, range: WireRange },
    /// A definition by qualified name and language, a heading included. When several share
    /// the name, `path`, then `ordinal` (its place among those of the name in that file,
    /// from 0, in file order), say which; without them the call is refused, naming each.
    Symbol {
        qualified_name: String,
        language: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ordinal: Option<u32>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateAnchorRequest {
    pub workspace_id: WorkspaceIdStr,
    pub target: WireAnchorTarget,
}

/// How an uncommitted range's text lies on its lines.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireRangeShape {
    /// The byte column it starts at on its first line.
    pub column: u32,
    /// How many lines after the first it reaches onto.
    pub lines: u32,
    /// The byte column it ends at on its last line; absent when it ends with that line's
    /// line break.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_column: Option<u32>,
}

/// An anchor, kept by the client and handed back to `anchor.resolve` in any worktree of its
/// repository. In a workspace of another repository it resolves `unlocated`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireAnchor {
    File {
        /// The repository it was made in.
        repository_id: RepositoryIdStr,
        /// The commit `HEAD` named when it was made: 40 or 64 lowercase hex digits.
        commit: String,
        path: String,
    },
    Range {
        repository_id: RepositoryIdStr,
        commit: String,
        path: String,
        /// Bytes of the commit's version of the file, unless `uncommitted`.
        range: WireRange,
        /// Present when the text was not the commit's when it was made: `range` is in the
        /// working file as it stood, and it is found again by its text laid out this way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uncommitted: Option<WireRangeShape>,
        /// `blake3:` and 64 hex digits, over the text with each CR LF read as LF.
        hash: String,
    },
    Symbol {
        repository_id: RepositoryIdStr,
        commit: String,
        /// The file it was defined in then.
        path: String,
        /// Its own name.
        name: String,
        qualified_name: String,
        language: String,
        /// Its place among the definitions of `qualified_name` in `path`, from 0.
        ordinal: u32,
        /// Of the definition's whole text, its `body`.
        hash: String,
    },
}

/// Where an anchor is at the answer's revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireAnchorLocation {
    pub path: String,
    /// Bytes of the working file; absent for a file anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<WireRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<WireLines>,
    /// The definition, for a symbol anchor, with a handle for the graph's other calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<WireSymbol>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateAnchorResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    pub anchor: WireAnchor,
    pub location: WireAnchorLocation,
    /// For a symbol, how many definitions in the workspace share its qualified name and
    /// language; the anchor's `path` and `ordinal` say which one it is.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shared_by: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveAnchorsRequest {
    pub workspace_id: WorkspaceIdStr,
    /// At most 256, each as `anchor.create` gave it.
    pub anchors: Vec<WireAnchor>,
}

/// One anchor at the answer's revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WireAnchorStatus {
    /// Where the changes since its commit put it, its text unchanged.
    Live {
        location: WireAnchorLocation,
    },
    /// Its text unchanged, but elsewhere: a renamed file, a range found at another place in
    /// its file, a symbol defined in another file. Keep the anchor; this is where it is.
    Moved {
        location: WireAnchorLocation,
    },
    /// Its text is no longer the hashed one; `location` is where it is now.
    Changed {
        location: WireAnchorLocation,
    },
    Gone,
    /// Several places hold it and nothing tells which.
    Ambiguous {
        places: Vec<WireAnchorLocation>,
    },
    /// It could not be placed: it was made in another repository, its commit is unknown
    /// here and its text is not where it was, or a bound stopped the search. A coverage gap
    /// names the anchor, by its place in the request, and the reason.
    Unlocated,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolveAnchorsResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Incomplete when a file changed on disk since the revision, an anchor's commit is
    /// unknown here, or a bound cut a search.
    pub coverage: WireCoverage,
    /// One per anchor asked, in order.
    pub anchors: Vec<WireAnchorStatus>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn byte_range(name: &str, wire: WireRange) -> Result<ByteRange, WireError> {
    ByteRange::new(wire.start, wire.end)
        .ok_or_else(|| WireError::invalid_params(format!("{name}: start is past end")))
}

fn commit(text: &str) -> Result<CommitId, WireError> {
    let hex = text
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !hex || !(text.len() == 40 || text.len() == 64) {
        return Err(WireError::invalid_params(
            "commit must be 40 or 64 lowercase hex digits",
        ));
    }
    Ok(CommitId(text.to_owned()))
}

const HASH_PREFIX: &str = "blake3:";

fn hash(text: &str) -> Result<TextHash, WireError> {
    let bad = || WireError::invalid_params("hash must be `blake3:` and 64 hex digits");
    let digits = text.strip_prefix(HASH_PREFIX).ok_or_else(bad)?.as_bytes();
    if digits.len() != 64 {
        return Err(bad());
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; 32];
    for (at, pair) in digits.chunks(2).enumerate() {
        bytes[at] = (nibble(pair[0]).ok_or_else(bad)? << 4) | nibble(pair[1]).ok_or_else(bad)?;
    }
    Ok(TextHash(bytes))
}

fn hash_text(hash: &TextHash) -> String {
    let mut text = String::from(HASH_PREFIX);
    for byte in hash.0 {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

impl CreateAnchorRequest {
    /// What to anchor, after checking every field.
    pub fn query(&self) -> Result<AnchorRequest, WireError> {
        Ok(match &self.target {
            WireAnchorTarget::File { path } => AnchorRequest::File {
                path: path_param("path", path)?,
            },
            WireAnchorTarget::Range { path, range } => AnchorRequest::Range {
                path: path_param("path", path)?,
                range: byte_range("range", *range)?,
            },
            WireAnchorTarget::Symbol {
                qualified_name,
                language,
                path,
                ordinal,
            } => {
                if qualified_name.is_empty() || language.is_empty() {
                    return Err(WireError::invalid_params(
                        "qualified_name and language must not be empty",
                    ));
                }
                AnchorRequest::Symbol {
                    qualified_name: qualified_name.clone(),
                    language: LanguageId(language.clone()),
                    path: path.as_deref().map(|p| path_param("path", p)).transpose()?,
                    ordinal: *ordinal,
                }
            }
        })
    }
}

impl TryFrom<&WireAnchor> for Anchor {
    type Error = WireError;

    fn try_from(wire: &WireAnchor) -> Result<Self, WireError> {
        Ok(match wire {
            WireAnchor::File {
                repository_id,
                commit: at,
                path,
            } => Anchor {
                repository: repository_id.0,
                commit: commit(at)?,
                path: path_param("path", path)?,
                target: AnchorTarget::File,
            },
            WireAnchor::Range {
                repository_id,
                commit: at,
                path,
                range,
                uncommitted,
                hash: text,
            } => Anchor {
                repository: repository_id.0,
                commit: commit(at)?,
                path: path_param("path", path)?,
                target: AnchorTarget::Range {
                    range: byte_range("range", *range)?,
                    uncommitted: uncommitted.map(|shape| RangeShape {
                        column: shape.column,
                        lines: shape.lines,
                        end_column: shape.end_column,
                    }),
                    hash: hash(text)?,
                },
            },
            WireAnchor::Symbol {
                repository_id,
                commit: at,
                path,
                name,
                qualified_name,
                language,
                ordinal,
                hash: text,
            } => Anchor {
                repository: repository_id.0,
                commit: commit(at)?,
                path: path_param("path", path)?,
                target: AnchorTarget::Symbol {
                    name: name.clone(),
                    qualified_name: qualified_name.clone(),
                    language: LanguageId(language.clone()),
                    ordinal: *ordinal,
                    hash: hash(text)?,
                },
            },
        })
    }
}

impl From<&Anchor> for WireAnchor {
    fn from(anchor: &Anchor) -> Self {
        let repository_id = RepositoryIdStr(anchor.repository);
        let commit = anchor.commit.0.clone();
        let path = anchor.path.as_str().to_owned();
        match &anchor.target {
            AnchorTarget::File => WireAnchor::File {
                repository_id,
                commit,
                path,
            },
            AnchorTarget::Range {
                range: at,
                uncommitted,
                hash,
            } => WireAnchor::Range {
                repository_id,
                commit,
                path,
                range: range(*at),
                uncommitted: uncommitted.map(|shape| WireRangeShape {
                    column: shape.column,
                    lines: shape.lines,
                    end_column: shape.end_column,
                }),
                hash: hash_text(hash),
            },
            AnchorTarget::Symbol {
                name,
                qualified_name,
                language,
                ordinal,
                hash,
            } => WireAnchor::Symbol {
                repository_id,
                commit,
                path,
                name: name.clone(),
                qualified_name: qualified_name.clone(),
                language: language.0.clone(),
                ordinal: *ordinal,
                hash: hash_text(hash),
            },
        }
    }
}

impl ResolveAnchorsRequest {
    /// The anchors, after checking every field.
    pub fn query(&self) -> Result<Vec<Anchor>, WireError> {
        self.anchors.iter().map(Anchor::try_from).collect()
    }
}

fn path_of(path: &WorkspacePath) -> String {
    path.as_str().to_owned()
}

impl From<&AnchorLocation> for WireAnchorLocation {
    fn from(location: &AnchorLocation) -> Self {
        Self {
            path: path_of(&location.path),
            range: location.range.map(range),
            lines: location.lines.map(|lines| WireLines {
                first: lines.first.saturating_add(1),
                last: lines.last.saturating_add(1),
            }),
            symbol: location.symbol.as_ref().map(WireSymbol::from),
        }
    }
}

impl From<&AnchorStatus> for WireAnchorStatus {
    fn from(status: &AnchorStatus) -> Self {
        match status {
            AnchorStatus::Live(at) => Self::Live {
                location: at.into(),
            },
            AnchorStatus::Moved(at) => Self::Moved {
                location: at.into(),
            },
            AnchorStatus::Changed(at) => Self::Changed {
                location: at.into(),
            },
            AnchorStatus::Gone => Self::Gone,
            AnchorStatus::Unlocated => Self::Unlocated,
            AnchorStatus::Ambiguous(places) => Self::Ambiguous {
                places: places.iter().map(Into::into).collect(),
            },
        }
    }
}

impl From<&Answer<CreatedAnchor>> for CreateAnchorResponse {
    fn from(answer: &Answer<CreatedAnchor>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            anchor: (&answer.value.anchor).into(),
            location: (&answer.value.location).into(),
            shared_by: answer.value.shared_by,
        }
    }
}

impl From<&Answer<Vec<AnchorStatus>>> for ResolveAnchorsResponse {
    fn from(answer: &Answer<Vec<AnchorStatus>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            anchors: answer.value.iter().map(Into::into).collect(),
        }
    }
}
