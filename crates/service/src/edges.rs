//! Neighbors and traces over the stored index, for [`StoredGraph`].
//!
//! Edges are matched by name, as the stored facts allow. A reference's candidates are the
//! definitions of its name in the view, in the referring file's language; each is its own
//! [`Confidence::Inferred`] edge carrying how many there are, so two same-named definitions
//! give two candidates, never one confident edge. Containment is read from the parse itself,
//! so a [`EdgeKind::Contains`] edge is [`Confidence::Resolved`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Confidence, Coverage, CoverageGap, Cursor, GapReason, Page};
use crosscut_contracts::graph::{
    Direction, Edge, EdgeKind, EdgeTarget, FileFacts, GraphResult, NeighborQuery, Symbol,
    SymbolHandle, TraceQuery,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{SourceLocation, WorkspacePath};
use crosscut_contracts::store::{BATCH_LIMIT, HitCursor, PAGE_LIMIT, SymbolIndex};

use crate::graph::{
    EDGES_TOKEN, StoredGraph, containers_of, foreign_cursor, symbol_of_hit, token_of,
};

/// Most definitions of one name an edge counts as its candidates. A name with more makes the
/// answer partial.
pub const CANDIDATES: u32 = 8;

/// Most symbols one trace expands. A trace that would expand more is partial.
pub const TRACE_SYMBOLS: usize = 512;

/// Most unfinished paths one trace keeps at once. A trace that would keep more is partial.
pub const TRACE_PATHS: usize = 4096;

/// Names per [`SymbolIndex::definitions_named`] call. Each asks for one candidate past
/// [`CANDIDATES`], to tell a full list from a cut one, within [`BATCH_LIMIT`] rows.
const NAMES_PER_LOOKUP: usize = BATCH_LIMIT / (CANDIDATES as usize + 1);

/// One page of [`NeighborQuery`]'s edges. `limit` counts sites: an ambiguous site gives one
/// edge per candidate.
pub(crate) fn neighbors(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &NeighborQuery,
) -> GraphResult<Page<Edge>> {
    let view = View::new(&*graph.symbols, cx, snapshot.revision());
    let token = token_of(&query.page, view.revision)?;
    let at = view.locate(&query.symbol)?;
    let limit = query.page.limit.clamp(1, PAGE_LIMIT) as usize;
    let mut gaps = Gaps::default();
    // A cursor names its operation, direction and symbol, so one of another call is refused
    // rather than read as a position among other edges.
    let mark = format!(
        "{EDGES_TOKEN}{}{}.",
        match query.direction {
            Direction::Incoming => 'i',
            Direction::Outgoing => 'o',
        },
        at.symbol.handle.name_range.start
    );
    let position = match token {
        None => None,
        Some(token) => Some(
            token
                .strip_prefix(mark.as_str())
                .ok_or_else(foreign_cursor)?,
        ),
    };
    let wanted = |kind: EdgeKind| query.kinds.is_empty() || query.kinds.contains(&kind);
    let (items, next) = match query.direction {
        Direction::Outgoing => {
            let from = match position {
                None => 0,
                Some(position) => position.parse().map_err(|_| foreign_cursor())?,
            };
            let (items, next) = view.outgoing(&at, &wanted, from, limit, &mut gaps)?;
            (items, next.map(|next| next.to_string()))
        }
        Direction::Incoming => {
            // `None`: the first page. `Some(None)`: the references from their start.
            let after = match position {
                None => None,
                Some("") => Some(None),
                Some(position) => Some(Some(HitCursor(
                    hex::decode(position).map_err(|_| foreign_cursor())?,
                ))),
            };
            let (items, next) =
                view.incoming(&at, &query.kinds, &wanted, after, limit, &mut gaps)?;
            let next =
                next.map(|after| after.map(|after| hex::encode(after.0)).unwrap_or_default());
            (items, next)
        }
    };
    let next = next.map(|position| Cursor {
        revision: view.revision,
        token: format!("{mark}{position}"),
    });
    answer(graph, cx, snapshot, gaps, Page { items, next })
}

/// An answer at the snapshot's revision: the store's gaps for the whole view, since an edge
/// may come from any file, then the operation's own.
fn answer<T>(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    gaps: Gaps,
    value: T,
) -> GraphResult<T> {
    let mut coverage = graph.coverage_of(cx, snapshot, None)?;
    if !gaps.0.is_empty() {
        match &mut coverage {
            Coverage::Complete => coverage = Coverage::Partial(gaps.0),
            Coverage::Partial(found) => found.extend(gaps.0),
        }
    }
    Ok(graph.answer(snapshot.revision(), coverage, value))
}

/// [`TraceQuery`]'s paths, breadth first so shorter paths come first. A path visits a symbol
/// at most once. Whatever a bound leaves unexplored makes the answer partial.
pub(crate) fn trace(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &TraceQuery,
) -> GraphResult<Vec<Vec<Edge>>> {
    let view = View::new(&*graph.symbols, cx, snapshot.revision());
    let start = view.locate(&query.from)?.symbol.handle;
    let goal = view.locate(&query.to)?.symbol.handle;
    let max_depth = query.max_depth.max(1) as usize;
    let max_paths = query.max_paths.max(1) as usize;
    let mut walk = Walk {
        view: &view,
        expanded: HashMap::new(),
        cut: None,
        gaps: Gaps::default(),
    };
    let mut found: Vec<Vec<Edge>> = Vec::new();
    let mut frontier: Vec<Vec<Edge>> = vec![Vec::new()];
    'depth: for depth in 1..=max_depth {
        let mut longer_paths = Vec::new();
        for path in frontier {
            let last = path
                .last()
                .and_then(target)
                .unwrap_or_else(|| start.clone());
            let Some(edges) = walk.edges_of(&last)? else {
                break 'depth;
            };
            for edge in edges.iter() {
                let next = target(edge).expect("a trace keeps only edges to symbols");
                if next == start || path.iter().any(|step| target(step).as_ref() == Some(&next)) {
                    continue;
                }
                if next == goal {
                    if found.len() == max_paths {
                        walk.stop(format!("the trace stopped at max_paths, {max_paths} paths"));
                        break 'depth;
                    }
                    let mut done = path.clone();
                    done.push(edge.clone());
                    found.push(done);
                } else if depth == max_depth {
                    // Cut only if the path could have gone on.
                    if walk.edges_of(&next)?.is_none_or(|more| !more.is_empty()) {
                        walk.stop(format!("the trace stopped at max_depth, {max_depth} edges"));
                    }
                } else if longer_paths.len() >= TRACE_PATHS {
                    walk.stop(format!(
                        "the trace stopped at {TRACE_PATHS} unfinished paths"
                    ));
                    break 'depth;
                } else {
                    let mut longer = path.clone();
                    longer.push(edge.clone());
                    longer_paths.push(longer);
                }
            }
        }
        frontier = longer_paths;
        if frontier.is_empty() {
            break;
        }
    }
    let Walk { cut, mut gaps, .. } = walk;
    if let Some(detail) = cut {
        gaps.push(GapReason::LimitReached, detail);
    }
    answer(graph, cx, snapshot, gaps, found)
}

fn target(edge: &Edge) -> Option<SymbolHandle> {
    match &edge.to {
        EdgeTarget::Symbol(symbol) => Some(symbol.handle.clone()),
        EdgeTarget::Unresolved(_) => None,
    }
}

/// A trace's expansions, each symbol's edges read once.
struct Walk<'v, 'a> {
    view: &'v View<'a>,
    expanded: HashMap<SymbolHandle, Rc<Vec<Edge>>>,
    /// Why the trace is partial, the first bound it met.
    cut: Option<String>,
    gaps: Gaps,
}

impl Walk<'_, '_> {
    fn stop(&mut self, why: String) {
        self.cut.get_or_insert(why);
    }

    /// The edges a trace follows out of `symbol`, or `None` once the trace has expanded as
    /// many symbols as it may.
    fn edges_of(&mut self, symbol: &SymbolHandle) -> Result<Option<Rc<Vec<Edge>>>, DomainError> {
        if let Some(edges) = self.expanded.get(symbol) {
            return Ok(Some(edges.clone()));
        }
        if self.expanded.len() >= TRACE_SYMBOLS {
            self.stop(format!(
                "the trace stopped after expanding {TRACE_SYMBOLS} symbols"
            ));
            return Ok(None);
        }
        self.view.cx.check()?;
        let at = self.view.locate(symbol)?;
        let limit = PAGE_LIMIT as usize;
        let followed = |kind: EdgeKind| kind != EdgeKind::Contains;
        let (edges, more) = self
            .view
            .outgoing(&at, &followed, 0, limit, &mut self.gaps)?;
        if more.is_some() {
            self.stop(format!(
                "`{}` has more than {limit} outgoing sites; the trace followed the first {limit}",
                symbol.qualified_name
            ));
        }
        // A path is a sequence of symbols: of several sites reaching one symbol, the first.
        let mut reached = HashSet::new();
        let edges: Rc<Vec<Edge>> = Rc::new(
            edges
                .into_iter()
                .filter(|edge| target(edge).is_some_and(|to| reached.insert(to)))
                .collect(),
        );
        self.expanded.insert(symbol.clone(), edges.clone());
        Ok(Some(edges))
    }
}

/// An operation's own gaps, each detail once.
#[derive(Default)]
struct Gaps(Vec<CoverageGap>);

impl Gaps {
    fn push(&mut self, reason: GapReason, detail: String) {
        if !self.0.iter().any(|gap| gap.detail == detail) {
            self.0.push(CoverageGap {
                reason,
                path: None,
                detail,
            });
        }
    }
}

/// A file of the view whose facts are stored.
struct File {
    language: LanguageId,
    facts: Arc<FileFacts>,
}

/// A definition of the view, with its file's facts.
struct Located {
    file: Rc<File>,
    index: u32,
    symbol: Symbol,
}

/// The files of one revision, each read from the store at most once per call.
struct View<'a> {
    symbols: &'a dyn SymbolIndex,
    cx: &'a RequestContext,
    revision: WorkspaceRevision,
    files: RefCell<HashMap<WorkspacePath, Option<Rc<File>>>>,
}

/// One outgoing site of a definition, in file order: a definition it contains, or a
/// reference directly inside it.
#[derive(Clone, Copy)]
enum Site {
    Child(u32),
    Reference(u32),
}

impl<'a> View<'a> {
    fn new(
        symbols: &'a dyn SymbolIndex,
        cx: &'a RequestContext,
        revision: WorkspaceRevision,
    ) -> Self {
        Self {
            symbols,
            cx,
            revision,
            files: RefCell::new(HashMap::new()),
        }
    }

    fn file(&self, path: &WorkspacePath) -> Result<Option<Rc<File>>, DomainError> {
        if let Some(file) = self.files.borrow().get(path) {
            return Ok(file.clone());
        }
        let file = match self.symbols.file_facts(self.cx, self.revision, path)? {
            Some((entry, Some(facts))) => entry.extraction.map(|profile| {
                Rc::new(File {
                    language: profile.language,
                    facts,
                })
            }),
            _ => None,
        };
        self.files.borrow_mut().insert(path.clone(), file.clone());
        Ok(file)
    }

    /// The definition at `index` of `file`, which is at `path`.
    fn symbol(&self, path: &WorkspacePath, file: &File, index: u32) -> Symbol {
        let definitions = &file.facts.definitions;
        let definition = &definitions[index as usize];
        let containers = containers_of(definitions, definition);
        Symbol {
            handle: SymbolHandle {
                revision: self.revision,
                path: path.clone(),
                name_range: definition.name_range,
                qualified_name: SymbolHandle::qualify(&containers, &definition.name),
            },
            name: definition.name.clone(),
            containers,
            kind: definition.kind.clone(),
            language: file.language.clone(),
            body: definition.body_range,
            name_line: definition.name_line,
            body_lines: definition.body_lines,
        }
    }

    /// The definition `handle` names at this revision: in the same file, with the same
    /// qualified name, the one at the same range, else the only one. The registry has checked
    /// that the handle is of this workspace.
    fn locate(&self, handle: &SymbolHandle) -> Result<Located, DomainError> {
        let refused = |why: &str| {
            DomainError::InvalidArgument(format!(
                "`{}` in {} {why} at revision {}; search for it again",
                handle.qualified_name,
                handle.path.as_str(),
                self.revision.sequence
            ))
        };
        let file = self
            .file(&handle.path)?
            .ok_or_else(|| refused("is not defined"))?;
        let mut same: Vec<Symbol> = Vec::new();
        let mut indices = Vec::new();
        for (index, definition) in file.facts.definitions.iter().enumerate() {
            if !handle.qualified_name.ends_with(definition.name.as_str()) {
                continue;
            }
            let symbol = self.symbol(&handle.path, &file, index as u32);
            if symbol.handle.qualified_name == handle.qualified_name {
                same.push(symbol);
                indices.push(index as u32);
            }
        }
        let chosen = same
            .iter()
            .position(|symbol| symbol.handle.name_range == handle.name_range)
            .or(if same.len() == 1 { Some(0) } else { None });
        match chosen {
            Some(at) => Ok(Located {
                file,
                index: indices[at],
                symbol: same.swap_remove(at),
            }),
            None if same.is_empty() => Err(refused("is not defined")),
            None => Err(refused("names several definitions that moved")),
        }
    }

    /// Same-language definitions of each name, at most [`CANDIDATES`] each. A name with
    /// more adds a gap.
    fn candidates(
        &self,
        names: Vec<String>,
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<HashMap<String, Vec<Symbol>>, DomainError> {
        let mut found = HashMap::new();
        for chunk in names.chunks(NAMES_PER_LOOKUP) {
            let lists =
                self.symbols
                    .definitions_named(self.cx, self.revision, chunk, CANDIDATES + 1)?;
            for (name, hits) in chunk.iter().zip(lists) {
                if hits.len() > CANDIDATES as usize {
                    gaps.push(
                        GapReason::LimitReached,
                        format!(
                            "`{name}` has more than {CANDIDATES} definitions; its edges list \
                             at most {CANDIDATES} candidates"
                        ),
                    );
                }
                let symbols: Vec<Symbol> = hits
                    .into_iter()
                    .filter(|hit| &hit.language == language)
                    .take(CANDIDATES as usize)
                    .map(|hit| symbol_of_hit(self.revision, hit))
                    .collect();
                found.insert(name.clone(), symbols);
            }
        }
        Ok(found)
    }

    /// From the `from`th outgoing site of `at` that `wanted` keeps, at most `limit` sites,
    /// and the position after them when more are left.
    fn outgoing(
        &self,
        at: &Located,
        wanted: &dyn Fn(EdgeKind) -> bool,
        from: usize,
        limit: usize,
        gaps: &mut Gaps,
    ) -> Result<(Vec<Edge>, Option<usize>), DomainError> {
        let facts = &at.file.facts;
        let me = Some(at.index);
        let mut sites: Vec<Site> = Vec::new();
        if wanted(EdgeKind::Contains) {
            sites.extend(
                facts
                    .definitions
                    .iter()
                    .enumerate()
                    .filter(|(_, definition)| definition.container == me)
                    .map(|(index, _)| Site::Child(index as u32)),
            );
        }
        sites.extend(
            facts
                .references
                .iter()
                .enumerate()
                .filter(|(_, reference)| reference.enclosing == me && wanted(reference.kind))
                .map(|(index, _)| Site::Reference(index as u32)),
        );
        let page: Vec<Site> = sites.iter().skip(from).take(limit).copied().collect();
        let next = (from + limit < sites.len()).then_some(from + limit);
        let mut names: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for site in &page {
            if let Site::Reference(index) = site {
                let name = &facts.references[*index as usize].name;
                if seen.insert(name) {
                    names.push(name.clone());
                }
            }
        }
        let candidates = self.candidates(names, &at.file.language, gaps)?;
        let path = &at.symbol.handle.path;
        let mut edges = Vec::new();
        for site in page {
            match site {
                Site::Child(index) => {
                    let child = self.symbol(path, &at.file, index);
                    edges.push(Edge {
                        from: Some(at.symbol.clone()),
                        site: SourceLocation {
                            path: path.clone(),
                            range: child.handle.name_range,
                        },
                        to: EdgeTarget::Symbol(child),
                        kind: EdgeKind::Contains,
                        confidence: Confidence::Resolved,
                        candidates: 1,
                    });
                }
                Site::Reference(index) => {
                    let reference = &facts.references[index as usize];
                    let site = SourceLocation {
                        path: path.clone(),
                        range: reference.range,
                    };
                    let found = &candidates[&reference.name];
                    if found.is_empty() {
                        edges.push(Edge {
                            from: Some(at.symbol.clone()),
                            to: EdgeTarget::Unresolved(reference.name.clone()),
                            kind: reference.kind,
                            confidence: Confidence::Inferred,
                            candidates: 0,
                            site: site.clone(),
                        });
                    }
                    for candidate in found {
                        edges.push(Edge {
                            from: Some(at.symbol.clone()),
                            to: EdgeTarget::Symbol(candidate.clone()),
                            kind: reference.kind,
                            confidence: Confidence::Inferred,
                            candidates: found.len() as u32,
                            site: site.clone(),
                        });
                    }
                }
            }
        }
        Ok((edges, next))
    }

    /// At most `limit` incoming sites of `at`: on the first page (`after` of `None`) the
    /// definition containing it, then the same-language references to its name, from
    /// `after`. Returns where the references continue, if they do.
    fn incoming(
        &self,
        at: &Located,
        kinds: &[EdgeKind],
        wanted: &dyn Fn(EdgeKind) -> bool,
        after: Option<Option<HitCursor>>,
        limit: usize,
        gaps: &mut Gaps,
    ) -> Result<(Vec<Edge>, Option<Option<HitCursor>>), DomainError> {
        let mut edges = Vec::new();
        let path = &at.symbol.handle.path;
        let me = &at.file.facts.definitions[at.index as usize];
        if after.is_none()
            && wanted(EdgeKind::Contains)
            && let Some(container) = me.container
        {
            edges.push(Edge {
                from: Some(self.symbol(path, &at.file, container)),
                to: EdgeTarget::Symbol(at.symbol.clone()),
                kind: EdgeKind::Contains,
                confidence: Confidence::Resolved,
                candidates: 1,
                site: SourceLocation {
                    path: path.clone(),
                    range: me.name_range,
                },
            });
        }
        // Empty kinds mean every kind to the store, so only containment asked for reads none.
        let referring: Vec<EdgeKind> = kinds
            .iter()
            .copied()
            .filter(|kind| *kind != EdgeKind::Contains)
            .collect();
        if !kinds.is_empty() && referring.is_empty() {
            return Ok((edges, None));
        }
        let room = limit - edges.len();
        if room == 0 {
            return Ok((edges, Some(None)));
        }
        let after = after.flatten();
        let page = self.symbols.references_to(
            self.cx,
            self.revision,
            &at.symbol.name,
            &referring,
            after.as_ref(),
            room as u32,
        )?;
        let candidates = self.candidates(vec![at.symbol.name.clone()], &at.file.language, gaps)?;
        let count = candidates
            .get(&at.symbol.name)
            .map_or(1, |found| found.len().max(1)) as u32;
        for hit in page.hits {
            if hit.language != at.file.language {
                continue;
            }
            let from = match (hit.reference.enclosing, self.file(&hit.path)?) {
                (Some(index), Some(file)) => Some(self.symbol(&hit.path, &file, index)),
                _ => None,
            };
            edges.push(Edge {
                from,
                to: EdgeTarget::Symbol(at.symbol.clone()),
                kind: hit.reference.kind,
                confidence: Confidence::Inferred,
                candidates: count,
                site: SourceLocation {
                    path: hit.path,
                    range: hit.reference.range,
                },
            });
        }
        Ok((edges, page.next.map(Some)))
    }
}
