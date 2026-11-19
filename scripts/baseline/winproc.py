"""Private commit of a process tree on Windows, from the standard library alone.

Two measurements, because each misses what the other sees:

* A job object. Every process started inside it is accounted to it, so
  `PeakJobMemoryUsed` is the exact peak of the tree's committed private memory,
  however short the spike. Used for the processes this harness starts itself.
* Sampling. Every 50 ms the tree under a set of roots is walked by parent PID and
  each process's `PrivateUsage` is summed. Used for processes the harness does
  not start, such as a daemon a client spawns, and as a cross-check of the job.
"""

import ctypes
import ctypes.wintypes as wt
import subprocess
import threading
import time

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
ntdll = ctypes.WinDLL("ntdll")

TH32CS_SNAPPROCESS = 0x2
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010
PROCESS_SET_QUOTA = 0x0100
PROCESS_TERMINATE = 0x0001
PROCESS_SUSPEND_RESUME = 0x0800
CREATE_SUSPENDED = 0x4
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
JOB_OBJECT_LIMIT_BREAKAWAY_OK = 0x0800
JobObjectExtendedLimitInformation = 9
JobObjectBasicAccountingInformation = 1


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ProcessID", wt.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wt.DWORD),
        ("cntThreads", wt.DWORD),
        ("th32ParentProcessID", wt.DWORD),
        ("pcPriClassBase", wt.LONG),
        ("dwFlags", wt.DWORD),
        ("szExeFile", wt.WCHAR * 260),
    ]


class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wt.DWORD),
        ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


class IO_COUNTERS(ctypes.Structure):
    _fields_ = [(n, ctypes.c_ulonglong) for n in (
        "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
        "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]


class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_longlong),
        ("PerJobUserTimeLimit", ctypes.c_longlong),
        ("LimitFlags", wt.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wt.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wt.DWORD),
        ("SchedulingClass", wt.DWORD),
    ]


class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
        ("IoInfo", IO_COUNTERS),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


class JOBOBJECT_BASIC_ACCOUNTING_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("TotalUserTime", ctypes.c_longlong),
        ("TotalKernelTime", ctypes.c_longlong),
        ("ThisPeriodTotalUserTime", ctypes.c_longlong),
        ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
        ("TotalPageFaultCount", wt.DWORD),
        ("TotalProcesses", wt.DWORD),
        ("ActiveProcesses", wt.DWORD),
        ("TotalTerminatedProcesses", wt.DWORD),
    ]


kernel32.CreateToolhelp32Snapshot.restype = wt.HANDLE
kernel32.OpenProcess.restype = wt.HANDLE
kernel32.CreateJobObjectW.restype = wt.HANDLE
kernel32.K32GetProcessMemoryInfo.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]
kernel32.GetProcessTimes.argtypes = [wt.HANDLE] + [ctypes.POINTER(wt.FILETIME)] * 4
kernel32.QueryInformationJobObject.argtypes = [wt.HANDLE, ctypes.c_int, ctypes.c_void_p, wt.DWORD, ctypes.c_void_p]
kernel32.SetInformationJobObject.argtypes = [wt.HANDLE, ctypes.c_int, ctypes.c_void_p, wt.DWORD]
kernel32.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
kernel32.CloseHandle.argtypes = [wt.HANDLE]
ntdll.NtResumeProcess.argtypes = [wt.HANDLE]


def processes():
    """Every process as (pid, ppid, exe)."""
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    entry = PROCESSENTRY32W()
    entry.dwSize = ctypes.sizeof(entry)
    out = []
    try:
        ok = kernel32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            out.append((entry.th32ProcessID, entry.th32ParentProcessID, entry.szExeFile))
            ok = kernel32.Process32NextW(snap, ctypes.byref(entry))
    finally:
        kernel32.CloseHandle(snap)
    return out


def _open(pid):
    return kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)


def created(pid):
    """Creation time as a FILETIME integer, or None when the process is gone."""
    h = _open(pid)
    if not h:
        return None
    try:
        c, e, k, u = wt.FILETIME(), wt.FILETIME(), wt.FILETIME(), wt.FILETIME()
        if not kernel32.GetProcessTimes(h, ctypes.byref(c), ctypes.byref(e), ctypes.byref(k), ctypes.byref(u)):
            return None
        return (c.dwHighDateTime << 32) | c.dwLowDateTime
    finally:
        kernel32.CloseHandle(h)


def memory(pid):
    """(PrivateUsage, PeakPagefileUsage) in bytes, or None when the process is gone."""
    h = _open(pid)
    if not h:
        return None
    try:
        pmc = PROCESS_MEMORY_COUNTERS_EX()
        pmc.cb = ctypes.sizeof(pmc)
        if not kernel32.K32GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
            return None
        return pmc.PrivateUsage, pmc.PeakPagefileUsage
    finally:
        kernel32.CloseHandle(h)


def tree(roots, table=None):
    """PIDs of the roots and every descendant, as {pid: exe}. A child must have been
    created after its parent, so a reused parent PID does not adopt strangers."""
    table = table if table is not None else processes()
    children = {}
    exes = {}
    for pid, ppid, exe in table:
        children.setdefault(ppid, []).append(pid)
        exes[pid] = exe
    born = {}
    found = {}
    stack = [r for r in roots if r in exes]
    while stack:
        pid = stack.pop()
        if pid in found:
            continue
        found[pid] = exes[pid]
        parent_born = born.setdefault(pid, created(pid))
        for child in children.get(pid, ()):
            child_born = born.setdefault(child, created(child))
            if parent_born is None or child_born is None or child_born >= parent_born:
                stack.append(child)
    return found


class Sampler:
    """Samples the summed PrivateUsage of the trees under `roots` every `period` seconds."""

    def __init__(self, roots=(), period=0.05):
        self.roots = set(roots)
        self.period = period
        self.peak = 0
        self.last = 0
        self.samples = 0
        self.peak_by_pid = {}
        self.exes = {}
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def add_root(self, pid):
        with self._lock:
            self.roots.add(pid)

    def start(self):
        self._thread.start()
        return self

    def reset_peak(self):
        with self._lock:
            self.peak = self.last

    def sample(self):
        with self._lock:
            roots = set(self.roots)
        total = 0
        for pid, exe in tree(roots).items():
            m = memory(pid)
            if m is None:
                continue
            total += m[0]
            self.exes[pid] = exe
            self.peak_by_pid[pid] = max(self.peak_by_pid.get(pid, 0), m[1])
        with self._lock:
            self.last = total
            self.peak = max(self.peak, total)
            self.samples += 1
        return total

    def _run(self):
        while not self._stop.is_set():
            self.sample()
            self._stop.wait(self.period)

    def stop(self):
        self._stop.set()
        self._thread.join()


class Job:
    """A job object that kills its processes when closed and records their peak commit."""

    def __init__(self):
        self.handle = kernel32.CreateJobObjectW(None, None)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK
        if not kernel32.SetInformationJobObject(self.handle, JobObjectExtendedLimitInformation, ctypes.byref(info), ctypes.sizeof(info)):
            raise ctypes.WinError(ctypes.get_last_error())

    def spawn(self, args, **kwargs):
        """Starts `args` suspended, places it in the job, then resumes it, so every
        process it starts is accounted to the job from its first instruction."""
        flags = kwargs.pop("creationflags", 0) | CREATE_SUSPENDED
        proc = subprocess.Popen(args, creationflags=flags, **kwargs)
        h = kernel32.OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_SUSPEND_RESUME | PROCESS_QUERY_LIMITED_INFORMATION, False, proc.pid)
        try:
            if not kernel32.AssignProcessToJobObject(self.handle, h):
                err = ctypes.get_last_error()
                proc.kill()
                raise ctypes.WinError(err)
            ntdll.NtResumeProcess(h)
        finally:
            kernel32.CloseHandle(h)
        return proc

    def peak(self):
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        kernel32.QueryInformationJobObject(self.handle, JobObjectExtendedLimitInformation, ctypes.byref(info), ctypes.sizeof(info), None)
        return info.PeakJobMemoryUsed

    def accounting(self):
        info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION()
        kernel32.QueryInformationJobObject(self.handle, JobObjectBasicAccountingInformation, ctypes.byref(info), ctypes.sizeof(info), None)
        return {
            "cpu_user_s": info.TotalUserTime / 1e7,
            "cpu_kernel_s": info.TotalKernelTime / 1e7,
            "processes_total": info.TotalProcesses,
            "processes_active": info.ActiveProcesses,
        }

    def close(self):
        if self.handle:
            kernel32.CloseHandle(self.handle)
            self.handle = None


def wait_gone(pids, timeout=30.0):
    """Waits until none of `pids` is running. Returns those still alive."""
    deadline = time.monotonic() + timeout
    alive = set(pids)
    while alive and time.monotonic() < deadline:
        running = {p for p, _, _ in processes()}
        alive &= running
        if alive:
            time.sleep(0.2)
    return alive
