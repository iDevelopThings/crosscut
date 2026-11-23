//! Semantic project contexts and the inputs that determine a semantic answer.

use crate::error::DomainError;
use crate::resource::RequestContext;
use crate::revision::Snapshot;
use crate::settings::SettingValue;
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
    /// How many files of the plugin's language the revision holds for the project, when
    /// discovery counted them: for a backend that sizes its memory claim by them. It changes
    /// with the revision and is not part of the project's identity.
    pub source_files: Option<u64>,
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
    /// Files the backend reads from disk rather than taking as documents, such as data files a
    /// module imports, embedded files or resources, as gitignore-syntax patterns. They are not
    /// fingerprinted: an edit to one leaves resolved facts alone, but a view that differs from
    /// its base in one reads its own checkout, since the base would show the old bytes.
    pub read_from_disk: Vec<String>,
}

/// Hash over `SemanticInputs`, the content of its files and the plugin's table of
/// `crosscut.toml`, computed by the service.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InputFingerprint(pub [u8; 32]);

/// Discovery reads the view through the snapshot, which pages and can fail, so every method
/// takes the request and returns a result. `settings` is the plugin's table of the
/// workspace's `crosscut.toml`, an empty table when it has none: a project choice such as the
/// solution to load lives there ([ADR 0004 §3]).
///
/// [ADR 0004 §3]: ../../../docs/decisions/0004-project-configuration.md#3-contracts
pub trait ProjectDiscovery: Send + Sync {
    /// One page of the project contexts in the workspace, ordered by `key`, starting after
    /// the key `after`.
    fn discover(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ProjectCandidate>, DomainError>;

    /// Contexts that can interpret `file`, most preferred first. More than one means the
    /// choice can change the answer and the caller may pick explicitly.
    fn contexts_for(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        file: &WorkspacePath,
    ) -> Result<Vec<ProjectCandidate>, DomainError>;

    fn inputs(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        project: &ProjectCandidate,
    ) -> Result<SemanticInputs, DomainError>;
}
