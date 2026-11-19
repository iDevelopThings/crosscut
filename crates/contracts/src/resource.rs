//! Request control and supervised processes.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::BoxFuture;
use crate::error::DomainError;

/// Interactive reads run ahead of background indexing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkClass {
    Interactive,
    Background,
}

/// Cancellation of one waiter. Shared work continues while another waiter remains.
pub trait CancelSignal: Send + Sync {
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

#[derive(Clone)]
pub struct RequestContext {
    pub class: WorkClass,
    pub deadline: Option<Instant>,
    pub cancel: Arc<dyn CancelSignal>,
}

impl RequestContext {
    pub fn interactive() -> Self {
        Self {
            class: WorkClass::Interactive,
            deadline: None,
            cancel: Arc::new(NeverCancelled),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessSpec {
    /// Shown in resource reports.
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub working_directory: Option<PathBuf>,
    pub environment: Vec<(String, String)>,
}

pub struct ProcessStreams {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
}

/// A process and every descendant it starts, accounted and terminated together.
pub trait ManagedProcess: Send + Sync {
    fn process_id(&self) -> u32;

    /// The standard streams. Returns them once.
    fn take_streams(&self) -> Option<ProcessStreams>;

    /// Private commit of the whole process tree, in bytes.
    fn private_commit_bytes(&self) -> u64;

    /// The exit code once the root process has ended.
    fn try_exit_code(&self) -> Option<i32>;

    /// Ends the whole tree.
    fn kill(&self);
}

/// The only way a plugin starts a process, so no helper escapes accounting.
pub trait ProcessHost: Send + Sync {
    fn spawn(&self, spec: ProcessSpec) -> Result<Arc<dyn ManagedProcess>, DomainError>;
}
