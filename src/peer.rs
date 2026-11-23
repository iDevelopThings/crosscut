//! The process serving the pipe: who owns it, and whether it is the daemon this client
//! would start.
//!
//! A pipe name is machine-wide, so whoever creates it first serves it. Before a client sends
//! anything it asks Windows which process serves its end (`GetNamedPipeServerProcessId`) and
//! refuses one that runs as another user. The same process tells the bridge whether the daemon
//! is the build beside it: a rebuild leaves the old daemon running from a file that has since
//! been replaced (ADR 0002, section 2).

use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::net::windows::named_pipe::NamedPipeClient;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, LocalFree, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForSingleObject,
};

/// The file name of the daemon's executable, which the bridge starts from its own directory.
pub const DAEMON_EXE: &str = "crosscutd.exe";
const DAEMON_STEM: &str = "crosscutd";

/// How long a stopped daemon may take to exit.
const EXIT_WAIT: Duration = Duration::from_secs(15);

/// A process, held open so waiting for it waits for that process even after its ID is reused.
pub struct Process {
    handle: HANDLE,
    pub pid: u32,
}

// The handle is only waited on and queried.
unsafe impl Send for Process {}
unsafe impl Sync for Process {}

impl Process {
    pub fn open(pid: u32) -> Result<Self, String> {
        // SAFETY: OpenProcess takes no pointers; a null handle reports failure.
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Err(format!(
                "cannot open the daemon's process {pid}: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self { handle, pid })
    }

    /// The process serving the client end of `pipe`.
    pub fn serving(pipe: &NamedPipeClient) -> Result<Self, String> {
        let mut pid = 0u32;
        // SAFETY: the handle is the open client end; `pid` is a valid out pointer.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
            return Err(format!(
                "cannot tell which process serves the pipe: {}",
                io::Error::last_os_error()
            ));
        }
        Self::open(pid)
    }

    /// The string SID of the user the process runs as.
    pub fn user(&self) -> io::Result<String> {
        token_user(self.handle)
    }

    /// The full path of the process's executable, as it was started.
    pub fn image(&self) -> io::Result<PathBuf> {
        let mut buffer = vec![0u16; 32 * 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: the buffer holds `length` UTF-16 units; the API writes at most that many.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                self.handle,
                PROCESS_NAME_WIN32,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PathBuf::from(String::from_utf16_lossy(
            &buffer[..length as usize],
        )))
    }

    /// When the process started.
    pub fn started(&self) -> io::Result<SystemTime> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: four valid FILETIME out pointers.
        let ok = unsafe {
            GetProcessTimes(
                self.handle,
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // FILETIME counts 100 ns intervals from 1601; the Unix epoch is 11644473600 s later.
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let unix = Duration::from_nanos(ticks.saturating_mul(100))
            .saturating_sub(Duration::from_secs(11_644_473_600));
        Ok(UNIX_EPOCH + unix)
    }

    /// Waits until the process has exited.
    pub async fn exited(&self) -> Result<(), String> {
        let deadline = Instant::now() + EXIT_WAIT;
        loop {
            // SAFETY: the handle is open until drop; a zero timeout only polls.
            if unsafe { WaitForSingleObject(self.handle, 0) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the daemon did not exit within {EXIT_WAIT:?} of stopping"
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Refuses a process that runs as anyone but `me`.
    pub fn check_owner(&self, me: &str, pipe: &str) -> Result<(), String> {
        match self.user() {
            Ok(user) if user == me => Ok(()),
            Ok(user) => Err(format!(
                "{pipe} is served by process {} running as {user}, not as you ({me}); \
                 Crosscut sends it nothing. End that process, or set CROSSCUT_HOME to use \
                 another pipe.",
                self.pid
            )),
            Err(e) => Err(format!(
                "{pipe} is served by process {}, whose owner cannot be read ({e}); Crosscut \
                 sends it nothing. End that process, or set CROSSCUT_HOME to use another pipe.",
                self.pid
            )),
        }
    }

    /// Whether this process is a daemon other than the one `daemon` names: started from
    /// another file, or from that file before it was last replaced. A process that is not a
    /// Crosscut daemon at all is not judged.
    pub fn is_other_build(&self, daemon: &Path) -> bool {
        let Ok(image) = self.image() else {
            return false;
        };
        // Windows keeps a running executable from being replaced but not from being renamed
        // aside (`crosscutd.old`), so the name is matched on its stem's start.
        let is_daemon = image.file_name().is_some_and(|name| {
            name.to_string_lossy()
                .to_ascii_lowercase()
                .starts_with(DAEMON_STEM)
        });
        if !is_daemon {
            return false;
        }
        let (Ok(theirs), Ok(mine)) = (std::fs::canonicalize(&image), std::fs::canonicalize(daemon))
        else {
            // Its file is gone, deleted by a rebuild, or there is no daemon beside this client
            // to start instead; only the first is worth replacing.
            return daemon.is_file();
        };
        if !theirs.as_os_str().eq_ignore_ascii_case(mine.as_os_str()) {
            return true;
        }
        let (Ok(started), Ok(file)) = (self.started(), std::fs::metadata(&mine)) else {
            return false;
        };
        // A rebuild writes the file anew; a copy keeps the build's write time but is created
        // anew (unless the file system carries the old creation time over).
        [file.modified(), file.created()]
            .into_iter()
            .flatten()
            .any(|changed| changed > started)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe { CloseHandle(self.handle) };
    }
}

/// The process serving `pipe`, once it is known to run as `me`.
pub fn verified_server(pipe: &NamedPipeClient, name: &str, me: &str) -> Result<Process, String> {
    let server = Process::serving(pipe)
        .map_err(|e| format!("{e}; Crosscut sends {name} nothing while its owner is unknown"))?;
    server.check_owner(me, name)?;
    Ok(server)
}

/// The string SID of the user this process runs as.
pub fn current_user() -> io::Result<String> {
    // SAFETY: the pseudo-handle of this process needs no closing.
    token_user(unsafe { GetCurrentProcess() })
}

fn token_user(process: HANDLE) -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: plain Win32 calls; every buffer is sized by the API and the token is closed.
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let mut length = 0u32;
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut length);
            // u64 elements keep the buffer aligned for TOKEN_USER.
            let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
            if GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast::<c_void>(),
                length,
                &mut length,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let mut text: *mut u16 = null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut end = 0;
            while *text.add(end) != 0 {
                end += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, end));
            LocalFree(text.cast());
            Ok(sid)
        })();
        CloseHandle(token);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::ClientOptions;

    /// `InitShutdown` is served by `wininit`, which runs as `SYSTEM` on every Windows machine:
    /// a pipe another account created, as a squatter's would be.
    #[tokio::test]
    async fn a_pipe_served_by_another_account_is_refused() {
        let me = current_user().unwrap();
        let name = r"\\.\pipe\InitShutdown";
        let pipe = ClientOptions::new().open(name).expect("wininit's pipe");
        let refused = verified_server(&pipe, name, &me)
            .err()
            .expect("a SYSTEM process is not this user");
        assert!(refused.contains(name), "{refused}");
    }

    #[test]
    fn the_owner_check_accepts_this_user_and_refuses_any_other() {
        let me = current_user().unwrap();
        let this = Process::open(std::process::id()).unwrap();
        this.check_owner(&me, "pipe").unwrap();
        let refused = this.check_owner("S-1-5-18", "pipe").unwrap_err();
        assert!(
            refused.contains(&me) && refused.contains("S-1-5-18"),
            "{refused}"
        );
    }
}
