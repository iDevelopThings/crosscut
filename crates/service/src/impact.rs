//! Change impact for [`StoredGraph`]: the definitions a set of changed files touches, and
//! their callers to a bounded depth.
//!
//! A file's two versions are diffed by line (`imara-diff`). A changed line belongs to the
//! innermost definition whose lines hold it, on the side it is on, so a removed line belongs to
//! what held it before. A definition is matched across the two versions by its qualified name: one only after is added, one only before is removed,
//! one on both sides with a changed line of its own is modified. Callers are the incoming
//! edges of each touched symbol at the answer's revision, as [`crate::edges`] finds them, then
//! of each caller, breadth first, each site once and each calling symbol followed once; a
//! removed symbol's callers are the sites that still name it.

use std::collections::{HashSet, VecDeque};

use crosscut_contracts::analysis::{
    ChangeImpact, ChangeKind, ChangeSet, ChangedFile, ChangedFileSummary, ChangedSymbol,
    FileVersion, ImpactCaller, ImpactQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Confidence, GapReason};
use crosscut_contracts::graph::{Edge, EdgeKind, EdgeTarget, FileFacts, GraphResult, SymbolHandle};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::source::{ByteRange, SourceLocation, WorkspacePath};
use crosscut_contracts::store::{HitCursor, PAGE_LIMIT};
use imara_diff::{Algorithm, Diff, InternedInput};

use crate::edges::{Gaps, Located, View, answer};
use crate::graph::StoredGraph;

/// Most changed symbols one answer lists.
pub const MAX_CHANGED_SYMBOLS: usize = 512;

/// The lines, numbered from 0, that each side of a file changed: removed or replaced
/// before, inserted or replacing after.
struct Lines {
    before: Vec<u32>,
    after: Vec<u32>,
}

fn changed_lines(before: &[u8], after: &[u8]) -> Lines {
    let input = InternedInput::new(before, after);
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut lines = Lines {
        before: Vec::new(),
        after: Vec::new(),
    };
    for hunk in diff.hunks() {
        lines.before.extend(hunk.before.clone());
        lines.after.extend(hunk.after.clone());
    }
    lines
}

/// One version's definitions, with their qualified names.
struct Side<'f> {
    facts: &'f FileFacts,
    qualified: Vec<String>,
    containers: Vec<Vec<String>>,
}

impl<'f> Side<'f> {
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

/// What one file's change touches, in definition order on each side.
fn touched(file: &ChangedFile) -> (Vec<(ChangeKind, bool, usize)>, bool) {
    let empty = FileFacts::default();
    let before = facts_of(&file.before);
    let after = facts_of(&file.after);
    let before_side = Side::new(before.map_or(&empty, |(f, _)| f));
    let after_side = Side::new(after.map_or(&empty, |(f, _)| f));
    let lines = changed_lines(
        file.before.as_ref().map_or(&[][..], |v| &v.bytes),
        file.after.as_ref().map_or(&[][..], |v| &v.bytes),
    );
    let mut outside = false;
    // (after side?, index) of each owning definition.
    let mut owners: Vec<(bool, usize)> = Vec::new();
    for (on_after, side, changed) in [
        (true, &after_side, &lines.after),
        (false, &before_side, &lines.before),
    ] {
        let held = side.owners();
        for line in changed {
            match held.get(*line as usize).copied().flatten() {
                Some(at) => owners.push((on_after, at as usize)),
                None => outside = true,
            }
        }
    }
    let after_names: HashSet<&str> = after_side.qualified.iter().map(String::as_str).collect();
    let before_names: HashSet<&str> = before_side.qualified.iter().map(String::as_str).collect();
    let mut seen: HashSet<(bool, usize)> = HashSet::new();
    let mut found = Vec::new();
    // Every definition of only one side is added or removed, whether or not a line of its own
    // changed: its lines may all belong to definitions inside it.
    for (at, name) in after_side.qualified.iter().enumerate() {
        if !before_names.contains(name.as_str()) && seen.insert((true, at)) {
            found.push((ChangeKind::Added, true, at));
        }
    }
    for (at, name) in before_side.qualified.iter().enumerate() {
        if !after_names.contains(name.as_str()) && seen.insert((false, at)) {
            found.push((ChangeKind::Removed, false, at));
        }
    }
    for (on_after, at) in owners {
        // A modified definition is named on the after side.
        let (on_after, at) = if on_after {
            (true, at)
        } else {
            let name = &before_side.qualified[at];
            match after_side.qualified.iter().position(|n| n == name) {
                Some(after_at) => (true, after_at),
                None => (false, at),
            }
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
        let view = View::new(self, cx, snapshot.revision());
        let mut gaps = Gaps::default();
        for gap in changes.gaps {
            gaps.push(gap.reason, gap.detail);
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
            let (found, outside) = touched(file);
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
                let version = if on_after { &file.after } else { &file.before };
                let Some((facts, language)) = facts_of(version) else {
                    continue;
                };
                let side = Side::new(facts);
                let definition = &facts.definitions[at];
                symbols.push(ChangedSymbol {
                    change: kind,
                    path: file.path.clone(),
                    name: definition.name.clone(),
                    containers: side.containers[at].clone(),
                    kind: definition.kind.clone(),
                    language: language.clone(),
                    lines: definition.body_lines,
                    symbol: match kind {
                        ChangeKind::Removed => None,
                        _ => self.at_revision(&view, &file.path, &side.qualified[at])?,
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
            },
        )
    }

    /// The definition of `qualified` in `path` at the view's revision, if it has one.
    fn at_revision(
        &self,
        view: &View<'_>,
        path: &WorkspacePath,
        qualified: &str,
    ) -> Result<Option<crosscut_contracts::graph::Symbol>, DomainError> {
        let Some(file) = view.file(path)? else {
            return Ok(None);
        };
        Ok(file
            .facts
            .definitions
            .iter()
            .enumerate()
            .find(|(at, d)| SymbolHandle::qualify(&file.containers[*at], &d.name) == qualified)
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
                        queue.push_back((at, of as u32, 1));
                    }
                }
                None if changed.change == ChangeKind::Removed => {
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
                None => {}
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
        let candidates = view.candidates_of(&removed.name, &removed.language, gaps)?;
        let mut edges = Vec::new();
        let mut after: Option<HitCursor> = None;
        loop {
            let page = self.symbols.references_to(
                view_cx(view),
                view.revision,
                &removed.name,
                &[],
                after.as_ref(),
                PAGE_LIMIT,
            )?;
            for hit in page.hits {
                let reference = &hit.reference;
                if hit.language != removed.language
                    || reference.kind == EdgeKind::Contains
                    || !reference.reach.admits(&removed.kind, &removed.containers)
                {
                    continue;
                }
                let from = match (reference.enclosing, view.file(&hit.path)?) {
                    (Some(index), Some(file)) => Some(view.symbol(&hit.path, &file, index)),
                    _ => None,
                };
                let site = SourceLocation {
                    path: hit.path.clone(),
                    range: reference.range,
                };
                let named: Vec<_> = candidates
                    .iter()
                    .filter(|c| reference.reach.admits(&c.kind, &c.containers))
                    .collect();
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
                            to: EdgeTarget::Symbol((*candidate).clone()),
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
