//! One recursive watch per checkout root, read straight from `ReadDirectoryChangesW`, with a
//! cookie barrier per call (ADR 0006 §3).
//!
//! `notify` 8 was the first choice (ADR 0002 §8). Its Windows backend reads into a fixed
//! 16 KiB buffer and, when the buffer overflows (`ERROR_NOTIFY_ENUM_DIR`) or the watched
//! directory is deleted, stops the watch without telling its handler, so a lost event could
//! never mark a rescan and a removed root's handle could not be closed on cue. ADR 0006 §3
//! allows reading the handle directly, which this module does.
//!
//! **Threads.** Each watch has a reading thread and a classification thread. The reading
//! thread owns the directory handle: it issues one overlapped read at a time into a
//! 64 KiB buffer, copies the entries out, issues the next read and hands what it copied to the
//! classification thread over a channel. Nothing slow runs on it, so classification cannot
//! overflow the buffer. The classification thread decides which changes count under the
//! [`WatchRules`] and Git's ignore rules, hands counted paths to the sink in order, and
//! resolves a barrier when its cookie's event comes through, which is therefore after every
//! event the filesystem reported before it.
//!
//! **Barrier.** A cookie named `.crosscut-cookie-<pid>-<sequence>` is created with
//! `FILE_FLAG_DELETE_ON_CLOSE` and closed at once, in the checkout's Git directory when that
//! is beneath the root and in the root otherwise. A barrier joins a cookie whose creation
//! began after the barrier's call did, or issues the next one.

use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crosscut_contracts::host::{
    BarrierError, ChangeSink, ChangeWatcher, RescanReason, Unwatched, WatchGuard, WatchRules,
};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::RootIdentity;
use crosscut_contracts::settings::SETTINGS_FILE;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::Selection;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ACTION_MODIFIED, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_TEMPORARY,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetVolumePathNameW,
    OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

use crate::identity::{IdentityRead, read_identity};
use crate::walk::{Patterns, Rules};

/// The prefix of every cookie's name. No cookie is ever classified or counted, whichever
/// daemon or watch made it.
pub const COOKIE_PREFIX: &str = ".crosscut-cookie-";

/// How a watch behaves. The defaults are ADR 0006's.
#[derive(Clone, Debug)]
pub struct WatchOptions {
    /// Bytes of the buffer each read fills.
    pub buffer: usize,
    /// How long a barrier waits for its cookie's event.
    pub barrier_timeout: Duration,
    /// Barriers in a row that time out before the checkout is unwatched.
    pub timeouts_to_unwatch: u32,
    /// Attempts to re-establish a failed watch, with the first backoff doubled each time.
    pub reestablish_attempts: u32,
    pub first_backoff: Duration,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            buffer: 64 << 10,
            barrier_timeout: Duration::from_secs(1),
            timeouts_to_unwatch: 3,
            reestablish_attempts: 3,
            first_backoff: Duration::from_millis(100),
        }
    }
}

/// Watches checkout roots with `ReadDirectoryChangesW`.
#[derive(Clone, Debug, Default)]
pub struct DirectoryWatcher {
    options: WatchOptions,
}

impl DirectoryWatcher {
    pub fn new(options: WatchOptions) -> Self {
        Self { options }
    }
}

/// One sequence for every cookie this process makes.
static COOKIES: AtomicU64 = AtomicU64::new(0);

impl ChangeWatcher for DirectoryWatcher {
    fn watch(
        &self,
        root: &Path,
        rules: WatchRules,
        sink: Arc<dyn ChangeSink>,
    ) -> Result<Box<dyn WatchGuard>, Unwatched> {
        if is_remote(root) {
            return Err(Unwatched::Remote);
        }
        let identity = match read_identity(root) {
            Ok(IdentityRead::Directory(identity)) => identity,
            Ok(_) => return Err(Unwatched::RootGone),
            Err(error) => return Err(Unwatched::Failed(format!("{}: {error}", root.display()))),
        };
        // A main checkout's Git directory is beneath the root; a linked worktree's `.git`
        // is a file naming a directory elsewhere.
        let git_dir = root.join(".git");
        let cookie_dir = if git_dir.is_dir() {
            git_dir
        } else {
            root.to_path_buf()
        };
        let handle = open_directory(root).map_err(Unwatched::Failed)?;
        let stop = Event::new().map_err(Unwatched::Failed)?;
        let (sender, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            root: root.to_path_buf(),
            identity,
            cookie_dir,
            cookies: Mutex::new(Vec::new()),
            resolved: Condvar::new(),
            unwatched: Mutex::new(None),
            live: AtomicBool::new(true),
            timeouts: AtomicU32::new(0),
            sink,
            options: self.options.clone(),
            stop: stop.0,
        });
        // The watch exists once its first read is issued: Windows records nothing before
        // that, so a change made earlier would never be reported, and neither would the
        // first barrier's cookie.
        let (ready, issued) = mpsc::sync_channel(1);
        let reader = {
            let shared = shared.clone();
            let sender = sender.clone();
            std::thread::Builder::new()
                .name("crosscut-watch-read".into())
                .spawn(move || read_loop(&shared, handle, &sender, Some(ready)))
                .map_err(|error| Unwatched::Failed(error.to_string()))?
        };
        // A first read that fails is handled by the reading thread like any failed read.
        let _ = issued.recv();
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("crosscut-watch-classify".into())
                .spawn(move || classify_loop(&shared, rules, &receiver))
                .map_err(|error| Unwatched::Failed(error.to_string()))?;
        }
        Ok(Box::new(Watch {
            shared,
            control: Mutex::new(sender),
            reader: Mutex::new(Some(reader)),
            _stop: stop,
        }))
    }
}

/// What the reading thread hands the classification thread, in the order it happened.
enum Message {
    /// Entries of one read, relative to the root, with their action.
    Events(Vec<(u32, OsString)>),
    /// The buffer overflowed: events were lost.
    Overflow,
    /// The watch failed and is being re-established.
    Failed(String),
    /// New rules from the service.
    Rules(Box<WatchRules>),
}

struct Shared {
    root: PathBuf,
    identity: RootIdentity,
    cookie_dir: PathBuf,
    /// Cookies issued and not yet resolved, oldest first.
    cookies: Mutex<Vec<Arc<Cookie>>>,
    resolved: Condvar,
    unwatched: Mutex<Option<Unwatched>>,
    /// False while the watch is being re-established, when no cookie's event can arrive.
    live: AtomicBool,
    /// Barriers in a row that timed out.
    timeouts: AtomicU32,
    sink: Arc<dyn ChangeSink>,
    options: WatchOptions,
    /// Signalled when the watch must stop; owned by the guard's [`Event`].
    stop: HANDLE,
}

// The stop handle is an event handle, usable from any thread.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

struct Cookie {
    name: String,
    /// When its creation began. A barrier that arrived before this may join it.
    issued: Instant,
    outcome: Mutex<Option<Result<(), BarrierError>>>,
}

impl Shared {
    fn cookies(&self) -> MutexGuard<'_, Vec<Arc<Cookie>>> {
        lock(&self.cookies)
    }

    /// Resolves the cookie named `name`, if this watch issued it.
    fn resolve(&self, name: &str) {
        let mut cookies = self.cookies();
        if let Some(at) = cookies.iter().position(|cookie| cookie.name == name) {
            let cookie = cookies.remove(at);
            lock(&cookie.outcome).get_or_insert(Ok(()));
            self.resolved.notify_all();
        }
    }

    /// Resolves every pending cookie with `outcome`.
    fn resolve_all(&self, outcome: &Result<(), BarrierError>) {
        let mut cookies = self.cookies();
        for cookie in cookies.drain(..) {
            lock(&cookie.outcome).get_or_insert_with(|| outcome.clone());
        }
        self.resolved.notify_all();
    }

    /// Ends the watch for good: no handle is kept and every barrier fails.
    fn unwatch(&self, why: Unwatched) {
        lock(&self.unwatched).get_or_insert(why.clone());
        self.live.store(false, Ordering::Release);
        // SAFETY: the guard keeps the event open while any thread can reach `Shared`.
        unsafe { SetEvent(self.stop) };
        self.resolve_all(&Err(BarrierError::Unwatched(why)));
    }

    fn root_present(&self) -> bool {
        matches!(read_identity(&self.root), Ok(IdentityRead::Directory(id)) if id == self.identity)
    }
}

struct Watch {
    shared: Arc<Shared>,
    control: Mutex<Sender<Message>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    _stop: Event,
}

impl WatchGuard for Watch {
    fn set_rules(&self, rules: WatchRules) {
        let _ = lock(&self.control).send(Message::Rules(Box::new(rules)));
    }

    fn barrier(&self, cx: &RequestContext) -> Result<(), BarrierError> {
        let arrived = Instant::now();
        let shared = &self.shared;
        if let Some(why) = self.unwatched() {
            return Err(BarrierError::Unwatched(why));
        }
        if let Some(why) = cx.interruption() {
            return Err(BarrierError::Interrupted(why));
        }
        // A renamed or deleted root keeps reporting nothing it should; close it now.
        if !shared.root_present() {
            shared.unwatch(Unwatched::RootGone);
            return Err(BarrierError::Unwatched(Unwatched::RootGone));
        }
        if !shared.live.load(Ordering::Acquire) {
            return Err(BarrierError::Lost);
        }
        let (cookie, create) = {
            let mut cookies = shared.cookies();
            match cookies.iter().find(|cookie| cookie.issued > arrived) {
                Some(cookie) => (cookie.clone(), false),
                None => {
                    let sequence = COOKIES.fetch_add(1, Ordering::Relaxed);
                    let cookie = Arc::new(Cookie {
                        name: format!("{COOKIE_PREFIX}{}-{sequence}", std::process::id()),
                        issued: Instant::now(),
                        outcome: Mutex::new(None),
                    });
                    cookies.push(cookie.clone());
                    (cookie, true)
                }
            }
        };
        if create && let Err(error) = touch_cookie(&shared.cookie_dir.join(&cookie.name)) {
            let why = Unwatched::CookieFailed(error);
            shared.unwatch(why.clone());
            return Err(BarrierError::Unwatched(why));
        }
        let timeout_at = cookie.issued + shared.options.barrier_timeout;
        let deadline = cx.deadline.map_or(timeout_at, |d| d.min(timeout_at));
        let mut cookies = shared.cookies();
        loop {
            if let Some(outcome) = lock(&cookie.outcome).clone() {
                drop(cookies);
                if outcome.is_ok() {
                    shared.timeouts.store(0, Ordering::Relaxed);
                }
                return outcome;
            }
            if let Some(why) = cx.interruption() {
                return Err(BarrierError::Interrupted(why));
            }
            let now = Instant::now();
            if now >= timeout_at {
                // The first waiter to see it times the cookie out for everyone on it.
                cookies.retain(|c| !Arc::ptr_eq(c, &cookie));
                let outcome = lock(&cookie.outcome)
                    .get_or_insert(Err(BarrierError::Timeout))
                    .clone();
                shared.resolved.notify_all();
                drop(cookies);
                if outcome == Err(BarrierError::Timeout) {
                    self.timed_out();
                }
                return outcome;
            }
            if now >= deadline {
                return Err(BarrierError::Interrupted(
                    crosscut_contracts::resource::Interruption::DeadlineExceeded,
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(25));
            cookies = shared
                .resolved
                .wait_timeout(cookies, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn unwatched(&self) -> Option<Unwatched> {
        lock(&self.shared.unwatched).clone()
    }
}

impl Watch {
    /// A cookie timed out: events may be missing, so the root is walked again; three in a
    /// row and the checkout is unwatched.
    fn timed_out(&self) {
        let shared = &self.shared;
        shared.sink.rescan(RescanReason::BarrierTimedOut);
        let row = shared.timeouts.fetch_add(1, Ordering::Relaxed) + 1;
        if row >= shared.options.timeouts_to_unwatch {
            shared.unwatch(Unwatched::TimedOut);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: the event is open until `_stop` drops, after this.
        unsafe { SetEvent(self.shared.stop) };
        if let Some(reader) = lock(&self.reader).take() {
            let _ = reader.join();
        }
        self.shared
            .resolve_all(&Err(BarrierError::Unwatched(Unwatched::Failed(
                "the watch was dropped".into(),
            ))));
    }
}

/// Creates the cookie and closes it at once. It exists only between the two, so no crash
/// leaves it behind.
fn touch_cookie(path: &Path) -> Result<(), String> {
    let wide = wide(path);
    // SAFETY: `wide` is a NUL-terminated path that outlives the call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            CREATE_NEW,
            FILE_FLAG_DELETE_ON_CLOSE | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_TEMPORARY,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "{}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a handle this call opened.
    unsafe { CloseHandle(handle) };
    Ok(())
}

/// Whether `root` is on a remote volume: a UNC path, or a drive whose volume is remote. The
/// root is canonical, so a `subst` drive is already its target.
pub fn is_remote(root: &Path) -> bool {
    let text = root.as_os_str().to_string_lossy();
    if text.starts_with(r"\\") && !text.starts_with(r"\\?\") && !text.starts_with(r"\\.\") {
        return true;
    }
    if text.starts_with(r"\\?\UNC\") {
        return true;
    }
    let path = wide(root);
    let mut volume = vec![0u16; 1024];
    // SAFETY: both buffers are valid for the lengths given.
    let found = unsafe { GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), 1024) };
    if found == 0 {
        return false;
    }
    // SAFETY: a NUL-terminated volume path.
    unsafe { GetDriveTypeW(volume.as_ptr()) == DRIVE_REMOTE }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// An owned event handle.
struct Event(HANDLE);

unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Self, String> {
        // SAFETY: an unnamed manual-reset event with default security.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Self(handle))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: owned and not yet closed.
        unsafe { CloseHandle(self.0) };
    }
}

/// An owned directory handle opened for overlapped change notification.
struct Directory(HANDLE);

unsafe impl Send for Directory {}

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: owned and not yet closed.
        unsafe { CloseHandle(self.0) };
    }
}

fn open_directory(root: &Path) -> Result<Directory, String> {
    let path = wide(root);
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "{}: {}",
            root.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(Directory(handle))
}

/// What one read of the handle came to.
enum Read {
    Events(Vec<(u32, OsString)>),
    Overflow,
    Stopped,
    Failed(String),
    /// The thread cannot wait on its handles: nothing more can be read, ever.
    Broken(String),
}

/// Issues one read and waits for it or for the stop event.
/// One read of the handle. `ready` is told once the read is issued, the first time.
fn read_once(
    directory: &Directory,
    buffer: &mut [u32],
    io_event: &Event,
    stop: HANDLE,
    ready: &mut Option<mpsc::SyncSender<()>>,
) -> Read {
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;
    // SAFETY: a zeroed OVERLAPPED is valid; the event is ours.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = io_event.0;
    let bytes = u32::try_from(std::mem::size_of_val(buffer)).unwrap_or(u32::MAX);
    // SAFETY: the buffer and OVERLAPPED stay alive and unmoved until the read completes or
    // is cancelled and waited for below.
    unsafe { ResetEvent(io_event.0) };
    let issued = unsafe {
        ReadDirectoryChangesW(
            directory.0,
            buffer.as_mut_ptr().cast(),
            bytes,
            1,
            filter,
            std::ptr::null_mut(),
            &mut overlapped,
            None,
        )
    };
    if issued == 0 {
        // SAFETY: plain call.
        let code = unsafe { GetLastError() };
        if code != ERROR_IO_PENDING {
            return Read::Failed(std::io::Error::from_raw_os_error(code as i32).to_string());
        }
    }
    if let Some(ready) = ready.take() {
        let _ = ready.send(());
    }
    let handles = [io_event.0, stop];
    // SAFETY: both handles are open.
    let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    let mut transferred = 0u32;
    if woke != WAIT_OBJECT_0 {
        // Read before the cancel below can change it.
        let broken = (woke != WAIT_OBJECT_0 + 1).then(std::io::Error::last_os_error);
        // Stopping: cancel the read and wait for it, so the buffer is free.
        // SAFETY: the handle and OVERLAPPED are the read's own.
        unsafe {
            CancelIoEx(directory.0, &overlapped);
            GetOverlappedResult(directory.0, &overlapped, &mut transferred, 1);
        }
        return match broken {
            Some(error) => Read::Broken(format!("cannot wait for changes: {error}")),
            None => Read::Stopped,
        };
    }
    // SAFETY: the read completed.
    let done = unsafe { GetOverlappedResult(directory.0, &overlapped, &mut transferred, 0) };
    if done == 0 {
        // SAFETY: plain call.
        let code = unsafe { GetLastError() };
        if code == ERROR_NOTIFY_ENUM_DIR {
            return Read::Overflow;
        }
        return Read::Failed(std::io::Error::from_raw_os_error(code as i32).to_string());
    }
    if transferred == 0 {
        return Read::Overflow;
    }
    Read::Events(parse(buffer, transferred as usize))
}

/// Copies the entries of a filled buffer out.
fn parse(buffer: &[u32], filled: usize) -> Vec<(u32, OsString)> {
    let bytes: &[u8] =
        // SAFETY: a u32 buffer viewed as bytes, within its length.
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast(), filled.min(buffer.len() * 4)) };
    let mut events = Vec::new();
    let mut at = 0usize;
    let header = std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
    while at + header <= bytes.len() {
        let field = |offset: usize| {
            u32::from_le_bytes(
                bytes[at + offset..at + offset + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            )
        };
        let next = field(0) as usize;
        let action = field(4);
        let length = field(8) as usize;
        let start = at + header;
        let end = (start + length).min(bytes.len());
        let name: Vec<u16> = bytes[start..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        events.push((action, OsString::from_wide(&name)));
        if next == 0 {
            break;
        }
        at += next;
    }
    events
}

/// The reading thread: reads until stopped, re-establishes a failed watch, and closes the
/// handle at once when the root goes.
fn read_loop(
    shared: &Shared,
    directory: Directory,
    sender: &Sender<Message>,
    mut ready: Option<mpsc::SyncSender<()>>,
) {
    let Ok(io_event) = Event::new() else {
        shared.unwatch(Unwatched::Failed("cannot create an event".into()));
        return;
    };
    let mut buffer = vec![0u32; shared.options.buffer / 4];
    let mut directory = Some(directory);
    loop {
        let Some(open) = &directory else { return };
        match read_once(open, &mut buffer, &io_event, shared.stop, &mut ready) {
            Read::Events(events) => {
                if sender.send(Message::Events(events)).is_err() {
                    return;
                }
            }
            Read::Overflow => {
                if sender.send(Message::Overflow).is_err() {
                    return;
                }
            }
            Read::Stopped => return,
            Read::Broken(why) => {
                // Unwatched, not lost: a watch whose reader has ended would look live and
                // report nothing.
                shared.unwatch(Unwatched::Failed(why));
                return;
            }
            Read::Failed(why) => {
                // Close at once, so a deleted root is not held open.
                drop(directory.take());
                if !shared.root_present() {
                    shared.unwatch(Unwatched::RootGone);
                    return;
                }
                shared.live.store(false, Ordering::Release);
                if sender.send(Message::Failed(why.clone())).is_err() {
                    return;
                }
                directory = reestablish(shared);
                match &directory {
                    Some(_) => shared.live.store(true, Ordering::Release),
                    None if !shared.root_present() => {
                        shared.unwatch(Unwatched::RootGone);
                        return;
                    }
                    None => {
                        shared.unwatch(Unwatched::Failed(why));
                        return;
                    }
                }
            }
        }
    }
}

fn reestablish(shared: &Shared) -> Option<Directory> {
    let mut backoff = shared.options.first_backoff;
    for _ in 0..shared.options.reestablish_attempts {
        let handles = [shared.stop];
        // SAFETY: the stop event is open; waits out the backoff unless stopped.
        let woke = unsafe {
            WaitForMultipleObjects(
                1,
                handles.as_ptr(),
                0,
                u32::try_from(backoff.as_millis()).unwrap_or(u32::MAX),
            )
        };
        if woke == WAIT_OBJECT_0 || !shared.root_present() {
            return None;
        }
        if let Ok(directory) = open_directory(&shared.root) {
            return Some(directory);
        }
        backoff *= 2;
    }
    None
}

/// The classification thread. Rebuilds its view of the rules on each [`Message::Rules`],
/// borrowing the repositories it opened for as long as those rules stand.
fn classify_loop(shared: &Shared, mut rules: WatchRules, receiver: &Receiver<Message>) {
    // Whether events must all count until the next rules: set by a rule file's change, an
    // overflow or a failed watch, any of which may change or hide what the rules decide.
    let mut stale = false;
    loop {
        // Opened when a change first needs classifying under these rules, not before: a
        // cookie with no change before it resolves without waiting for a repository and
        // its index to load.
        let repositories = std::cell::OnceCell::new();
        let mut classifier: Option<Classifier<'_>> = None;
        let next = loop {
            let Ok(message) = receiver.recv() else { return };
            match message {
                Message::Rules(new) => break *new,
                Message::Overflow => {
                    stale = true;
                    shared.sink.rescan(RescanReason::Overflow);
                    shared.resolve_all(&Err(BarrierError::Lost));
                }
                Message::Failed(why) => {
                    stale = true;
                    shared.sink.rescan(RescanReason::WatchFailed(why));
                    shared.resolve_all(&Err(BarrierError::Lost));
                }
                Message::Events(events) => {
                    let mut counted: Vec<WorkspacePath> = Vec::new();
                    for (action, name) in events {
                        let Some(text) = name.to_str() else { continue };
                        let text = text.replace('\\', "/");
                        let file = text.rsplit('/').next().unwrap_or(&text);
                        if let Some(rest) = file.strip_prefix(COOKIE_PREFIX) {
                            // Deliver what came before it, then resolve it.
                            if !counted.is_empty() {
                                shared.sink.changed(std::mem::take(&mut counted));
                            }
                            if rest.starts_with(&format!("{}-", std::process::id())) {
                                shared.resolve(file);
                            }
                            continue;
                        }
                        // Git's own writes are never counted, so they never load the rules.
                        if text
                            .split('/')
                            .any(|segment| segment.eq_ignore_ascii_case(".git"))
                        {
                            continue;
                        }
                        let classifier = classifier.get_or_insert_with(|| {
                            let repositories = repositories
                                .get_or_init(|| Repositories::open(&shared.root, &rules));
                            Classifier::new(&shared.root, &rules, repositories)
                        });
                        match classifier.classify(&text, action, stale) {
                            Class::Ignored => {}
                            Class::Counted(path) => {
                                if counted.last() != Some(&path) {
                                    counted.push(path);
                                }
                            }
                            Class::Rules(path) => {
                                stale = true;
                                if !counted.is_empty() {
                                    shared.sink.changed(std::mem::take(&mut counted));
                                }
                                shared.sink.rescan(RescanReason::RulesChanged(path));
                            }
                        }
                    }
                    if !counted.is_empty() {
                        shared.sink.changed(counted);
                    }
                }
            }
        };
        drop(classifier);
        drop(repositories);
        rules = next;
        stale = false;
    }
}

/// The repositories of the root and of each nested checkout the rules name, with their
/// indexes, opened once per set of rules.
struct Repositories {
    /// Checkout prefix (empty for the root), repository and index, deepest prefix first.
    open: Vec<(String, gix::Repository, gix::worktree::Index)>,
}

impl Repositories {
    fn open(root: &Path, rules: &WatchRules) -> Self {
        let mut open = Vec::new();
        let mut prefixes: Vec<String> =
            rules.nested.iter().map(|p| p.as_str().to_owned()).collect();
        prefixes.push(String::new());
        prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for prefix in prefixes {
            let dir = prefix
                .split('/')
                .filter(|s| !s.is_empty())
                .fold(root.to_path_buf(), |at, s| at.join(s));
            if fs::symlink_metadata(dir.join(".git")).is_err() {
                continue;
            }
            let Ok(repository) = gix::open(&dir) else {
                continue;
            };
            let Ok(index) = repository.index_or_empty() else {
                continue;
            };
            open.push((prefix, repository, index));
        }
        Self { open }
    }
}

enum Class {
    Ignored,
    Counted(WorkspacePath),
    /// A rule file changed: everything counts until the next rules.
    Rules(WorkspacePath),
}

/// Decides whether a change counts (ADR 0006 §2), by the walk's own rules and Git's.
struct Classifier<'r> {
    root: PathBuf,
    walk: Rules,
    inputs: Patterns,
    generated: Vec<String>,
    skipped: Vec<String>,
    /// Per checkout, deepest prefix first: its prefix and Git's view of it.
    checkouts: Vec<(String, crate::walk::GitView<'r>)>,
}

impl<'r> Classifier<'r> {
    fn new(root: &Path, rules: &WatchRules, repositories: &'r Repositories) -> Self {
        let selection = Selection {
            plugins: &rules.plugins,
            settings: &rules.walk,
        };
        let checkouts = repositories
            .open
            .iter()
            .filter_map(|(prefix, repository, index)| {
                Some((
                    prefix.clone(),
                    crate::walk::GitView::new(repository, index)?,
                ))
            })
            .collect();
        Self {
            root: root.to_path_buf(),
            walk: Rules::new(selection),
            inputs: Patterns::new(&rules.inputs),
            generated: rules
                .generated_roots
                .iter()
                .map(|p| p.as_str().to_lowercase())
                .collect(),
            skipped: rules
                .skipped
                .iter()
                .map(|p| p.as_str().to_lowercase())
                .collect(),
            checkouts,
        }
    }

    fn classify(&mut self, text: &str, action: u32, stale: bool) -> Class {
        let Ok(path) = WorkspacePath::new(text) else {
            return Class::Ignored;
        };
        let lower = text.to_lowercase();
        if lower.split('/').any(|segment| segment == ".git") {
            return Class::Ignored;
        }
        if self.skipped.iter().any(|s| beneath(&lower, s)) {
            return Class::Ignored;
        }
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        if name == ".gitignore" || name == ".gitattributes" || name == SETTINGS_FILE {
            return Class::Rules(path);
        }
        let forced = stale
            || self.generated.iter().any(|g| beneath(&lower, g))
            || self.inputs.matches(text, false);
        // A path the walk would take neither as a file nor as a directory is ignored before
        // anything is opened: a stat holds a handle, and Windows refuses to rename a
        // directory while a handle beneath it is open, so a watch must not touch what a
        // build or test writes and moves under an ignored directory.
        let (as_file, as_directory) = if forced {
            (false, false)
        } else {
            let as_file = self.lists_as_file(&path);
            let as_directory = self.enters_as_directory(&path);
            if !as_file && !as_directory {
                return Class::Ignored;
            }
            (as_file, as_directory)
        };
        // What is there now decides which rules apply; a path that is gone may have been
        // either.
        let kind = self.kind(text);
        // A directory's own last-write time moves when its entries change; those entries
        // report themselves.
        if action == FILE_ACTION_MODIFIED && kind == Some(true) {
            return Class::Ignored;
        }
        if forced {
            return Class::Counted(path);
        }
        let counted = match kind {
            Some(true) => as_directory,
            Some(false) => as_file,
            None => true,
        };
        if counted {
            Class::Counted(path)
        } else {
            Class::Ignored
        }
    }

    /// `Some(true)` for a directory, `Some(false)` for anything else, `None` when gone.
    fn kind(&self, text: &str) -> Option<bool> {
        let absolute = text
            .split('/')
            .fold(self.root.clone(), |at, segment| at.join(segment));
        fs::symlink_metadata(absolute).ok().map(|m| m.is_dir())
    }

    /// The checkout holding `path` and the path relative to it.
    fn checkout_of<'p>(
        &mut self,
        path: &'p str,
    ) -> Option<(&mut crate::walk::GitView<'r>, &'p str)> {
        let lower = path.to_lowercase();
        let at = self
            .checkouts
            .iter()
            .position(|(prefix, _)| prefix.is_empty() || beneath(&lower, &prefix.to_lowercase()))?;
        let prefix_len = self.checkouts[at].0.len();
        let rel = if prefix_len == 0 {
            path
        } else {
            path.get(prefix_len + 1..).unwrap_or("")
        };
        Some((&mut self.checkouts[at].1, rel))
    }

    /// Whether the walk would list a file at `path`.
    fn lists_as_file(&mut self, path: &WorkspacePath) -> bool {
        let text = path.as_str();
        let dropped = match self.checkout_of(text) {
            Some((git, rel)) => !rel.is_empty() && !git.tracked(rel) && git.is_excluded(rel, false),
            None => false,
        };
        self.walk.lists(path, dropped)
    }

    /// Whether the walk would enter a directory at `path`, and so list what is beneath it.
    fn enters_as_directory(&mut self, path: &WorkspacePath) -> bool {
        let text = path.as_str();
        let mut so_far = String::new();
        for segment in text.split('/') {
            if !so_far.is_empty() {
                so_far.push('/');
            }
            so_far.push_str(segment);
            let forced = self.walk.included_beneath(&so_far);
            if !forced && (self.walk.skips(segment) || self.walk.excludes_directory(&so_far)) {
                return false;
            }
        }
        if self.walk.included_beneath(text) {
            return true;
        }
        match self.checkout_of(text) {
            Some((git, rel)) if !rel.is_empty() => {
                git.tracked_beneath(rel) || !git.is_excluded(rel, true)
            }
            _ => true,
        }
    }
}

/// Whether lower-cased `path` is `directory` or beneath it.
fn beneath(path: &str, directory: &str) -> bool {
    path == directory
        || path
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
