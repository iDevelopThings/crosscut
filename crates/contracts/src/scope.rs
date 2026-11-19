//! Domain identity values. Allocation belongs to the workspace registry.

use crate::source::WorkspacePath;

/// A local repository shared by its linked checkouts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RepositoryId(pub u128);

/// One checkout incarnation. A replacement at the same path receives a new ID.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WorkspaceId(pub u128);

/// One acquisition of a workspace by a client.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AttachmentId(pub u128);

/// A semantic project configuration selected within a workspace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ProjectContextId(pub u128);

/// One transport connection. It owns the attachments acquired through it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConnectionId(pub u64);

/// A published sequence is meaningful only inside its workspace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WorkspaceRevision {
    pub workspace_id: WorkspaceId,
    pub sequence: u64,
}

/// Milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Timestamp(pub u64);

/// Wall-clock time. Injected so tests control it.
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

/// Source of fresh 128-bit identifiers. Production uses random values.
pub trait IdSource: Send + Sync {
    fn next_id(&self) -> u128;
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RepositoryKind {
    /// Identified by the Git common directory.
    Git,
    /// A directory tree without Git. It has exactly one workspace.
    Plain,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CheckoutKind {
    Primary,
    LinkedWorktree,
    Submodule,
    Plain,
}

/// Filesystem identity of a directory. Equal values mean the same directory incarnation.
///
/// `file_id` is the full 128-bit identifier. The 64-bit file index cannot represent ReFS IDs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RootIdentity {
    pub volume_serial: u64,
    pub file_id: u128,
    /// Creation time in 100 ns ticks. The only signal on filesystems without stable IDs.
    pub created_ticks: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum NestedKind {
    Submodule,
    Repository,
}

/// A checkout that lives beneath a workspace root and is part of its view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NestedCheckout {
    pub relative_root: WorkspacePath,
    pub kind: NestedKind,
}

#[cfg(test)]
mod tests {
    use super::{WorkspaceId, WorkspaceRevision};
    use std::collections::HashMap;

    #[test]
    fn equal_sequences_in_sibling_workspaces_remain_distinct_cache_keys() {
        let a = WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence: 7,
        };
        let b = WorkspaceRevision {
            workspace_id: WorkspaceId(2),
            sequence: 7,
        };

        let entries = HashMap::from([(a, "main"), (b, "review")]);

        assert_eq!(entries.get(&a), Some(&"main"));
        assert_eq!(entries.get(&b), Some(&"review"));
    }
}
