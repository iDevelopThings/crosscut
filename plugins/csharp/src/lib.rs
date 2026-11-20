//! C# extraction rules, solution discovery and Roslyn support.
//!
//! Use the selected checkout and solution when configuring the semantic backend.

pub mod server;

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::source::WorkspacePath;

const EXTENSIONS: &[&str] = &[".cs"];
const TREES: &[&str] = &["bin", "obj"];

/// Registered by the daemon. Every operation is unavailable until its backend lands.
pub struct CSharpPlugin;

impl LanguagePlugin for CSharpPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("csharp".to_owned())
    }

    fn display_name(&self) -> String {
        "C#".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("the C# backend is not implemented yet")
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
        let plugin = CSharpPlugin;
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
