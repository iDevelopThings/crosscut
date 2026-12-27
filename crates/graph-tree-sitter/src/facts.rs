//! Turns a tree and its query matches into [`FileFacts`].

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use crosscut_contracts::graph::{
    Arity, DefinitionFact, EdgeKind, ExtractError, FileFacts, ParameterRules, ParameterType, Reach,
    ReferenceFact, Signature, SiteFacts, Through,
};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::source::{ByteRange, LineIndex};
use tree_sitter::{Node, QueryCursor, QueryCursorOptions, StreamingIterator, Tree};

use crate::rules::{Compiled, Detail, Role};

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
    let mut found = collect(cx, rules, tree, 0, bytes, &lines)?;
    let mut errors = error_ranges(tree.root_node());
    add_injected(
        cx,
        rules,
        injected,
        bytes,
        &lines,
        (&mut found, &mut errors),
    )?;
    Ok(finish(found, errors, bytes))
}

/// Adds the facts and errors of each injected tree ([`Compiled::injections`]), whose patterns
/// come after the file's own.
fn add_injected(
    cx: &RequestContext,
    rules: &Compiled,
    injected: &[(usize, Tree)],
    bytes: &[u8],
    lines: &LineIndex,
    (found, errors): (&mut Collected, &mut Vec<ByteRange>),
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
        found.extend(collect(cx, inner, tree, offsets[*at], bytes, lines)?);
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
    let mut found = collect(cx, rules, recovered, 0, bytes, &lines)?;
    let broken = collect(cx, rules, original, 0, bytes, &lines)?;
    let on_blanked = |at: ByteRange| {
        blanked
            .iter()
            .find(|region| contains(**region, at))
            .copied()
    };
    for (pattern, mut definition) in broken.definitions {
        let Some(region) = on_blanked(definition.name_range) else {
            continue;
        };
        let body = &mut definition.body_range;
        *body = ByteRange::new(body.start.max(region.start), body.end.min(region.end))
            .expect("both hold the name");
        definition.body_lines = lines.span(*body);
        found.definitions.push((pattern, definition));
    }
    found.references.extend(
        broken
            .references
            .into_iter()
            .filter(|reference| on_blanked(reference.range).is_some()),
    );
    found.bindings.extend(
        broken
            .bindings
            .into_iter()
            .filter(|binding| on_blanked(binding.name_range).is_some()),
    );
    found.opaque.extend(broken.opaque);
    // Of what both trees read, the recovered one's stands.
    let intact = std::mem::take(&mut found);
    found.values = broken.values;
    found.receivers = broken.receivers;
    found.sets = broken.sets;
    found.arguments = broken.arguments;
    found.extend(intact);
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
        (&mut found, &mut errors),
    )?;
    Ok(finish(found, errors, bytes))
}

/// A definition and the query pattern that found it.
type Found = (usize, DefinitionFact);

/// A name whose declaration says its type, where the innermost definition holding `range`
/// reaches.
struct Binding {
    pattern: usize,
    name: String,
    name_range: ByteRange,
    range: ByteRange,
    /// [`Through::Named`] its type, [`Through::Given`] what it was set to, or
    /// [`Through::Untyped`] when the declaration says neither.
    says: Through,
}

/// What one tree's matches give. A reference whose receiver is a value holds its name as
/// [`Through::Value`] until [`finish`] looks for the value's type.
#[derive(Default)]
struct Collected {
    definitions: Vec<Found>,
    references: Vec<ReferenceFact>,
    bindings: Vec<Binding>,
    opaque: HashSet<String>,
    /// What an expression is, by its own range.
    values: HashMap<ByteRange, Value>,
    /// The expression the reference at a range is reached through, by that range.
    receivers: HashMap<ByteRange, ByteRange>,
    /// The expression the binding at a range is set to, by that range.
    sets: HashMap<ByteRange, ByteRange>,
    /// Each argument of the call whose name is at the range.
    arguments: HashMap<ByteRange, Vec<ByteRange>>,
}

/// What an expression is: `through` itself, or where `of` is another expression, that one or
/// what its member or function called `given` gives.
#[derive(Clone, Default)]
struct Value {
    through: Through,
    given: Option<(String, Option<u32>)>,
    of: Option<ByteRange>,
    points: Points,
}

/// How a value stands to the expression it is of.
#[derive(Clone, Copy, Default)]
enum Points {
    #[default]
    Itself,
    Address,
    Pointee,
}

/// `through` as what a member is looked for in, which a pointer to it is as well.
fn pointed(through: Through) -> Through {
    match through {
        Through::Pointer(of) | Through::Pointee(of) => pointed(*of),
        other => other,
    }
}

/// Whether what is declared between its type `of` and its `name` is a pointer.
fn points(of: Node<'_>, name: Node<'_>, rules: &Compiled, bytes: &[u8]) -> bool {
    let Some(typed) = &rules.parameters.typed else {
        return false;
    };
    let text = |range: std::ops::Range<usize>| String::from_utf8_lossy(&bytes[range]).into_owned();
    let follows = |node: Node<'_>| {
        let to = bytes.len().min(node.end_byte() + 16);
        let after = text(node.end_byte()..to);
        let after = after.trim_start();
        typed.pointers.iter().any(|mark| after.starts_with(mark))
    };
    if of.end_byte() > name.start_byte() {
        return follows(of);
    }
    // Of `int *a, b`, what is written for this name.
    let between = text(of.end_byte()..name.start_byte());
    let own = between.rsplit(',').next().unwrap_or_default();
    typed.pointers.iter().any(|mark| own.contains(mark)) || follows(name)
}

/// Most steps of a chain of calls and members followed from its end.
const CHAIN: usize = 16;

impl Collected {
    /// What the expression at `range` is. `steps` are those followed to it.
    fn value(&self, range: ByteRange, bytes: &[u8], steps: usize) -> Through {
        let text = String::from_utf8_lossy(&bytes[range.start as usize..range.end as usize]);
        let Some(value) = self.values.get(&range).filter(|_| steps < CHAIN) else {
            // Only a value with a name can be looked up.
            let named = text.starts_with(|c: char| c.is_alphabetic() || c == '_')
                && text.chars().all(|c| c.is_alphanumeric() || c == '_');
            return if named {
                Through::Value(text.into_owned())
            } else {
                Through::Untyped
            };
        };
        let of = match value.of {
            Some(of) => self.value(of, bytes, steps + 1),
            None => value.through.clone(),
        };
        let of = match value.points {
            Points::Itself => of,
            Points::Address => Through::Pointer(Box::new(of)),
            Points::Pointee => Through::Pointee(Box::new(of)),
        };
        match &value.given {
            Some((name, arguments)) => {
                Through::Given(name.clone(), *arguments, Box::new(pointed(of)))
            }
            None => of,
        }
    }

    /// Puts what each receiver, argument and set expression is where it is used.
    fn read_values(&mut self, bytes: &[u8]) {
        let mut references = std::mem::take(&mut self.references);
        for reference in &mut references {
            if let Some(receiver) = self.receivers.get(&reference.range) {
                reference.site.through = pointed(self.value(*receiver, bytes, 0));
            }
            if reference.kind != EdgeKind::Calls {
                continue;
            }
            let types: Vec<Through> = self
                .arguments
                .get(&reference.range)
                .into_iter()
                .flatten()
                .map(|range| self.value(*range, bytes, 0))
                .collect();
            if types.iter().any(|is| *is != Through::Untyped) {
                reference.site.types = types;
            }
        }
        self.references = references;
        let mut bindings = std::mem::take(&mut self.bindings);
        for binding in &mut bindings {
            if binding.says == Through::Untyped
                && let Some(set) = self.sets.get(&binding.name_range)
            {
                binding.says = self.value(*set, bytes, 0);
            }
        }
        self.bindings = bindings;
    }
    fn extend(&mut self, other: Collected) {
        self.definitions.extend(other.definitions);
        self.references.extend(other.references);
        self.bindings.extend(other.bindings);
        self.opaque.extend(other.opaque);
        self.values.extend(other.values);
        self.receivers.extend(other.receivers);
        self.sets.extend(other.sets);
        self.arguments.extend(other.arguments);
    }
}

/// The last name in a type's text, before any type arguments: `Widget` of `ui::Widget<int>`;
/// of a holder ([`StructuralRules::holders`]), its first argument's; of one in an external
/// scope ([`StructuralRules::external`]), with that scope.
///
/// [`StructuralRules::holders`]: crosscut_contracts::graph::StructuralRules::holders
/// [`StructuralRules::external`]: crosscut_contracts::graph::StructuralRules::external
fn type_name(text: &str, rules: &Compiled) -> Option<String> {
    // A type defined where it is used has no name of its own to give.
    if text.contains('{') {
        return None;
    }
    let (own, arguments) = match text.split_once('<') {
        Some((own, arguments)) => (own, Some(arguments)),
        None => (text, None),
    };
    let mut parts = own
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|part| !part.is_empty());
    let name = parts.next_back()?;
    let scope = parts.next_back();
    match arguments {
        Some(held) if rules.holders.iter().any(|holder| holder == name) => {
            let mut depth = 0;
            let end = held.find(|c| {
                depth += i32::from(c == '<') - i32::from(c == '>');
                depth < 0 || (depth == 0 && c == ',')
            });
            type_name(&held[..end.unwrap_or(held.len())], rules)
        }
        // Told from any other type of the name, which no view defines.
        _ => Some(match scope {
            Some(scope) if rules.external.iter().any(|external| external == scope) => {
                format!("{scope}.{name}")
            }
            _ => name.to_owned(),
        }),
    }
}

/// The least and most that a list's children count, as `rules` say; a most of `None` when one
/// stands for any number.
fn count(list: Node<'_>, rules: &ParameterRules, bytes: &[u8]) -> Arity {
    let text = |node: Node<'_>| String::from_utf8_lossy(&bytes[node.byte_range()]).into_owned();
    let mut arity = Arity {
        least: 0,
        most: Some(0),
    };
    if !rules.empty.is_empty() {
        let own: String = text(list).split_whitespace().collect();
        if rules.empty.contains(&own) {
            return arity;
        }
    }
    let mut cursor = list.walk();
    for child in list.children(&mut cursor) {
        if child.is_extra() {
            continue;
        }
        let is = |kinds: &[String]| kinds.iter().any(|kind| kind == child.kind());
        if is(&rules.object) {
            continue;
        }
        if is(&rules.any_number) {
            arity.most = None;
        } else if child.is_named() {
            arity.least += u32::from(!is(&rules.optional));
            arity.most = arity.most.map(|most| most + 1);
        }
    }
    arity
}

/// What stands in and beside parameter list `list` of the definition at `node`: what each
/// parameter takes, and what tells it from its overloads and from what it overrides.
fn beside(
    node: Node<'_>,
    list: Node<'_>,
    returns: Option<Node<'_>>,
    rules: &Compiled,
    bytes: &[u8],
) -> Signature {
    let Some(typed) = &rules.parameters.typed else {
        return Signature::default();
    };
    let text = |node: Node<'_>| String::from_utf8_lossy(&bytes[node.byte_range()]).into_owned();
    let one = |kinds: &[String], kind: &str| kinds.iter().any(|k| k == kind);
    let empty: String = text(list).split_whitespace().collect();
    let mut types = Vec::new();
    let mut object = None;
    let mut cursor = list.walk();
    for parameter in list.named_children(&mut cursor) {
        if one(&rules.parameters.object, parameter.kind()) {
            object = Some(text(parameter));
            continue;
        }
        if parameter.is_extra() || rules.parameters.empty.contains(&empty) {
            continue;
        }
        let default = parameter.child_by_field_name(&typed.value_field);
        let mut words: Vec<String> = Vec::new();
        let mut stack = vec![parameter];
        while let Some(at) = stack.pop() {
            if at.is_extra() || Some(at) == default || at.kind() == "=" {
                continue;
            }
            if one(&typed.names, at.kind()) || one(&typed.scopes, at.kind()) {
                continue;
            }
            if at.child_count() == 0 {
                words.push(text(at));
                continue;
            }
            let mut children = at.walk();
            let below: Vec<_> = at.children(&mut children).collect();
            stack.extend(below.into_iter().rev());
        }
        if !words.iter().any(|word| one(&typed.references, word)) {
            words.retain(|word| !one(&typed.by_value, word));
        }
        types.push(ParameterType {
            points: words.iter().any(|word| one(&typed.pointers, word)),
            text: words.join(" "),
            name: parameter
                .child_by_field_name(&typed.type_field)
                .and_then(|own| type_name(&text(own), rules)),
        });
    }
    let mut qualifiers = Vec::new();
    let mut overriding = false;
    let mut next = list.next_sibling();
    while let Some(at) = next {
        if one(&typed.qualifiers, at.kind()) {
            qualifiers.push(text(at));
        }
        overriding |= one(&typed.overriding, at.kind());
        next = at.next_sibling();
    }
    let mut cursor = node.walk();
    overriding |= node
        .children(&mut cursor)
        .any(|child| one(&typed.overriding, child.kind()));
    Signature {
        // `Self&& Id(this Self&& self)`: its type is in the object parameter's text.
        gives_object: returns.zip(object).is_some_and(|(returns, object)| {
            let returns = text(returns);
            object
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == returns)
        }),
        types: Some(types),
        qualifiers: qualifiers.join(" "),
        overriding,
        ..Signature::default()
    }
}

/// What `tree` matches, each definition with the pattern that found it (numbered from
/// `first_pattern`).
fn collect(
    cx: &RequestContext,
    rules: &Compiled,
    tree: &Tree,
    first_pattern: usize,
    bytes: &[u8],
    lines: &LineIndex,
) -> Result<Collected, ExtractError> {
    let mut all = Collected::default();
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
        let mut details: Vec<(Detail, Node<'_>)> = Vec::new();
        for capture in found.captures() {
            match &rules.roles[capture.index as usize] {
                Role::Name => name = Some(capture.node),
                Role::Helper => {
                    if body_from == Some(capture.index) {
                        from = Some(capture.node);
                    }
                }
                Role::Detail(detail) => details.push((*detail, capture.node)),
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
        // An expression has no name to give: itself stands for it.
        if let (Some((Role::Value, node)), None) = (&role, name) {
            name = Some(*node);
        }
        let (Some((role, node)), Some(name)) = (role, name) else {
            return Err(ExtractError::Incomplete(format!(
                "pattern {} matched without both a role and @name",
                found.pattern_index
            )));
        };
        let outside = &rules.not_in[found.pattern_index];
        if !outside.is_empty()
            && node
                .parent()
                .is_some_and(|parent| outside.iter().any(|kind| kind == parent.kind()))
        {
            continue;
        }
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
        let detail = |wanted: Detail| {
            details
                .iter()
                .find(|(detail, _)| *detail == wanted)
                .map(|(_, node)| *node)
        };
        let words = |node: Node<'_>| String::from_utf8_lossy(&bytes[node.byte_range()]);
        let of_type = detail(Detail::Type).and_then(|node| type_name(&words(node), rules));
        let is_pointer = detail(Detail::Type).is_some_and(|of| points(of, name, rules, bytes));
        let declared = |name: String| match is_pointer {
            true => Through::Pointer(Box::new(Through::Named(name))),
            false => Through::Named(name),
        };
        let through = if let Some(scope) = detail(Detail::Scope) {
            type_name(&words(scope), rules).map_or(Through::Unknown, Through::Named)
        } else if detail(Detail::Own).is_some() {
            Through::Own
        } else if detail(Detail::Bare).is_some() {
            Through::Bare
        } else {
            Through::Unknown
        };
        let receiver = detail(Detail::Receiver).map(range).transpose()?;
        let address = detail(Detail::Address).map(range).transpose()?;
        let pointee = detail(Detail::Pointee).map(range).transpose()?;
        match role {
            Role::Binding => {
                if let Some(set) = detail(Detail::Set) {
                    all.sets.insert(name_range, range(set)?);
                }
                all.bindings.push(Binding {
                    pattern: first_pattern + found.pattern_index,
                    name: text,
                    name_range,
                    range: range(node)?,
                    says: of_type.map_or(Through::Untyped, declared),
                });
            }
            Role::Opaque => {
                all.opaque.insert(text);
            }
            Role::Value => {
                // A literal's type may be written as a pointer.
                let literal = rules.typed[found.pattern_index].as_deref().map(|own| {
                    let marks = rules.parameters.typed.iter().flat_map(|t| &t.pointers);
                    let to = marks
                        .filter_map(|mark| own.strip_suffix(mark.as_str()))
                        .next();
                    (to.unwrap_or(own).trim_end().to_owned(), to.is_some())
                });
                let literal_points = literal.as_ref().is_some_and(|(_, points)| *points);
                let value = Value {
                    through: match literal {
                        Some((name, _)) => Through::Named(name),
                        None => through,
                    },
                    given: detail(Detail::Given).map(|given| {
                        let list = detail(Detail::Arguments);
                        let count =
                            list.and_then(|list| count(list, &rules.parameters, bytes).most);
                        (words(given).into_owned(), count)
                    }),
                    of: receiver.or(address).or(pointee),
                    points: match (address, pointee) {
                        (Some(_), _) => Points::Address,
                        (_, Some(_)) => Points::Pointee,
                        _ if literal_points => Points::Address,
                        _ => Points::Itself,
                    },
                };
                // Of two patterns, the one that names a type.
                let named = matches!(value.through, Through::Named(_)) && value.given.is_none();
                let at = range(node)?;
                if named || !all.values.contains_key(&at) {
                    all.values.insert(at, value);
                }
            }
            Role::Definition(kind, declares) => {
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
                let callable = detail(Detail::Parameters).is_some();
                if let Some(name) = of_type.clone().filter(|_| !callable) {
                    all.bindings.push(Binding {
                        pattern: first_pattern + found.pattern_index,
                        name: text.clone(),
                        name_range,
                        range: body_range,
                        says: declared(name),
                    });
                }
                all.definitions.push((
                    first_pattern + found.pattern_index,
                    DefinitionFact {
                        name: text,
                        kind,
                        name_range,
                        body_range,
                        name_line: lines.line(name_range.start),
                        body_lines: lines.span(body_range),
                        container: None,
                        signature: match detail(Detail::Parameters) {
                            None => Signature {
                                declares,
                                of_type,
                                points: is_pointer,
                                ..Signature::default()
                            },
                            Some(list) => Signature {
                                declares,
                                of_type,
                                points: is_pointer,
                                parameters: Some(count(list, &rules.parameters, bytes)),
                                ..beside(node, list, detail(Detail::Type), rules, bytes)
                            },
                        },
                    },
                ));
            }
            Role::Reference(kind, reach) => {
                if let Some(list) = detail(Detail::Arguments) {
                    let mut cursor = list.walk();
                    let given = list
                        .named_children(&mut cursor)
                        .filter(|child| !child.is_extra())
                        .map(range)
                        .collect::<Result<_, _>>()?;
                    all.arguments.insert(name_range, given);
                }
                if let Some(receiver) = receiver {
                    all.receivers.insert(name_range, receiver);
                }
                all.references.push(ReferenceFact {
                    name: text,
                    kind,
                    range: name_range,
                    line: lines.line(name_range.start),
                    enclosing: None,
                    reach,
                    site: SiteFacts {
                        arguments: detail(Detail::Arguments).and_then(|list| {
                            let given = count(list, &rules.parameters, bytes);
                            given.most
                        }),
                        through,
                        types: Vec::new(),
                    },
                });
            }
            Role::Name | Role::Helper | Role::Detail(_) => unreachable!("only roles are kept"),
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
    Ok(all)
}

fn finish(mut found: Collected, error_ranges: Vec<ByteRange>, bytes: &[u8]) -> FileFacts {
    found.read_values(bytes);
    let Collected {
        mut definitions,
        references,
        bindings,
        opaque,
        ..
    } = found;
    // One name defines one thing, as the pattern first in the query says.
    definitions.sort_by_key(|(pattern, d)| (d.name_range.start, d.name_range.end, *pattern));
    definitions.dedup_by(|b, a| a.1.name_range == b.1.name_range);
    let definitions = nest(definitions.into_iter().map(|(_, d)| d).collect());
    let mut definitions = definitions;
    for definition in &mut definitions {
        let of_type = &mut definition.signature.of_type;
        if of_type.as_ref().is_some_and(|name| opaque.contains(name)) {
            *of_type = None;
        }
        for each in definition.signature.types.iter_mut().flatten() {
            if each.name.as_ref().is_some_and(|name| opaque.contains(name)) {
                each.name = None;
            }
        }
    }
    let mut references = enclose(references, &definitions);
    name_receivers(&mut references, &definitions, bindings, &opaque);
    FileFacts {
        definitions,
        references,
        error_ranges,
    }
}

/// Most values followed to say what one is, as `a` set to `b.x()` and `b` to `c`.
const FOLLOWED: usize = 4;

/// `through` with each value a declaration `find` finds explains replaced by what that says.
fn settle<'b>(
    through: Through,
    scope: Option<u32>,
    at: u32,
    find: &impl Fn(&str, Option<u32>, u32) -> Option<&'b Binding>,
    opaque: &HashSet<String>,
    followed: usize,
) -> Through {
    match through {
        Through::Value(value) => match find(&value, scope, at) {
            None => Through::Value(value),
            Some(_) if followed == FOLLOWED => Through::Untyped,
            Some(binding) => settle(
                binding.says.clone(),
                scope,
                binding.name_range.start,
                find,
                opaque,
                followed + 1,
            ),
        },
        Through::Given(name, arguments, of) => {
            let of = pointed(settle(*of, scope, at, find, opaque, followed));
            Through::Given(name, arguments, Box::new(of))
        }
        Through::Pointer(of) => {
            Through::Pointer(Box::new(settle(*of, scope, at, find, opaque, followed)))
        }
        Through::Pointee(of) => match settle(*of, scope, at, find, opaque, followed) {
            Through::Pointer(of) => *of,
            of => Through::Pointee(Box::new(of)),
        },
        Through::Named(name) if opaque.contains(&name) => Through::Untyped,
        other => other,
    }
}

/// Replaces each reference's receiver value ([`Through::Value`]) with the type its declaration
/// says, looked for in the definitions holding the reference, innermost first: the last
/// declaration of the name before the reference, else the first after it. A value this file
/// does not declare stays; one whose type is not said, or is `opaque`, says only that it is a
/// value ([`Through::Untyped`]). A member
/// named by its bare name ([`Through::Bare`]) that is such a value's name, or outside every
/// definition, is no member and goes.
fn name_receivers(
    references: &mut Vec<ReferenceFact>,
    definitions: &[DefinitionFact],
    mut bindings: Vec<Binding>,
    opaque: &HashSet<String>,
) {
    // A type nobody can look up is no reference to one.
    references.retain(|r| r.reach != Reach::Type || !opaque.contains(&r.name));
    for reference in references.iter_mut() {
        if matches!(&reference.site.through, Through::Named(name) if opaque.contains(name)) {
            reference.site.through = Through::Unknown;
        }
    }
    let bare_member =
        |r: &ReferenceFact| r.reach == Reach::Member && r.site.through == Through::Bare;
    if !references.iter().any(|r| {
        matches!(r.site.through, Through::Value(_) | Through::Given(..))
            || !r.site.types.is_empty()
            || bare_member(r)
    }) {
        return;
    }
    bindings.sort_by_key(|b| {
        (
            b.name_range.start,
            b.name_range.end,
            b.says == Through::Untyped,
            b.pattern,
        )
    });
    bindings.dedup_by(|b, a| b.name_range == a.name_range);
    // By the definition holding it and its name, in position order.
    let mut declared: HashMap<(Option<u32>, &str), Vec<&Binding>> = HashMap::new();
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    for binding in &bindings {
        while next < definitions.len() && definitions[next].body_range.start <= binding.range.start
        {
            open.push(next);
            next += 1;
        }
        // A definition's own binding is its container's, as a field is its type's.
        let holds = |&at: &usize| {
            contains(definitions[at].body_range, binding.range)
                && definitions[at].name_range != binding.name_range
        };
        open.retain(|&at| definitions[at].body_range.end >= binding.range.start);
        let holder = open.iter().rev().copied().find(holds).map(|at| at as u32);
        declared
            .entry((holder, binding.name.as_str()))
            .or_default()
            .push(binding);
    }
    let find = |value: &str, mut scope: Option<u32>, at: u32| loop {
        if let Some(list) = declared.get(&(scope, value)) {
            let before = list.partition_point(|b| b.name_range.start < at);
            return Some(list[before.saturating_sub(1)]);
        }
        scope = definitions[scope? as usize].container;
    };
    references.retain_mut(|reference| {
        let at = reference.range.start;
        if !bare_member(reference) {
            let through = std::mem::take(&mut reference.site.through);
            let through = settle(through, reference.enclosing, at, &find, opaque, 0);
            reference.site.through = pointed(through);
            for is in &mut reference.site.types {
                let own = std::mem::take(is);
                *is = settle(own, reference.enclosing, at, &find, opaque, 0);
            }
            return true;
        }
        if reference.enclosing.is_none() {
            return false;
        }
        // A type's own field declares a value too, which is the member named.
        find(&reference.name, reference.enclosing, at).is_none_or(|binding| {
            definitions
                .iter()
                .any(|d| d.name_range == binding.name_range)
        })
    });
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
    // A directive on a last line with no line end lacks only that, which the tree shows as an
    // error of the directive's node and of none of its children. Nothing in it is unread.
    let end = root.end_byte();
    let at_end = |node: &Node<'_>| {
        !node.is_error() && !node.is_missing() && *node != root && node.end_byte() == end
    };
    loop {
        let node = cursor.node();
        let descend = if node.is_error()
            || node.is_missing()
            || (node.has_error() && !node.children(&mut children).any(|c| c.has_error()))
        {
            if !at_end(&node) {
                nodes.push(node);
            }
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
            signature: Signature::default(),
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
            site: SiteFacts::default(),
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
