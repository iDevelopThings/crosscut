//! Measures this process and every process started in its tree.
//!
//! [`ProcessTreeMeter::join`] puts the process in a job object of its own, so every process it
//! starts, and every process those start, belongs to that job. The job does not allow
//! breakaway, so a helper started with `CREATE_BREAKAWAY_FROM_JOB` fails to start: every
//! process the daemon starts must stay in its tree. The job lists the live members and keeps totals that include
//! exited ones. Each sample asks `sysinfo` about those members alone, through a `System` made
//! for the sample and dropped after it, so no handle is kept on any process, and none is ever
//! opened on a process outside the tree.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Instant;

use crosscut_contracts::resource::{LifetimeUsage, ProcessUsage, UsageMeter, UsageSample};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, GetLastError};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
    JobObjectBasicAndIoAccountingInformation, JobObjectBasicProcessIdList,
    QueryInformationJobObject,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Measures the job this process joined.
pub struct ProcessTreeMeter {
    root: u32,
    job: OwnedHandle,
}

impl ProcessTreeMeter {
    /// Puts this process in a new job object and measures it. Call it before the process
    /// starts any other: one started earlier is not in the job. The job has no limits, so
    /// joining changes nothing else; when the process already belongs to a job, the new one
    /// nests inside it.
    pub fn join() -> io::Result<Self> {
        // SAFETY: null attributes and name are allowed and create an unnamed job.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh handle that nothing else owns.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: the job handle is open; the current-process pseudo handle needs no closing.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            root: std::process::id(),
            job,
        })
    }

    /// Measures the job `job`, whose first process is `root`.
    pub(crate) fn of_job(root: u32, job: OwnedHandle) -> Self {
        Self { root, job }
    }

    pub(crate) fn job(&self) -> &OwnedHandle {
        &self.job
    }

    /// Private commit summed over the job's live processes.
    pub(crate) fn committed_bytes(&self) -> u64 {
        let Ok(members) = self.members() else {
            return 0;
        };
        match System::new() {
            Ok(system) => measure(system, self.root, &members)
                .iter()
                .map(|p| p.committed_bytes)
                .sum(),
            Err(_) => 0,
        }
    }

    /// The job's live process IDs.
    fn members(&self) -> io::Result<Vec<u32>> {
        // The list is two `u32` counts and then the IDs as `usize`; a `usize` buffer keeps it
        // aligned. Grown until the job's processes fit.
        let header = 1;
        let mut capacity = 64usize;
        loop {
            let mut buffer = vec![0usize; header + capacity];
            let bytes =
                u32::try_from(buffer.len() * size_of::<usize>()).map_err(io::Error::other)?;
            // SAFETY: valid job handle; the buffer is `bytes` long and outlives the call.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: the first `usize` holds the two `u32` counts the call wrote.
            let counts: [u32; 2] = unsafe { std::ptr::read(buffer.as_ptr().cast()) };
            let [assigned, listed] = counts.map(|n| n as usize);
            // SAFETY: plain read of this thread's last error.
            if ok == 0 && unsafe { GetLastError() } != ERROR_MORE_DATA {
                return Err(io::Error::last_os_error());
            }
            if ok != 0 && listed == assigned {
                return Ok(buffer[header..header + listed]
                    .iter()
                    .filter_map(|&pid| u32::try_from(pid).ok())
                    .collect());
            }
            capacity = assigned.max(capacity * 2);
        }
    }

    /// The job's totals, exited processes included.
    fn lifetime(&self) -> io::Result<LifetimeUsage> {
        let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
        let size = u32::try_from(size_of_val(&info)).map_err(io::Error::other)?;
        // SAFETY: valid job handle; the pointer and size describe `info`, the struct this
        // information class documents.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAndIoAccountingInformation,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let basic = info.BasicInfo;
        // User and kernel times are in 100-nanosecond units.
        let cpu = (basic.TotalUserTime.max(0) + basic.TotalKernelTime.max(0)) / 10_000;
        Ok(LifetimeUsage {
            processes_started: u64::from(basic.TotalProcesses),
            cpu_time_ms: u64::try_from(cpu).unwrap_or(0),
            io_read_bytes: info.IoInfo.ReadTransferCount,
            io_written_bytes: info.IoInfo.WriteTransferCount,
        })
    }
}

impl UsageMeter for ProcessTreeMeter {
    fn sample(&self) -> UsageSample {
        let members = self.members().unwrap_or_else(|e| {
            eprintln!("crosscutd: cannot list the daemon's processes: {e}");
            vec![self.root]
        });
        let lifetime = self.lifetime().unwrap_or_else(|e| {
            eprintln!("crosscutd: cannot read the daemon's process totals: {e}");
            LifetimeUsage::default()
        });
        let processes = match System::new() {
            Ok(system) => measure(system, self.root, &members),
            Err(e) => {
                eprintln!("crosscutd: cannot measure processes: {e}");
                Vec::new()
            }
        };
        UsageSample {
            taken: Instant::now(),
            cpu_count: std::thread::available_parallelism()
                .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX)),
            processes,
            lifetime,
        }
    }
}

/// Reads `members` alone; the `System` and every handle it opened go when it returns. A
/// member that exits after the listing and whose ID an outsider takes at once is reported for
/// this one sample; the window is the few microseconds between listing and opening.
fn measure(mut system: System, root: u32, members: &[u32]) -> Vec<ProcessUsage> {
    let pids: Vec<Pid> = members.iter().map(|&pid| Pid::from_u32(pid)).collect();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage(),
    );
    let listed: Vec<Listed> = members
        .iter()
        .filter_map(|&pid| {
            let process = system.process(Pid::from_u32(pid))?;
            Some(Listed {
                pid,
                parent: process.parent().map(Pid::as_u32),
                started: process.start_time(),
            })
        })
        .collect();
    order(root, &listed)
        .into_iter()
        .filter_map(|(pid, parent)| {
            let process = system.process(Pid::from_u32(pid))?;
            let io = process.disk_usage();
            Some(ProcessUsage {
                pid,
                parent,
                name: process.name().to_string_lossy().into_owned(),
                cpu_time_ms: process.accumulated_cpu_time(),
                resident_bytes: process.memory(),
                // `sysinfo` reports private usage as virtual memory on Windows.
                committed_bytes: process.virtual_memory(),
                io_read_bytes: io.total_read_bytes,
                io_written_bytes: io.total_written_bytes,
            })
        })
        .collect()
}

/// One member as listed.
#[derive(Clone, Copy, Debug)]
struct Listed {
    pid: u32,
    parent: Option<u32>,
    /// Seconds since the epoch.
    started: u64,
}

/// The members, root first, then breadth first from it, then any whose starter has exited.
/// Each comes with its parent when that is a live member that started no later than it:
/// Windows keeps a process's parent ID after the parent exits and may reuse it.
fn order(root: u32, listed: &[Listed]) -> Vec<(u32, Option<u32>)> {
    let by_pid: HashMap<u32, Listed> = listed.iter().map(|l| (l.pid, *l)).collect();
    let parent_of = |l: &Listed| {
        l.parent
            .filter(|&p| p != l.pid && l.pid != root)
            .and_then(|p| by_pid.get(&p))
            .filter(|p| p.started <= l.started)
            .map(|p| p.pid)
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for l in listed {
        if let Some(parent) = parent_of(l) {
            children.entry(parent).or_default().push(l.pid);
        }
    }
    let mut ordered = Vec::with_capacity(listed.len());
    let mut seen = HashSet::new();
    let mut walk = |start: u32, parent: Option<u32>, ordered: &mut Vec<(u32, Option<u32>)>| {
        let mut queue = VecDeque::from([(start, parent)]);
        while let Some((pid, parent)) = queue.pop_front() {
            if !seen.insert(pid) {
                continue;
            }
            ordered.push((pid, parent));
            let mut kids = children.get(&pid).cloned().unwrap_or_default();
            kids.sort_unstable();
            queue.extend(kids.into_iter().map(|kid| (kid, Some(pid))));
        }
    };
    if by_pid.contains_key(&root) {
        walk(root, None, &mut ordered);
    }
    let mut orphans: Vec<u32> = listed
        .iter()
        .filter(|l| l.pid != root && parent_of(l).is_none())
        .map(|l| l.pid)
        .collect();
    orphans.sort_unstable();
    for orphan in orphans {
        walk(orphan, None, &mut ordered);
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(pid: u32, parent: Option<u32>, started: u64) -> Listed {
        Listed {
            pid,
            parent,
            started,
        }
    }

    #[test]
    fn members_are_ordered_from_the_root_with_their_live_parents() {
        let members = [
            listed(20, Some(10), 200), // the root, started by a process outside the tree
            listed(30, Some(20), 210), // a helper
            listed(31, Some(20), 220), // another helper
            listed(40, Some(30), 230), // a helper's own child
            listed(50, Some(77), 240), // a helper whose starter has exited
            listed(51, Some(50), 250), // its child
        ];
        assert_eq!(
            order(20, &members),
            vec![
                (20, None),
                (30, Some(20)),
                (31, Some(20)),
                (40, Some(30)),
                (50, None),
                (51, Some(50))
            ]
        );
    }

    #[test]
    fn a_parent_id_reused_by_a_later_member_is_not_taken_as_the_parent() {
        // Process 60's starter exited and its ID now belongs to 30, which started later.
        let members = [
            listed(20, None, 200),
            listed(30, Some(20), 260),
            listed(60, Some(30), 250),
        ];
        assert_eq!(
            order(20, &members),
            vec![(20, None), (30, Some(20)), (60, None)]
        );
    }
}
