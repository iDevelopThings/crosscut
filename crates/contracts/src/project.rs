//! Semantic project contexts and the inputs that determine a semantic answer.

use crate::revision::Snapshot;
use crate::source::WorkspacePath;

/// A project context a plugin found in a workspace.
///
/// The registry assigns its `ProjectContextId` from the workspace, the language and `key`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCandidate {
    /// Stable within a workspace for the same project and configuration.
    pub key: String,
    /// Plugin-declared label for the kind of project. Shown to users, never matched on.
    pub kind_label: String,
    pub display_name: String,
    /// The file that defines the project, when there is one.
    pub anchor: Option<WorkspacePath>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolVersion {
    pub name: String,
    pub version: String,
}

/// Everything besides source bytes that can change what a symbol resolves to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SemanticInputs {
    /// Configuration, lock and restore files. A change to any invalidates resolved facts.
    pub files: Vec<WorkspacePath>,
    pub environment: Vec<(String, String)>,
    pub tools: Vec<ToolVersion>,
    /// Directories of generated sources the backend reads but the graph walk skips.
    pub generated_roots: Vec<WorkspacePath>,
}

/// Hash over `SemanticInputs` and the content of its files, computed by the service.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InputFingerprint(pub [u8; 32]);

pub trait ProjectDiscovery: Send + Sync {
    /// Every project context in the workspace.
    fn discover(&self, snapshot: &dyn Snapshot) -> Vec<ProjectCandidate>;

    /// Contexts that can interpret `file`, most preferred first. More than one means the
    /// choice can change the answer and the caller may pick explicitly.
    fn contexts_for(&self, snapshot: &dyn Snapshot, file: &WorkspacePath) -> Vec<ProjectCandidate>;

    fn inputs(&self, snapshot: &dyn Snapshot, project: &ProjectCandidate) -> SemanticInputs;
}
