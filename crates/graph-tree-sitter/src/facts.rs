//! Turns a tree and its query matches into [`FileFacts`].

use std::collections::HashSet;
use std::ops::ControlFlow;

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, ExtractError, FileFacts, Reach, ReferenceFact,
};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::source::{ByteRange, LineIndex};
use tree_sitter::{Node, QueryCursor, QueryCursorOptions, StreamingIterator, Tree};

use crate::rules::{Compiled, Role};

/// The facts of `tree`, parsed from `bytes`, under `rules`. Deterministic: the same tree
/// shape over the same bytes gives the same facts in the same order, however it was parsed.
pub(crate) fn extract(
    cx: &RequestContext,
    rules: &Compiled,
    tree: &Tree,
    injected: &[(usize, Tree)],
    bytes: &[u8],
) -> Result<FileFacts, ExtractError> {
    let lines = LineIndex::of_bytes(bytes).ok_or(ExtractError::TooLarge)?;
    let (mut definitions, mut references) = collect(cx, rules, tree, 0, bytes, &lines)?;
    let mut errors = error_ranges(tree.root_node());
    add_injected(
        cx,
        rules,
        injected,
        bytes,
        &lines,
        (&mut definitions, &mut references, &mut errors),
    )?;
    Ok(finish(definitions, references, errors))
}

/// Adds the facts and errors of each injected tree ([`Compiled::injections`]), whose patterns
/// come after the file's own.
fn add_injected(
    cx: &RequestContext,
    rules: &Compiled,
    injected: &[(usize, Tree)],
    bytes: &[u8],
    lines: &LineIndex,
    (definitions, references, errors): (
        &mut Vec<Found>,
        &mut Vec<ReferenceFact>,
        &mut Vec<ByteRange>,
    ),
) -> Result<(), ExtractError> {
    if injected.is_empty() {
        return Ok(());
    }
    let mut offsets = Vec::with_capacity(rules.injections.len());
    let mut next = rules.query.pattern_count();
    for (_, inner) in &rules.injections {
        offsets.push(next);
        next += inner.query.pattern_count();
    }
    for (at, tree) in injected {
        let inner = &rules.injections[*at].1;
        let (found, referred) = collect(cx, inner, tree, offsets[*at], bytes, lines)?;
        definitions.extend(found);
        references.extend(referred);
        errors.extend(error_ranges(tree.root_node()));
    }
    errors.sort_by_key(|error| (error.start, error.end));
    errors.dedup();
    Ok(())
}

/// The facts of a file whose own tree has errors, from the tree [`crate::recover`] parsed
/// with the broken regions `blanked`: its facts, and those `original` finds in a blanked
/// region, each definition's body cut to that region. The error ranges are the original's
/// in a blanked region, the region itself where it has none, and what the recovered tree
/// still has.
pub(crate) fn extract_recovered(
    cx: &RequestContext,
    rules: &Compiled,
    original: &Tree,
    recovered: &Tree,
    blanked: &[ByteRange],
    injected: &[(usize, Tree)],
    bytes: &[u8],
) -> Result<FileFacts, ExtractError> {
    let lines = LineIndex::of_bytes(bytes).ok_or(ExtractError::TooLarge)?;
    let (mut definitions, mut references) = collect(cx, rules, recovered, 0, bytes, &lines)?;
    let (broken_definitions, broken_references) = collect(cx, rules, original, 0, bytes, &lines)?;
    let on_blanked = |at: ByteRange| {
        blanked
            .iter()
            .find(|region| contains(**region, at))
            .copied()
    };
    for (pattern, mut definition) in broken_definitions {
        let Some(region) = on_blanked(definition.name_range) else {
            continue;
        };
        let body = &mut definition.body_range;
        *body = ByteRange::new(body.start.max(region.start), body.end.min(region.end))
            .expect("both hold the name");
        definition.body_lines = lines.span(*body);
        definitions.push((pattern, definition));
    }
    references.extend(
        broken_references
            .into_iter()
            .filter(|reference| on_blanked(reference.range).is_some()),
    );
    let original_errors = error_ranges(original.root_node());
    let mut errors = Vec::new();
    for region in blanked {
        let before = errors.len();
        errors.extend(
            original_errors
                .iter()
                .filter(|error| region.start <= error.start && error.start <= region.end),
        );
        if errors.len() == before {
            errors.push(*region);
        }
    }
    errors.extend(error_ranges(recovered.root_node()));
    errors.sort_by_key(|error| (error.start, error.end));
    errors.dedup();
    add_injected(
        cx,
        rules,
        injected,
        bytes,
        &lines,
        (&mut definitions, &mut references, &mut errors),
    )?;
    Ok(finish(definitions, references, errors))
}

/// A definition and the query pattern that found it.
type Found = (usize, DefinitionFact);

/// Every definition, with the pattern that found it (numbered from `first_pattern`), and
/// every reference `tree` matches.
fn collect(
    cx: &RequestContext,
    rules: &Compiled,
    tree: &Tree,
    first_pattern: usize,
    bytes: &[u8],
    lines: &LineIndex,
) -> Result<(Vec<Found>, Vec<ReferenceFact>), ExtractError> {
    let mut definitions = Vec::new();
    let mut references = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut stop = |_: &_| {
        if cx.interruption().is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut matches = cursor.matches_with_options(
        &rules.query,
        tree.root_node(),
        bytes,
        QueryCursorOptions::new().progress_callback(&mut stop),
    );
    while let Some(found) = matches.next() {
        let mut role = None;
        let mut name = None;
        let body_from = rules.body_from[found.pattern_index];
        let mut from = None;
        for capture in found.captures() {
            match &rules.roles[capture.index as usize] {
                Role::Name => name = Some(capture.node),
                Role::Helper => {
                    if body_from == Some(capture.index) {
                        from = Some(capture.node);
                    }
                }
                other => {
                    if role.replace((other.clone(), capture.node)).is_some() {
                        return Err(ExtractError::Incomplete(format!(
                            "pattern {} captures two definitions or references",
                            found.pattern_index
                        )));
                    }
                }
            }
        }
        let (Some((role, node)), Some(name)) = (role, name) else {
            return Err(ExtractError::Incomplete(format!(
                "pattern {} matched without both a role and @name",
                found.pattern_index
            )));
        };
        // Error recovery can supply a missing name, which names nothing.
        if name.is_missing() || name.byte_range().is_empty() {
            continue;
        }
        let mut name_range = range(name)?;
        if let Some(narrow) = &rules.names[found.pattern_index] {
            let captured = &bytes[name.byte_range()];
            let Some(part) = narrow
                .captures(captured)
                .and_then(|groups| groups.get(1).or_else(|| groups.get(0)))
                .filter(|part| !part.is_empty())
            else {
                continue;
            };
            name_range = ByteRange::new(
                name_range.start + part.start() as u32,
                name_range.start + part.end() as u32,
            )
            .expect("a match ends where it starts or later");
        }
        let text =
            String::from_utf8_lossy(&bytes[name_range.start as usize..name_range.end as usize])
                .into_owned();
        match role {
            Role::Definition(kind) => {
                let mut body_range = range(node)?;
                if let Some(from) = from {
                    body_range = ByteRange::new(range(from)?.start, body_range.end)
                        .filter(|_| from.start_byte() >= node.start_byte())
                        .ok_or_else(|| {
                            ExtractError::Incomplete(format!(
                                "pattern {}: #body-from! names a node outside the definition",
                                found.pattern_index
                            ))
                        })?;
                }
                definitions.push((
                    first_pattern + found.pattern_index,
                    DefinitionFact {
                        name: text,
                        kind,
                        name_range,
                        body_range,
                        name_line: lines.line(name_range.start),
                        body_lines: lines.span(body_range),
                        container: None,
                    },
                ));
            }
            Role::Reference(kind, reach) => references.push(ReferenceFact {
                name: text,
                kind,
                range: name_range,
                line: lines.line(name_range.start),
                enclosing: None,
                reach,
            }),
            Role::Name | Role::Helper => unreachable!("only roles are kept"),
        }
    }
    drop(matches);
    if let Some(interruption) = cx.interruption() {
        return Err(ExtractError::Interrupted(interruption));
    }
    if cursor.did_exceed_match_limit() {
        return Err(ExtractError::Incomplete(
            "the query exceeded its match limit".into(),
        ));
    }
    Ok((definitions, references))
}

fn finish(
    mut definitions: Vec<Found>,
    references: Vec<ReferenceFact>,
    error_ranges: Vec<ByteRange>,
) -> FileFacts {
    // One name defines one thing, as the pattern first in the query says.
    definitions.sort_by_key(|(pattern, d)| (d.name_range.start, d.name_range.end, *pattern));
    definitions.dedup_by(|b, a| a.1.name_range == b.1.name_range);
    let definitions = nest(definitions.into_iter().map(|(_, d)| d).collect());
    let references = enclose(references, &definitions);
    FileFacts {
        definitions,
        references,
        error_ranges,
    }
}

fn range(node: Node<'_>) -> Result<ByteRange, ExtractError> {
    let start = u32::try_from(node.start_byte()).map_err(|_| ExtractError::TooLarge)?;
    let end = u32::try_from(node.end_byte()).map_err(|_| ExtractError::TooLarge)?;
    Ok(ByteRange::new(start, end).expect("a node ends where it starts or later"))
}

fn contains(outer: ByteRange, inner: ByteRange) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// Sorts definitions by position, outer before inner, drops a definition two patterns found
/// alike, and gives each the innermost definition whose body holds it.
fn nest(mut definitions: Vec<DefinitionFact>) -> Vec<DefinitionFact> {
    definitions.sort_by(|a, b| {
        (
            a.body_range.start,
            std::cmp::Reverse(a.body_range.end),
            a.name_range.start,
        )
            .cmp(&(
                b.body_range.start,
                std::cmp::Reverse(b.body_range.end),
                b.name_range.start,
            ))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    definitions.dedup_by(|b, a| {
        a.kind == b.kind && a.name_range == b.name_range && a.body_range == b.body_range
    });
    let mut open: Vec<usize> = Vec::new();
    for at in 0..definitions.len() {
        while let Some(&top) = open.last() {
            // Definitions with one body, such as fields declared together, are siblings.
            let outer = definitions[top].body_range;
            if outer != definitions[at].body_range && contains(outer, definitions[at].body_range) {
                break;
            }
            open.pop();
        }
        definitions[at].container = open.last().map(|&top| top as u32);
        open.push(at);
    }
    definitions
}

/// Sorts references by position, drops one at a definition's own name, one two patterns
/// found alike (of a [`Reach::Any`] and a [`Reach::Member`] one at one site, the member one)
/// and a plain `References` one at a site with a more specific kind, other than `Contains`,
/// which says where a definition belongs rather than what it refers to; and gives each the
/// innermost definition whose body holds it. Linear after sorting, with `definitions` in
/// [`nest`]'s order.
fn enclose(
    mut references: Vec<ReferenceFact>,
    definitions: &[DefinitionFact],
) -> Vec<ReferenceFact> {
    let names: HashSet<ByteRange> = definitions.iter().map(|d| d.name_range).collect();
    references.retain(|reference| !names.contains(&reference.range));
    references.sort_by(|a, b| {
        (a.range.start, a.range.end, a.kind, a.reach).cmp(&(
            b.range.start,
            b.range.end,
            b.kind,
            b.reach,
        ))
    });
    references.dedup_by(|b, a| a.kind == b.kind && a.range == b.range);
    let specific: HashSet<ByteRange> = references
        .iter()
        .filter(|r| !matches!(r.kind, EdgeKind::References | EdgeKind::Contains))
        .map(|r| r.range)
        .collect();
    references.retain(|r| r.kind != EdgeKind::References || !specific.contains(&r.range));
    drop_members_inside_names(&mut references, definitions);

    // One sweep in position order with the chain of open definitions. Syntax nodes nest or
    // are disjoint, so a definition that does not hold this reference holds no later one.
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    for reference in &mut references {
        while next < definitions.len()
            && definitions[next].body_range.start <= reference.range.start
        {
            let body = definitions[next].body_range;
            // Of two with one body the later ends on top, as `nest` orders them.
            while open
                .last()
                .is_some_and(|&top| !contains(definitions[top].body_range, body))
            {
                open.pop();
            }
            open.push(next);
            next += 1;
        }
        while open
            .last()
            .is_some_and(|&top| !contains(definitions[top].body_range, reference.range))
        {
            open.pop();
        }
        reference.enclosing = open.last().map(|&top| top as u32);
    }
    references
}

/// Drops each [`Reach::Member`] reference that lies inside a longer name a definition or
/// another reference already takes, such as a part of a dotted namespace or import: it is
/// part of that name, not a member. `references` is in position order.
fn drop_members_inside_names(references: &mut Vec<ReferenceFact>, definitions: &[DefinitionFact]) {
    if !references.iter().any(|r| r.reach == Reach::Member) {
        return;
    }
    let mut names: Vec<ByteRange> = definitions
        .iter()
        .map(|d| d.name_range)
        .chain(
            references
                .iter()
                .filter(|r| r.reach == Reach::Any)
                .map(|r| r.range),
        )
        .collect();
    names.sort_by_key(|range| (range.start, range.end));
    // The furthest end of the names starting at or before each one.
    let mut furthest = Vec::with_capacity(names.len());
    let mut end = 0;
    for range in &names {
        end = end.max(range.end);
        furthest.push(end);
    }
    references.retain(|r| {
        if r.reach != Reach::Member {
            return true;
        }
        let before = names.partition_point(|range| range.start <= r.range.start);
        before == 0 || furthest[before - 1] < r.range.end
    });
}

/// The ranges of every error and missing node, not descending into an error. A missing
/// token a grammar hides, which no cursor visits, is reported as the visible node holding it,
/// unless another child of that node has an error: then only that child is reported.
pub(crate) fn error_ranges(root: Node<'_>) -> Vec<ByteRange> {
    error_nodes(root)
        .into_iter()
        .filter_map(|node| range(node).ok())
        .collect()
}

/// The nodes [`error_ranges`] reports, in position order.
pub(crate) fn error_nodes(root: Node<'_>) -> Vec<Node<'_>> {
    let mut nodes = Vec::new();
    if !root.has_error() {
        return nodes;
    }
    let mut cursor = root.walk();
    let mut children = root.walk();
    loop {
        let node = cursor.node();
        let descend = if node.is_error()
            || node.is_missing()
            || (node.has_error() && !node.children(&mut children).any(|c| c.has_error()))
        {
            nodes.push(node);
            false
        } else {
            node.has_error()
        };
        if descend && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return nodes;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::graph::SymbolKind;
    use crosscut_contracts::source::LineSpan;

    fn definition(name: &str, body: (u32, u32), at: u32) -> DefinitionFact {
        DefinitionFact {
            name: name.into(),
            kind: SymbolKind::Function,
            name_range: ByteRange::new(at, at + name.len() as u32).unwrap(),
            body_range: ByteRange::new(body.0, body.1).unwrap(),
            name_line: 0,
            body_lines: LineSpan { first: 0, last: 0 },
            container: None,
        }
    }

    #[test]
    fn definitions_nest_by_their_bodies_and_duplicates_collapse() {
        let nested = nest(vec![
            definition("inner", (10, 20), 11),
            definition("after", (30, 40), 31),
            definition("outer", (0, 50), 1),
            definition("inner", (10, 20), 11),
            definition("deeper", (12, 18), 13),
            definition("sibling", (12, 18), 15),
        ]);
        let shape: Vec<_> = nested
            .iter()
            .map(|d| (d.name.as_str(), d.container))
            .collect();
        assert_eq!(
            shape,
            [
                ("outer", None),
                ("inner", Some(0)),
                ("deeper", Some(1)),
                ("sibling", Some(1)),
                ("after", Some(0)),
            ]
        );
    }

    #[test]
    fn references_take_the_innermost_definition_and_skip_definition_names() {
        let definitions = nest(vec![
            definition("outer", (0, 50), 1),
            definition("inner", (10, 20), 11),
        ]);
        let reference = |at: u32| ReferenceFact {
            name: "x".into(),
            kind: EdgeKind::Calls,
            range: ByteRange::new(at, at + 1).unwrap(),
            line: 0,
            enclosing: None,
            reach: Reach::Any,
        };
        let mut at_name = reference(11);
        at_name.range = definitions[1].name_range;
        let enclosed = enclose(
            vec![
                reference(15),
                reference(60),
                reference(5),
                at_name,
                reference(15),
            ],
            &definitions,
        );
        let shape: Vec<_> = enclosed
            .iter()
            .map(|r| (r.range.start, r.enclosing))
            .collect();
        assert_eq!(shape, [(5, Some(0)), (15, Some(1)), (60, None)]);
    }
}
