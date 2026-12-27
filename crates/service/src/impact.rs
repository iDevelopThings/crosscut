//! Change impact for [`StoredGraph`]: the definitions a set of changed files touches, and
//! their callers to a bounded depth.
//!
//! A file's two versions are diffed by line (`imara-diff`). A changed line belongs to the
//! innermost definition whose lines hold it, on the side it is on, so a removed line belongs to
//! what held it before. A definition is matched across the two versions first through the
//! diff: one whose name line the diff left unchanged is the definition of the same qualified
//! name on that line after. The rest are matched by qualified name in order, so an overload
//! added beside another, or a second `init`, is added rather than taken for the first. One
//! only after is added, one only before is removed, one on both sides with a changed line of
//! its own is modified. Callers are the incoming
//! edges of each touched symbol at the answer's revision, as [`crate::edges`] finds them, then
//! of each caller, breadth first, each site once and each calling symbol followed once; a
//! removed symbol's callers are the sites that still name it.

use std::collections::{HashMap, HashSet, VecDeque};

use crosscut_contracts::analysis::{
    ChangeImpact, ChangeKind, ChangeSet, ChangedFile, ChangedFileSummary, ChangedSymbol,
    FileVersion, ImpactCaller, ImpactQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Confidence, GapReason};
use crosscut_contracts::graph::{
    Edge, EdgeKind, EdgeTarget, FileFacts, GraphResult, SiteLocation, Symbol, SymbolHandle,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::source::{ByteRange, WorkspacePath};
use crosscut_contracts::store::{HitCursor, PAGE_LIMIT, SymbolIndex};

use crate::candidates::{Meant, Named};
use crate::edges::{CANDIDATES, Gaps, Located, View, answer};
use crate::graph::StoredGraph;
use crate::lines::{Lines, changed_lines};

/// Most changed symbols one answer lists.
pub const MAX_CHANGED_SYMBOLS: usize = 512;

/// One version's definitions, with their qualified names.
struct Side<'f> {
    facts: &'f FileFacts,
    qualified: Vec<String>,
    containers: Vec<Vec<String>>,
}

impl<'f> Side<'f> {
    fn of(version: &'f Option<FileVersion>) -> Self {
        static EMPTY: FileFacts = FileFacts {
            definitions: Vec::new(),
            references: Vec::new(),
            error_ranges: Vec::new(),
        };
        Self::new(facts_of(version).map_or(&EMPTY, |(facts, _)| facts))
    }

    fn new(facts: &'f FileFacts) -> Self {
        let containers = facts.containers();
        let qualified = facts
            .definitions
            .iter()
            .zip(&containers)
            .map(|(definition, containers)| SymbolHandle::qualify(containers, &definition.name))
            .collect();
        Self {
            facts,
            qualified,
            containers,
        }
    }

    /// The innermost definition holding each line: definitions widest first, each writing its
    /// lines over its container's, so the cost is the lines of every definition, not their
    /// product with the changed lines.
    /// Its position among the definitions of the same qualified name, in file order.
    fn ordinal(&self, at: usize) -> usize {
        let name = &self.qualified[at];
        self.qualified[..at].iter().filter(|n| *n == name).count()
    }

    fn owners(&self) -> Vec<Option<u32>> {
        let end = self
            .facts
            .definitions
            .iter()
            .map(|d| d.body_lines.last as usize + 1)
            .max()
            .unwrap_or(0);
        let mut by_width: Vec<usize> = (0..self.facts.definitions.len()).collect();
        by_width.sort_by_key(|at| {
            let lines = self.facts.definitions[*at].body_lines;
            std::cmp::Reverse(lines.last - lines.first)
        });
        let mut owners = vec![None; end];
        for at in by_width {
            let lines = self.facts.definitions[at].body_lines;
            for owner in &mut owners[lines.first as usize..=lines.last as usize] {
                *owner = Some(at as u32);
            }
        }
        owners
    }
}

fn facts_of(version: &Option<FileVersion>) -> Option<(&FileFacts, &LanguageId)> {
    let version = version.as_ref()?;
    Some((version.facts.as_deref()?, version.language.as_ref()?))
}

/// Each definition before matched to its definition after, if it has one: through the diff
/// where its name line is unchanged, then by qualified name in order among the rest.
fn matched(before: &Side<'_>, after: &Side<'_>, lines: &Lines) -> Vec<Option<usize>> {
    let mut to: Vec<Option<usize>> = vec![None; before.qualified.len()];
    let mut taken = vec![false; after.qualified.len()];
    let mut on_line: HashMap<u32, Vec<usize>> = HashMap::new();
    for (at, definition) in after.facts.definitions.iter().enumerate() {
        on_line.entry(definition.name_line).or_default().push(at);
    }
    for (at, definition) in before.facts.definitions.iter().enumerate() {
        let Some(Some(line)) = lines.kept.get(definition.name_line as usize) else {
            continue;
        };
        if let Some(found) = on_line.get(line).and_then(|candidates| {
            candidates
                .iter()
                .copied()
                .find(|c| !taken[*c] && after.qualified[*c] == before.qualified[at])
        }) {
            to[at] = Some(found);
            taken[found] = true;
        }
    }
    let mut rest: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (at, name) in after.qualified.iter().enumerate() {
        if !taken[at] {
            rest.entry(name.as_str()).or_default().push_back(at);
        }
    }
    for (at, name) in before.qualified.iter().enumerate() {
        if to[at].is_none() {
            to[at] = rest.get_mut(name.as_str()).and_then(VecDeque::pop_front);
        }
    }
    to
}

/// What one file's change touches, in definition order on each side.
fn touched(
    file: &ChangedFile,
    before_side: &Side<'_>,
    after_side: &Side<'_>,
) -> (Vec<(ChangeKind, bool, usize)>, bool) {
    let lines = changed_lines(
        file.before.as_ref().map_or(&[][..], |v| &v.bytes),
        file.after.as_ref().map_or(&[][..], |v| &v.bytes),
    );
    let mut outside = false;
    // (after side?, index) of each owning definition.
    let mut owners: Vec<(bool, usize)> = Vec::new();
    for (on_after, side, changed) in [
        (true, after_side, &lines.after),
        (false, before_side, &lines.before),
    ] {
        let held = side.owners();
        for line in changed {
            match held.get(*line as usize).copied().flatten() {
                Some(at) => owners.push((on_after, at as usize)),
                None => outside = true,
            }
        }
    }
    let to = matched(before_side, after_side, &lines);
    let mut kept = vec![false; after_side.qualified.len()];
    for after in to.iter().flatten() {
        kept[*after] = true;
    }
    let mut seen: HashSet<(bool, usize)> = HashSet::new();
    let mut found = Vec::new();
    // Every definition of only one side is added or removed, whether or not a line of its own
    // changed: its lines may all belong to definitions inside it.
    for (at, kept) in kept.iter().enumerate() {
        if !kept && seen.insert((true, at)) {
            found.push((ChangeKind::Added, true, at));
        }
    }
    for (at, after) in to.iter().enumerate() {
        if after.is_none() && seen.insert((false, at)) {
            found.push((ChangeKind::Removed, false, at));
        }
    }
    for (on_after, at) in owners {
        // A modified definition is named on the after side.
        let (on_after, at) = match (on_after, to.get(at).copied().flatten()) {
            (true, _) => (true, at),
            (false, Some(after_at)) => (true, after_at),
            (false, None) => (false, at),
        };
        if seen.insert((on_after, at)) {
            found.push((ChangeKind::Modified, on_after, at));
        }
    }
    (found, outside)
}

impl StoredGraph {
    pub(crate) fn change_impact(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        changes: ChangeSet,
        query: &ImpactQuery,
    ) -> GraphResult<ChangeImpact> {
        let view = View::new(self, cx, snapshot);
        let mut gaps = Gaps::default();
        for gap in changes.gaps {
            gaps.push_gap(gap);
        }
        let mut files = Vec::new();
        let mut symbols: Vec<ChangedSymbol> = Vec::new();
        let mut cut = 0usize;
        for file in &changes.files {
            cx.check()?;
            let change = match (&file.before, &file.after) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            };
            let language = file
                .after
                .as_ref()
                .and_then(|v| v.language.clone())
                .or_else(|| file.before.as_ref().and_then(|v| v.language.clone()));
            let before_side = Side::of(&file.before);
            let after_side = Side::of(&file.after);
            let (found, outside) = touched(file, &before_side, &after_side);
            files.push(ChangedFileSummary {
                path: file.path.clone(),
                change,
                language,
                outside_definitions: outside,
            });
            for (kind, on_after, at) in found {
                if symbols.len() == MAX_CHANGED_SYMBOLS {
                    cut += 1;
                    continue;
                }
                let (version, side) = if on_after {
                    (&file.after, &after_side)
                } else {
                    (&file.before, &before_side)
                };
                let Some((facts, language)) = facts_of(version) else {
                    continue;
                };
                let definition = &facts.definitions[at];
                symbols.push(ChangedSymbol {
                    change: kind,
                    path: file.path.clone(),
                    name: definition.name.clone(),
                    containers: side.containers[at].clone(),
                    kind: definition.kind.clone(),
                    signature: definition.signature.clone(),
                    language: language.clone(),
                    lines: definition.body_lines,
                    symbol: match kind {
                        ChangeKind::Removed => None,
                        _ => self.at_revision(
                            &view,
                            &file.path,
                            &side.qualified[at],
                            side.ordinal(at),
                        )?,
                    },
                });
            }
        }
        if cut > 0 {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "the changes touch {} symbols; the first {MAX_CHANGED_SYMBOLS} are listed",
                    MAX_CHANGED_SYMBOLS + cut
                ),
            );
        }
        let callers = self.callers(&view, &symbols, query, &mut gaps)?;
        answer(
            self,
            cx,
            snapshot,
            gaps,
            ChangeImpact {
                files,
                symbols,
                callers,
                unsupported: changes.unsupported,
            },
        )
    }

    /// The `ordinal`th definition of `qualified` in `path` at the view's revision, if it has
    /// one: the same definition when the changed version is the revision's, as it is for
    /// every base but the index.
    fn at_revision(
        &self,
        view: &View<'_>,
        path: &WorkspacePath,
        qualified: &str,
        ordinal: usize,
    ) -> Result<Option<crosscut_contracts::graph::Symbol>, DomainError> {
        let Some(file) = view.file(path)? else {
            return Ok(None);
        };
        Ok(file
            .facts
            .definitions
            .iter()
            .enumerate()
            .filter(|(at, d)| SymbolHandle::qualify(&file.containers[*at], &d.name) == qualified)
            .nth(ordinal)
            .map(|(at, _)| view.symbol(path, &file, at as u32)))
    }

    /// Breadth first from every changed symbol: its incoming edges but containment, then
    /// those of each caller, each site once and each calling symbol followed once (a changed
    /// symbol being followed already), to `depth`, at most `max_callers`.
    fn callers(
        &self,
        view: &View<'_>,
        symbols: &[ChangedSymbol],
        query: &ImpactQuery,
        gaps: &mut Gaps,
    ) -> Result<Vec<ImpactCaller>, DomainError> {
        let max = query.max_callers as usize;
        let mut callers = Vec::new();
        let mut visited: HashSet<(WorkspacePath, ByteRange)> = HashSet::new();
        let mut sites: HashSet<(WorkspacePath, ByteRange)> = HashSet::new();
        let mut queue: VecDeque<(Located, u32, u32)> = VecDeque::new();
        let mut cut = false;
        let mut push = |caller: ImpactCaller,
                        callers: &mut Vec<ImpactCaller>,
                        queue: &mut VecDeque<(Located, u32, u32)>,
                        visited: &mut HashSet<(WorkspacePath, ByteRange)>|
         -> Result<(), DomainError> {
            let key = (caller.edge.site.path.clone(), caller.edge.site.range);
            if !sites.insert(key) {
                return Ok(());
            }
            if let Some(from) = &caller.edge.from
                && caller.depth < query.depth
                && visited.insert((from.handle.path.clone(), from.handle.name_range))
                && let Some(at) = view.located(from)?
            {
                queue.push_back((at, caller.of, caller.depth + 1));
            }
            callers.push(caller);
            Ok(())
        };
        for (of, changed) in symbols.iter().enumerate() {
            match &changed.symbol {
                Some(symbol) => {
                    visited.insert((symbol.handle.path.clone(), symbol.handle.name_range));
                    if let Some(at) = view.located(symbol)? {
                        // The callers of what a changed declaration declares name both.
                        for at in view.defining(at)? {
                            let own = &at.symbol.handle;
                            visited.insert((own.path.clone(), own.name_range));
                            queue.push_back((at, of as u32, 1));
                        }
                    }
                }
                None => {
                    // A symbol the index changed that the working files no longer define has
                    // no handle at the revision: its callers are the sites still naming it.
                    if changed.change != ChangeKind::Removed {
                        gaps.push(
                            GapReason::Other,
                            format!(
                                "`{}` in `{}` is {} against the base but not defined in the \
                                 workspace's latest revision, so its callers are the sites \
                                 naming it there",
                                SymbolHandle::qualify(&changed.containers, &changed.name),
                                changed.path.as_str(),
                                match changed.change {
                                    ChangeKind::Added => "added",
                                    _ => "modified",
                                },
                            ),
                        );
                    }
                    for edge in self.naming(view, changed, gaps)? {
                        if callers.len() >= max {
                            cut = true;
                            break;
                        }
                        let caller = ImpactCaller {
                            of: of as u32,
                            depth: 1,
                            edge,
                        };
                        push(caller, &mut callers, &mut queue, &mut visited)?;
                    }
                }
            }
        }
        while let Some((at, of, depth)) = queue.pop_front() {
            view_check(view)?;
            if callers.len() >= max {
                cut = true;
                break;
            }
            let wanted = |kind: EdgeKind| kind != EdgeKind::Contains;
            let (edges, more) =
                view.incoming(&at, &[], &wanted, None, PAGE_LIMIT as usize, gaps)?;
            if more.is_some() {
                gaps.push(
                    GapReason::LimitReached,
                    format!(
                        "`{}` has more than {PAGE_LIMIT} incoming sites; its first {PAGE_LIMIT} \
                         are followed",
                        at.symbol.handle.qualified_name
                    ),
                );
            }
            for edge in edges {
                if callers.len() >= max {
                    cut = true;
                    break;
                }
                push(
                    ImpactCaller { of, depth, edge },
                    &mut callers,
                    &mut queue,
                    &mut visited,
                )?;
            }
        }
        if cut {
            gaps.push(
                GapReason::LimitReached,
                format!("the callers stopped at max_callers, {max}, with more to find"),
            );
        }
        Ok(callers)
    }

    /// The sites at the view's revision that still name a removed symbol: an edge to each
    /// definition of its name the revision has, or one unresolved when it has none.
    fn naming(
        &self,
        view: &View<'_>,
        removed: &ChangedSymbol,
        gaps: &mut Gaps,
    ) -> Result<Vec<Edge>, DomainError> {
        // Among the candidates of a site, so one that means another definition is told apart.
        let gone = Symbol {
            handle: SymbolHandle {
                revision: view.revision,
                path: removed.path.clone(),
                name_range: ByteRange {
                    start: u32::MAX,
                    end: u32::MAX,
                },
                qualified_name: SymbolHandle::qualify(&removed.containers, &removed.name),
            },
            name: removed.name.clone(),
            containers: removed.containers.clone(),
            kind: removed.kind.clone(),
            language: removed.language.clone(),
            body: ByteRange {
                start: u32::MAX,
                end: u32::MAX,
            },
            name_line: removed.lines.first,
            body_lines: removed.lines,
            // Its overloads that are left are told from it by what it took.
            signature: Box::new(removed.signature.clone()),
        };
        let candidates_in = |language: &LanguageId| -> Result<Named, DomainError> {
            let mut named = view.named_one(&removed.name, language)?;
            named.include(&gone);
            Ok(named)
        };
        let own = candidates_in(&removed.language)?;
        // The candidates of a site in another language that names any, once asked.
        let mut every = None;
        let mut edges = Vec::new();
        let mut after: Option<HitCursor> = None;
        loop {
            let page = view.symbols.references_to(
                view_cx(view),
                view.revision,
                &removed.name,
                &[],
                after.as_ref(),
                PAGE_LIMIT,
            )?;
            for hit in page.hits {
                let reference = &hit.reference;
                if !view.names(&hit.language, &removed.language)
                    || reference.kind == EdgeKind::Contains
                    || !reference.may_lead_to(&removed.kind, &removed.containers)
                {
                    continue;
                }
                let Some(file) = view.file(&hit.path)? else {
                    continue;
                };
                let from = reference
                    .enclosing
                    .map(|index| view.symbol(&hit.path, &file, index));
                let site = SiteLocation {
                    path: hit.path.clone(),
                    range: reference.range,
                    line: reference.line,
                };
                let candidates = if hit.language == removed.language {
                    &own
                } else {
                    match &mut every {
                        Some(every) => every,
                        slot => slot.insert(candidates_in(&hit.language)?),
                    }
                };
                let Meant {
                    symbols: mut named,
                    cut,
                } = view.meant(&hit.path, &file, reference, candidates)?;
                let all = named.len();
                named.retain(|symbol| symbol.handle != gone.handle);
                if named.len() == all {
                    continue;
                }
                if cut || named.len() > CANDIDATES as usize {
                    gaps.crowded(&removed.name);
                    named.truncate(CANDIDATES as usize);
                }
                if named.is_empty() {
                    edges.push(Edge {
                        from,
                        to: EdgeTarget::Unresolved(removed.name.clone()),
                        kind: reference.kind,
                        confidence: Confidence::Inferred,
                        candidates: 0,
                        site,
                    });
                } else {
                    for candidate in &named {
                        edges.push(Edge {
                            from: from.clone(),
                            to: EdgeTarget::Symbol((**candidate).clone()),
                            kind: reference.kind,
                            confidence: Confidence::Inferred,
                            candidates: named.len() as u32,
                            site: site.clone(),
                        });
                    }
                }
            }
            match page.next {
                Some(next) if edges.len() < PAGE_LIMIT as usize => after = Some(next),
                Some(_) => {
                    gaps.push(
                        GapReason::LimitReached,
                        format!(
                            "more than {PAGE_LIMIT} sites name the removed `{}`; the first are \
                             listed",
                            removed.name
                        ),
                    );
                    return Ok(edges);
                }
                None => return Ok(edges),
            }
        }
    }
}

fn view_check(view: &View<'_>) -> Result<(), DomainError> {
    view_cx(view).check().map_err(DomainError::from)
}

fn view_cx<'v>(view: &'v View<'_>) -> &'v RequestContext {
    view.cx
}
