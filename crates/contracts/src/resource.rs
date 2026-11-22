//! Request control, the memory budget and supervised processes.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::BoxFuture;
use crate::error::DomainError;
use crate::scope::{RepositoryId, RootIdentity};

/// Interactive reads run ahead of background indexing.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WorkClass {
    Interactive,
    Background,
}

/// Cancellation of one waiter. Shared work continues while another waiter remains.
pub trait CancelSignal: Send + Sync {
    /// A flag read: never blocks and takes no lock, because waiters call it while holding
    /// their queue's lock.
    fn is_cancelled(&self) -> bool;

    /// Resolves when the request is cancelled.
    fn cancelled(&self) -> BoxFuture<'_, ()>;
}

/// A signal that never fires.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeverCancelled;

impl CancelSignal for NeverCancelled {
    fn is_cancelled(&self) -> bool {
        false
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

/// Why a request stopped before it finished.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Interruption {
    Cancelled,
    DeadlineExceeded,
}

/// What every call that can wait carries: a queue, a lock, a connection, a process, a budget.
///
/// A callee checks [`RequestContext::interruption`] before it starts waiting and wakes to
/// check it again at least every [`RequestContext::POLL`] while it waits. A waiter that is
/// interrupted leaves its queue; work already shared with other waiters continues.
#[derive(Clone)]
pub struct RequestContext {
    pub class: WorkClass,
    pub deadline: Option<Instant>,
    pub cancel: Arc<dyn CancelSignal>,
    /// The repository the request works for. Fair queues give each repository its own turn
    /// within a class, so one repository's backlog cannot hold up another's. `None` is
    /// machine-wide work such as maintenance, which takes turns like one more repository.
    ///
    /// A request arrives knowing a path or a workspace ID, not a repository. Whoever learns
    /// the repository sets it with [`RequestContext::for_repository`] before the next call
    /// that can wait, so at most the first short read of an operation (the registry lookup
    /// that finds the repository) queues as machine-wide. A registration's write, and every
    /// store, budget and process call of a scoped operation, carries the repository.
    pub origin: Option<RepositoryId>,
}

impl RequestContext {
    /// Longest a blocking waiter sleeps between two checks of the cancellation signal, which
    /// a thread can only poll.
    pub const POLL: std::time::Duration = std::time::Duration::from_millis(10);

    pub fn interactive() -> Self {
        Self::new(WorkClass::Interactive)
    }

    pub fn background() -> Self {
        Self::new(WorkClass::Background)
    }

    fn new(class: WorkClass) -> Self {
        Self {
            class,
            deadline: None,
            cancel: Arc::new(NeverCancelled),
            origin: None,
        }
    }

    /// The same request, now known to work for `repository`.
    pub fn for_repository(&self, repository: RepositoryId) -> Self {
        Self {
            origin: Some(repository),
            ..self.clone()
        }
    }

    /// Why the request must stop now, if it must. Cancellation wins over a passed deadline.
    pub fn interruption(&self) -> Option<Interruption> {
        if self.cancel.is_cancelled() {
            Some(Interruption::Cancelled)
        } else if self.deadline.is_some_and(|at| Instant::now() >= at) {
            Some(Interruption::DeadlineExceeded)
        } else {
            None
        }
    }

    /// `Err` with the interruption, for use with `?`.
    pub fn check(&self) -> Result<(), Interruption> {
        self.interruption().map_or(Ok(()), Err)
    }
}

/// The repository a request is admitted under, known before the request runs: the identity
/// of the repository's anchor (its Git common directory, or a plain directory's root), which
/// is what the store keys a repository by. Every worktree of a repository and every spelling
/// of a path inside it name one share.
///
/// Management calls that span repositories (listing workspaces, maintenance, the workers)
/// share [`Share::Management`], so they neither wait behind one repository's backlog nor
/// share the share of calls whose repository is unknown.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Share {
    Repository(RootIdentity),
    Management,
}

/// A share of the machine-wide memory budget. Dropping it returns the share.
pub trait MemoryGrant: Send + Sync {
    fn bytes(&self) -> u64;

    /// Changes the share to what the holder measures it actually uses. Shrinking always
    /// succeeds. Growing fails, leaving the share unchanged, when the budget has no room.
    fn resize(&self, bytes: u64) -> bool;
}

/// The machine-wide budget for helper processes and in-memory semantic state.
pub trait MemoryBudget: Send + Sync {
    /// Waits for `bytes` to fit. Waiters are served interactive first and fairly across
    /// `cx.origin`. An interrupted waiter leaves the queue. A claim larger than the whole
    /// budget can never fit and fails at once with [`DomainError::OverBudget`]. A full
    /// wait queue is [`DomainError::Busy`].
    fn claim<'a>(
        &'a self,
        cx: &'a RequestContext,
        label: &'a str,
        bytes: u64,
    ) -> BoxFuture<'a, Result<Arc<dyn MemoryGrant>, DomainError>>;

    fn total_bytes(&self) -> u64;

    fn claimed_bytes(&self) -> u64;

    /// Every grant now, largest first, with the claims waiting for room.
    fn report(&self) -> BudgetReport;
}

/// What the memory budget holds now.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BudgetReport {
    pub total_bytes: u64,
    pub claimed_bytes: u64,
    pub waiting: u32,
    pub grants: Vec<GrantReport>,
}

/// One grant of the memory budget.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantReport {
    pub label: String,
    pub bytes: u64,
    /// The repository it was claimed for; `None` for machine-wide work.
    pub origin: Option<RepositoryId>,
    /// The process holding it, once its holder has said.
    pub pid: Option<u32>,
}

/// How the scheduler treats a process tree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CpuClass {
    /// Normal priority. For a process while it serves an interactive request.
    Interactive,
    /// Below-normal priority with the operating system's efficiency mode, so loading,
    /// warming and idle helpers yield to interactive work and to other repositories.
    Background,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessSpec {
    /// Shown in resource reports.
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub working_directory: Option<PathBuf>,
    pub environment: Vec<(String, String)>,
    /// Private commit the process tree is expected to reach. The host claims this from the
    /// memory budget before the process starts and corrects the claim from measurements.
    pub expected_bytes: u64,
    /// The class the tree starts in. A long-lived helper starts `Background` and is raised
    /// with [`ManagedProcess::set_cpu_class`] only while it serves an interactive request.
    pub cpu: CpuClass,
}

pub struct ProcessStreams {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
}

/// A process and every descendant it starts, accounted and terminated together. Dropping the
/// last reference ends the tree and returns its memory claim.
pub trait ManagedProcess: Send + Sync {
    fn process_id(&self) -> u32;

    /// The standard streams. Returns them once.
    fn take_streams(&self) -> Option<ProcessStreams>;

    /// Private commit of the whole process tree, in bytes.
    fn private_commit_bytes(&self) -> u64;

    /// The exit code once the root process has ended.
    fn try_exit_code(&self) -> Option<i32>;

    /// Moves the whole tree, including processes it starts later, to `class`.
    fn set_cpu_class(&self, class: CpuClass);

    /// Ends the whole tree.
    fn kill(&self);
}

/// The only way a plugin starts a process, so no helper escapes accounting.
pub trait ProcessHost: Send + Sync {
    /// Claims `spec.expected_bytes` under `cx`, which may wait, then starts the process
    /// inside a container that ends every descendant with it.
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>>;

    /// A program shipped beside the daemon, at `relative` beneath the daemon's own directory,
    /// or `None` when it is not there. Plugins name such programs, never absolute paths, so
    /// where Crosscut is installed is the host's business (ADR 0005 §9).
    fn bundled_program(&self, relative: &Path) -> Option<PathBuf>;
}

/// One live process's use of the machine, as the operating system reports it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessUsage {
    pub pid: u32,
    /// The measured process that started it. `None` for the root, and for a process whose
    /// starter has exited.
    pub parent: Option<u32>,
    /// The executable's file name.
    pub name: String,
    /// CPU time used since the process started, across all its threads, in milliseconds.
    pub cpu_time_ms: u64,
    /// Memory in physical RAM now (the working set). Pages shared with other processes count
    /// in each of them.
    pub resident_bytes: u64,
    /// Private memory committed for the process, resident or paged out.
    pub committed_bytes: u64,
    /// Bytes read since it started. On Windows this counts all I/O, pipes included.
    pub io_read_bytes: u64,
    /// Bytes written since it started. On Windows this counts all I/O, pipes included.
    pub io_written_bytes: u64,
}

/// What every process the measured tree has had, exited ones included, has used.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LifetimeUsage {
    /// Processes that have belonged to the tree, the root included.
    pub processes_started: u64,
    pub cpu_time_ms: u64,
    pub io_read_bytes: u64,
    pub io_written_bytes: u64,
}

/// A measurement of a process tree at one moment.
#[derive(Clone, Debug)]
pub struct UsageSample {
    pub taken: Instant,
    /// Logical processors on the machine; CPU time can grow this many milliseconds a
    /// millisecond.
    pub cpu_count: u32,
    /// The root first, then each live process in the tree, each after the process that
    /// started it when that one is still running.
    pub processes: Vec<ProcessUsage>,
    pub lifetime: LifetimeUsage,
}

/// Measures a process and every process started in its tree, directly or through others,
/// so a helper's use is counted with the process that owns it. Membership is the operating
/// system's, not inferred from parent IDs, so a helper whose starter has exited still counts.
pub trait UsageMeter: Send + Sync {
    /// Blocks while the operating system is asked; call it on a thread of its own. Holds
    /// nothing open on any process once it returns.
    fn sample(&self) -> UsageSample;
}
