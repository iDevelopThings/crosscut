//! Runs a short-lived helper process under a request's cancellation and deadline.
//!
//! The process starts suspended, joins a job object configured to kill on close, and only
//! then runs, so every descendant it starts is in the job too. Stopping the job ends the whole
//! tree. That is what lets the pipe readers finish: a pipe stays open while any process in the
//! tree holds it, and the Git for Windows launcher on `PATH` is itself a parent of the real Git.

use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::{ChildExt, CommandExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, ScopedJoinHandle};
use std::time::Instant;

use crosscut_contracts::resource::{Interruption, RequestContext};
use windows_sys::Win32::Foundation::WAIT_FAILED;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread, WaitForSingleObject,
};

pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) enum RunError {
    /// The program could not be started. `NotFound` means it does not exist.
    Spawn(io::Error),
    /// Supervising or reading the process failed. The tree has been stopped.
    Io(io::Error),
    /// Cancelled or past the deadline, before the start or while running, for the reason
    /// observed at that moment. The tree has been stopped.
    Interrupted(Interruption),
}

/// Runs `command` with null stdin and captured output. Returns only after the root process has
/// been reaped, the rest of its tree terminated, and both pipe readers joined. The readers end
/// once every process holding a pipe is gone, so no thread outlives the call.
pub(crate) fn run(cx: &RequestContext, command: &mut Command) -> Result<Captured, RunError> {
    if let Some(why) = cx.interruption() {
        return Err(RunError::Interrupted(why));
    }
    let job = Job::new().map_err(RunError::Io)?;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()
        .map_err(RunError::Spawn)?;
    let mut tree = Tree { child, job };
    tree.start().map_err(RunError::Io)?;
    let (Some(stdout), Some(stderr)) = (tree.child.stdout.take(), tree.child.stderr.take()) else {
        return Err(RunError::Io(io::Error::other(
            "the child's pipes were not created",
        )));
    };

    thread::scope(|scope| {
        // Both pipes drain concurrently, so a child blocked writing one cannot deadlock us.
        let out = thread::Builder::new().spawn_scoped(scope, move || read_all(stdout));
        let err = thread::Builder::new().spawn_scoped(scope, move || read_all(stderr));
        let waited = match (&out, &err) {
            (Ok(_), Ok(_)) => tree.wait(cx),
            (Err(error), _) | (_, Err(error)) => Err(RunError::Io(io::Error::new(
                error.kind(),
                error.to_string(),
            ))),
        };
        // Ends any descendant still holding a pipe, so the joins below cannot block.
        tree.stop();
        let stdout = join(out);
        let stderr = join(err);
        let status = waited?;
        Ok(Captured {
            status,
            stdout: stdout.map_err(RunError::Io)?,
            stderr: stderr.map_err(RunError::Io)?,
        })
    })
}

fn read_all(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn join(reader: io::Result<ScopedJoinHandle<'_, io::Result<Vec<u8>>>>) -> io::Result<Vec<u8>> {
    match reader {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("a pipe reader panicked"))),
        Err(error) => Err(error),
    }
}

/// A child and the job that holds its whole tree. Dropping it stops the tree and reaps the child.
struct Tree {
    child: Child,
    job: Job,
}

impl Tree {
    /// Places the suspended child in the job, then lets it run.
    fn start(&mut self) -> io::Result<()> {
        self.job.assign(&self.child)?;
        resume_main_thread(&self.child)
    }

    /// Waits for the root process to exit, or for the request to be interrupted.
    fn wait(&mut self, cx: &RequestContext) -> Result<ExitStatus, RunError> {
        loop {
            if let Some(status) = self.child.try_wait().map_err(RunError::Io)? {
                return Ok(status);
            }
            if let Some(why) = cx.interruption() {
                return Err(RunError::Interrupted(why));
            }
            let mut slice = RequestContext::POLL;
            if let Some(deadline) = cx.deadline {
                slice = slice.min(deadline.saturating_duration_since(Instant::now()));
            }
            // At least one millisecond, so a sub-millisecond remainder does not spin.
            let millis = u32::try_from(slice.as_millis()).unwrap_or(u32::MAX).max(1);
            // SAFETY: the process handle is owned by `self.child` and open for this call.
            let woke = unsafe { WaitForSingleObject(self.child.as_raw_handle(), millis) };
            if woke == WAIT_FAILED {
                return Err(RunError::Io(io::Error::last_os_error()));
            }
        }
    }

    /// Ends every process in the tree and reaps the root. Safe to call more than once.
    fn stop(&mut self) {
        self.job.terminate();
        // Covers a child that never made it into the job.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A job object that kills its processes when its last handle closes.
pub(crate) struct Job(OwnedHandle);

impl Job {
    pub(crate) fn new() -> io::Result<Self> {
        Self::with_priority(None)
    }

    /// As [`Job::new`], with every process in the job held to `priority`, a
    /// `*_PRIORITY_CLASS` value, when one is given.
    pub(crate) fn with_priority(priority: Option<u32>) -> io::Result<Self> {
        // SAFETY: null attributes and name are allowed and create an unnamed job.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh handle that nothing else owns.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        set_limits(&job.0, priority)?;
        Ok(job)
    }

    pub(crate) fn assign(&self, child: &Child) -> io::Result<()> {
        // SAFETY: both handles are open for the duration of the call.
        let ok = unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn into_handle(self) -> OwnedHandle {
        self.0
    }

    fn terminate(&self) {
        terminate(&self.0);
    }
}

/// Ends every process in the job. Failure leaves nothing to undo; closing the handle still
/// kills the job's processes.
pub(crate) fn terminate(job: &OwnedHandle) {
    // SAFETY: valid job handle.
    unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
}

/// Kill on close, and when `priority` is given, that priority class for every process in the
/// job, those it starts later included.
pub(crate) fn set_limits(job: &OwnedHandle, priority: Option<u32>) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(priority) = priority {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
        limits.BasicLimitInformation.PriorityClass = priority;
    }
    let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .map_err(io::Error::other)?;
    // SAFETY: valid job handle; the pointer and size describe `limits`, the struct this
    // information class documents, which outlives the call.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Resumes the main thread of a process created suspended. A freshly created process has no
/// other thread, so this is the only thread to resume.
pub(crate) fn resume_main_thread(child: &Child) -> io::Result<()> {
    // SAFETY: the handle is borrowed from `child`, which keeps it open for the call. Creating
    // the process returned it with full access, which includes suspend/resume.
    if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
