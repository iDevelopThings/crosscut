//! TypeScript and TSX extraction rules, project discovery and workspace SDK selection.
//!
//! Use the selected checkout's TypeScript SDK and project configuration.

pub mod server;

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::source::WorkspacePath;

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
        Vec::new()
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        TREES
            .iter()
            .map(|&name| WalkExclusion::Tree(name.to_owned()))
            .collect()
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
