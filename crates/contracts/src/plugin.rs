//! The interface a language plugin implements. It is the only place a language is described.

use std::fmt;

use crate::capability::CapabilitySet;
use crate::graph::StructuralRules;
use crate::project::ProjectDiscovery;
use crate::semantic::SemanticBackend;
use crate::source::WorkspacePath;

/// Plugin-declared identifier. Opaque to everything outside the plugin.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LanguageId(pub String);

impl fmt::Display for LanguageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub trait LanguagePlugin: Send + Sync {
    fn id(&self) -> LanguageId;

    fn display_name(&self) -> String;

    /// Whether this plugin owns a file.
    fn recognizes(&self, path: &WorkspacePath) -> bool;

    /// What the plugin can do right now, with a reason for each operation it cannot.
    fn capabilities(&self) -> CapabilitySet;

    /// Extraction rules, one per dialect. Empty when the plugin has no structural support.
    fn structural_rules(&self) -> Vec<StructuralRules>;

    /// Directory names the graph walk skips for this language, such as build output.
    fn walk_exclusions(&self) -> Vec<String>;

    fn projects(&self) -> Option<&dyn ProjectDiscovery>;

    fn semantic(&self) -> Option<&dyn SemanticBackend>;
}
