//! Graph analysis requests and responses, with their domain conversions.

use crosscut_contracts::analysis::{
    Architecture, ArchitectureQuery, ChangeBase, ChangeImpact, ChangeKind, FanOrder, FanQuery,
    ImpactQuery, Ranked, UnreferencedQuery,
};
use crosscut_contracts::evidence::{Answer, Page};
use crosscut_contracts::graph::{Symbol, SymbolKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::id::{WireWorkspaceRevision, WorkspaceIdStr};
use crate::resolve::WireResolver;
use crate::structural::{
    WireCoverage, WireEdge, WireLines, WireProvenance, WireSite, WireSymbol, WireSymbolKind,
    WireUnsupportedFiles, coverage, encode_cursor, page_request, path_param, provenance,
};

/// Callers' depth when a change impact request names none.
pub const DEFAULT_IMPACT_DEPTH: u32 = 1;
/// Deepest callers a change impact may be asked for.
pub const MAX_IMPACT_DEPTH: u32 = 4;
/// Callers a change impact lists when a request names no limit.
pub const DEFAULT_IMPACT_CALLERS: u32 = 100;
/// Packages, dependencies, entry points and symbols an architecture lists when a request
/// names no limit.
pub const DEFAULT_ARCHITECTURE_PACKAGES: u32 = 50;
pub const DEFAULT_ARCHITECTURE_DEPENDENCIES: u32 = 30;
pub const DEFAULT_ARCHITECTURE_ENTRY_POINTS: u32 = 50;
pub const DEFAULT_ARCHITECTURE_SYMBOLS: u32 = 20;
/// Symbols a fan ranking lists when a request names no limit.
pub const DEFAULT_FAN_LIMIT: u32 = 20;
/// Symbols per page of unreferenced symbols when a request names no limit.
pub const DEFAULT_UNREFERENCED_LIMIT: u32 = 100;

/// Most of anything one list holds.
const MAX_LIST: u32 = crosscut_contracts::store::PAGE_LIMIT;

fn bounded(name: &str, value: Option<u32>, default: u32, max: u32) -> Result<u32, WireError> {
    let value = value.unwrap_or(default);
    if !(1..=max).contains(&value) {
        return Err(WireError::invalid_params(format!(
            "{name} must be from 1 to {max}"
        )));
    }
    Ok(value)
}

/// What a change impact compares the workspace with.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireChangeBase {
    /// The working files against Git's index: unstaged edits and untracked files.
    #[default]
    Unstaged,
    /// Git's index against HEAD: what a commit would record.
    Staged,
    /// The working files against the tree of `commit`: everything since it, staged or not.
    Commit,
    /// The working files against the merge base of HEAD and `commit`, as `git diff
    /// <commit>...` does: this checkout's own changes, without what `commit` gained since.
    MergeBase,
}

/// `graph.change_impact`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeImpactRequest {
    pub workspace_id: WorkspaceIdStr,
    /// `unstaged` when absent.
    #[serde(default)]
    pub base: WireChangeBase,
    /// With `base: commit` or `merge_base`, the commit as Git names one: a branch, a tag, an ID, `HEAD~1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// How many edges of callers to follow from each changed symbol, 1 to 4; 1 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Most callers listed, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_callers: Option<u32>,
}

impl ChangeImpactRequest {
    /// The domain query, after checking every field.
    pub fn query(&self) -> Result<ImpactQuery, WireError> {
        let base = match (self.base, &self.commit) {
            (WireChangeBase::Commit, Some(commit)) if !commit.is_empty() => {
                ChangeBase::Commit(commit.clone())
            }
            (WireChangeBase::MergeBase, Some(commit)) if !commit.is_empty() => {
                ChangeBase::MergeBase(commit.clone())
            }
            (WireChangeBase::Commit, _) => {
                return Err(WireError::invalid_params("base commit needs a commit"));
            }
            (WireChangeBase::MergeBase, _) => {
                return Err(WireError::invalid_params("base merge_base needs a commit"));
            }
            (_, Some(_)) => {
                return Err(WireError::invalid_params(
                    "commit is only given with base commit or merge_base",
                ));
            }
            (WireChangeBase::Unstaged, None) => ChangeBase::Unstaged,
            (WireChangeBase::Staged, None) => ChangeBase::Staged,
        };
        Ok(ImpactQuery {
            base,
            depth: bounded("depth", self.depth, DEFAULT_IMPACT_DEPTH, MAX_IMPACT_DEPTH)?,
            max_callers: bounded(
                "max_callers",
                self.max_callers,
                DEFAULT_IMPACT_CALLERS,
                MAX_LIST,
            )?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireChangeKind {
    Added,
    Modified,
    Removed,
}

impl From<ChangeKind> for WireChangeKind {
    fn from(kind: ChangeKind) -> Self {
        match kind {
            ChangeKind::Added => Self::Added,
            ChangeKind::Modified => Self::Modified,
            ChangeKind::Removed => Self::Removed,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireChangedFile {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    pub change: WireChangeKind,
    /// The language whose rules read it; absent when none do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// A changed line lies outside every definition, such as an import.
    pub outside_definitions: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireChangedSymbol {
    pub change: WireChangeKind,
    pub path: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: WireSymbolKind,
    pub language: String,
    /// Its lines after the change, or before it when removed, numbered from 1.
    pub lines: WireLines,
    /// The symbol at the answer's revision, with its handle; absent when removed, or when
    /// only the index holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<WireSymbol>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireImpactCaller {
    /// The index in `symbols` of the changed symbol it leads to.
    pub of: u32,
    /// Edges from that symbol: 1 for its own callers.
    pub depth: u32,
    /// The incoming edge: `from` is the caller, absent at file level.
    pub edge: WireEdge,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeImpactResponse {
    /// The revision callers and symbols' handles belong to.
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    /// Changed files in path order.
    pub files: Vec<WireChangedFile>,
    pub symbols: Vec<WireChangedSymbol>,
    /// Breadth first: every caller at depth 1, then 2, each site once; a calling symbol's own
    /// callers are followed from where it is first found.
    pub callers: Vec<WireImpactCaller>,
    /// Changed files Crosscut has no language for, by extension, most files first, at most 20
    /// extensions: not indexed and not a gap in `coverage`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<WireUnsupportedFiles>,
    /// Compiler-backed operations that resolve what this answer matched by name, for the
    /// languages a provider serves in this workspace; absent when nothing is inferred or
    /// nothing serves it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_with: Vec<WireResolver>,
}

impl From<&Answer<ChangeImpact>> for ChangeImpactResponse {
    fn from(answer: &Answer<ChangeImpact>) -> Self {
        let impact = &answer.value;
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            files: impact
                .files
                .iter()
                .map(|file| WireChangedFile {
                    path: file.path.as_str().to_owned(),
                    change: file.change.into(),
                    language: file.language.as_ref().map(|l| l.0.clone()),
                    outside_definitions: file.outside_definitions,
                })
                .collect(),
            symbols: impact
                .symbols
                .iter()
                .map(|symbol| WireChangedSymbol {
                    change: symbol.change.into(),
                    path: symbol.path.as_str().to_owned(),
                    name: symbol.name.clone(),
                    qualified_name: crosscut_contracts::graph::SymbolHandle::qualify(
                        &symbol.containers,
                        &symbol.name,
                    ),
                    kind: (&symbol.kind).into(),
                    language: symbol.language.0.clone(),
                    lines: WireLines {
                        first: symbol.lines.first.saturating_add(1),
                        last: symbol.lines.last.saturating_add(1),
                    },
                    symbol: symbol.symbol.as_ref().map(WireSymbol::from),
                })
                .collect(),
            callers: impact
                .callers
                .iter()
                .map(|caller| WireImpactCaller {
                    of: caller.of,
                    depth: caller.depth,
                    edge: WireEdge::from(&caller.edge),
                })
                .collect(),
            unsupported: impact
                .unsupported
                .iter()
                .map(WireUnsupportedFiles::from)
                .collect(),
            resolve_with: Vec::new(),
        }
    }
}

/// `graph.architecture`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ArchitectureRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Most packages listed, most files first, 1 to 1024; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_packages: Option<u32>,
    /// Most dependencies between listed packages listed, most references first, 1 to 1024;
    /// 30 when absent. Cycles are found among all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dependencies: Option<u32>,
    /// Most entry points listed, 1 to 1024; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entry_points: Option<u32>,
    /// Most connected symbols listed, 1 to 1024; 20 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_symbols: Option<u32>,
}

impl ArchitectureRequest {
    pub fn query(&self) -> Result<ArchitectureQuery, WireError> {
        Ok(ArchitectureQuery {
            max_packages: bounded(
                "max_packages",
                self.max_packages,
                DEFAULT_ARCHITECTURE_PACKAGES,
                MAX_LIST,
            )?,
            max_dependencies: bounded(
                "max_dependencies",
                self.max_dependencies,
                DEFAULT_ARCHITECTURE_DEPENDENCIES,
                MAX_LIST,
            )?,
            max_entry_points: bounded(
                "max_entry_points",
                self.max_entry_points,
                DEFAULT_ARCHITECTURE_ENTRY_POINTS,
                MAX_LIST,
            )?,
            max_symbols: bounded(
                "max_symbols",
                self.max_symbols,
                DEFAULT_ARCHITECTURE_SYMBOLS,
                MAX_LIST,
            )?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WirePackage {
    pub language: String,
    /// The package's directory, forward-slash and relative to the workspace root; `""` at
    /// the root.
    pub root: String,
    /// The file that makes `root` a package, such as a project file or manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    pub files: u32,
    pub definitions: u32,
}

/// References from one package to another, matched by name: the sites whose name only the
/// other package defines, so `references` is a floor and the dependency a candidate.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireDependency {
    /// Indexes in `packages`.
    pub from: u32,
    pub to: u32,
    pub references: u32,
    /// One of the sites.
    pub example: WireSite,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireEntryPoint {
    pub symbol: WireSymbol,
    /// What runs it by its language's conventions: `program`, `test`.
    pub role: String,
}

/// A symbol with how many reference sites may name it and how many it holds, all matched
/// by name, so each count is of candidates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireRanked {
    pub symbol: WireSymbol,
    /// Reference sites whose name and language match it.
    pub fan_in: u32,
    /// Of those, the sites at which it is the only candidate.
    pub sole_fan_in: u32,
    /// Reference sites directly inside it whose name the workspace defines.
    pub fan_out: u32,
}

impl From<&Ranked> for WireRanked {
    fn from(ranked: &Ranked) -> Self {
        Self {
            symbol: WireSymbol::from(&ranked.symbol),
            fan_in: ranked.fan_in,
            sole_fan_in: ranked.sole_fan_in,
            fan_out: ranked.fan_out,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ArchitectureResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    pub coverage: WireCoverage,
    /// Most files first.
    pub packages: Vec<WirePackage>,
    /// Packages in the workspace, listed or not.
    pub packages_total: u32,
    /// Between listed packages, most references first, at most `max_dependencies`.
    pub dependencies: Vec<WireDependency>,
    /// Dependencies between listed packages, listed or not.
    pub dependencies_total: u32,
    /// Sets of listed packages each depending on every other through the set, as indexes
    /// in `packages`, found among all their dependencies, listed or not.
    pub cycles: Vec<Vec<u32>>,
    pub entry_points: Vec<WireEntryPoint>,
    pub entry_points_total: u32,
    /// By fan_in plus fan_out, most first.
    pub most_connected: Vec<WireRanked>,
}

impl From<&Answer<Architecture>> for ArchitectureResponse {
    fn from(answer: &Answer<Architecture>) -> Self {
        let value = &answer.value;
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            packages: value
                .packages
                .iter()
                .map(|package| WirePackage {
                    language: package.language.0.clone(),
                    root: package.root.clone(),
                    manifest: package.manifest.as_ref().map(|m| m.as_str().to_owned()),
                    files: package.files,
                    definitions: package.definitions,
                })
                .collect(),
            packages_total: value.packages_total,
            dependencies: value
                .dependencies
                .iter()
                .map(|dependency| WireDependency {
                    from: dependency.from,
                    to: dependency.to,
                    references: dependency.references,
                    example: WireSite::from(&dependency.example),
                })
                .collect(),
            dependencies_total: value.dependencies_total,
            cycles: value.cycles.clone(),
            entry_points: value
                .entry_points
                .iter()
                .map(|entry| WireEntryPoint {
                    symbol: WireSymbol::from(&entry.symbol),
                    role: entry.role.clone(),
                })
                .collect(),
            entry_points_total: value.entry_points_total,
            most_connected: value.most_connected.iter().map(WireRanked::from).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireFanOrder {
    FanIn,
    FanOut,
    /// fan_in plus fan_out.
    #[default]
    Total,
}

/// `graph.fan`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanRequest {
    pub workspace_id: WorkspaceIdStr,
    /// What to rank by; `total` when absent.
    #[serde(default)]
    pub by: WireFanOrder,
    /// Only symbols of these kinds. Every kind when empty or absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireSymbolKind>,
    /// Most symbols listed, 1 to 1024; 20 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl FanRequest {
    pub fn query(&self) -> Result<FanQuery, WireError> {
        Ok(FanQuery {
            order: match self.by {
                WireFanOrder::FanIn => FanOrder::In,
                WireFanOrder::FanOut => FanOrder::Out,
                WireFanOrder::Total => FanOrder::Total,
            },
            kinds: kinds(&self.kinds),
            limit: bounded("limit", self.limit, DEFAULT_FAN_LIMIT, MAX_LIST)?,
        })
    }
}

fn kinds(kinds: &[WireSymbolKind]) -> Vec<SymbolKind> {
    kinds
        .iter()
        .map(|kind| SymbolKind::from_word(&kind.0))
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Always incomplete: it says what name matching cannot see.
    pub coverage: WireCoverage,
    /// Highest first; symbols with nothing to count are left out.
    pub symbols: Vec<WireRanked>,
    /// Compiler-backed operations that resolve what this answer matched by name, for the
    /// languages a provider serves in this workspace; absent when nothing is inferred or
    /// nothing serves it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_with: Vec<WireResolver>,
}

impl From<&Answer<Vec<Ranked>>> for FanResponse {
    fn from(answer: &Answer<Vec<Ranked>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.iter().map(WireRanked::from).collect(),
            resolve_with: Vec::new(),
        }
    }
}

/// `graph.unreferenced`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnreferencedRequest {
    pub workspace_id: WorkspaceIdStr,
    /// Only symbols of these kinds. Every kind when empty or absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<WireSymbolKind>,
    /// Only symbols in files beneath this directory, a forward-slash path relative to the
    /// workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
    /// Most symbols in the page, 1 to 1024; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl UnreferencedRequest {
    pub fn query(&self) -> Result<UnreferencedQuery, WireError> {
        Ok(UnreferencedQuery {
            kinds: kinds(&self.kinds),
            under: self
                .under
                .as_deref()
                .map(|under| path_param("under", under))
                .transpose()?,
            page: page_request(
                self.limit,
                DEFAULT_UNREFERENCED_LIMIT,
                self.cursor.as_deref(),
            )?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnreferencedResponse {
    pub revision: WireWorkspaceRevision,
    pub provenance: WireProvenance,
    /// Always incomplete: it says what name matching cannot see, and what was left out as
    /// run without a caller.
    pub coverage: WireCoverage,
    /// In path order.
    pub symbols: Vec<WireSymbol>,
    /// Present when there may be more: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Compiler-backed operations that resolve what this answer matched by name, for the
    /// languages a provider serves in this workspace; absent when nothing is inferred or
    /// nothing serves it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_with: Vec<WireResolver>,
}

impl From<&Answer<Page<Symbol>>> for UnreferencedResponse {
    fn from(answer: &Answer<Page<Symbol>>) -> Self {
        Self {
            revision: answer.revision.into(),
            provenance: provenance(answer),
            coverage: coverage(&answer.coverage),
            symbols: answer.value.items.iter().map(WireSymbol::from).collect(),
            next_cursor: answer.value.next.as_ref().map(encode_cursor),
            resolve_with: Vec::new(),
        }
    }
}
