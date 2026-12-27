//! A [`GraphProvider`] that answers from the stored index: the facts the indexer extracted,
//! looked up through [`SymbolIndex`] for exactly the files of one revision.
//!
//! Symbol search, file outlines, coverage reports, neighbors and traces are served; neighbors
//! and traces are in [`crate::edges`], and a symbol's source, text search and ranked search in
//! [`crate::reads`]. No operation is refused yet.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub use crate::reads::ReadLimits;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::analysis::{
    Architecture, ArchitectureQuery, ArchitectureRules, ChangeImpact, ChangeSet, FanQuery,
    GraphAnalysis, ImpactQuery, Ranked, UnreferencedQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest, Provenance, ProviderInfo,
};
use crosscut_contracts::graph::{
    CoverageReport, DefinitionFact, GraphProvider, GraphResult, NeighborQuery, Neighbors,
    RankQuery, RankedSymbol, Sources, Symbol, SymbolHandle, SymbolKind, SymbolQuery, SymbolRef,
    TextMatch, TextQuery, TraceQuery, Traces, UnsupportedFiles,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    DefinitionHit, FactStore, GapFile, GapKind, HitCursor, NameMatch, PAGE_LIMIT, SymbolIndex,
};

use crate::analysis::Models;
use crate::links::LinkedIndex;

/// Most files an answer lists as gaps. More are summed up in one gap that says so.
pub const LISTED_GAPS: u32 = 3;

/// Most entries a coverage report reads to find the files no language owns.
const SCANNED_FILES: usize = 100_000;

/// The first word of an outline's cursor token, a coverage report's and a neighbors call's. A
/// search token is bare hex, so no operation's cursor is ever read as another's.
const OUTLINE_TOKEN: &str = "outline.";
const GAPS_TOKEN: &str = "gaps.";
pub(crate) const EDGES_TOKEN: &str = "edges.";

pub(crate) fn foreign_cursor() -> DomainError {
    DomainError::InvalidArgument("the cursor was not issued by this operation".into())
}

/// The token of `page`'s cursor, which must name the revision being read.
pub(crate) fn token_of(
    page: &PageRequest,
    revision: WorkspaceRevision,
) -> Result<Option<&str>, DomainError> {
    match &page.after {
        None => Ok(None),
        Some(cursor) if cursor.revision != revision => Err(DomainError::InvalidArgument(
            "the cursor names another revision than the one being read".into(),
        )),
        Some(cursor) => Ok(Some(&cursor.token)),
    }
}

/// Answers from the stored index.
pub struct StoredGraph {
    pub(crate) symbols: Arc<dyn SymbolIndex>,
    /// The facts a whole-view analysis reads in batches.
    pub(crate) facts: Arc<dyn FactStore>,
    /// Each plugin's packages and entry points.
    pub(crate) architecture: HashMap<LanguageId, ArchitectureRules>,
    pub(crate) models: Models,
    provider: ProviderInfo,
    /// The languages whose rules say a type implements an interface by having its methods
    /// ([`StructuralRules::implements_by_method_set`]).
    ///
    /// [`StructuralRules::implements_by_method_set`]: crosscut_contracts::graph::StructuralRules::implements_by_method_set
    pub(crate) method_sets: HashSet<LanguageId>,
    /// The languages whose references name definitions of any language
    /// ([`StructuralRules::references_any_language`]), and every language with rules, in order.
    ///
    /// [`StructuralRules::references_any_language`]: crosscut_contracts::graph::StructuralRules::references_any_language
    pub(crate) any_language: HashSet<LanguageId>,
    /// Each language's types that are taken for one another ([`ParameterRules::alike`]).
    ///
    /// [`ParameterRules::alike`]: crosscut_contracts::graph::ParameterRules::alike
    pub(crate) alike: HashMap<LanguageId, HashSet<String>>,
    pub(crate) languages: Vec<LanguageId>,
    /// Each language's [`StructuralRules::type_prefixes`].
    ///
    /// [`StructuralRules::type_prefixes`]: crosscut_contracts::graph::StructuralRules::type_prefixes
    pub(crate) type_prefixes: Vec<(LanguageId, String)>,
    /// Every plugin, to tell a file no language owns from one with no rules.
    plugins: Vec<Arc<dyn LanguagePlugin>>,
    /// How much one page of a graph read may read.
    pub(crate) limits: ReadLimits,
}

impl StoredGraph {
    /// `provider` names what extracted the facts, for every answer's provenance. `plugins`
    /// are those whose rules extracted them, for how each language's edges are read.
    pub fn new(
        symbols: Arc<dyn SymbolIndex>,
        facts: Arc<dyn FactStore>,
        provider: ProviderInfo,
        plugins: &[Arc<dyn LanguagePlugin>],
    ) -> Self {
        let method_sets = plugins
            .iter()
            .filter(|plugin| {
                plugin
                    .structural_rules()
                    .iter()
                    .any(|rules| rules.implements_by_method_set)
            })
            .map(|plugin| plugin.id())
            .collect();
        let any_language = plugins
            .iter()
            .filter(|plugin| {
                plugin
                    .structural_rules()
                    .iter()
                    .any(|rules| rules.references_any_language)
            })
            .map(|plugin| plugin.id())
            .collect();
        let alike = plugins
            .iter()
            .map(|plugin| {
                let rules = plugin.structural_rules().into_iter();
                let names = rules.flat_map(|rules| rules.parameters.alike).collect();
                (plugin.id(), names)
            })
            .collect();
        let mut type_prefixes = Vec::new();
        for plugin in plugins {
            for rules in plugin.structural_rules() {
                let own = rules.type_prefixes.into_iter();
                type_prefixes.extend(own.map(|prefix| (plugin.id(), prefix)));
            }
        }
        let mut languages: Vec<LanguageId> = plugins
            .iter()
            .filter(|plugin| !plugin.structural_rules().is_empty())
            .map(|plugin| plugin.id())
            .collect();
        languages.sort();
        languages.dedup();
        let architecture = plugins
            .iter()
            .map(|plugin| (plugin.id(), plugin.architecture()))
            .collect();
        Self {
            symbols,
            facts,
            architecture,
            models: Models::default(),
            provider,
            method_sets,
            any_language,
            alike,
            languages,
            type_prefixes,
            plugins: plugins.to_vec(),
            limits: ReadLimits::default(),
        }
    }

    /// The same graph with other bounds on what one page of a graph read reads.
    pub fn with_read_limits(mut self, limits: ReadLimits) -> Self {
        self.limits = limits;
        self
    }

    pub(crate) fn answer<T>(
        &self,
        revision: WorkspaceRevision,
        coverage: Coverage,
        value: T,
    ) -> Answer<T> {
        Answer {
            revision,
            provenance: Provenance {
                provider: self.provider.clone(),
                project: None,
            },
            coverage,
            value,
        }
    }

    /// The types `query` finds under each prefix of its language
    /// ([`StructuralRules::type_prefixes`]), what defines one before what only declares it, and
    /// whether those are all.
    ///
    /// [`StructuralRules::type_prefixes`]: crosscut_contracts::graph::StructuralRules::type_prefixes
    fn prefixed(
        &self,
        cx: &RequestContext,
        index: &LinkedIndex<'_>,
        revision: WorkspaceRevision,
        query: &SymbolQuery,
    ) -> Result<(Vec<DefinitionHit>, bool), DomainError> {
        let mut kinds = vec![SymbolKind::Type, SymbolKind::Interface];
        kinds.retain(|kind| query.kinds.is_empty() || query.kinds.contains(kind));
        let (mut found, mut all) = (Vec::new(), true);
        if kinds.is_empty() {
            return Ok((found, all));
        }
        for (language, prefix) in &self.type_prefixes {
            let name = match &query.name {
                NameMatch::Exact(name) => NameMatch::Exact(format!("{prefix}{name}")),
                NameMatch::Prefix(name) => NameMatch::Prefix(format!("{prefix}{name}")),
            };
            let under = query.under.as_ref();
            let page = index.definitions(cx, revision, &name, &kinds, under, None, PAGE_LIMIT)?;
            all &= page.next.is_none();
            let own = page.hits.into_iter();
            found.extend(own.filter(|hit| hit.language == *language));
        }
        found.sort_by_key(|hit| hit.definition.signature.declares);
        Ok((found, all))
    }

    fn search(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        query: &SymbolQuery,
    ) -> GraphResult<Page<Symbol>> {
        let revision = snapshot.revision();
        let after = match token_of(&query.page, revision)? {
            None => None,
            Some(token) => Some(HitCursor(hex::decode(token).map_err(|_| foreign_cursor())?)),
        };
        let limit = query.page.limit.clamp(1, PAGE_LIMIT);
        let index = LinkedIndex::new(&*self.symbols, snapshot.links());
        let mut page = index.definitions(
            cx,
            revision,
            &query.name,
            &query.kinds,
            query.under.as_ref(),
            after.as_ref(),
            limit,
        )?;
        let mut cut = None;
        let is_type = |kind: &SymbolKind| matches!(kind, SymbolKind::Type | SymbolKind::Interface);
        if after.is_none()
            && page.next.is_none()
            && !page.hits.iter().any(|hit| is_type(&hit.definition.kind))
        {
            // Types under the name their convention gives them, after what has the name itself.
            let (found, all) = self.prefixed(cx, &index, revision, query)?;
            let room = (limit as usize).saturating_sub(page.hits.len());
            if !all || found.len() > room {
                cut = Some(found.first().map_or(String::new(), |hit| {
                    format!(
                        "more types are found by a prefix of the name than are listed; search \
                         for one as it is written, such as `{}`",
                        hit.definition.name
                    )
                }));
            }
            page.hits.extend(found.into_iter().take(room));
        }
        let items = page
            .hits
            .into_iter()
            .map(|hit| symbol_of_hit(revision, hit))
            .collect();
        let next = page.next.map(|next| Cursor {
            revision,
            token: hex::encode(next.0),
        });
        let mut coverage = self.coverage_of(cx, snapshot, query.under.as_ref())?;
        if let Some(detail) = cut {
            let gap = CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail,
            };
            match &mut coverage {
                Coverage::Complete => coverage = Coverage::Partial(vec![gap]),
                Coverage::Partial(gaps) => gaps.push(gap),
            }
        }
        Ok(self.answer(revision, coverage, Page { items, next }))
    }

    /// One keyed read of the file's entry and facts, then a page of its definitions. The
    /// cursor holds the file's content and the position to continue at, so it is refused for
    /// any other bytes.
    fn outline(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        path: WorkspacePath,
        page: &PageRequest,
    ) -> GraphResult<Page<Symbol>> {
        let revision = snapshot.revision();
        let after = token_of(page, revision)?;
        let index = LinkedIndex::new(&*self.symbols, snapshot.links());
        let Some((entry, facts)) = index.file_facts(cx, revision, &path)? else {
            return Err(DomainError::InvalidArgument(format!(
                "`{}` is not a file of the workspace's revision {}",
                path.as_str(),
                revision.sequence
            )));
        };
        let start = match after {
            None => 0,
            Some(token) => {
                let content = hex::encode(entry.content.0);
                token
                    .strip_prefix(OUTLINE_TOKEN)
                    .and_then(|rest| rest.strip_prefix(content.as_str()))
                    .and_then(|rest| rest.strip_prefix('.'))
                    .and_then(|index| index.parse::<usize>().ok())
                    .ok_or_else(foreign_cursor)?
            }
        };
        let (Some(profile), Some(facts)) = (&entry.extraction, &facts) else {
            // Nothing to outline: say why, rather than answer an empty outline as complete.
            let gap = match &entry.extraction {
                None => CoverageGap {
                    reason: GapReason::Other,
                    path: Some(path),
                    detail: "no structural rules index this file, so its declarations are not \
                             known"
                        .into(),
                },
                Some(_) => gap_of(GapFile {
                    file: entry,
                    kind: GapKind::NotIndexed,
                }),
            };
            let empty = Page {
                items: Vec::new(),
                next: None,
            };
            return Ok(self.answer(revision, Coverage::Partial(vec![gap]), empty));
        };
        let limit = page.limit.clamp(1, PAGE_LIMIT) as usize;
        let definitions = &facts.definitions;
        let start = start.min(definitions.len());
        let end = definitions.len().min(start.saturating_add(limit));
        let mut chains = facts.containers();
        let items = definitions[start..end]
            .iter()
            .zip(chains.drain(start..end))
            .map(|(definition, containers)| {
                symbol_of_fact(
                    revision,
                    path.clone(),
                    profile.language.clone(),
                    definition,
                    containers,
                )
            })
            .collect();
        let next = (end < definitions.len()).then(|| Cursor {
            revision,
            token: format!("{OUTLINE_TOKEN}{}.{end}", hex::encode(entry.content.0)),
        });
        let coverage = if facts.error_ranges.is_empty() {
            Coverage::Complete
        } else {
            Coverage::Partial(vec![gap_of(GapFile {
                file: entry,
                kind: GapKind::ParseErrors,
            })])
        };
        Ok(self.answer(revision, coverage, Page { items, next }))
    }

    /// The store's totals and one page of its gaps beneath `under`. The cursor holds the
    /// path of the page's last gap.
    fn report(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        under: Option<&WorkspacePath>,
        page: &PageRequest,
    ) -> GraphResult<CoverageReport> {
        let revision = snapshot.revision();
        let after = match token_of(page, revision)? {
            None => None,
            Some(token) => Some(
                token
                    .strip_prefix(GAPS_TOKEN)
                    .and_then(|path| hex::decode(path).ok())
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .and_then(|path| WorkspacePath::new(&path).ok())
                    .ok_or_else(foreign_cursor)?,
            ),
        };
        // One gap more than the page is read, within the store's bound, to learn whether
        // there is a next page.
        let limit = page.limit.clamp(1, PAGE_LIMIT - 1);
        let counts = self.symbols.counts(cx, revision)?;
        let mut found = self
            .symbols
            .gaps(cx, revision, under, after.as_ref(), limit + 1)?;
        let next = if found.len() > limit as usize {
            found.truncate(limit as usize);
            found.last().map(|last| Cursor {
                revision,
                token: format!(
                    "{GAPS_TOKEN}{}",
                    hex::encode(last.file.path.as_str().as_bytes())
                ),
            })
        } else {
            None
        };
        let mut report = CoverageReport {
            files: counts.files,
            files_indexed: counts.indexed,
            files_with_parse_errors: counts.with_parse_errors,
            gaps: Page {
                items: found.into_iter().map(gap_of).collect(),
                next,
            },
            unsupported: Vec::new(),
            unsupported_scan_cut: false,
        };
        // The files no language owns are not in the store's gap list, which holds the files
        // rules apply to; they are listed by extension on a report's first page.
        let (unsupported, unsupported_scan_cut) = if page.after.is_none() {
            self.unsupported_under(cx, snapshot, under)?
        } else {
            (Vec::new(), false)
        };
        report.unsupported = unsupported;
        report.unsupported_scan_cut = unsupported_scan_cut;
        Ok(self.answer(revision, Coverage::Complete, report))
    }

    /// The files beneath `under` that no plugin owns, counted by extension, and whether the
    /// scan stopped at [`SCANNED_FILES`] entries of the view.
    fn unsupported_under(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        under: Option<&WorkspacePath>,
    ) -> Result<(Vec<UnsupportedFiles>, bool), DomainError> {
        let mut unowned = Vec::new();
        let mut after: Option<WorkspacePath> = None;
        let mut scanned = 0usize;
        let mut cut = false;
        loop {
            cx.check()?;
            let page = snapshot
                .entries(cx, under, after.as_ref(), PAGE_LIMIT)
                .map_err(crate::semantic::snapshot_error)?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            scanned += page.len();
            let full = page.len() == PAGE_LIMIT as usize;
            for entry in page {
                if entry.extraction.is_none()
                    && crate::unsupported::unowned(&self.plugins, &entry.path)
                {
                    unowned.push(entry.path);
                }
            }
            if !full {
                break;
            }
            if scanned >= SCANNED_FILES {
                cut = true;
                break;
            }
        }
        Ok((crate::unsupported::summary(&unowned), cut))
    }

    /// The files beneath `under` a lookup may have missed: one page of the store's gap list,
    /// one seek when there are none.
    pub(crate) fn coverage_of(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        under: Option<&WorkspacePath>,
    ) -> Result<Coverage, DomainError> {
        let found = LinkedIndex::new(&*self.symbols, snapshot.links()).gaps(
            cx,
            snapshot.revision(),
            under,
            None,
            LISTED_GAPS + 1,
        )?;
        if found.is_empty() {
            return Ok(Coverage::Complete);
        }
        let more = found.len() > LISTED_GAPS as usize;
        let mut gaps: Vec<CoverageGap> = found
            .into_iter()
            .take(LISTED_GAPS as usize)
            .map(gap_of)
            .collect();
        if more {
            gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail: format!(
                    "more than {LISTED_GAPS} files may be missing symbols; graph.index_coverage \
                     lists them"
                ),
            });
        }
        Ok(Coverage::Partial(gaps))
    }
}

pub(crate) fn symbol_of_hit(revision: WorkspaceRevision, hit: DefinitionHit) -> Symbol {
    symbol_of_fact(
        revision,
        hit.path,
        hit.language,
        &hit.definition,
        hit.containers,
    )
}

/// The symbol a definition of the file at `path` is, inside `containers`.
pub(crate) fn symbol_of_fact(
    revision: WorkspaceRevision,
    path: WorkspacePath,
    language: LanguageId,
    definition: &DefinitionFact,
    containers: Vec<String>,
) -> Symbol {
    Symbol {
        handle: SymbolHandle {
            revision,
            path,
            name_range: definition.name_range,
            qualified_name: SymbolHandle::qualify(&containers, &definition.name),
        },
        name: definition.name.clone(),
        containers,
        kind: definition.kind.clone(),
        language,
        body: definition.body_range,
        name_line: definition.name_line,
        body_lines: definition.body_lines,
        signature: Box::new(definition.signature.clone()),
    }
}

pub(crate) fn gap_of(gap: GapFile) -> CoverageGap {
    let (reason, detail) = match gap.kind {
        GapKind::ParseErrors => (
            GapReason::ParseError,
            "the parser could not read part of the file, so definitions there may be missing",
        ),
        GapKind::NotIndexed => (
            GapReason::BackendLoading,
            "the file is not indexed yet, or its facts could not be extracted",
        ),
    };
    CoverageGap {
        reason,
        path: Some(gap.file.path),
        detail: detail.to_owned(),
    }
}

impl GraphProvider for StoredGraph {
    fn search_symbols<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: SymbolQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>> {
        Box::pin(async move { self.search(cx, &*snapshot, &query) })
    }

    fn file_outline<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        path: WorkspacePath,
        page: PageRequest,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>> {
        Box::pin(async move { self.outline(cx, &*snapshot, path, &page) })
    }

    fn neighbors<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: NeighborQuery,
    ) -> BoxFuture<'a, GraphResult<Neighbors>> {
        Box::pin(async move { crate::edges::neighbors(self, cx, &*snapshot, &query) })
    }

    fn trace_paths<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: TraceQuery,
    ) -> BoxFuture<'a, GraphResult<Traces>> {
        Box::pin(async move { crate::edges::trace(self, cx, &*snapshot, &query) })
    }

    fn coverage<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        under: Option<WorkspacePath>,
        gaps: PageRequest,
    ) -> BoxFuture<'a, GraphResult<CoverageReport>> {
        Box::pin(async move { self.report(cx, &*snapshot, under.as_ref(), &gaps) })
    }

    fn symbol_source<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        symbol: SymbolRef,
        full: bool,
    ) -> BoxFuture<'a, GraphResult<Sources>> {
        Box::pin(async move { crate::reads::symbol_source(self, cx, &*snapshot, &symbol, full) })
    }

    fn search_text<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: TextQuery,
    ) -> BoxFuture<'a, GraphResult<Page<TextMatch>>> {
        Box::pin(async move { crate::reads::search_text(self, cx, &*snapshot, &query) })
    }

    fn rank_symbols<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: RankQuery,
    ) -> BoxFuture<'a, GraphResult<Page<RankedSymbol>>> {
        Box::pin(async move { crate::reads::rank_symbols(self, cx, &*snapshot, &query) })
    }
}

impl GraphAnalysis for StoredGraph {
    fn change_impact<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        changes: ChangeSet,
        query: ImpactQuery,
    ) -> BoxFuture<'a, GraphResult<ChangeImpact>> {
        Box::pin(async move { StoredGraph::change_impact(self, cx, &*snapshot, changes, &query) })
    }

    fn architecture<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: ArchitectureQuery,
    ) -> BoxFuture<'a, GraphResult<Architecture>> {
        Box::pin(async move { StoredGraph::architecture(self, cx, &*snapshot, &query) })
    }

    fn fan<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: FanQuery,
    ) -> BoxFuture<'a, GraphResult<Vec<Ranked>>> {
        Box::pin(async move { StoredGraph::fan(self, cx, &*snapshot, &query) })
    }

    fn unreferenced<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: UnreferencedQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>> {
        Box::pin(async move { StoredGraph::unreferenced(self, cx, &*snapshot, &query) })
    }
}
