//! Neighbors and traces over the stored index, for [`StoredGraph`].
//!
//! Edges are matched by name, as the stored facts allow. A reference's candidates are the
//! definitions of its name in the view, in the referring file's language, or in every
//! language where that language's references name any
//! ([`StructuralRules::references_any_language`]); each is its own
//! [`Confidence::Inferred`] edge carrying how many there are, so two same-named definitions
//! give two candidates, never one confident edge. A [`Reach::Member`] reference's candidates
//! are only the members of that name. Containment is read from the parse itself, so a
//! [`EdgeKind::Contains`] edge is [`Confidence::Resolved`]; a member declared outside its
//! type's body belongs to the type its `Contains` reference names, resolved when that type is
//! in the same file and a candidate otherwise.
//!
//! Implementation edges ([`StructuralRules::tags_query`] says how references give them):
//!
//! - A type's base that is an interface, where the type is not one, is implemented.
//! - A member's explicit implementation targets the interface's member of its own name.
//! - A member implements, by name, the same-named member of each interface its type
//!   implements, unless a member of its type implements that one explicitly. These are
//!   derived when a neighbors call asks, and a trace does not follow them.
//! - In a language whose types implement by method set, a type implements each interface
//!   whose method names it has, again by name.
//!
//! [`StructuralRules::tags_query`]: crosscut_contracts::graph::StructuralRules::tags_query
//! [`StructuralRules::references_any_language`]: crosscut_contracts::graph::StructuralRules::references_any_language

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use crosscut_contracts::analysis::ArchitectureRules;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Confidence, Coverage, CoverageGap, Cursor, GapReason, Page};
use crosscut_contracts::graph::{
    Direction, Edge, EdgeKind, EdgeTarget, FileFacts, GraphResult, MATCHES_ANSWERED, Matched,
    NeighborQuery, Neighbors, Reach, ReferenceFact, SiteLocation, Symbol, SymbolEdges,
    SymbolHandle, SymbolKind, TracePair, TraceQuery, Traces,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{LinkedCheckout, Snapshot};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::{BATCH_LIMIT, HitCursor, PAGE_LIMIT, ReferenceHit, SymbolIndex};

use crate::analysis::directory;
use crate::candidates::{EXAMINED, Lineage, Meant, Named, fold};
use crate::graph::{EDGES_TOKEN, StoredGraph, foreign_cursor, symbol_of_hit, token_of};
use crate::links::LinkedIndex;
use crate::refs::{Resolved, cite};

/// Most definitions of one name an edge counts as its candidates. A name with more makes the
/// answer partial.
pub const CANDIDATES: u32 = 8;

/// Most symbols one trace expands. A trace that would expand more is partial.
pub const TRACE_SYMBOLS: usize = 512;

/// Most unfinished paths one trace keeps at once. A trace that would keep more is partial.
pub const TRACE_PATHS: usize = 4096;

/// Most references one derivation reads: the members a type holds from outside its body, or
/// the references naming an interface whose implementations are asked for. More make the
/// answer partial.
pub const DERIVED_REFERENCES: usize = 4 * PAGE_LIMIT as usize;

/// Names per [`SymbolIndex::definitions_named`] call. Each asks for one candidate past
/// [`CANDIDATES`], to tell a full list from a cut one, within [`BATCH_LIMIT`] rows.
const NAMES_PER_LOOKUP: usize = BATCH_LIMIT / (CANDIDATES as usize + 1);

/// One page of [`NeighborQuery`]'s edges for each definition its reference matches.
/// `limit` counts sites, per definition: an ambiguous site gives one edge per candidate.
pub(crate) fn neighbors(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &NeighborQuery,
) -> GraphResult<Neighbors> {
    let view = View::new(graph, cx, snapshot);
    let token = token_of(&query.page, view.revision)?;
    let limit = query.page.limit.clamp(1, PAGE_LIMIT) as usize;
    let mut gaps = Gaps::default();
    let Resolved {
        mut matched,
        located,
    } = view.resolve(&query.symbol, &mut gaps)?;
    let wanted = |kind: EdgeKind| query.kinds.is_empty() || query.kinds.contains(&kind);
    let mut answers = Vec::new();
    for at in located {
        // A cursor names its operation, direction and definition (its file, that file's
        // content and its name's offset there), so one of another call or definition is
        // refused rather than read as a position among other edges, and of several matches
        // only the one it continues is answered.
        let mark = format!(
            "{EDGES_TOKEN}{}{}.{}.{}.",
            match query.direction {
                Direction::Incoming => 'i',
                Direction::Outgoing => 'o',
            },
            hex::encode(at.symbol.handle.path.as_str()),
            hex::encode(at.file.content.0),
            at.symbol.handle.name_range.start
        );
        let position = match token {
            None => None,
            Some(token) => match token.strip_prefix(mark.as_str()) {
                Some(position) => Some(position),
                None => continue,
            },
        };
        let (items, next) = match query.direction {
            Direction::Outgoing => {
                let from = match position {
                    None => 0,
                    Some(position) => position.parse().map_err(|_| foreign_cursor())?,
                };
                let (items, next) =
                    view.outgoing(&at, &wanted, Follow::All, from, limit, &mut gaps)?;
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
        answers.push(SymbolEdges {
            symbol: at.symbol,
            edges: Page { items, next },
        });
    }
    if token.is_some() {
        // A definition is one file's name at one offset, so a cursor continues one at most.
        if answers.is_empty() {
            return Err(foreign_cursor());
        }
        matched.answered = 1;
    }
    answer(graph, cx, snapshot, gaps, Neighbors { matched, answers })
}

/// An answer at the snapshot's revision: the store's gaps for the whole view, since an edge
/// may come from any file, then the operation's own.
pub(crate) fn answer<T>(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    gaps: Gaps,
    value: T,
) -> GraphResult<T> {
    let mut coverage = graph.coverage_of(cx, snapshot, None)?;
    let gaps = gaps.into_gaps();
    if !gaps.is_empty() {
        match &mut coverage {
            Coverage::Complete => coverage = Coverage::Partial(gaps),
            Coverage::Partial(found) => found.extend(gaps),
        }
    }
    Ok(graph.answer(snapshot.revision(), coverage, value))
}

/// [`TraceQuery`]'s paths for each pair of the definitions its ends match, every `from` with
/// every `to` in order, at most [`MATCHES_ANSWERED`] pairs. Of several pairs, each one's gaps
/// say which pair they are of.
pub(crate) fn trace(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &TraceQuery,
) -> GraphResult<Traces> {
    let view = View::new(graph, cx, snapshot);
    let mut gaps = Gaps::default();
    let froms = view.resolve(&query.from, &mut gaps)?;
    let tos = view.resolve(&query.to, &mut gaps)?;
    let pairs: Vec<(&Located, &Located)> = froms
        .located
        .iter()
        .flat_map(|from| tos.located.iter().map(move |to| (from, to)))
        .collect();
    let traced = pairs.len().min(MATCHES_ANSWERED as usize);
    let pair_of =
        |from: &Located, to: &Located| format!("{} to {}", cite(&from.symbol), cite(&to.symbol));
    if pairs.len() > traced {
        let rest: Vec<String> = pairs[traced..]
            .iter()
            .map(|(from, to)| pair_of(from, to))
            .collect();
        gaps.push(
            GapReason::LimitReached,
            format!(
                "the ends make {} pairs and the first {MATCHES_ANSWERED} are traced; not \
                 traced: {}. Name one end by its path and line",
                pairs.len(),
                rest.join(", ")
            ),
        );
    }
    let labelled = traced > 1;
    let mut answers = Vec::new();
    for (from, to) in pairs.into_iter().take(traced) {
        let (paths, pair_gaps) = trace_pair(&view, &from.symbol, &to.symbol, query)?;
        let label = labelled.then(|| pair_of(from, to));
        gaps.extend(label.as_deref(), pair_gaps);
        answers.push(TracePair {
            from: from.symbol.clone(),
            to: to.symbol.clone(),
            paths,
        });
    }
    let answered = |ends: &Resolved, of: fn(&TracePair) -> &Symbol| -> u32 {
        ends.located
            .iter()
            .filter(|end| {
                answers
                    .iter()
                    .any(|pair| of(pair).handle == end.symbol.handle)
            })
            .count() as u32
    };
    let from = Matched {
        answered: answered(&froms, |pair| &pair.from),
        ..froms.matched
    };
    let to = Matched {
        answered: answered(&tos, |pair| &pair.to),
        ..tos.matched
    };
    answer(graph, cx, snapshot, gaps, Traces { from, to, answers })
}

/// The paths from `start` to `goal`, breadth first so shorter paths come first. A path
/// visits a symbol at most once. Whatever a bound leaves unexplored is in the gaps, one per
/// bound that says how much it cut.
fn trace_pair(
    view: &View<'_>,
    start: &Symbol,
    goal: &Symbol,
    query: &TraceQuery,
) -> Result<(Vec<Vec<Edge>>, Gaps), DomainError> {
    let start = start.handle.clone();
    let goal_symbol = goal.clone();
    let goal = goal_symbol.handle.clone();
    let max_depth = query.max_depth.max(1) as usize;
    let max_paths = query.max_paths.max(1) as usize;
    let mut walk = Walk {
        view,
        goal: goal_symbol,
        expanded: HashMap::new(),
        unexpanded: HashSet::new(),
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
                        walk.gaps.cut(Bound::MaxPaths(max_paths));
                        break 'depth;
                    }
                    let mut done = path.clone();
                    done.push(edge.clone());
                    found.push(done);
                } else if depth == max_depth {
                    // Cut only if the path could have gone on.
                    if walk.edges_of(&next)?.is_none_or(|more| !more.is_empty()) {
                        walk.gaps.cut(Bound::MaxDepth(max_depth));
                    }
                } else if longer_paths.len() >= TRACE_PATHS {
                    walk.gaps.cut(Bound::OpenPaths);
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
    let Walk { gaps, .. } = walk;
    Ok((found, gaps))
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
    goal: Symbol,
    expanded: HashMap<SymbolHandle, Rc<Vec<Edge>>>,
    /// The symbols the expansion budget left unexpanded.
    unexpanded: HashSet<SymbolHandle>,
    gaps: Gaps,
}

impl Walk<'_, '_> {
    /// The edges a trace follows out of `symbol`, or `None` once the trace has expanded as
    /// many symbols as it may.
    fn edges_of(&mut self, symbol: &SymbolHandle) -> Result<Option<Rc<Vec<Edge>>>, DomainError> {
        if let Some(edges) = self.expanded.get(symbol) {
            return Ok(Some(edges.clone()));
        }
        if self.expanded.len() >= TRACE_SYMBOLS {
            if self.unexpanded.insert(symbol.clone()) {
                self.gaps.cut(Bound::Symbols);
            }
            return Ok(None);
        }
        self.view.cx.check()?;
        let at = self.view.locate(symbol)?;
        let limit = PAGE_LIMIT as usize;
        let followed = |kind: EdgeKind| kind != EdgeKind::Contains;
        let (edges, more) = self.view.outgoing(
            &at,
            &followed,
            Follow::Trace { goal: &self.goal },
            0,
            limit,
            &mut self.gaps,
        )?;
        if more.is_some() {
            self.gaps.cut(Bound::Sites);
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

/// A bound an operation met.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Bound {
    /// A trace's path reached `max_depth` and could have gone on.
    MaxDepth(usize),
    /// A trace found `max_paths` paths and there were more.
    MaxPaths(usize),
    /// A trace's symbol was left unexpanded past [`TRACE_SYMBOLS`].
    Symbols,
    /// A trace held [`TRACE_PATHS`] unfinished paths.
    OpenPaths,
    /// A trace's symbol had more outgoing sites than one page.
    Sites,
}

/// An operation's own gaps: one per bound, saying how often it cut, one for every name with
/// more definitions than [`CANDIDATES`], and the rest each detail once.
#[derive(Default)]
pub(crate) struct Gaps {
    cuts: BTreeMap<Bound, u64>,
    /// In the order met, each once.
    crowded: Vec<String>,
    seen: HashSet<String>,
    other: Vec<CoverageGap>,
}

impl Gaps {
    fn cut(&mut self, bound: Bound) {
        *self.cuts.entry(bound).or_default() += 1;
    }

    pub(crate) fn crowded(&mut self, name: &str) {
        if self.seen.insert(name.to_owned()) {
            self.crowded.push(name.to_owned());
        }
    }

    pub(crate) fn push(&mut self, reason: GapReason, detail: String) {
        if !self.other.iter().any(|gap| gap.detail == detail) {
            self.other.push(CoverageGap {
                reason,
                path: None,
                detail,
            });
        }
    }

    /// A gap another part measured, whole: its file stays named.
    pub(crate) fn push_gap(&mut self, gap: CoverageGap) {
        if !self.other.contains(&gap) {
            self.other.push(gap);
        }
    }

    /// Another operation's gaps beside these, each detail after `label` when there is one.
    pub(crate) fn extend(&mut self, label: Option<&str>, other: Gaps) {
        for mut gap in other.into_gaps() {
            if let Some(label) = label {
                gap.detail = format!("{label}: {}", gap.detail);
            }
            if !self.other.contains(&gap) {
                self.other.push(gap);
            }
        }
    }

    pub(crate) fn into_gaps(self) -> Vec<CoverageGap> {
        let limit = |detail: String| CoverageGap {
            reason: GapReason::LimitReached,
            path: None,
            detail,
        };
        let mut gaps = Vec::new();
        for (bound, times) in self.cuts {
            gaps.push(limit(match bound {
                Bound::MaxDepth(depth) => format!(
                    "the trace stopped at max_depth, {depth} edges, where {times} paths went on"
                ),
                Bound::MaxPaths(paths) => {
                    format!("the trace stopped at max_paths, {paths} paths, with more to find")
                }
                Bound::Symbols => format!(
                    "the trace stopped after expanding {TRACE_SYMBOLS} symbols, leaving {times} \
                     unexpanded"
                ),
                Bound::OpenPaths => {
                    format!("the trace stopped at {TRACE_PATHS} unfinished paths")
                }
                Bound::Sites => format!(
                    "{times} symbols have more than {PAGE_LIMIT} outgoing sites; the trace \
                     followed the first {PAGE_LIMIT} of each"
                ),
            }));
        }
        match self.crowded.as_slice() {
            [] => {}
            [name] => gaps.push(limit(format!(
                "`{name}` has more than {CANDIDATES} definitions; its edges list at most \
                 {CANDIDATES} candidates"
            ))),
            names => {
                let shown: Vec<String> = names
                    .iter()
                    .take(3)
                    .map(|name| format!("`{name}`"))
                    .collect();
                gaps.push(limit(format!(
                    "{} names have more than {CANDIDATES} definitions, such as {}; their edges \
                     list at most {CANDIDATES} candidates each",
                    names.len(),
                    shown.join(", ")
                )));
            }
        }
        gaps.extend(self.other);
        gaps
    }
}

/// A file of the view whose facts are stored.
pub(crate) struct File {
    pub(crate) language: LanguageId,
    /// The content the facts were extracted from.
    pub(crate) content: ContentId,
    pub(crate) facts: Arc<FileFacts>,
    /// Each definition's containers ([`FileFacts::containers`]).
    pub(crate) containers: Vec<Vec<String>>,
}

/// A definition of the view, with its file's facts.
pub(crate) struct Located {
    pub(crate) file: Rc<File>,
    pub(crate) index: u32,
    pub(crate) symbol: Symbol,
}

/// The files of one revision, each read from the store at most once per call.
pub(crate) struct View<'a> {
    pub(crate) symbols: LinkedIndex<'a>,
    method_sets: &'a HashSet<LanguageId>,
    any_language: &'a HashSet<LanguageId>,
    pub(crate) alike: &'a HashMap<LanguageId, HashSet<String>>,
    pub(crate) type_prefixes: &'a [(LanguageId, String)],
    architecture: &'a HashMap<LanguageId, ArchitectureRules>,
    pub(crate) cx: &'a RequestContext,
    pub(crate) revision: WorkspaceRevision,
    files: RefCell<HashMap<WorkspacePath, Option<Rc<File>>>>,
    /// The definitions of names read in full ([`View::known`]).
    pub(crate) known: RefCell<HashMap<(LanguageId, String, bool), Rc<Named>>>,
    /// Each type's name and its bases' ([`View::lineage`]), once asked.
    pub(crate) lineages: RefCell<HashMap<(LanguageId, String), Rc<Lineage>>>,
}

/// What an outgoing call follows beyond the stored references of the definition.
#[derive(Clone, Copy)]
enum Follow<'g> {
    /// Everything: a neighbors call, which also derives implementations by name.
    All,
    /// A trace, which derives nothing and follows a member reference only to its goal: a
    /// field or property leads to data, not along the code, and most of a body's sites are
    /// member reads that would spend the trace's budget.
    Trace { goal: &'g Symbol },
}

/// One outgoing site of a definition: a definition it contains, a reference directly inside
/// it, a member held from another file, or an implementation found by name.
enum Site {
    Child(u32),
    Reference(u32),
    Held(Box<Edge>),
    Derived(Box<Edge>),
}

/// A type's methods by name.
type Methods = HashMap<String, Vec<Symbol>>;

/// Whether a definition of `kind` declares a type, which can hold members and have bases.
fn is_type(kind: &SymbolKind) -> bool {
    matches!(kind, SymbolKind::Type | SymbolKind::Interface)
}

/// Whether a definition of `kind` is a member that can implement an interface's member.
fn is_implementing_member(kind: &SymbolKind) -> bool {
    matches!(kind, SymbolKind::Method | SymbolKind::Property)
}

/// Whether `reference`, inside a definition of `enclosing` kind, is an explicit
/// implementation of an interface's member rather than a type's of an interface.
fn is_explicit(reference: &ReferenceFact, enclosing: Option<&SymbolKind>) -> bool {
    reference.kind == EdgeKind::Implements && enclosing.is_some_and(is_implementing_member)
}

/// The edge a base reference of `kind` gives from a `from` to a `to`: implementing where an
/// interface is the base of what is not one.
fn effective(kind: EdgeKind, from: Option<&SymbolKind>, to: &SymbolKind) -> EdgeKind {
    if kind == EdgeKind::Inherits
        && *to == SymbolKind::Interface
        && from.is_some_and(|from| *from != SymbolKind::Interface)
    {
        EdgeKind::Implements
    } else {
        kind
    }
}

/// An edge found by name, from a site.
fn inferred(
    from: &Symbol,
    to: Symbol,
    kind: EdgeKind,
    candidates: u32,
    site: SiteLocation,
) -> Edge {
    Edge {
        from: Some(from.clone()),
        to: EdgeTarget::Symbol(to),
        kind,
        confidence: Confidence::Inferred,
        candidates,
        site,
    }
}

impl<'a> View<'a> {
    pub(crate) fn new(
        graph: &'a StoredGraph,
        cx: &'a RequestContext,
        snapshot: &'a dyn Snapshot,
    ) -> Self {
        Self::over(graph, cx, snapshot.revision(), snapshot.links())
    }

    pub(crate) fn over(
        graph: &'a StoredGraph,
        cx: &'a RequestContext,
        revision: WorkspaceRevision,
        links: &'a [LinkedCheckout],
    ) -> Self {
        Self {
            symbols: LinkedIndex::new(&*graph.symbols, links),
            method_sets: &graph.method_sets,
            any_language: &graph.any_language,
            alike: &graph.alike,
            type_prefixes: &graph.type_prefixes,
            architecture: &graph.architecture,
            cx,
            revision,
            files: RefCell::new(HashMap::new()),
            lineages: RefCell::new(HashMap::new()),
            known: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn file(&self, path: &WorkspacePath) -> Result<Option<Rc<File>>, DomainError> {
        if let Some(file) = self.files.borrow().get(path) {
            return Ok(file.clone());
        }
        let file = match self.symbols.file_facts(self.cx, self.revision, path)? {
            Some((entry, Some(facts))) => entry.extraction.map(|profile| {
                Rc::new(File {
                    language: profile.language,
                    content: entry.content,
                    containers: facts.containers(),
                    facts,
                })
            }),
            _ => None,
        };
        self.files.borrow_mut().insert(path.clone(), file.clone());
        Ok(file)
    }

    /// The definition at `index` of `file`, which is at `path`.
    pub(crate) fn symbol(&self, path: &WorkspacePath, file: &File, index: u32) -> Symbol {
        let definition = &file.facts.definitions[index as usize];
        let containers = file.containers[index as usize].clone();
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
            signature: Box::new(definition.signature.clone()),
        }
    }

    /// The definition `handle` names at this revision: in the same file, with the same
    /// qualified name, the one at the same range, else the only one. The registry has checked
    /// that the handle is of this workspace.
    pub(crate) fn locate(&self, handle: &SymbolHandle) -> Result<Located, DomainError> {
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

    /// The definition of this revision a candidate `symbol` of it names.
    pub(crate) fn located(&self, symbol: &Symbol) -> Result<Option<Located>, DomainError> {
        let Some(file) = self.file(&symbol.handle.path)? else {
            return Ok(None);
        };
        let index = file
            .facts
            .definitions
            .iter()
            .position(|d| d.name_range == symbol.handle.name_range);
        Ok(index.map(|index| Located {
            file,
            index: index as u32,
            symbol: symbol.clone(),
        }))
    }

    /// Whether a reference in a file of `referrer` can name a definition in one of `target`.
    pub(crate) fn names(&self, referrer: &LanguageId, target: &LanguageId) -> bool {
        referrer == target || self.any_language.contains(referrer)
    }

    /// The definitions of each name a reference in a file of `language` can name, at most
    /// [`CANDIDATES`] each. A name with more adds a gap.
    fn candidates(
        &self,
        names: Vec<String>,
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<HashMap<String, Vec<Symbol>>, DomainError> {
        let mut found = HashMap::new();
        for chunk in names.chunks(NAMES_PER_LOOKUP) {
            let lists = self.symbols.near().definitions_named(
                self.cx,
                self.revision,
                chunk,
                CANDIDATES + 1,
            )?;
            for (name, hits) in chunk.iter().zip(lists) {
                if hits.iter().any(|hit| hit.definition.signature.declares) {
                    // Declared and defined apart, so counted once folded.
                    let known = self.known(name, language)?;
                    if known.symbols.len() > CANDIDATES as usize {
                        gaps.crowded(name);
                    }
                    let symbols = known.symbols.iter().take(CANDIDATES as usize);
                    found.insert(name.clone(), symbols.map(|f| (*f.symbol).clone()).collect());
                    continue;
                }
                if hits.len() > CANDIDATES as usize {
                    gaps.crowded(name);
                }
                let symbols: Vec<Symbol> = hits
                    .into_iter()
                    .filter(|hit| self.names(language, &hit.language))
                    .take(CANDIDATES as usize)
                    .map(|hit| symbol_of_hit(self.revision, hit))
                    .collect();
                found.insert(name.clone(), symbols);
            }
        }
        Ok(found)
    }

    /// The definitions of each name a reference in a file of `language` can name, as many as a
    /// site's are narrowed from ([`View::meant`]), declarations folded.
    pub(crate) fn named_each(
        &self,
        names: Vec<String>,
        language: &LanguageId,
    ) -> Result<HashMap<String, Named>, DomainError> {
        let mut found = HashMap::new();
        for chunk in names.chunks(BATCH_LIMIT / (EXAMINED as usize + 1)) {
            let lists = self.symbols.near().definitions_named(
                self.cx,
                self.revision,
                chunk,
                EXAMINED + 1,
            )?;
            for (name, hits) in chunk.iter().zip(lists) {
                let cut = hits.len() > EXAMINED as usize;
                let symbols = hits
                    .into_iter()
                    .filter(|hit| self.names(language, &hit.language))
                    .take(EXAMINED as usize)
                    .map(|hit| symbol_of_hit(self.revision, hit))
                    .collect();
                let symbols = fold(symbols);
                found.insert(
                    name.clone(),
                    Named {
                        symbols,
                        cut,
                        ..Named::default()
                    },
                );
            }
        }
        Ok(found)
    }

    /// What `reference`, in `file` at `path`, means of `named`, at most [`CANDIDATES`]. More,
    /// or more definitions than were examined, add a gap.
    pub(crate) fn candidates_at(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        named: &Named,
        gaps: &mut Gaps,
    ) -> Result<Vec<Symbol>, DomainError> {
        let Meant {
            symbols: mut meant,
            cut,
        } = self.meant(path, file, reference, named)?;
        if cut || meant.len() > CANDIDATES as usize {
            gaps.crowded(&reference.name);
        }
        meant.truncate(CANDIDATES as usize);
        Ok(meant.into_iter().map(Rc::unwrap_or_clone).collect())
    }

    /// The candidates of one name.
    pub(crate) fn candidates_of(
        &self,
        name: &str,
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<Vec<Symbol>, DomainError> {
        Ok(self
            .candidates(vec![name.to_owned()], language, gaps)?
            .remove(name)
            .unwrap_or_default())
    }

    /// Whether a member declared at `member` outside its type's body can belong to a type
    /// declared at `holder`: in a language whose package is its directory
    /// ([`ArchitectureRules::package_per_directory`]), only a type of the member's own
    /// directory can hold it.
    fn may_hold(
        &self,
        language: &LanguageId,
        member: &WorkspacePath,
        holder: &WorkspacePath,
    ) -> bool {
        !self
            .architecture
            .get(language)
            .is_some_and(|rules| rules.package_per_directory)
            || directory(member.as_str()) == directory(holder.as_str())
    }

    /// The types `at`'s name may be, when `at` holds a member from outside its body: of those
    /// that may hold it ([`Self::may_hold`]), the ones in the member's own file if there are
    /// any, which are then resolved, else every candidate.
    fn holders(
        &self,
        name: &str,
        path: &WorkspacePath,
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<(Vec<Symbol>, Confidence), DomainError> {
        let types: Vec<Symbol> = self
            .candidates_of(name, language, gaps)?
            .into_iter()
            .filter(|symbol| {
                is_type(&symbol.kind) && self.may_hold(language, path, &symbol.handle.path)
            })
            .collect();
        let local: Vec<Symbol> = types
            .iter()
            .filter(|symbol| &symbol.handle.path == path)
            .cloned()
            .collect();
        Ok(if local.len() == 1 {
            (local, Confidence::Resolved)
        } else if local.is_empty() {
            (types, Confidence::Inferred)
        } else {
            (local, Confidence::Inferred)
        })
    }

    /// The references naming `name` of `kinds` in the view, in `language`, at most
    /// [`DERIVED_REFERENCES`] of them; more add a gap.
    fn all_references_to(
        &self,
        name: &str,
        kinds: &[EdgeKind],
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<Vec<ReferenceHit>, DomainError> {
        let mut found = Vec::new();
        let mut after: Option<HitCursor> = None;
        loop {
            let page = self.symbols.references_to(
                self.cx,
                self.revision,
                name,
                kinds,
                after.as_ref(),
                PAGE_LIMIT,
            )?;
            found.extend(
                page.hits
                    .into_iter()
                    .filter(|hit| &hit.language == language),
            );
            match page.next {
                Some(next) if found.len() < DERIVED_REFERENCES => after = Some(next),
                Some(_) => {
                    gaps.push(
                        GapReason::LimitReached,
                        format!(
                            "`{name}` is named by more than {DERIVED_REFERENCES} references; \
                             what is derived from them read the first {DERIVED_REFERENCES}"
                        ),
                    );
                    return Ok(found);
                }
                None => return Ok(found),
            }
        }
    }

    /// The definitions `at` holds from outside its body, as `Contains` edges: each member
    /// whose `Contains` reference names `at` and that `at` may hold ([`Self::may_hold`]),
    /// unless the member's own file defines a type of that name, which holds it instead.
    fn held(&self, at: &Located, gaps: &mut Gaps) -> Result<Vec<Edge>, DomainError> {
        let hits = self.all_references_to(
            &at.symbol.name,
            &[EdgeKind::Contains],
            &at.file.language,
            gaps,
        )?;
        let mut edges = Vec::new();
        let mut count = None;
        for hit in hits {
            let (Some(index), Some(file)) = (hit.reference.enclosing, self.file(&hit.path)?) else {
                continue;
            };
            // Of `A::B::f` only `B` holds `f`, and what `at` declares in its body is there.
            let member = self.symbol(&hit.path, &file, index);
            if file.facts.owner_of(index) != Some(at.symbol.name.as_str())
                || self.declares(at, &member)
            {
                continue;
            }
            let site = SiteLocation {
                path: hit.path.clone(),
                range: member.handle.name_range,
                line: member.name_line,
            };
            if hit.path == at.symbol.handle.path {
                edges.push(Edge {
                    from: Some(at.symbol.clone()),
                    to: EdgeTarget::Symbol(member),
                    kind: EdgeKind::Contains,
                    confidence: Confidence::Resolved,
                    candidates: 1,
                    site,
                });
                continue;
            }
            if !self.may_hold(&at.file.language, &hit.path, &at.symbol.handle.path) {
                continue;
            }
            let local_type = file
                .facts
                .definitions
                .iter()
                .any(|d| d.name == at.symbol.name && is_type(&d.kind));
            if local_type {
                continue;
            }
            let count = match count {
                Some(count) => count,
                None => {
                    let found = self
                        .candidates_of(&at.symbol.name, &at.file.language, gaps)?
                        .iter()
                        .filter(|symbol| {
                            is_type(&symbol.kind)
                                && self.may_hold(
                                    &at.file.language,
                                    &at.symbol.handle.path,
                                    &symbol.handle.path,
                                )
                        })
                        .count()
                        .max(1) as u32;
                    *count.insert(found)
                }
            };
            edges.push(inferred(
                &at.symbol,
                member,
                EdgeKind::Contains,
                count,
                site,
            ));
        }
        Ok(edges)
    }

    /// Whether type `at` declares, in its body, the member `member` defines outside it.
    fn declares(&self, at: &Located, member: &Symbol) -> bool {
        self.members_named(at, &member.name)
            .into_iter()
            .any(|(_, own)| own.signature.declares && fold(vec![own, member.clone()]).len() == 1)
    }

    /// The members of `of`, in its file, named `name`.
    fn members_named(&self, of: &Located, name: &str) -> Vec<(u32, Symbol)> {
        let path = &of.symbol.handle.path;
        of.file
            .facts
            .definitions
            .iter()
            .enumerate()
            .filter(|(_, d)| d.container == Some(of.index) && d.name == name)
            .map(|(index, _)| (index as u32, self.symbol(path, &of.file, index as u32)))
            .collect()
    }

    /// Whether member `index` of `file` has an explicit implementation reference, of
    /// interface `interface` if given.
    fn implements_explicitly(file: &File, index: u32, interface: Option<&str>) -> bool {
        file.facts.references.iter().any(|r| {
            r.enclosing == Some(index)
                && r.kind == EdgeKind::Implements
                && interface.is_none_or(|name| r.name == name)
        })
    }

    /// The interfaces type `at` names as bases, by name.
    fn declared_interfaces(
        &self,
        at: &Located,
        gaps: &mut Gaps,
    ) -> Result<Vec<Symbol>, DomainError> {
        let names: Vec<String> = at
            .file
            .facts
            .references
            .iter()
            .filter(|r| {
                r.enclosing == Some(at.index)
                    && matches!(r.kind, EdgeKind::Inherits | EdgeKind::Implements)
            })
            .map(|r| r.name.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if names.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .candidates(names, &at.file.language, gaps)?
            .into_values()
            .flatten()
            .filter(|symbol| symbol.kind == SymbolKind::Interface)
            .collect())
    }

    /// The method names interface `at` requires, or `None` when it takes others from a base,
    /// which a match by name alone would get wrong.
    fn required_methods(at: &Located) -> Option<Vec<String>> {
        let facts = &at.file.facts;
        if facts
            .references
            .iter()
            .any(|r| r.enclosing == Some(at.index) && r.kind == EdgeKind::Inherits)
        {
            return None;
        }
        let mut names: Vec<String> = facts
            .definitions
            .iter()
            .filter(|d| d.container == Some(at.index) && d.kind == SymbolKind::Method)
            .map(|d| d.name.clone())
            .collect();
        names.sort();
        names.dedup();
        (!names.is_empty()).then_some(names)
    }

    /// In a language whose types implement by method set, the types other than `except`
    /// that have a method of each of `names`, with those methods by name.
    fn types_with_methods(
        &self,
        names: &[String],
        except: &str,
        language: &LanguageId,
        gaps: &mut Gaps,
    ) -> Result<Vec<(Symbol, Methods)>, DomainError> {
        let methods = self.candidates(names.to_vec(), language, gaps)?;
        // Type name to its methods by name, kept while it has every name so far.
        let mut holders: Option<HashMap<String, Methods>> = None;
        for name in names {
            let mut of_name: HashMap<String, Methods> = HashMap::new();
            for method in methods.get(name).into_iter().flatten() {
                if method.kind != SymbolKind::Method {
                    continue;
                }
                let Some(holder) = method.containers.last() else {
                    continue;
                };
                if holder == except
                    || holders
                        .as_ref()
                        .is_some_and(|holders| !holders.contains_key(holder))
                {
                    continue;
                }
                of_name
                    .entry(holder.clone())
                    .or_default()
                    .entry(name.clone())
                    .or_default()
                    .push(method.clone());
            }
            holders = Some(match holders {
                None => of_name,
                Some(mut before) => {
                    before.retain(|holder, _| of_name.contains_key(holder));
                    for (holder, found) in of_name {
                        if let Some(entry) = before.get_mut(&holder) {
                            entry.extend(found);
                        }
                    }
                    before
                }
            });
        }
        let holders = holders.unwrap_or_default();
        if holders.is_empty() {
            return Ok(Vec::new());
        }
        let mut types = self.candidates(holders.keys().cloned().collect(), language, gaps)?;
        let mut found = Vec::new();
        for (holder, methods) in holders {
            for symbol in types.remove(&holder).unwrap_or_default() {
                if symbol.kind == SymbolKind::Type {
                    found.push((symbol, methods.clone()));
                }
            }
        }
        Ok(found)
    }

    /// In a language whose types implement by method set, the interfaces type `at` has every
    /// method of.
    fn interfaces_by_method_set(
        &self,
        at: &Located,
        gaps: &mut Gaps,
    ) -> Result<Vec<Symbol>, DomainError> {
        let language = &at.file.language;
        if !self.method_sets.contains(language) {
            return Ok(Vec::new());
        }
        let mut methods: HashSet<String> = at
            .file
            .facts
            .definitions
            .iter()
            .filter(|d| d.container == Some(at.index) && d.kind == SymbolKind::Method)
            .map(|d| d.name.clone())
            .collect();
        for edge in self.held(at, gaps)? {
            if let EdgeTarget::Symbol(member) = edge.to
                && member.kind == SymbolKind::Method
            {
                methods.insert(member.name);
            }
        }
        if methods.is_empty() {
            return Ok(Vec::new());
        }
        // Interfaces holding a method of one of these names, then those whose every method
        // is one of them.
        let names: Vec<String> = methods.iter().cloned().collect();
        let mut holders: HashSet<String> = HashSet::new();
        for symbols in self.candidates(names, language, gaps)?.into_values() {
            for symbol in symbols {
                if symbol.kind == SymbolKind::Method
                    && let Some(holder) = symbol.containers.last()
                    && holder != &at.symbol.name
                {
                    holders.insert(holder.clone());
                }
            }
        }
        if holders.is_empty() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for symbol in self
            .candidates(holders.into_iter().collect(), language, gaps)?
            .into_values()
            .flatten()
        {
            if symbol.kind != SymbolKind::Interface {
                continue;
            }
            let Some(interface) = self.located(&symbol)? else {
                continue;
            };
            if Self::required_methods(&interface)
                .is_some_and(|required| required.iter().all(|name| methods.contains(name)))
            {
                found.push(symbol);
            }
        }
        Ok(found)
    }

    /// The interfaces type `at` implements: those it names as bases and, by method set, the
    /// others.
    fn interfaces_of(&self, at: &Located, gaps: &mut Gaps) -> Result<Vec<Symbol>, DomainError> {
        let mut found = self.declared_interfaces(at, gaps)?;
        for symbol in self.interfaces_by_method_set(at, gaps)? {
            if !found.iter().any(|known| known.handle == symbol.handle) {
                found.push(symbol);
            }
        }
        Ok(found)
    }

    /// The `Implements` edges member `at` gets by name: to the same-named member of each
    /// interface its type implements, unless its type implements that one explicitly. None
    /// for a member that implements explicitly.
    fn implemented_members(&self, at: &Located, gaps: &mut Gaps) -> Result<Vec<Edge>, DomainError> {
        let me = &at.file.facts.definitions[at.index as usize];
        if !is_implementing_member(&me.kind)
            || Self::implements_explicitly(&at.file, at.index, None)
        {
            return Ok(Vec::new());
        }
        let holders: Vec<Located> = match (at.file.facts.owner_of(at.index), me.container) {
            (Some(owner), _) => {
                let (types, _) =
                    self.holders(owner, &at.symbol.handle.path, &at.file.language, gaps)?;
                let mut found = Vec::new();
                for symbol in &types {
                    found.extend(self.located(symbol)?);
                }
                found
            }
            (None, Some(container)) => {
                let symbol = self.symbol(&at.symbol.handle.path, &at.file, container);
                vec![Located {
                    file: at.file.clone(),
                    index: container,
                    symbol,
                }]
            }
            (None, None) => Vec::new(),
        };
        let site = SiteLocation {
            path: at.symbol.handle.path.clone(),
            range: at.symbol.handle.name_range,
            line: at.symbol.name_line,
        };
        let mut targets = Vec::new();
        for holder in holders {
            if holder.symbol.kind != SymbolKind::Type {
                continue;
            }
            let explicit: Vec<u32> = self
                .members_named(&holder, &at.symbol.name)
                .into_iter()
                .map(|(index, _)| index)
                .collect();
            for interface in self.interfaces_of(&holder, gaps)? {
                if explicit.iter().any(|&index| {
                    Self::implements_explicitly(&holder.file, index, Some(&interface.name))
                }) {
                    continue;
                }
                let Some(interface) = self.located(&interface)? else {
                    continue;
                };
                targets.extend(
                    self.members_named(&interface, &at.symbol.name)
                        .into_iter()
                        .map(|(_, member)| member),
                );
            }
        }
        let count = targets.len() as u32;
        Ok(targets
            .into_iter()
            .map(|to| inferred(&at.symbol, to, EdgeKind::Implements, count, site.clone()))
            .collect())
    }

    /// From the `from`th outgoing site of `at` that `wanted` keeps, at most `limit` sites,
    /// and the position after them when more are left. What `follow` says decides what is
    /// found by name beyond the file's references and which member references count.
    fn outgoing(
        &self,
        at: &Located,
        wanted: &dyn Fn(EdgeKind) -> bool,
        follow: Follow<'_>,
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
        // A base may give either kind; its edges are kept by their own.
        let kept = |reference: &ReferenceFact| {
            let kind = reference.kind;
            let member = match (follow, reference.reach) {
                (Follow::Trace { goal }, Reach::Member) => reference.name == goal.name,
                _ => true,
            };
            member
                && kind != EdgeKind::Contains
                && (wanted(kind) || (kind == EdgeKind::Inherits && wanted(EdgeKind::Implements)))
        };
        sites.extend(
            facts
                .references
                .iter()
                .enumerate()
                .filter(|(_, reference)| reference.enclosing == me && kept(reference))
                .map(|(index, _)| Site::Reference(index as u32)),
        );
        if wanted(EdgeKind::Contains) && is_type(&at.symbol.kind) {
            sites.extend(
                self.held(at, gaps)?
                    .into_iter()
                    .map(|edge| Site::Held(Box::new(edge))),
            );
        }
        if matches!(follow, Follow::All) && wanted(EdgeKind::Implements) {
            if at.symbol.kind == SymbolKind::Type {
                let site = SiteLocation {
                    path: at.symbol.handle.path.clone(),
                    range: at.symbol.handle.name_range,
                    line: at.symbol.name_line,
                };
                let declared = self.declared_interfaces(at, gaps)?;
                for interface in self.interfaces_by_method_set(at, gaps)? {
                    if !declared
                        .iter()
                        .any(|known| known.handle == interface.handle)
                    {
                        let edge =
                            inferred(&at.symbol, interface, EdgeKind::Implements, 1, site.clone());
                        sites.push(Site::Derived(Box::new(edge)));
                    }
                }
            }
            self.crowded_overrides(&at.symbol, gaps)?;
            for base in self.overridden(&at.symbol, false)? {
                let site = SiteLocation {
                    path: at.symbol.handle.path.clone(),
                    range: at.symbol.handle.name_range,
                    line: at.symbol.name_line,
                };
                let edge = inferred(&at.symbol, base, EdgeKind::Implements, 1, site);
                sites.push(Site::Derived(Box::new(edge)));
            }
            sites.extend(
                self.implemented_members(at, gaps)?
                    .into_iter()
                    .map(|edge| Site::Derived(Box::new(edge))),
            );
        }
        let next = (from + limit < sites.len()).then_some(from + limit);
        let page: Vec<Site> = sites.into_iter().skip(from).take(limit).collect();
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
        let named = self.named_each(names, &at.file.language)?;
        let path = &at.symbol.handle.path;
        let mut edges = Vec::new();
        for site in page {
            match site {
                Site::Child(index) => {
                    let child = self.symbol(path, &at.file, index);
                    edges.push(Edge {
                        from: Some(at.symbol.clone()),
                        site: SiteLocation {
                            path: path.clone(),
                            range: child.handle.name_range,
                            line: child.name_line,
                        },
                        to: EdgeTarget::Symbol(child),
                        kind: EdgeKind::Contains,
                        confidence: Confidence::Resolved,
                        candidates: 1,
                    });
                }
                Site::Held(edge) | Site::Derived(edge) => edges.push(*edge),
                Site::Reference(index) => {
                    let reference = &facts.references[index as usize];
                    let site = SiteLocation {
                        path: path.clone(),
                        range: reference.range,
                        line: reference.line,
                    };
                    let found = self.candidates_at(
                        path,
                        &at.file,
                        reference,
                        &named[&reference.name],
                        gaps,
                    )?;
                    let mut found: Vec<&Symbol> = found.iter().collect();
                    if let Follow::Trace { goal } = follow {
                        // A path to what a call can run ends there.
                        for symbol in &mut found {
                            if self.leads_to(symbol, goal)? {
                                *symbol = goal;
                            }
                        }
                    }
                    if let (Follow::Trace { goal }, Reach::Member) = (follow, reference.reach) {
                        let count = found.len() as u32;
                        if let Some(goal) = found.into_iter().find(|s| s.handle == goal.handle) {
                            let edge = inferred(
                                &at.symbol,
                                goal.clone(),
                                reference.kind,
                                count,
                                site.clone(),
                            );
                            edges.push(edge);
                        }
                        continue;
                    }
                    if is_explicit(reference, Some(&at.symbol.kind)) {
                        edges.extend(self.explicit(at, reference, &found, site)?);
                        continue;
                    }
                    if found.is_empty() {
                        if reference.reach != Reach::Member {
                            edges.push(Edge {
                                from: Some(at.symbol.clone()),
                                to: EdgeTarget::Unresolved(reference.name.clone()),
                                kind: reference.kind,
                                confidence: Confidence::Inferred,
                                candidates: 0,
                                site,
                            });
                        }
                        continue;
                    }
                    for candidate in &found {
                        let kind =
                            effective(reference.kind, Some(&at.symbol.kind), &candidate.kind);
                        if wanted(kind) {
                            edges.push(inferred(
                                &at.symbol,
                                (*candidate).clone(),
                                kind,
                                found.len() as u32,
                                site.clone(),
                            ));
                        }
                    }
                }
            }
        }
        Ok((edges, next))
    }

    /// The edges of member `at`'s explicit implementation `reference`, naming one of
    /// `interfaces`: to each one's member of `at`'s name, or unresolved as `Interface.member`.
    fn explicit(
        &self,
        at: &Located,
        reference: &ReferenceFact,
        interfaces: &[&Symbol],
        site: SiteLocation,
    ) -> Result<Vec<Edge>, DomainError> {
        let mut targets = Vec::new();
        for interface in interfaces {
            if let Some(interface) = self.located(interface)? {
                targets.extend(
                    self.members_named(&interface, &at.symbol.name)
                        .into_iter()
                        .map(|(_, member)| member),
                );
            }
        }
        if targets.is_empty() {
            return Ok(vec![Edge {
                from: Some(at.symbol.clone()),
                to: EdgeTarget::Unresolved(format!("{}.{}", reference.name, at.symbol.name)),
                kind: EdgeKind::Implements,
                confidence: Confidence::Inferred,
                candidates: 0,
                site,
            }]);
        }
        let count = targets.len() as u32;
        Ok(targets
            .into_iter()
            .map(|to| inferred(&at.symbol, to, EdgeKind::Implements, count, site.clone()))
            .collect())
    }

    /// The `Implements` edges into `at` found by name rather than read as references to its
    /// name: for an interface's member, its explicit and same-named implementations; for an
    /// interface, in a language whose types implement by method set, the types that do.
    fn implementations(&self, at: &Located, gaps: &mut Gaps) -> Result<Vec<Edge>, DomainError> {
        let language = &at.file.language;
        let me = &at.file.facts.definitions[at.index as usize];
        let by_method_set = self.method_sets.contains(language);
        if at.symbol.kind == SymbolKind::Interface {
            if !by_method_set {
                return Ok(Vec::new());
            }
            let Some(required) = Self::required_methods(at) else {
                return Ok(Vec::new());
            };
            return Ok(self
                .types_with_methods(&required, &at.symbol.name, language, gaps)?
                .into_iter()
                .map(|(holder, _)| {
                    let site = SiteLocation {
                        path: holder.handle.path.clone(),
                        range: holder.handle.name_range,
                        line: holder.name_line,
                    };
                    Edge {
                        from: Some(holder),
                        to: EdgeTarget::Symbol(at.symbol.clone()),
                        kind: EdgeKind::Implements,
                        confidence: Confidence::Inferred,
                        candidates: 1,
                        site,
                    }
                })
                .collect());
        }
        let Some(container) = me.container else {
            return Ok(Vec::new());
        };
        let interface = &at.file.facts.definitions[container as usize];
        if !is_implementing_member(&me.kind) || interface.kind != SymbolKind::Interface {
            return Ok(Vec::new());
        }
        let count = self
            .candidates_of(&interface.name, language, gaps)?
            .iter()
            .filter(|symbol| symbol.kind == SymbolKind::Interface)
            .count()
            .max(1) as u32;
        let edge = |from: Symbol, site: SiteLocation| Edge {
            from: Some(from),
            to: EdgeTarget::Symbol(at.symbol.clone()),
            kind: EdgeKind::Implements,
            confidence: Confidence::Inferred,
            candidates: count,
            site,
        };
        let mut edges = Vec::new();
        let hits = self.all_references_to(
            &interface.name,
            &[EdgeKind::Inherits, EdgeKind::Implements],
            language,
            gaps,
        )?;
        for hit in hits {
            let (Some(index), Some(enclosing), Some(file)) = (
                hit.reference.enclosing,
                hit.enclosing.as_ref(),
                self.file(&hit.path)?,
            ) else {
                continue;
            };
            if is_explicit(&hit.reference, Some(&enclosing.kind)) {
                if enclosing.name == at.symbol.name {
                    let site = SiteLocation {
                        path: hit.path.clone(),
                        range: hit.reference.range,
                        line: hit.reference.line,
                    };
                    edges.push(edge(self.symbol(&hit.path, &file, index), site));
                }
                continue;
            }
            if enclosing.kind != SymbolKind::Type {
                continue;
            }
            let holder = Located {
                symbol: self.symbol(&hit.path, &file, index),
                file,
                index,
            };
            let members = self.members_named(&holder, &at.symbol.name);
            if members.iter().any(|(index, _)| {
                Self::implements_explicitly(&holder.file, *index, Some(&interface.name))
            }) {
                continue;
            }
            for (index, member) in members {
                if is_implementing_member(&member.kind)
                    && !Self::implements_explicitly(&holder.file, index, None)
                {
                    let site = SiteLocation {
                        path: member.handle.path.clone(),
                        range: member.handle.name_range,
                        line: member.name_line,
                    };
                    edges.push(edge(member, site));
                }
            }
        }
        if by_method_set {
            let interface = Located {
                symbol: self.symbol(&at.symbol.handle.path, &at.file, container),
                file: at.file.clone(),
                index: container,
            };
            if let Some(required) = Self::required_methods(&interface) {
                for (_, methods) in
                    self.types_with_methods(&required, &interface.symbol.name, language, gaps)?
                {
                    for member in methods.get(&at.symbol.name).into_iter().flatten() {
                        let site = SiteLocation {
                            path: member.handle.path.clone(),
                            range: member.handle.name_range,
                            line: member.name_line,
                        };
                        edges.push(edge(member.clone(), site));
                    }
                }
            }
        }
        Ok(edges)
    }

    /// At most `limit` incoming sites of `at`: on the first page (`after` of `None`) the
    /// definition holding it and the implementations found by name, then the same-language
    /// references to its name, from `after`. Returns where the references continue, if they
    /// do.
    pub(crate) fn incoming(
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
        if after.is_none() && wanted(EdgeKind::Contains) {
            let site = SiteLocation {
                path: path.clone(),
                range: me.name_range,
                line: me.name_line,
            };
            if let Some(owner) = at.file.facts.owner_of(at.index) {
                let (types, confidence) = self.holders(owner, path, &at.file.language, gaps)?;
                let count = types.len() as u32;
                for holder in types {
                    edges.push(Edge {
                        from: Some(holder),
                        to: EdgeTarget::Symbol(at.symbol.clone()),
                        kind: EdgeKind::Contains,
                        confidence,
                        candidates: count,
                        site: site.clone(),
                    });
                }
            } else if let Some(container) = me.container {
                edges.push(Edge {
                    from: Some(self.symbol(path, &at.file, container)),
                    to: EdgeTarget::Symbol(at.symbol.clone()),
                    kind: EdgeKind::Contains,
                    confidence: Confidence::Resolved,
                    candidates: 1,
                    site,
                });
            }
        }
        if after.is_none() && wanted(EdgeKind::Implements) {
            let mut found = self.implementations(at, gaps)?;
            self.crowded_overrides(&at.symbol, gaps)?;
            for own in self.overridden(&at.symbol, true)? {
                let site = SiteLocation {
                    path: own.handle.path.clone(),
                    range: own.handle.name_range,
                    line: own.name_line,
                };
                let to = at.symbol.clone();
                found.push(inferred(&own, to, EdgeKind::Implements, 1, site));
            }
            let room = limit.saturating_sub(edges.len());
            if found.len() > room {
                gaps.push(
                    GapReason::LimitReached,
                    format!(
                        "`{}` has more implementations found by name than one page of {limit} \
                         lists",
                        at.symbol.handle.qualified_name
                    ),
                );
            }
            edges.extend(found.into_iter().take(room));
        }
        // Empty kinds mean every kind to the store, so only containment asked for reads none.
        // A base is stored as inherited and read as implemented where its target says so.
        let mut referring: Vec<EdgeKind> = kinds
            .iter()
            .copied()
            .filter(|kind| *kind != EdgeKind::Contains)
            .collect();
        if referring.contains(&EdgeKind::Implements) && !referring.contains(&EdgeKind::Inherits) {
            referring.push(EdgeKind::Inherits);
        }
        if !kinds.is_empty() && referring.is_empty() {
            return Ok((edges, None));
        }
        let room = limit.saturating_sub(edges.len());
        if room == 0 {
            return Ok((edges, Some(None)));
        }
        let after = after.flatten();
        // No link can name what the workspace defines, but one can call what that overrides, or
        // what it declared for the workspace to define.
        let linked = |symbol: &Symbol| self.symbols.link_of(&symbol.handle.path).is_some();
        let reachable = !self.symbols.has_links()
            || linked(&at.symbol)
            || self.overridden(&at.symbol, false)?.iter().any(linked)
            || self.declared_by_link(&at.symbol)?;
        let link = self.symbols.link_of(&at.symbol.handle.path);
        let naming = if !reachable {
            self.symbols.own()
        } else if link.is_some_and(|link| link.package) {
            self.symbols
        } else {
            self.symbols.near()
        };
        let page = naming.references_to(
            self.cx,
            self.revision,
            &at.symbol.name,
            &referring,
            after.as_ref(),
            room as u32,
        )?;
        // The candidates a referrer's site has, by whether its language names any.
        let mut candidates: [Option<Named>; 2] = [None, None];
        for hit in page.hits {
            let reference = &hit.reference;
            // A `Contains` reference says where its member belongs, an explicit
            // implementation targets a member, and a member reference names only members.
            if !self.names(&hit.language, &at.file.language)
                || reference.kind == EdgeKind::Contains
                || is_explicit(reference, hit.enclosing.as_ref().map(|d| &d.kind))
                || !reference.may_lead_to(&at.symbol.kind, &at.symbol.containers)
            {
                continue;
            }
            let kind = effective(
                reference.kind,
                hit.enclosing.as_ref().map(|d| &d.kind),
                &at.symbol.kind,
            );
            if !wanted(kind) {
                continue;
            }
            let file = self.file(&hit.path)?;
            let any = self.any_language.contains(&hit.language);
            let named = match &mut candidates[any as usize] {
                Some(named) => named,
                slot => {
                    let mut named = self.named_one(&at.symbol.name, &hit.language)?;
                    named.include(&at.symbol);
                    slot.insert(named)
                }
            };
            let count = match &file {
                None => 1,
                Some(file) => {
                    let Meant {
                        symbols: meant,
                        cut,
                    } = self.meant(&hit.path, file, reference, named)?;
                    let mut leads = false;
                    for symbol in &meant {
                        leads = leads || self.leads_to(symbol, &at.symbol)?;
                    }
                    if !leads {
                        continue;
                    }
                    if cut || meant.len() > CANDIDATES as usize {
                        gaps.crowded(&at.symbol.name);
                    }
                    (meant.len() as u32).min(CANDIDATES)
                }
            };
            let from = match (reference.enclosing, &file) {
                (Some(index), Some(file)) => Some(self.symbol(&hit.path, file, index)),
                _ => None,
            };
            edges.push(Edge {
                from,
                to: EdgeTarget::Symbol(at.symbol.clone()),
                kind,
                confidence: Confidence::Inferred,
                candidates: count,
                site: SiteLocation {
                    path: hit.path.clone(),
                    range: reference.range,
                    line: reference.line,
                },
            });
        }
        Ok((edges, page.next.map(Some)))
    }
}
