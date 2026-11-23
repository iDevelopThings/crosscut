//! A test double around the real process host: every process still starts as the host starts
//! it, and this records it, so a test can kill a real language server as a crash would, read
//! what the worker wrote to it, and hold back what it writes to the worker.

use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams, RequestContext,
};

/// One process the host started.
#[derive(Clone)]
pub(crate) struct Started {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) working_directory: Option<PathBuf>,
    pub(crate) pid: u32,
    /// The process's own handle, held for as long as the record lives: Windows reuses a
    /// process ID once the last handle to an ended process closes, and under load the next
    /// `git` or server may be given it within milliseconds.
    handle: Arc<OwnedHandle>,
    /// Everything the worker wrote to its standard input.
    input: Arc<Mutex<Vec<u8>>>,
}

impl Started {
    /// Whether this process is still running, asked of its own handle rather than its ID.
    pub(crate) fn alive(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the handle is open for as long as `self` holds it.
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Ends the process and every process it started, from outside, as a crash or a user
    /// would, and waits for it to end.
    pub(crate) fn kill_tree(&self) {
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &self.pid.to_string()])
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "taskkill {}: {}",
            self.pid,
            String::from_utf8_lossy(&status.stderr)
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.alive() {
            assert!(Instant::now() < deadline, "{} outlived taskkill", self.pid);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What the worker wrote to the process's standard input, as text.
    pub(crate) fn input(&self) -> String {
        String::from_utf8_lossy(&self.input.lock().unwrap()).into_owned()
    }
}

/// Whether the processes' output reaches the worker.
#[derive(Default)]
struct Gate {
    held: Mutex<bool>,
    changed: Condvar,
}

/// The recording host. See the module documentation.
pub(crate) struct Spawned {
    inner: Arc<dyn ProcessHost>,
    started: Mutex<Vec<Started>>,
    gate: Arc<Gate>,
}

impl Spawned {
    pub(crate) fn new(inner: Arc<dyn ProcessHost>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            started: Mutex::default(),
            gate: Arc::default(),
        })
    }

    /// Every process started so far whose program's file name contains `name`, ignoring case,
    /// in start order.
    pub(crate) fn named(&self, name: &str) -> Vec<Started> {
        let name = name.to_lowercase();
        self.started
            .lock()
            .unwrap()
            .iter()
            .filter(|s| {
                s.program
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy().to_lowercase().contains(&name))
            })
            .cloned()
            .collect()
    }

    /// Stops every process's standard output from reaching the worker until [`release`].
    pub(crate) fn hold(&self) {
        *self.gate.held.lock().unwrap() = true;
    }

    pub(crate) fn release(&self) {
        *self.gate.held.lock().unwrap() = false;
        self.gate.changed.notify_all();
    }
}

impl ProcessHost for Spawned {
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            let program = spec.program.clone();
            let args = spec.args.clone();
            let working_directory = spec.working_directory.clone();
            let process = self.inner.spawn(cx, spec).await?;
            let input: Arc<Mutex<Vec<u8>>> = Arc::default();
            let pid = process.process_id();
            self.started.lock().unwrap().push(Started {
                program,
                args,
                working_directory,
                pid,
                handle: Arc::new(open(pid)),
                input: input.clone(),
            });
            Ok(Arc::new(Recorded {
                inner: process,
                input,
                gate: self.gate.clone(),
            }) as Arc<dyn ManagedProcess>)
        })
    }

    fn bundled_program(&self, relative: &Path) -> Option<PathBuf> {
        self.inner.bundled_program(relative)
    }
}

/// A handle to the process `pid`, which the host's own handle still holds, so the ID cannot
/// have been reused yet.
fn open(pid: u32) -> OwnedHandle {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    // SAFETY: a null result is checked; any other is a new handle this record owns.
    unsafe {
        let handle = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        assert!(
            !handle.is_null(),
            "cannot open process {pid}: {}",
            std::io::Error::last_os_error()
        );
        OwnedHandle::from_raw_handle(handle)
    }
}

struct Recorded {
    inner: Arc<dyn ManagedProcess>,
    input: Arc<Mutex<Vec<u8>>>,
    gate: Arc<Gate>,
}

impl ManagedProcess for Recorded {
    fn process_id(&self) -> u32 {
        self.inner.process_id()
    }

    fn take_streams(&self) -> Option<ProcessStreams> {
        let streams = self.inner.take_streams()?;
        Some(ProcessStreams {
            stdin: Box::new(Tee {
                inner: streams.stdin,
                copy: self.input.clone(),
            }),
            stdout: Box::new(Gated {
                inner: streams.stdout,
                gate: self.gate.clone(),
            }),
            stderr: streams.stderr,
        })
    }

    fn private_commit_bytes(&self) -> u64 {
        self.inner.private_commit_bytes()
    }

    fn try_exit_code(&self) -> Option<i32> {
        self.inner.try_exit_code()
    }

    fn set_cpu_class(&self, class: CpuClass) {
        self.inner.set_cpu_class(class);
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

struct Tee {
    inner: Box<dyn Write + Send>,
    copy: Arc<Mutex<Vec<u8>>>,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.copy.lock().unwrap().extend_from_slice(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Gated {
    inner: Box<dyn Read + Send>,
    gate: Arc<Gate>,
}

impl Read for Gated {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // The gate is looked at after the bytes arrive, so output the process writes after a
        // hold waits for the release even when the reader was already waiting for it.
        let read = self.inner.read(buf)?;
        let mut held = self.gate.held.lock().unwrap();
        while *held {
            held = self.gate.changed.wait(held).unwrap();
        }
        Ok(read)
    }
}
