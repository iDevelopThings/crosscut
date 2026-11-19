//! What the service needs from Git and the filesystem. The host adapter implements these.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::BoxFuture;
use crate::error::DomainError;
use crate::resource::{Interruption, RequestContext};
use crate::revision::TreeId;
use crate::scope::{CheckoutKind, NestedCheckout, RepositoryId, RepositoryKind, RootIdentity};
use crate::semantic::BaseCheckoutSpec;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProbeError {
    NotAbsolute,
    NotFound,
    NotADirectory,
    /// The path is a bare repository. It has no working files of its own.
    NoCheckout {
        worktrees: Vec<PathBuf>,
    },
    Io(String),
    Git(String),
    /// The probe stopped early and says nothing about the path. Cancelled when the request
    /// was; out of time when its deadline, or the probe's own limit for one Git process,
    /// passed. Any process the probe started has been stopped.
    Interrupted(Interruption),
}

/// How a path resolves to a checkout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbedCheckout {
    pub repository_kind: RepositoryKind,
    pub checkout_kind: CheckoutKind,
    /// Canonical top level of the checkout containing the path. For a directory without Git,
    /// the canonical form of the path itself.
    pub root: PathBuf,
    pub root_identity: RootIdentity,
    /// The canonical Git common directory, or `root` for a plain directory.
    pub repository_anchor: PathBuf,
    pub repository_anchor_identity: RootIdentity,
    /// Top level of the superproject checkout, for a submodule.
    pub superproject_root: Option<PathBuf>,
    /// Submodules registered beneath the root. Nested independent repositories are found
    /// later by the index walk.
    pub nested: Vec<NestedCheckout>,
}

pub trait CheckoutProbe: Send + Sync {
    /// Resolves any absolute path inside a directory tree. The nearest enclosing repository wins.
    /// Stops any process it started when the request is cancelled or its deadline passes.
    fn probe(&self, cx: &RequestContext, path: &Path) -> Result<ProbedCheckout, ProbeError>;

    /// Current identity of a directory. `None` when it no longer exists. A single filesystem
    /// query, cheap enough to run on every scoped call.
    fn identity(&self, directory: &Path) -> Result<Option<RootIdentity>, ProbeError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkedFile {
    pub path: PathBuf,
    pub size: u64,
    /// Last write time in 100 ns ticks, for the stat cache.
    pub modified_ticks: u64,
}

pub trait TreeWalker: Send + Sync {
    /// Visits every file under `root` that is not ignored or matched by `exclusions`, and
    /// stops with [`ProbeError::Interrupted`] when the request is.
    fn walk(
        &self,
        cx: &RequestContext,
        root: &Path,
        exclusions: &[String],
        visit: &mut dyn FnMut(WalkedFile),
    ) -> Result<(), ProbeError>;
}

pub trait ChangeSink: Send + Sync {
    fn changed(&self, paths: Vec<PathBuf>);

    /// Events were lost. The root must be walked and hashed again.
    fn rescan(&self);
}

/// Dropping the guard stops the watch.
pub trait WatchGuard: Send + Sync {}

pub trait ChangeWatcher: Send + Sync {
    /// One recursive watch per checkout root.
    fn watch(
        &self,
        root: &Path,
        sink: Arc<dyn ChangeSink>,
    ) -> Result<Box<dyn WatchGuard>, ProbeError>;
}

/// What a base checkout is made from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaseCheckoutRequest {
    pub repository: RepositoryId,
    /// A live checkout of the repository to read Git objects and conversion settings through.
    /// Its conversion settings hash to `conversion`, so the files are written with the bytes
    /// the views' base maps describe.
    pub source: PathBuf,
    pub tree: TreeId,
    pub conversion: [u8; 32],
    pub spec: BaseCheckoutSpec,
}

/// A checkout of one tree, owned by Crosscut. Its source files never change after its
/// preparation steps finish; a backend may still write build state beneath it, as a design-time
/// build writes `obj` files. Dropping the last reference lets the host delete it.
pub trait BaseCheckout: Send + Sync {
    fn root(&self) -> &Path;

    fn repository(&self) -> RepositoryId;

    fn tree(&self) -> &TreeId;

    fn conversion(&self) -> [u8; 32];
}

/// Makes and keeps base checkouts. One per (repository, tree, conversion settings, spec),
/// which together determine its bytes and preparation: concurrent requests for
/// the same one wait for a single preparation, and an interrupted waiter leaves without
/// abandoning it for the others. The files and preparation steps run through the host's
/// accounted processes. A checkout no view holds is deleted after a grace period at least as
/// long as the longest worker [`idle_stop`](crate::semantic::WorkerPolicy::idle_stop), so a
/// worker restarted after an idle stop finds it prepared.
pub trait BaseCheckouts: Send + Sync {
    fn acquire<'a>(
        &'a self,
        cx: &'a RequestContext,
        request: BaseCheckoutRequest,
    ) -> BoxFuture<'a, Result<Arc<dyn BaseCheckout>, DomainError>>;
}
