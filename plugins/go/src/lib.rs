//! Go extraction rules, module discovery and gopls support.
//!
//! Include module, workspace and build flags in semantic project selection.

pub mod server;

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::source::WorkspacePath;

const EXTENSIONS: &[&str] = &[".go"];
/// Vendored modules: Go source, but not this module's, and other tools may read it.
const OWN_FILES: &[&str] = &["vendor"];

/// Registered by the daemon. Every operation is unavailable until its backend lands.
pub struct GoPlugin;

impl LanguagePlugin for GoPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("go".to_owned())
    }

    fn display_name(&self) -> String {
        "Go".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("the Go backend is not implemented yet")
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        OWN_FILES
            .iter()
            .map(|&name| WalkExclusion::OwnFiles(name.to_owned()))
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
        let plugin = GoPlugin;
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
