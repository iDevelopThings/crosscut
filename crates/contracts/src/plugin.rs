//! The interface a language plugin implements. It is the only place a language is described.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::analysis::ArchitectureRules;
use crate::capability::CapabilitySet;
use crate::graph::StructuralRules;
use crate::project::ProjectDiscovery;
use crate::semantic::SemanticBackend;
use crate::settings::{SettingValue, SettingsProblem};
use crate::source::WorkspacePath;

/// Plugin-declared identifier. Opaque to everything outside the plugin.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LanguageId(pub String);

impl fmt::Display for LanguageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A directory name a plugin asks the walk to leave out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalkExclusion {
    /// A dependency or build-output tree, such as a package manager's install directory.
    /// Nothing beneath a directory of this name is listed, whichever plugin owns the file.
    Tree(String),
    /// Only this plugin's files beneath a directory of this name are left out, unless every
    /// plugin excludes the name, which skips the directory. Otherwise another plugin's source
    /// there is still listed, and so is a file no plugin recognizes. For a
    /// name that can hold source other tools read, such as a vendored copy of dependencies.
    OwnFiles(String),
}

/// What a build says a project is built from.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuildLinks {
    pub links: Vec<BuildLink>,
    /// The files it was read from, with when each was written.
    pub read: Vec<(PathBuf, SystemTime)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildLink {
    pub root: PathBuf,
    /// The build fetched it, so it is a dependency and not source the project's author edits.
    pub package: bool,
}

pub trait LanguagePlugin: Send + Sync {
    fn id(&self) -> LanguageId;

    fn display_name(&self) -> String;

    /// Whether this plugin owns a file.
    fn recognizes(&self, path: &WorkspacePath) -> bool;

    /// What the plugin can do right now, with a reason for each operation it cannot. Status
    /// reports [`Operation::SearchSymbols`](crate::capability::Operation::SearchSymbols)
    /// from the index instead, since the service answers it from the facts the plugin's
    /// structural rules extract, whatever the plugin's own backend can do.
    fn capabilities(&self) -> CapabilitySet;

    /// Extraction rules, one per dialect. Empty when the plugin has no structural support.
    fn structural_rules(&self) -> Vec<StructuralRules>;

    /// Directory names the walk leaves out, compared without regard to case. The walk skips
    /// a directory outright when any plugin declares its name a [`WalkExclusion::Tree`], when
    /// every plugin excludes its name, or when the checkout ignores it and tracks nothing
    /// beneath it.
    fn walk_exclusions(&self) -> Vec<WalkExclusion>;

    /// Every problem with the plugin's table of a workspace's settings
    /// ([`ProjectSettings::languages`](crate::settings::ProjectSettings::languages)), keyed
    /// beneath the table: an unknown key, a value of the wrong type or out of range. Empty
    /// when the table is valid. A pass that reads a table with a problem fails, so a mistake
    /// is reported when the file is read rather than at the first query that uses it.
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem>;

    fn projects(&self) -> Option<&dyn ProjectDiscovery>;

    /// The directories outside a checkout's own source that its build says it is built from
    /// (ADR 0009 §6). Asked again on each graph call, so it must be cheap while the files it
    /// answered from ([`BuildLinks::read`]) are unchanged: `known` is its last answer.
    fn links(&self, root: &Path, known: Option<&BuildLinks>) -> BuildLinks {
        let _ = (root, known);
        BuildLinks::default()
    }

    /// How the plugin's files form packages and which definitions are entry points, for the
    /// architecture and unreferenced-symbol analyses. With none, its files are in no package
    /// and no definition is an entry point, which those answers say.
    fn architecture(&self) -> ArchitectureRules;

    fn semantic(&self) -> Option<&dyn SemanticBackend>;
}
