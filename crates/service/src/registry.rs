//! The workspace registry. Repository and workspace identity is durable through the injected
//! store; attachments live in memory and end with their connection or the process.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::scope::{
    AttachmentId, CheckoutKind, ConnectionId, IdSource, NestedCheckout, RepositoryId, WorkspaceId,
};
use crosscut_contracts::store::{RegistryStore, RepositoryRecord, StoreError, WorkspaceRecord};
use crosscut_contracts::workspace::{
    LanguageStatus, OpenedWorkspace, WorkspaceDescription, WorkspaceLifecycle, WorkspaceStatus,
};

/// A probe that reports an endless superproject chain is broken; stop instead of looping.
const MAX_SUPERPROJECT_DEPTH: usize = 32;

/// Implements [`WorkspaceLifecycle`] over injected host, store and ID interfaces.
///
/// One mutex guards the in-memory mirror of the store plus the attachments. Probe calls are
/// made outside it; store writes are made under it so the mirror only ever holds records the
/// store accepted.
pub struct Registry {
    probe: Arc<dyn CheckoutProbe>,
    store: Arc<dyn RegistryStore>,
    ids: Arc<dyn IdSource>,
    plugins: Vec<Arc<dyn LanguagePlugin>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    repositories: Vec<RepositoryRecord>,
    workspaces: Vec<WorkspaceRecord>,
    /// Nested checkouts from the latest probe of each workspace. Not durable.
    nested: HashMap<WorkspaceId, Vec<NestedCheckout>>,
    attachments: HashMap<AttachmentId, Attachment>,
}

struct Attachment {
    workspace: WorkspaceId,
    connection: ConnectionId,
}

impl Registry {
    /// Loads the durable registry state. `plugins` is the registration order `status` reports.
    pub fn new(
        probe: Arc<dyn CheckoutProbe>,
        store: Arc<dyn RegistryStore>,
        ids: Arc<dyn IdSource>,
        plugins: Vec<Arc<dyn LanguagePlugin>>,
    ) -> Result<Self, DomainError> {
        let durable = store.load().map_err(store_error)?;
        Ok(Self {
            probe,
            store,
            ids,
            plugins,
            state: Mutex::new(State {
                repositories: durable.repositories,
                workspaces: durable.workspaces,
                ..State::default()
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The nearest registered plain root strictly above `probed.root` that still resolves.
    fn enclosing_plain(&self, probed: &ProbedCheckout) -> Option<WorkspaceId> {
        let mut candidates: Vec<(usize, WorkspaceId)> = {
            let state = self.lock();
            state
                .workspaces
                .iter()
                .filter(|w| !w.retired && w.kind == CheckoutKind::Plain)
                .filter(|w| is_strict_ancestor(&w.root, &probed.root))
                .map(|w| (fold(&w.root).len(), w.id))
                .collect()
        };
        candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
        candidates
            .into_iter()
            .map(|(_, id)| id)
            .find(|id| self.resolve(*id).is_ok())
    }
}

impl WorkspaceLifecycle for Registry {
    fn open(&self, connection: ConnectionId, path: &Path) -> Result<OpenedWorkspace, DomainError> {
        // Probe the checkout and its superproject chain without holding the lock.
        let mut chain = vec![self.probe.probe(path).map_err(DomainError::InvalidRoot)?];
        while let Some(superproject) = chain.last().and_then(|c| c.superproject_root.clone()) {
            if chain.len() > MAX_SUPERPROJECT_DEPTH {
                return Err(DomainError::InvalidRoot(ProbeError::Git(
                    "superproject chain does not end".into(),
                )));
            }
            chain.push(
                self.probe
                    .probe(&superproject)
                    .map_err(DomainError::InvalidRoot)?,
            );
        }
        let checkout = &chain[0];
        let reuse = if checkout.checkout_kind == CheckoutKind::Plain {
            self.enclosing_plain(checkout)
        } else {
            None
        };

        let mut state = self.lock();
        let store = &*self.store;
        let reuse = reuse.filter(|id| state.workspace(*id).is_some_and(|w| !w.retired));
        let workspace = match reuse {
            Some(id) => id,
            None => {
                let mut parent = None;
                for link in chain.iter().rev() {
                    parent =
                        Some(state.find_or_create_repository(store, &*self.ids, link, parent)?);
                }
                let repository = parent.expect("the chain holds the opened checkout");
                state.register_workspace(store, &*self.ids, repository, checkout)?
            }
        };

        let attachment = AttachmentId(self.ids.next_id());
        let description = state.describe(workspace)?;
        state.attachments.insert(
            attachment,
            Attachment {
                workspace,
                connection,
            },
        );
        Ok(OpenedWorkspace {
            description,
            attachment,
        })
    }

    fn status(&self, workspace: WorkspaceId) -> Result<WorkspaceStatus, DomainError> {
        let description = self.resolve(workspace)?;
        let attachments = self
            .lock()
            .attachments
            .values()
            .filter(|a| a.workspace == workspace)
            .count();
        Ok(WorkspaceStatus {
            description,
            attachments: u32::try_from(attachments).unwrap_or(u32::MAX),
            languages: self
                .plugins
                .iter()
                .map(|plugin| LanguageStatus {
                    id: plugin.id(),
                    display_name: plugin.display_name(),
                    capabilities: plugin.capabilities(),
                })
                .collect(),
        })
    }

    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError> {
        let mut state = self.lock();
        match state.attachments.get(&attachment) {
            Some(live) if live.workspace != workspace => Err(DomainError::WrongScope {
                expected: live.workspace,
                actual: workspace,
            }),
            Some(_) => Ok(state.attachments.remove(&attachment).is_some()),
            None if state.workspace(workspace).is_none() => {
                Err(DomainError::UnknownWorkspace(workspace))
            }
            None => Ok(false),
        }
    }

    fn disconnect(&self, connection: ConnectionId) -> u32 {
        let mut state = self.lock();
        let before = state.attachments.len();
        state.attachments.retain(|_, a| a.connection != connection);
        u32::try_from(before - state.attachments.len()).unwrap_or(u32::MAX)
    }

    fn resolve(&self, workspace: WorkspaceId) -> Result<WorkspaceDescription, DomainError> {
        loop {
            let expected = self.lock().live(workspace)?.clone();
            let current = self
                .probe
                .identity(&expected.root)
                .map_err(DomainError::InvalidRoot)?;

            let mut state = self.lock();
            let record = state.live(workspace)?;
            if record.root != expected.root || record.identity != expected.identity {
                // Reopened at a new path while the probe ran. Check the new path instead.
                continue;
            }
            return match current {
                None => Err(DomainError::WorkspaceGone(workspace)),
                Some(identity) if identity == expected.identity => state.describe(workspace),
                Some(_) => {
                    state.retire(&*self.store, workspace)?;
                    Err(DomainError::WorkspaceReplaced {
                        requested: workspace,
                        current: state.live_at(&expected.root, workspace),
                    })
                }
            };
        }
    }
}

impl State {
    fn workspace(&self, id: WorkspaceId) -> Option<&WorkspaceRecord> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    /// The record, unless it was never issued or has been retired.
    fn live(&self, id: WorkspaceId) -> Result<&WorkspaceRecord, DomainError> {
        let record = self
            .workspace(id)
            .ok_or(DomainError::UnknownWorkspace(id))?;
        if record.retired {
            return Err(DomainError::WorkspaceReplaced {
                requested: id,
                current: self.live_at(&record.root, id),
            });
        }
        Ok(record)
    }

    /// The live workspace registered at `root`, other than `except`.
    fn live_at(&self, root: &Path, except: WorkspaceId) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find(|w| !w.retired && w.id != except && same_path(&w.root, root))
            .map(|w| w.id)
    }

    fn describe(&self, id: WorkspaceId) -> Result<WorkspaceDescription, DomainError> {
        let record = self
            .workspace(id)
            .ok_or(DomainError::UnknownWorkspace(id))?;
        let repository = self
            .repositories
            .iter()
            .find(|r| r.id == record.repository)
            .ok_or_else(|| {
                DomainError::Internal(format!("workspace {id:?} names a missing repository"))
            })?;
        Ok(WorkspaceDescription {
            repository: repository.id,
            repository_kind: repository.kind,
            workspace: id,
            checkout_kind: record.kind,
            root: record.root.clone(),
            nested: self.nested.get(&id).cloned().unwrap_or_default(),
        })
    }

    fn find_or_create_repository(
        &mut self,
        store: &dyn RegistryStore,
        ids: &dyn IdSource,
        probed: &ProbedCheckout,
        parent: Option<RepositoryId>,
    ) -> Result<RepositoryId, DomainError> {
        let existing = self.repositories.iter().find(|r| {
            r.kind == probed.repository_kind
                && r.anchor_identity == probed.repository_anchor_identity
        });
        let record = match existing {
            Some(r) if r.anchor == probed.repository_anchor && r.parent == parent => {
                return Ok(r.id);
            }
            Some(r) => RepositoryRecord {
                anchor: probed.repository_anchor.clone(),
                parent,
                ..r.clone()
            },
            None => RepositoryRecord {
                id: RepositoryId(ids.next_id()),
                kind: probed.repository_kind,
                anchor: probed.repository_anchor.clone(),
                anchor_identity: probed.repository_anchor_identity,
                parent,
            },
        };
        store.put_repository(&record).map_err(store_error)?;
        let id = record.id;
        match self.repositories.iter_mut().find(|r| r.id == id) {
            Some(slot) => *slot = record,
            None => self.repositories.push(record),
        }
        Ok(id)
    }

    /// Finds the workspace by root identity (reviving a record retired only because its old
    /// path was reused), updates its path, then retires any other live record at that path.
    fn register_workspace(
        &mut self,
        store: &dyn RegistryStore,
        ids: &dyn IdSource,
        repository: RepositoryId,
        probed: &ProbedCheckout,
    ) -> Result<WorkspaceId, DomainError> {
        let same_incarnation =
            |w: &&WorkspaceRecord| w.repository == repository && w.identity == probed.root_identity;
        let existing = self
            .workspaces
            .iter()
            .filter(same_incarnation)
            .find(|w| !w.retired)
            .or_else(|| self.workspaces.iter().find(same_incarnation));
        let wanted = WorkspaceRecord {
            id: existing.map_or_else(|| WorkspaceId(ids.next_id()), |w| w.id),
            repository,
            kind: probed.checkout_kind,
            root: probed.root.clone(),
            identity: probed.root_identity,
            retired: false,
        };
        let id = wanted.id;
        if existing != Some(&wanted) {
            self.put_workspace(store, wanted)?;
        }

        let stale: Vec<WorkspaceId> = self
            .workspaces
            .iter()
            .filter(|w| !w.retired && w.id != id && same_path(&w.root, &probed.root))
            .map(|w| w.id)
            .collect();
        for old in stale {
            self.retire(store, old)?;
        }
        self.nested.insert(id, probed.nested.clone());
        Ok(id)
    }

    fn retire(&mut self, store: &dyn RegistryStore, id: WorkspaceId) -> Result<(), DomainError> {
        let mut record = self
            .workspace(id)
            .cloned()
            .ok_or(DomainError::UnknownWorkspace(id))?;
        record.retired = true;
        self.put_workspace(store, record)
    }

    /// Writes through the store first, so the mirror never holds a record the store refused.
    fn put_workspace(
        &mut self,
        store: &dyn RegistryStore,
        record: WorkspaceRecord,
    ) -> Result<(), DomainError> {
        store.put_workspace(&record).map_err(store_error)?;
        match self.workspaces.iter_mut().find(|w| w.id == record.id) {
            Some(slot) => *slot = record,
            None => self.workspaces.push(record),
        }
        Ok(())
    }
}

fn store_error(error: StoreError) -> DomainError {
    DomainError::Store(error.0)
}

/// Path components folded for comparison. Checkout roots are compared case-insensitively.
fn fold(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

fn same_path(a: &Path, b: &Path) -> bool {
    fold(a) == fold(b)
}

fn is_strict_ancestor(ancestor: &Path, path: &Path) -> bool {
    let (ancestor, path) = (fold(ancestor), fold(path));
    ancestor.len() < path.len() && path.starts_with(&ancestor)
}
