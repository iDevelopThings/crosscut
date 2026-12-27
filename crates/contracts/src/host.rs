//! What the service needs from Git and the filesystem. The host adapter implements these.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::BoxFuture;
use crate::error::DomainError;
use crate::plugin::LanguagePlugin;
use crate::resource::{Interruption, RequestContext};
use crate::revision::TreeId;
use crate::scope::{CheckoutKind, NestedCheckout, RepositoryId, RepositoryKind, RootIdentity};
use crate::semantic::{BaseCheckoutSpec, CopiedFile};
use crate::settings::WalkSettings;
use crate::source::WorkspacePath;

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
    /// Submodules registered beneath the root. Nested independent repositories are found by
    /// the [`TreeWalker`](crate::walk::TreeWalker).
    pub nested: Vec<NestedCheckout>,
}

pub trait CheckoutProbe: Send + Sync {
    /// Resolves any absolute path inside a directory tree. The nearest enclosing repository wins.
    /// Stops any process it started when the request is cancelled or its deadline passes.
    fn probe(&self, cx: &RequestContext, path: &Path) -> Result<ProbedCheckout, ProbeError>;

    /// The directory at `path` as a plain checkout of its own, whatever repository encloses it:
    /// source a build unpacked in a directory its repository ignores.
    fn probe_alone(&self, path: &Path) -> Result<ProbedCheckout, ProbeError>;

    /// The `repository_anchor_identity` that [`CheckoutProbe::probe`] would report for `path`,
    /// found from the filesystem alone (a few metadata calls and small reads, no process), so
    /// a request can be admitted under its repository before it runs. `None` when the anchor
    /// cannot be read this way. A guess for admission only: it never decides what is
    /// registered.
    fn anchor(&self, path: &Path) -> Result<Option<RootIdentity>, ProbeError>;

    /// Current identity of a directory. `None` when it no longer exists. A single filesystem
    /// query, cheap enough to run on every scoped call.
    fn identity(&self, directory: &Path) -> Result<Option<RootIdentity>, ProbeError>;
}

/// What decides which changes beneath a watched root count (ADR 0006 §2): the walk's own
/// rules, as data the service builds from the last full walk. The watcher combines it with
/// Git's ignore rules, which it reads itself.
#[derive(Clone, Default)]
pub struct WatchRules {
    /// The plugins, in the walk's order, whose exclusions and file ownership apply.
    pub plugins: Vec<Arc<dyn LanguagePlugin>>,
    /// The `crosscut.toml` walk patterns.
    pub walk: WalkSettings,
    /// Gitignore-syntax patterns of files a semantic backend reads although the walk may
    /// not list them: the plugins' [`SemanticInputs`](crate::project::SemanticInputs) files
    /// and `read_from_disk` patterns. A change to one counts.
    pub inputs: Vec<String>,
    /// Directories of generated sources a backend reads; a change beneath one counts.
    pub generated_roots: Vec<WorkspacePath>,
    /// Checkouts of other repositories the walk entered beneath the root, each classified
    /// under its own ignore rules.
    pub nested: Vec<WorkspacePath>,
    /// Checkouts beneath the root the walk does not enter: other worktrees of the root's own
    /// repository, each a workspace of its own. Nothing beneath one counts.
    pub skipped: Vec<WorkspacePath>,
}

/// Why events may have been lost, so the root must be walked and hashed again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RescanReason {
    /// The watch's buffer overflowed.
    Overflow,
    /// The watch failed and is being re-established.
    WatchFailed(String),
    /// A file that changes what the walk includes or how it reads bytes changed: an ignore,
    /// attributes or settings file.
    RulesChanged(WorkspacePath),
    /// A barrier's cookie was not seen in time, so events may be missing.
    BarrierTimedOut,
}

/// Receives a watch's classified changes, on the watch's own classification thread.
pub trait ChangeSink: Send + Sync {
    /// Counted changes, relative to the watched root. A directory's creation, deletion or
    /// rename arrives as the directory's own path.
    fn changed(&self, paths: Vec<WorkspacePath>);

    /// Events were lost or the rules changed: the root must be walked and hashed again.
    /// Changes still pending are covered by that walk.
    fn rescan(&self, reason: RescanReason);
}

/// Why a checkout is not watched, so nothing is known about its freshness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Unwatched {
    /// No client has the checkout open, so the daemon does not watch it; `workspace.open`
    /// watches it again.
    NotOpen,
    /// On a remote volume: a UNC path, a mapped network drive, or a `subst` drive whose
    /// target is either. Change notification over SMB is not trusted.
    Remote,
    /// The watch could not be started, or could not be re-established after it failed.
    Failed(String),
    /// The root was deleted or renamed; the handle is closed.
    RootGone,
    /// A cookie file cannot be created beneath the root.
    CookieFailed(String),
    /// Three barriers in a row timed out.
    TimedOut,
}

impl std::fmt::Display for Unwatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOpen => f.write_str("no client has the checkout open"),
            Self::Remote => f.write_str("the checkout is on a remote volume"),
            Self::Failed(why) => write!(f, "the checkout's watch failed: {why}"),
            Self::RootGone => f.write_str("the checkout's root was deleted or renamed"),
            Self::CookieFailed(why) => write!(f, "a cookie file cannot be created: {why}"),
            Self::TimedOut => f.write_str("three barriers in a row timed out"),
        }
    }
}

/// Why a barrier did not confirm that every change before it was delivered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BarrierError {
    /// The cookie's event did not arrive within a second; a rescan is marked pending.
    Timeout,
    /// Events overflowed while the barrier waited. The barrier is resolved into the rescan
    /// the sink was handed first.
    Lost,
    Unwatched(Unwatched),
    Interrupted(Interruption),
}

/// A live watch of one checkout root. Dropping the guard closes its handle.
pub trait WatchGuard: Send + Sync {
    /// Replaces the classification rules, after each full walk. The watcher reads Git's
    /// ignore rules afresh too.
    fn set_rules(&self, rules: WatchRules);

    /// Returns once every change completed before the call has been delivered to the sink
    /// and counted (ADR 0006 §3): creates a cookie file and waits for its event, joining a
    /// cookie whose creation began after the call. Waits at most a second, and no longer
    /// than `cx` allows.
    fn barrier(&self, cx: &RequestContext) -> Result<(), BarrierError>;

    /// `None` while the watch is live.
    fn unwatched(&self) -> Option<Unwatched>;
}

pub trait ChangeWatcher: Send + Sync {
    /// One recursive watch of a checkout root, established before this returns, so a walk
    /// begun afterwards misses nothing the watch does not report.
    fn watch(
        &self,
        root: &Path,
        rules: WatchRules,
        sink: Arc<dyn ChangeSink>,
    ) -> Result<Box<dyn WatchGuard>, Unwatched>;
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

/// What a base checkout's preparation is doing: see [`BaseCheckouts::preparing`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Preparation {
    /// The checkout being written, or the step running, such as a build.
    pub activity: String,
    /// How long the activity has run.
    pub running_for: std::time::Duration,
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

    /// The files beneath `source` that `patterns` match (see
    /// [`BaseCheckoutSpec::copy`](crate::semantic::BaseCheckoutSpec::copy)), in path order,
    /// with their bytes. A pattern lists only the directories its segments name.
    fn copies(&self, source: &Path, patterns: &[String]) -> Result<Vec<CopiedFile>, DomainError>;

    /// Why the base `request` names failed to prepare, while that failure stands: a prepare
    /// step that exited with an error, such as a build of a commit that does not compile.
    /// Until it lapses, an acquisition of that base fails at once with the same reason
    /// rather than running the steps again; a different tree is a different base.
    fn failed(&self, request: &BaseCheckoutRequest) -> Option<String>;

    /// What the preparation of `request`'s base is doing now, and for how long it has: the
    /// checkout being written, or the prepare step running. `None` when it is not being
    /// prepared.
    fn preparing(&self, request: &BaseCheckoutRequest) -> Option<Preparation>;

    /// Raises the grace period to at least `grace`; never lowers it. The service calls it
    /// with each worker's [`idle_stop`](crate::semantic::WorkerPolicy::idle_stop) as the
    /// worker starts.
    fn grace_at_least(&self, grace: std::time::Duration);
}
