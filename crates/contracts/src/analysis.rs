//! Graph analysis over a whole workspace revision: the impact of its changes against a base,
//! its architecture, and the symbols nothing refers to or that most is connected to.
//!
//! Each answer comes from the stored facts and Git, matched by name as the graph's edges are,
//! so a caller, a dependency or a count is a candidate unless marked resolved. What the facts
//! cannot show, such as a call through reflection or from another repository, is stated in
//! each answer's coverage.

use std::sync::Arc;

use crate::BoxFuture;
use crate::evidence::{CoverageGap, Page, PageRequest};
use crate::graph::{
    Edge, FileFacts, GraphResult, Signature, SiteLocation, Symbol, SymbolKind, UnsupportedFiles,
};
use crate::plugin::LanguageId;
use crate::resource::RequestContext;
use crate::revision::Snapshot;
use crate::scope::WorkspaceId;
use crate::source::{LineSpan, WorkspacePath};

/// What a workspace's changes are measured against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangeBase {
    /// The working files against Git's index: edits not yet staged, and untracked files.
    Unstaged,
    /// Git's index against `HEAD`: what a commit would record.
    Staged,
    /// The working files against the tree of a commit, named as Git names one (a branch, a
    /// tag, a commit ID, `HEAD~2`): every change since, staged or not, untracked included.
    Commit(String),
    /// The working files against the merge base of `HEAD` and a commit, named as for
    /// [`ChangeBase::Commit`], as `git diff <commit>...` measures: this checkout's own
    /// changes, without what the commit gained since the two parted.
    MergeBase(String),
}

/// One version of a changed file: its bytes as the checkout writes them, and what its
/// language's rules extract from them when rules apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileVersion {
    pub bytes: Arc<[u8]>,
    pub language: Option<LanguageId>,
    pub facts: Option<Arc<FileFacts>>,
}

/// One file in which a workspace differs from its base. `before` is absent for an added
/// file, `after` for a removed one. The service builds these from Git and the index; the
/// provider measures what they touch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedFile {
    pub path: WorkspacePath,
    pub before: Option<FileVersion>,
    pub after: Option<FileVersion>,
}

/// The files that differ from a base, with what was left out of them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChangeSet {
    pub files: Vec<ChangedFile>,
    /// What the set could not hold or read, each a gap of the answer.
    pub gaps: Vec<CoverageGap>,
    /// The changed files no language plugin owns, by extension: not indexed, so they add no
    /// symbols, and say nothing about the coverage of the rest.
    pub unsupported: Vec<UnsupportedFiles>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

/// A definition a change touches: one added, one removed, or one with a changed line that no
/// definition inside it holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedSymbol {
    pub change: ChangeKind,
    pub path: WorkspacePath,
    pub name: String,
    /// The names of the definitions it is inside, outermost first.
    pub containers: Vec<String>,
    pub kind: SymbolKind,
    pub signature: Signature,
    pub language: LanguageId,
    /// The zero-based lines it spans after the change, or before it when removed.
    pub lines: LineSpan,
    /// The symbol at the answer's revision, when that revision defines it, so its handle can
    /// be asked further. A removed one, or one only the index holds, has none.
    pub symbol: Option<Symbol>,
}

/// A changed file, and whether any of its changed lines lies outside every definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedFileSummary {
    pub path: WorkspacePath,
    pub change: ChangeKind,
    pub language: Option<LanguageId>,
    /// A changed line outside every definition, such as an import.
    pub outside_definitions: bool,
}

/// A caller of a changed symbol, `depth` edges from it: an incoming edge of the symbol
/// itself at depth 1, or of a caller found at the depth before. `of` is the index in
/// [`ChangeImpact::symbols`] of the changed symbol it leads to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImpactCaller {
    pub of: u32,
    pub depth: u32,
    pub edge: Edge,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeImpact {
    pub files: Vec<ChangedFileSummary>,
    pub symbols: Vec<ChangedSymbol>,
    /// Breadth first: every caller at depth 1, then 2, each site once. A calling symbol's own
    /// callers are followed once, from where it is first found, so a caller reached from two
    /// changed symbols leads on from the first; a changed symbol is followed as one already.
    pub callers: Vec<ImpactCaller>,
    /// The changed files no language owns, by extension, most files first; informational.
    pub unsupported: Vec<UnsupportedFiles>,
}

/// The symbols a workspace's changes against `base` touch, and their callers to `depth`
/// edges, at most `max_callers` of them. Callers are found at the answer's revision, as
/// incoming edges are, so each is a candidate unless resolved; a removed symbol's callers
/// are the sites that still name it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImpactQuery {
    pub base: ChangeBase,
    pub depth: u32,
    pub max_callers: u32,
}

/// How a plugin groups its files into packages and finds its entry points, as data
/// ([`LanguagePlugin::architecture`](crate::plugin::LanguagePlugin::architecture)).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ArchitectureRules {
    /// Names of files that make the directory holding them a package root, such as a
    /// project file or a manifest; `*` matches any run of characters.
    pub package_manifests: Vec<String>,
    /// Whether each directory is a package of its own, as in a language whose package is its
    /// directory. A manifest then only names the package of its own directory.
    pub package_per_directory: bool,
    /// Definitions that run without a caller in the workspace, by convention.
    pub entry_points: Vec<EntryPointRule>,
    /// Kinds whose uses by bare name the plugin's structural rules do not capture as
    /// references, such as a variable read where it is in scope. Definitions of these kinds
    /// are never listed as unreferenced; the answer counts them instead.
    pub unseen_kinds: Vec<SymbolKind>,
}

/// Definitions that are entry points: of `kind` (any when absent) named `name`, at file level
/// unless `nested`, in a file whose name matches `file` (any when absent). `*` matches any
/// run of characters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryPointRule {
    pub kind: Option<SymbolKind>,
    pub name: String,
    pub file: Option<String>,
    /// Whether the definition may be inside another, as a method in a class.
    pub nested: bool,
    /// What runs it, for the answer: `program`, `test`.
    pub role: String,
}

/// A package: the files its language's rules group under `root`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Package {
    pub language: LanguageId,
    /// The directory, `""` at the workspace root.
    pub root: String,
    /// The file that makes `root` a package, when one does.
    pub manifest: Option<WorkspacePath>,
    pub files: u32,
    pub definitions: u32,
}

/// References from one package to definitions in another, by name: the sites whose name, in
/// their language, only definitions of the other package have. A name several packages define
/// is not counted, so an edge is evidence of a dependency and its count a floor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageDependency {
    /// Indexes in [`Architecture::packages`].
    pub from: u32,
    pub to: u32,
    pub references: u32,
    /// One of the sites.
    pub example: SiteLocation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryPoint {
    pub symbol: Symbol,
    pub role: String,
}

/// A definition with how many sites may refer to it and how many it holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ranked {
    pub symbol: Symbol,
    /// Reference sites in the view whose name and language it matches: each a candidate.
    pub fan_in: u32,
    /// Of those, the sites at which it is the only candidate.
    pub sole_fan_in: u32,
    /// Reference sites directly inside it whose name the view defines.
    pub fan_out: u32,
}

/// A workspace's packages, the dependencies between them, its entry points and its most
/// connected symbols, each list bounded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Architecture {
    /// Most files first, at most [`ArchitectureQuery::max_packages`].
    pub packages: Vec<Package>,
    pub packages_total: u32,
    /// Between listed packages, most references first, at most
    /// [`ArchitectureQuery::max_dependencies`].
    pub dependencies: Vec<PackageDependency>,
    /// Dependencies between listed packages, listed or not.
    pub dependencies_total: u32,
    /// Sets of listed packages each of which depends on every other through the set, two or
    /// more each, as indexes in `packages`, in index order; from every dependency between
    /// listed packages, listed or not.
    pub cycles: Vec<Vec<u32>>,
    pub entry_points: Vec<EntryPoint>,
    pub entry_points_total: u32,
    /// By `fan_in + fan_out`, most first.
    pub most_connected: Vec<Ranked>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchitectureQuery {
    pub max_packages: u32,
    pub max_dependencies: u32,
    pub max_entry_points: u32,
    pub max_symbols: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FanOrder {
    In,
    Out,
    Total,
}

/// The definitions with the most fan-in, fan-out or both, optionally only of some kinds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FanQuery {
    pub order: FanOrder,
    pub kinds: Vec<SymbolKind>,
    pub limit: u32,
}

/// Definitions no reference site in the view may name, in path order, optionally only of
/// some kinds and beneath a directory. Namespaces, modules and the definitions holding an
/// entry point are left out. Entry points, members whose name an interface of their language
/// declares, and kinds whose bare-name uses the rules do not capture
/// ([`ArchitectureRules::unseen_kinds`]) are left out and counted in the coverage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreferencedQuery {
    pub kinds: Vec<SymbolKind>,
    pub under: Option<WorkspacePath>,
    pub page: PageRequest,
}

/// The analyses over a whole workspace revision, beside
/// [`GraphProvider`](crate::graph::GraphProvider)'s lookups.
pub trait GraphAnalysis: Send + Sync {
    fn change_impact<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        changes: ChangeSet,
        query: ImpactQuery,
    ) -> BoxFuture<'a, GraphResult<ChangeImpact>>;

    fn architecture<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: ArchitectureQuery,
    ) -> BoxFuture<'a, GraphResult<Architecture>>;

    fn fan<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: FanQuery,
    ) -> BoxFuture<'a, GraphResult<Vec<Ranked>>>;

    fn unreferenced<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: UnreferencedQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>>;
}

/// The analyses as transports see them, under the rules of
/// [`StructuralQueries`](crate::graph::StructuralQueries): the workspace's latest revision,
/// reflecting every change completed before the call, or the revision a cursor names.
pub trait AnalysisQueries: Send + Sync {
    /// The workspace's changes against `query.base` as the symbols they touch and their
    /// callers. A base Git cannot resolve is
    /// [`DomainError::InvalidArgument`](crate::error::DomainError::InvalidArgument).
    fn change_impact(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ImpactQuery,
    ) -> GraphResult<ChangeImpact>;

    fn architecture(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: ArchitectureQuery,
    ) -> GraphResult<Architecture>;

    fn fan(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: FanQuery,
    ) -> GraphResult<Vec<Ranked>>;

    fn unreferenced(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: UnreferencedQuery,
    ) -> GraphResult<Page<Symbol>>;
}
