//! Markdown: headings as symbols and code names as references, from the Tree-sitter Markdown
//! grammars. Graph only: no project discovery and no language server.
//!
//! A heading is a `heading` definition whose body is its section, so its containers are the
//! headings above it and its qualified name is its heading path. The block grammar leaves
//! inline text unparsed; the inline grammar is an injection over it ([`Injection`]), whose
//! code spans holding a name are references matched in every language
//! ([`StructuralRules::references_any_language`]).

use crosscut_contracts::analysis::ArchitectureRules;
use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::{
    GrammarEntry, Injection, ParameterRules, StructuralRules, SymbolKind,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;

/// The grammar crate the rules parse with, and its version as locked.
#[cfg(test)]
const GRAMMAR_CRATE: &str = "tree-sitter-md";
const GRAMMAR_VERSION: &str = "0.5.4";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
const INLINE_QUERY: &str = include_str!("../queries/inline.scm");
/// Bump when `queries/tags.scm` or `queries/inline.scm` changes.
const RULES_VERSION: u32 = 1;
const EXTENSIONS: &[&str] = &["md", "markdown"];
/// The block grammar's nodes whose text the inline grammar parses.
const INLINE_NODES: &[&str] = &["inline", "pipe_table_cell"];

/// A section's word for its heading.
fn heading() -> SymbolKind {
    SymbolKind::Other("heading".to_owned())
}

/// Registered by the daemon.
#[derive(Default)]
pub struct MarkdownPlugin;

impl LanguagePlugin for MarkdownPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("markdown".to_owned())
    }

    fn display_name(&self) -> String {
        "Markdown".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS
            .iter()
            .any(|ext| lower.rsplit_once('.').is_some_and(|(_, own)| own == *ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("Markdown has no language server; its graph is the index")
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        vec![StructuralRules {
            dialect: "markdown".to_owned(),
            extensions: EXTENSIONS.iter().map(|ext| (*ext).to_owned()).collect(),
            grammar: GrammarEntry(tree_sitter_md::LANGUAGE.into_raw()),
            grammar_version: GRAMMAR_VERSION.to_owned(),
            tags_query: TAGS_QUERY.to_owned(),
            injections: INLINE_NODES
                .iter()
                .map(|node| Injection {
                    node: (*node).to_owned(),
                    grammar: GrammarEntry(tree_sitter_md::INLINE_LANGUAGE.into_raw()),
                    tags_query: INLINE_QUERY.to_owned(),
                })
                .collect(),
            parameters: ParameterRules::default(),
            blanked: Vec::new(),
            holders: Vec::new(),
            external: Vec::new(),
            type_prefixes: Vec::new(),
            rules_version: RULES_VERSION,
            implements_by_method_set: false,
            references_any_language: true,
        }]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        Vec::new()
    }

    /// Markdown has no settings of its own.
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        match table {
            SettingValue::Table(entries) => entries
                .keys()
                .map(|key| SettingsProblem::new(key.clone(), "Markdown takes no settings"))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// No packages and no entry points. A heading nobody links to is not dead code, and links
    /// to headings are not captured, so headings are never listed as unreferenced.
    fn architecture(&self) -> ArchitectureRules {
        ArchitectureRules {
            unseen_kinds: vec![heading()],
            ..ArchitectureRules::default()
        }
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        None
    }

    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grammar version the rules report is the one Cargo built, so upgrading the grammar
    /// cannot keep serving facts the old one produced.
    #[test]
    fn the_reported_markdown_grammar_version_is_the_locked_one() {
        let lock =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"))
                .expect("the workspace lock file");
        let entry = format!("name = \"{GRAMMAR_CRATE}\"\nversion = \"{GRAMMAR_VERSION}\"");
        assert!(
            lock.replace("\r\n", "\n").contains(&entry),
            "{entry} is not locked"
        );
    }

    #[test]
    fn it_recognizes_markdown_files_and_has_no_backend() {
        let plugin = MarkdownPlugin;
        for own in ["docs/PLAN.md", "notes/a.Markdown"] {
            assert!(
                plugin.recognizes(&WorkspacePath::new(own).unwrap()),
                "{own}"
            );
        }
        for other in ["notes.txt", "md", "src/md.rs"] {
            assert!(
                !plugin.recognizes(&WorkspacePath::new(other).unwrap()),
                "{other}"
            );
        }
        assert!(plugin.projects().is_none() && plugin.semantic().is_none());
    }
}
