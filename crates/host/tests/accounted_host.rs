//! An accounted process host on real processes: each helper claims its expected memory from
//! the machine budget before it starts, the grant and the usage label name its process, and a
//! helper that does not fit starts only once an earlier one has ended.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, MemoryBudget, ProcessHost, ProcessSpec, RequestContext,
};
use crosscut_host::{Accounting, JobProcessHost, MachineBudget};

const MIB: u64 = 1 << 20;

/// A shell that waits a while, labelled `label`, expecting `bytes`.
fn waiting(label: &str, bytes: u64) -> ProcessSpec {
    ProcessSpec {
        label: label.into(),
        program: std::env::var_os("ComSpec")
            .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from),
        args: vec![
            "/d".into(),
            "/c".into(),
            "ping -n 120 127.0.0.1 >nul".into(),
        ],
        working_directory: None,
        environment: Vec::new(),
        expected_bytes: bytes,
        cpu: CpuClass::Background,
    }
}

#[tokio::test]
async fn a_helper_claims_its_memory_before_it_starts_and_is_labelled_by_its_process() {
    let accounting = Accounting::new(MachineBudget::new(100 * MIB));
    let host = Arc::new(JobProcessHost::new().accounted(accounting.clone()));
    let cx = RequestContext::background();

    let first: Arc<dyn ManagedProcess> = host.spawn(&cx, waiting("first", 60 * MIB)).await.unwrap();
    let report = accounting.budget().report();
    assert_eq!(report.claimed_bytes, 60 * MIB);
    assert_eq!(report.grants.len(), 1);
    assert_eq!(report.grants[0].label, "first");
    assert_eq!(report.grants[0].pid, Some(first.process_id()));
    assert_eq!(
        accounting
            .labels()
            .get(&first.process_id())
            .map(String::as_str),
        Some("first")
    );

    // 60 more does not fit beside it: the second helper waits, unstarted.
    let second = tokio::spawn({
        let host = host.clone();
        async move {
            host.spawn(&RequestContext::background(), waiting("second", 60 * MIB))
                .await
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while accounting.budget().report().waiting != 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "the second claim never waited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!second.is_finished());
    assert_eq!(accounting.labels().len(), 1);

    // The first one ending makes room, and its label goes with it.
    let first_pid = first.process_id();
    drop(first);
    let second: Arc<dyn ManagedProcess> = tokio::time::timeout(Duration::from_secs(10), second)
        .await
        .expect("the second helper never started")
        .unwrap()
        .unwrap();
    let report = accounting.budget().report();
    assert_eq!((report.claimed_bytes, report.waiting), (60 * MIB, 0));
    assert_eq!(report.grants[0].label, "second");
    assert_eq!(report.grants[0].pid, Some(second.process_id()));
    let labels = accounting.labels();
    assert!(!labels.contains_key(&first_pid));
    assert_eq!(
        labels.get(&second.process_id()).map(String::as_str),
        Some("second")
    );

    // More than the whole budget never starts.
    let refused = host.spawn(&cx, waiting("huge", 101 * MIB)).await.err();
    assert!(
        matches!(
            refused,
            Some(crosscut_contracts::error::DomainError::OverBudget { .. })
        ),
        "{refused:?}"
    );
    drop(second);
    assert_eq!(accounting.budget().claimed_bytes(), 0);
    assert!(accounting.labels().is_empty());
}
