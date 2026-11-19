//! Domain identity values. Allocation belongs to the workspace registry.

/// A local Git repository shared by its linked checkouts.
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

/// A published sequence is meaningful only inside its workspace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WorkspaceRevision {
    pub workspace_id: WorkspaceId,
    pub sequence: u64,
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
