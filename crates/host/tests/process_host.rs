//! The job-backed process host on real processes: a tree is measured, moved between CPU
//! classes and ended as one, and it nests in the job of the process that starts it.
//!
//! Joining a job changes this whole test process, so this binary holds one test, whose steps
//! run in order.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, RequestContext, UsageMeter,
};
use crosscut_host::{JobProcessHost, ProcessTreeMeter};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetPriorityClass, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

fn cmd() -> PathBuf {
    std::env::var_os("ComSpec").map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
}

/// A shell that starts a second shell, which starts a long `ping`, and then pings itself: the
/// root, a child and two grandchildren.
fn tree_spec(cpu: CpuClass) -> ProcessSpec {
    ProcessSpec {
        label: "tree".into(),
        program: cmd(),
        args: vec![
            "/d".into(),
            "/c".into(),
            format!(
                "start /b {} /d /c ping -n 120 127.0.0.1 >nul & ping -n 120 127.0.0.1 >nul",
                cmd().display()
            ),
        ],
        working_directory: None,
        environment: Vec::new(),
        expected_bytes: 0,
        cpu,
    }
}

/// Every live process started, directly or not, by `root`, the root included.
fn descendants(root: u32) -> Vec<u32> {
    let mut system = System::new().unwrap();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut found = vec![root];
    let mut at = 0;
    while at < found.len() {
        let parent = found[at];
        for (pid, process) in system.processes() {
            if process.parent().map(Pid::as_u32) == Some(parent) && !found.contains(&pid.as_u32()) {
                found.push(pid.as_u32());
            }
        }
        at += 1;
    }
    found
}

/// The priority class of `pid`, or `None` once it has gone.
fn priority(pid: u32) -> Option<u32> {
    // SAFETY: plain query; the handle is closed at once.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: the handle was just opened with query access.
    let class = unsafe { GetPriorityClass(handle) };
    // SAFETY: the handle was just opened.
    unsafe { CloseHandle(handle) };
    (class != 0).then_some(class)
}

fn alive(pid: u32) -> bool {
    let mut system = System::new().unwrap();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
        true,
        ProcessRefreshKind::nothing(),
    );
    system.process(Pid::from_u32(pid)).is_some()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start(host: &JobProcessHost, cpu: CpuClass) -> Arc<dyn ManagedProcess> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = runtime
        .block_on(host.spawn(&RequestContext::background(), tree_spec(cpu)))
        .unwrap();
    // The streams are not read; closing them would not end the tree, so drop them unread.
    drop(process.take_streams());
    process
}

/// The root, its child shell and both pings, once all four run.
fn whole_tree(root: u32) -> Vec<u32> {
    let mut tree = Vec::new();
    wait_for("the tree to start", || {
        tree = descendants(root);
        tree.len() >= 4
    });
    tree
}

#[test]
fn a_job_process_tree_is_measured_moved_and_ended_as_one_inside_its_starters_job() {
    let meter = ProcessTreeMeter::join().expect("join a job");
    let host = JobProcessHost::new();

    // Measured, and counted by the job of the process that started it.
    let process = start(&host, CpuClass::Background);
    let tree = whole_tree(process.process_id());
    assert!(process.private_commit_bytes() > 0);
    let sample = meter.sample();
    for pid in &tree {
        assert!(
            sample.processes.iter().any(|p| p.pid == *pid),
            "process {pid} of the helper's tree is missing from its starter's usage: {sample:?}"
        );
    }

    // A CPU class holds for every process in the tree.
    for pid in &tree {
        assert_eq!(
            priority(*pid),
            Some(BELOW_NORMAL_PRIORITY_CLASS),
            "process {pid}"
        );
    }
    process.set_cpu_class(CpuClass::Interactive);
    for pid in &tree {
        assert_eq!(priority(*pid), Some(NORMAL_PRIORITY_CLASS), "process {pid}");
    }
    process.set_cpu_class(CpuClass::Background);
    for pid in &tree {
        assert_eq!(
            priority(*pid),
            Some(BELOW_NORMAL_PRIORITY_CLASS),
            "process {pid}"
        );
    }

    // Killing it ends the grandchildren too.
    process.kill();
    wait_for("the killed tree to end", || {
        tree.iter().all(|pid| !alive(*pid))
    });
    assert!(process.try_exit_code().is_some());
    drop(process);

    // So does dropping the last reference.
    let dropped = start(&host, CpuClass::Interactive);
    let tree = whole_tree(dropped.process_id());
    for pid in &tree {
        assert_eq!(priority(*pid), Some(NORMAL_PRIORITY_CLASS), "process {pid}");
    }
    drop(dropped);
    wait_for("the dropped tree to end", || {
        tree.iter().all(|pid| !alive(*pid))
    });
}
