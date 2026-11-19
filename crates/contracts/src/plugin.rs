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

    /// Directory names beneath which this plugin's files are not indexed, such as build
    /// output. They apply to this plugin's files only: another plugin's source in a
    /// directory of the same name is still indexed. The walk skips a directory outright
    /// only when the checkout ignores it or every plugin excludes it.
    fn walk_exclusions(&self) -> Vec<String>;

    fn projects(&self) -> Option<&dyn ProjectDiscovery>;

    fn semantic(&self) -> Option<&dyn SemanticBackend>;
}
