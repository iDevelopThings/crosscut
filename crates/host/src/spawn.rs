//! The host's [`ProcessHost`]: every process it starts runs in a job object of its own, nested
//! in the daemon's, so the daemon's usage counts it and ending the job ends its whole tree.
//!
//! The process starts suspended, joins its job, and only then runs, so every descendant is in
//! the job too. The job kills its processes when its last handle closes, so dropping the last
//! reference to the [`ManagedProcess`] ends the tree. A job's priority class holds for every
//! process in it, those started later included, which is how a CPU class moves the whole tree.
//!
//! An accounted host ([`JobProcessHost::accounted`]) claims [`ProcessSpec::expected_bytes`]
//! from the memory budget before it starts the process, waiting for room, and holds the grant
//! until the process ends; it also records each process's label for the usage report.
//!
//! Not yet: correcting a claim from the tree's measured commit, and the efficiency mode of
//! [`CpuClass::Background`].

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams, RequestContext,
};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, NORMAL_PRIORITY_CLASS,
};

use crate::budget::{Grant, MachineBudget};
use crate::process::{Job, resume_main_thread, set_limits, terminate};
use crate::usage::ProcessTreeMeter;

/// Starts processes in jobs of their own. Bundled programs resolve against `bundle`, the
/// directory the daemon runs from.
pub struct JobProcessHost {
    bundle: Option<PathBuf>,
    accounting: Option<Arc<Accounting>>,
}

/// What every accounted host of one daemon shares: the memory budget its processes claim
/// from, and the label each live process was started as.
pub struct Accounting {
    budget: Arc<MachineBudget>,
    labels: Mutex<HashMap<u32, String>>,
}

impl Accounting {
    pub fn new(budget: Arc<MachineBudget>) -> Arc<Self> {
        Arc::new(Self {
            budget,
            labels: Mutex::default(),
        })
    }

    pub fn budget(&self) -> &Arc<MachineBudget> {
        &self.budget
    }

    /// The label of each live process an accounted host started, by process ID.
    pub fn labels(&self) -> HashMap<u32, String> {
        self.labels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl JobProcessHost {
    /// Resolves bundled programs beside the running executable.
    pub fn new() -> Self {
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        Self {
            bundle,
            accounting: None,
        }
    }

    /// Claims each process's expected bytes from `accounting`'s budget and records its label.
    pub fn accounted(mut self, accounting: Arc<Accounting>) -> Self {
        self.accounting = Some(accounting);
        self
    }

    /// Resolves bundled programs beneath `bundle`, for a process that is not the daemon, such
    /// as a test binary beside it.
    pub fn bundled_from(bundle: PathBuf) -> Self {
        Self {
            bundle: Some(bundle),
            accounting: None,
        }
    }
}

impl Default for JobProcessHost {
    fn default() -> Self {
        Self::new()
    }
}

fn priority(class: CpuClass) -> u32 {
    match class {
        CpuClass::Interactive => NORMAL_PRIORITY_CLASS,
        CpuClass::Background => BELOW_NORMAL_PRIORITY_CLASS,
    }
}

impl ProcessHost for JobProcessHost {
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            cx.check()?;
            let grant = match &self.accounting {
                Some(accounting) if spec.expected_bytes > 0 => Some(
                    accounting
                        .budget
                        .claim_grant(cx, &spec.label, spec.expected_bytes)
                        .await?,
                ),
                _ => None,
            };
            let mut started = start(&spec).map_err(|e| {
                DomainError::Io(format!(
                    "cannot start {} ({}): {e}",
                    spec.label,
                    spec.program.display()
                ))
            })?;
            if let Some(grant) = &grant {
                grant.held_by(started.pid);
            }
            if let Some(accounting) = &self.accounting {
                accounting
                    .labels
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(started.pid, spec.label.clone());
            }
            started.accounted = self
                .accounting
                .clone()
                .map(|accounting| (accounting, grant));
            Ok(Arc::new(started) as Arc<dyn ManagedProcess>)
        })
    }

    fn bundled_program(&self, relative: &Path) -> Option<PathBuf> {
        let path = self.bundle.as_ref()?.join(relative);
        path.is_file().then_some(path)
    }
}

/// The program to start: a bare name is looked up on the `PATH` the process will have, with
/// each of `PATHEXT`'s extensions, as a shell would. `Command` itself tries only `.exe`, so a
/// tool installed as a `.cmd` shim (a .NET global tool, an npm package's command) would not
/// start. A name found nowhere is passed on, to fail as not found.
fn on_path(spec: &ProcessSpec) -> PathBuf {
    let program = &spec.program;
    if program.components().count() != 1 || program.is_absolute() {
        return program.clone();
    }
    let path = spec
        .environment
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os("PATH"));
    let directory = spec
        .working_directory
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    which::which_in(program, path, directory).unwrap_or_else(|_| program.clone())
}

fn start(spec: &ProcessSpec) -> std::io::Result<JobProcess> {
    let job = Job::with_priority(Some(priority(spec.cpu)))?;
    let mut command = Command::new(on_path(spec));
    command
        .args(&spec.args)
        .envs(spec.environment.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    if let Some(directory) = &spec.working_directory {
        command.current_dir(directory);
    }
    let mut child = command.spawn()?;
    if let Err(e) = job.assign(&child).and_then(|()| resume_main_thread(&child)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    let streams = match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
        (Some(stdin), Some(stdout), Some(stderr)) => Some(ProcessStreams {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
        }),
        _ => None,
    };
    Ok(JobProcess {
        pid: child.id(),
        meter: ProcessTreeMeter::of_job(child.id(), job.into_handle()),
        child: Mutex::new(child),
        streams: Mutex::new(streams),
        accounted: None,
    })
}

struct JobProcess {
    pid: u32,
    /// Owns the job: dropping it closes the last handle, which ends the tree.
    meter: ProcessTreeMeter,
    child: Mutex<Child>,
    streams: Mutex<Option<ProcessStreams>>,
    /// Where its label is recorded, and its share of the budget, returned as it ends.
    accounted: Option<(Arc<Accounting>, Option<Arc<Grant>>)>,
}

impl ManagedProcess for JobProcess {
    fn process_id(&self) -> u32 {
        self.pid
    }

    fn take_streams(&self) -> Option<ProcessStreams> {
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn private_commit_bytes(&self) -> u64 {
        self.meter.committed_bytes()
    }

    fn try_exit_code(&self) -> Option<i32> {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        match child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }

    fn set_cpu_class(&self, class: CpuClass) {
        if let Err(e) = set_limits(self.meter.job(), Some(priority(class))) {
            eprintln!(
                "crosscutd: cannot move process {} to {class:?}: {e}",
                self.pid
            );
        }
    }

    fn kill(&self) {
        terminate(self.meter.job());
    }
}

impl Drop for JobProcess {
    fn drop(&mut self) {
        terminate(self.meter.job());
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = child.wait();
        if let Some((accounting, _grant)) = self.accounted.take() {
            accounting
                .labels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.pid);
        }
    }
}
