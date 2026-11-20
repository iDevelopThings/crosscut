//! A plugin's [`StructuralRules`] compiled once: the grammar, the query, and what each capture
//! of the query means.

use crosscut_contracts::graph::{EdgeKind, GrammarEntry, StructuralRules, SymbolKind};
use tree_sitter::{Language, Parser, Query};

/// What one capture of a tags query stands for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    Definition(SymbolKind),
    Reference(EdgeKind),
    Name,
    /// Free for the query's own predicates.
    Helper,
}

pub(crate) struct Compiled {
    pub(crate) language: Language,
    pub(crate) query: Query,
    /// By capture index.
    pub(crate) roles: Vec<Role>,
}

/// Compiles `rules`, or says why they cannot be used.
pub(crate) fn compile(rules: &StructuralRules) -> Result<Compiled, String> {
    let language = language(rules.grammar);
    // The parser refuses a grammar generated for an ABI this build cannot read.
    Parser::new()
        .set_language(&language)
        .map_err(|error| format!("the grammar cannot be loaded: {error}"))?;
    let query = Query::new(&language, &rules.tags_query)
        .map_err(|error| format!("the tags query does not compile: {error}"))?;
    let roles = query
        .capture_names()
        .iter()
        .map(|name| role(name).ok_or_else(|| format!("unknown capture @{name}")))
        .collect::<Result<Vec<_>, _>>()?;
    for pattern in 0..query.pattern_count() {
        let unsupported = query
            .general_predicates(pattern)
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
    if let Some(kind) = capture.strip_prefix("definition.") {
        return (!kind.is_empty()).then(|| Role::Definition(symbol_kind(kind)));
    }
    let kind = capture.strip_prefix("reference.")?;
    Some(Role::Reference(match kind {
        "calls" => EdgeKind::Calls,
        "references" => EdgeKind::References,
        "imports" => EdgeKind::Imports,
        "inherits" => EdgeKind::Inherits,
        "implements" => EdgeKind::Implements,
        "contains" => EdgeKind::Contains,
        _ => return None,
    }))
}

fn symbol_kind(kind: &str) -> SymbolKind {
    match kind {
        "namespace" => SymbolKind::Namespace,
        "module" => SymbolKind::Module,
        "type" => SymbolKind::Type,
        "interface" => SymbolKind::Interface,
        "function" => SymbolKind::Function,
        "method" => SymbolKind::Method,
        "field" => SymbolKind::Field,
        "property" => SymbolKind::Property,
        "variable" => SymbolKind::Variable,
        "constant" => SymbolKind::Constant,
        other => SymbolKind::Other(other.to_owned()),
    }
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
            Some(Role::Definition(SymbolKind::Type))
        );
        assert_eq!(
            role("definition.event"),
            Some(Role::Definition(SymbolKind::Other("event".into())))
        );
        assert_eq!(
            role("reference.calls"),
            Some(Role::Reference(EdgeKind::Calls))
        );
        for unknown in [
            "doc",
            "reference.call",
            "reference.",
            "definition.",
            "names",
        ] {
            assert_eq!(role(unknown), None, "{unknown}");
        }
    }
}
