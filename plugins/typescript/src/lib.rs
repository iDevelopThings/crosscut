//! TypeScript and TSX extraction rules, project discovery and workspace SDK selection.
//!
//! Use the selected checkout's TypeScript SDK and project configuration.

pub mod server;

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::{GrammarEntry, StructuralRules};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;

/// The grammar crate the rules parse with, and its version as locked.
#[cfg(test)]
const GRAMMAR_CRATE: &str = "tree-sitter-typescript";
const GRAMMAR_VERSION: &str = "0.23.2";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
const JSX_QUERY: &str = include_str!("../queries/jsx.scm");
/// Bump when either query changes.
const RULES_VERSION: u32 = 2;
const EXTENSIONS: &[&str] = &[".ts", ".tsx", ".mts", ".cts"];
const TREES: &[&str] = &["node_modules", "dist"];

/// Registered by the daemon. Every operation is unavailable until its backend lands.
pub struct TypeScriptPlugin;

impl LanguagePlugin for TypeScriptPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("typescript".to_owned())
    }

    fn display_name(&self) -> String {
        "TypeScript".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("the TypeScript backend is not implemented yet")
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        // TSX is TypeScript with JSX, so its query is TypeScript's with the JSX patterns.
        vec![
            StructuralRules {
                dialect: "typescript".to_owned(),
                extensions: vec!["ts".to_owned(), "mts".to_owned(), "cts".to_owned()],
                grammar: GrammarEntry(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into_raw()),
                grammar_version: GRAMMAR_VERSION.to_owned(),
                tags_query: TAGS_QUERY.to_owned(),
                rules_version: RULES_VERSION,
                implements_by_method_set: false,
            },
            StructuralRules {
                dialect: "tsx".to_owned(),
                extensions: vec!["tsx".to_owned()],
                grammar: GrammarEntry(tree_sitter_typescript::LANGUAGE_TSX.into_raw()),
                grammar_version: GRAMMAR_VERSION.to_owned(),
                tags_query: format!(
                    "{TAGS_QUERY}
{JSX_QUERY}"
                ),
                rules_version: RULES_VERSION,
                implements_by_method_set: false,
            },
        ]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        TREES
            .iter()
            .map(|&name| WalkExclusion::Tree(name.to_owned()))
            .collect()
    }

    /// Only the shared `server` block, until the plugin's semantic backend lands.
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        crosscut_lsp::settings::check_table(table, &[], &|_, _| None)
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
    use crosscut_contracts::capability::{Availability, Operation};

    /// The grammar version the rules report is the one Cargo built, so upgrading the grammar
    /// cannot keep serving facts the old one produced.
    #[test]
    fn the_reported_typescript_grammar_version_is_the_locked_one() {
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
    fn stub_recognizes_its_files_and_reports_every_operation_unavailable_with_a_reason() {
        let plugin = TypeScriptPlugin;
        let own = WorkspacePath::new(&format!("src/File{}", EXTENSIONS[0].to_uppercase())).unwrap();
        assert!(plugin.recognizes(&own));
        assert!(!plugin.recognizes(&WorkspacePath::new("notes.txt").unwrap()));
        for operation in Operation::ALL {
            assert!(matches!(
                plugin.capabilities().get(operation),
                Availability::Unavailable { reason } if !reason.is_empty()
            ));
        }
    }
}
