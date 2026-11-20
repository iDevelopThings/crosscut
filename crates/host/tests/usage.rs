//! The process-tree meter on this test process. Joining a job changes the whole process, so
//! this binary holds one test, whose steps run in order: a process started before joining
//! stays outside the tree.

use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crosscut_contracts::resource::UsageMeter;
use crosscut_host::ProcessTreeMeter;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

fn waiting_child() -> Child {
    Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Whether a process object still exists for `pid`, held open by anyone.
fn object_exists(pid: u32) -> bool {
    // SAFETY: plain query; the handle is closed at once.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: the handle was just opened.
    unsafe { CloseHandle(handle) };
    true
}

fn wait_released(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while object_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "process {pid} is still held open"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_meter_measures_its_job_holds_nothing_open_and_keeps_exited_processes_in_its_totals() {
    // Started before joining, so outside the tree.
    let outsider = waiting_child();
    let meter = ProcessTreeMeter::join().expect("join a job");
    let helper = waiting_child();
    let before = meter.sample();

    let me = &before.processes[0];
    assert_eq!(me.pid, std::process::id());
    assert_eq!(me.parent, None);
    assert!(
        me.resident_bytes > 0 && me.committed_bytes > 0,
        "{before:?}"
    );
    assert!(before.cpu_count >= 1);
    assert!(
        before
            .processes
            .iter()
            .any(|p| p.pid == helper.id() && p.parent == Some(std::process::id())),
        "the helper is measured: {before:?}"
    );
    assert!(
        before.processes.iter().all(|p| p.pid != outsider.id()),
        "the outsider is not: {before:?}"
    );

    // Once each child has ended and its own handle is closed, its process object is gone:
    // the sample kept no handle on either.
    for mut child in [outsider, helper] {
        let pid = child.id();
        let _ = child.kill();
        let _ = child.wait();
        drop(child);
        wait_released(pid);
    }

    // `cmd` starts ping and exits at once, leaving ping without a live starter.
    Command::new("cmd")
        .raw_arg(r#"/c start "" /b ping -n 30 127.0.0.1 >nul"#)
        .status()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (orphan, after) = loop {
        let sample = meter.sample();
        if let Some(p) = sample
            .processes
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case("ping.exe") && p.parent.is_none())
        {
            break (p.pid, sample);
        }
        assert!(
            Instant::now() < deadline,
            "the orphan is not measured: {sample:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = Command::new("taskkill")
        .args(["/pid", &orphan.to_string(), "/f"])
        .output();
    // `cmd`, which exited, and the orphan are in the totals.
    assert!(
        after.lifetime.processes_started >= before.lifetime.processes_started + 2,
        "{:?} then {:?}",
        before.lifetime,
        after.lifetime
    );
    assert!(after.lifetime.cpu_time_ms >= before.lifetime.cpu_time_ms);
}
