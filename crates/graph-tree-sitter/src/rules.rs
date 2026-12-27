//! A plugin's [`StructuralRules`] compiled once: the grammar, the query, and what each capture
//! of the query means.

use crosscut_contracts::graph::{
    EdgeKind, GrammarEntry, ParameterRules, Reach, StructuralRules, SymbolKind,
};
use regex::bytes::Regex;
use tree_sitter::{Language, Parser, Query, QueryPredicateArg};

/// What one capture of a tags query stands for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    /// A definition, and whether it only declares.
    Definition(SymbolKind, bool),
    Reference(EdgeKind, Reach),
    /// A name with a declared type that is no definition.
    Binding,
    /// A name standing for a type nobody can look up.
    Opaque,
    /// An expression, and what it is.
    Value,
    Name,
    /// Beside a definition, reference or binding: what is known of it.
    Detail(Detail),
    /// Free for the query's own predicates.
    Helper,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Detail {
    Parameters,
    Arguments,
    Type,
    Scope,
    Receiver,
    Given,
    Set,
    Address,
    Pointee,
    Own,
    Bare,
}

pub(crate) struct Compiled {
    pub(crate) language: Language,
    pub(crate) query: Query,
    /// By capture index.
    pub(crate) roles: Vec<Role>,
    /// By pattern index: the `#name!` regex narrowing the pattern's `@name`, if any.
    pub(crate) names: Vec<Option<Regex>>,
    /// By pattern index: the capture whose start a `#body-from!` pattern's definition body
    /// starts at, if any.
    pub(crate) body_from: Vec<Option<u32>>,
    /// By pattern index: the kinds of node the captured definition or reference must not be
    /// directly in (`#not-in!`).
    pub(crate) not_in: Vec<Vec<String>>,
    /// By pattern index: the type its `@value` has (`#type!`).
    pub(crate) typed: Vec<Option<String>>,
    pub(crate) parameters: ParameterRules,
    /// Regexes whose first group is read as spaces.
    pub(crate) blanked: Vec<Regex>,
    pub(crate) holders: Vec<String>,
    pub(crate) external: Vec<String>,
    /// The grammars for nodes of a kind this one leaves unparsed, by that kind.
    pub(crate) injections: Vec<(String, Compiled)>,
}

/// Compiles `rules`, or says why they cannot be used.
pub(crate) fn compile(rules: &StructuralRules) -> Result<Compiled, String> {
    let mut compiled = compile_query(rules.grammar, &rules.tags_query)?;
    compiled.parameters = rules.parameters.clone();
    compiled.holders = rules.holders.clone();
    compiled.external = rules.external.clone();
    for pattern in &rules.blanked {
        let regex = Regex::new(pattern)
            .map_err(|error| format!("the blanked regex `{pattern}` does not compile: {error}"))?;
        if regex.captures_len() < 2 {
            return Err(format!("the blanked regex `{pattern}` has no group"));
        }
        compiled.blanked.push(regex);
    }
    for injection in &rules.injections {
        let inner = compile_query(injection.grammar, &injection.tags_query)
            .map_err(|reason| format!("the injection for `{}`: {reason}", injection.node))?;
        compiled.injections.push((injection.node.clone(), inner));
    }
    Ok(compiled)
}

fn compile_query(grammar: GrammarEntry, tags_query: &str) -> Result<Compiled, String> {
    let language = language(grammar);
    // The parser refuses a grammar generated for an ABI this build cannot read.
    Parser::new()
        .set_language(&language)
        .map_err(|error| format!("the grammar cannot be loaded: {error}"))?;
    let query = Query::new(&language, tags_query)
        .map_err(|error| format!("the tags query does not compile: {error}"))?;
    let roles = query
        .capture_names()
        .iter()
        .map(|name| role(name).ok_or_else(|| format!("unknown capture @{name}")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut names = Vec::with_capacity(query.pattern_count());
    let mut body_from = Vec::with_capacity(query.pattern_count());
    let mut not_in = Vec::with_capacity(query.pattern_count());
    let mut typed = Vec::with_capacity(query.pattern_count());
    for pattern in 0..query.pattern_count() {
        let mut name = None;
        let mut from = None;
        let mut outside: Vec<String> = Vec::new();
        let mut others = Vec::new();
        let mut literal = None;
        for predicate in query.general_predicates(pattern) {
            match (&*predicate.operator, &*predicate.args) {
                (
                    "name!",
                    [
                        QueryPredicateArg::Capture(capture),
                        QueryPredicateArg::String(regex),
                    ],
                ) if roles[*capture as usize] == Role::Name && name.is_none() => {
                    name = Some(Regex::new(regex).map_err(|error| {
                        format!("pattern {pattern}: the #name! regex does not compile: {error}")
                    })?);
                }
                ("name!", _) => {
                    return Err(format!(
                        "pattern {pattern}: #name! takes @name and one regex, once"
                    ));
                }
                ("body-from!", [QueryPredicateArg::Capture(capture)])
                    if roles[*capture as usize] == Role::Helper && from.is_none() =>
                {
                    from = Some(*capture);
                }
                ("body-from!", _) => {
                    return Err(format!(
                        "pattern {pattern}: #body-from! takes one `@_` capture, once"
                    ));
                }
                ("type!", [QueryPredicateArg::String(name)]) if literal.is_none() => {
                    literal = Some(name.to_string());
                }
                ("not-in!", kinds) => {
                    for kind in kinds {
                        match kind {
                            QueryPredicateArg::String(kind)
                                if language.id_for_node_kind(kind, true) != 0 =>
                            {
                                outside.push(kind.to_string());
                            }
                            _ => {
                                return Err(format!(
                                    "pattern {pattern}: #not-in! takes the grammar's node kinds"
                                ));
                            }
                        }
                    }
                }
                _ => others.push(predicate),
            }
        }
        names.push(name);
        body_from.push(from);
        not_in.push(outside);
        typed.push(literal);
        let unsupported = others
            .iter()
            .map(|predicate| format!("#{}", predicate.operator))
            .chain(
                query
                    .property_settings(pattern)
                    .iter()
                    .map(|setting| format!("#set! {}", setting.key)),
            )
            .chain(
                query
                    .property_predicates(pattern)
                    .iter()
                    .map(|(property, _)| format!("#is? {}", property.key)),
            )
            .next();
        if let Some(predicate) = unsupported {
            return Err(format!(
                "pattern {pattern} uses {predicate}, which the extractor does not interpret"
            ));
        }
    }
    Ok(Compiled {
        language,
        query,
        roles,
        names,
        body_from,
        not_in,
        typed,
        parameters: ParameterRules::default(),
        blanked: Vec::new(),
        holders: Vec::new(),
        external: Vec::new(),
        injections: Vec::new(),
    })
}

fn language(entry: GrammarEntry) -> Language {
    // SAFETY: a `GrammarEntry` is a grammar's `tree_sitter_<name>` function, as the plugin
    // took it from its grammar crate's `LanguageFn`.
    Language::new(unsafe { tree_sitter_language::LanguageFn::from_raw(entry.0) })
}

fn role(capture: &str) -> Option<Role> {
    if capture == "name" {
        return Some(Role::Name);
    }
    if capture.starts_with('_') {
        return Some(Role::Helper);
    }
    let detail = match capture {
        "binding" => return Some(Role::Binding),
        "opaque" => return Some(Role::Opaque),
        "value" => return Some(Role::Value),
        "parameters" => Some(Detail::Parameters),
        "arguments" => Some(Detail::Arguments),
        "type" => Some(Detail::Type),
        "scope" => Some(Detail::Scope),
        "receiver" => Some(Detail::Receiver),
        "given" => Some(Detail::Given),
        "set" => Some(Detail::Set),
        "address" => Some(Detail::Address),
        "pointee" => Some(Detail::Pointee),
        "own" => Some(Detail::Own),
        "bare" => Some(Detail::Bare),
        _ => None,
    };
    if let Some(detail) = detail {
        return Some(Role::Detail(detail));
    }
    for (prefix, declares) in [("definition.", false), ("declaration.", true)] {
        if let Some(kind) = capture.strip_prefix(prefix) {
            return (!kind.is_empty())
                .then(|| Role::Definition(SymbolKind::from_word(kind), declares));
        }
    }
    let kind = capture.strip_prefix("reference.")?;
    let (kind, reach) = match kind {
        "calls" => (EdgeKind::Calls, Reach::Any),
        "makes" => (EdgeKind::Calls, Reach::Type),
        "references" => (EdgeKind::References, Reach::Any),
        "member" => (EdgeKind::References, Reach::Member),
        "type" => (EdgeKind::References, Reach::Type),
        "imports" => (EdgeKind::Imports, Reach::Any),
        "inherits" => (EdgeKind::Inherits, Reach::Any),
        "implements" => (EdgeKind::Implements, Reach::Any),
        "contains" => (EdgeKind::Contains, Reach::Any),
        _ => return None,
    };
    Some(Role::Reference(kind, reach))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_map_to_roles_and_unknown_ones_are_refused() {
        assert_eq!(role("name"), Some(Role::Name));
        assert_eq!(role("_receiver"), Some(Role::Helper));
        assert_eq!(
            role("definition.type"),
            Some(Role::Definition(SymbolKind::Type, false))
        );
        assert_eq!(
            role("definition.event"),
            Some(Role::Definition(SymbolKind::Other("event".into()), false))
        );
        assert_eq!(
            role("declaration.type"),
            Some(Role::Definition(SymbolKind::Type, true))
        );
        assert_eq!(
            role("reference.calls"),
            Some(Role::Reference(EdgeKind::Calls, Reach::Any))
        );
        assert_eq!(
            role("reference.member"),
            Some(Role::Reference(EdgeKind::References, Reach::Member))
        );
        for unknown in [
            "doc",
            "reference.call",
            "reference.",
            "definition.",
            "declaration.",
            "names",
        ] {
            assert_eq!(role(unknown), None, "{unknown}");
        }
    }
}
