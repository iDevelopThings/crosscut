//! The [`HashCacheStore`] contract, case by case, and how its workspace rows hold back the
//! pruning of [`RegistryStore`] records.
//!
//! [`RegistryStore`]: crosscut_contracts::store::RegistryStore

use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::{BATCH_LIMIT, HashCacheStore, PAGE_LIMIT, StatRecord, StoreError};

use crate::support::{START, Scratch, cx, interrupted, register};

fn content(n: u32) -> [u8; 32] {
    let mut bytes = [0xc1; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    bytes
}

fn path(text: &str) -> WorkspacePath {
    WorkspacePath::new(text).unwrap()
}

fn stat(text: &str, n: u64) -> StatRecord {
    StatRecord {
        path: path(text),
        size: n,
        modified_ticks: n + 1,
        changed_ticks: n + 2,
        taken_ticks: n + 3,
        content: ContentId(content(u32::try_from(n % 1000).unwrap())),
    }
}

fn stats_of(
    store: &dyn HashCacheStore,
    workspace: u128,
    paths: &[&str],
) -> Vec<Option<StatRecord>> {
    let paths: Vec<WorkspacePath> = paths.iter().map(|p| path(p)).collect();
    store.stats(&cx(), WorkspaceId(workspace), &paths).unwrap()
}

/// Upserts `n` stat records, `batch` per call, from index `from`.
fn fill_stats(store: &dyn HashCacheStore, workspace: u128, from: u64, n: u64) {
    let all: Vec<StatRecord> = (from..from + n)
        .map(|i| stat(&format!("f/{i:06}"), i))
        .collect();
    for chunk in all.chunks(BATCH_LIMIT) {
        store
            .record_stats(&cx(), WorkspaceId(workspace), chunk.to_vec(), Vec::new())
            .unwrap();
    }
}

#[test]
fn stats_answers_one_result_per_path_in_order_within_one_workspace() {
    let scratch = Scratch::new("stats-order");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    register(&scratch, 2, None);
    let extreme = StatRecord {
        path: path("dir/b.bin"),
        size: u64::MAX,
        modified_ticks: 1 << 63,
        changed_ticks: 0,
        taken_ticks: u64::MAX,
        content: ContentId([9; 32]),
    };
    store
        .record_stats(
            &cx(),
            WorkspaceId(1),
            vec![stat("a", 1), extreme.clone()],
            Vec::new(),
        )
        .unwrap();
    store
        .record_stats(&cx(), WorkspaceId(2), vec![stat("a", 2)], Vec::new())
        .unwrap();
    assert_eq!(
        stats_of(store, 1, &["dir/b.bin", "missing", "a", "dir/b.bin"]),
        [
            Some(extreme.clone()),
            None,
            Some(stat("a", 1)),
            Some(extreme)
        ]
    );
    assert_eq!(
        stats_of(store, 2, &["a", "dir/b.bin"]),
        [Some(stat("a", 2)), None]
    );
    assert_eq!(stats_of(store, 3, &["a"]), [None]);

    let page = PAGE_LIMIT as usize;
    let paths: Vec<WorkspacePath> = (0..=page).map(|i| path(&format!("p{i}"))).collect();
    assert_eq!(
        store
            .stats(&cx(), WorkspaceId(1), &paths[..page])
            .unwrap()
            .len(),
        page
    );
    assert_eq!(
        store.stats(&cx(), WorkspaceId(1), &paths),
        Err(StoreError::BatchTooLarge { items: page + 1 })
    );
}

#[test]
fn record_stats_upserts_and_removes_in_one_transaction_bounded_by_both_lists_together() {
    let scratch = Scratch::new("stats-record");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    store
        .record_stats(
            &cx(),
            WorkspaceId(1),
            vec![stat("a", 1), stat("b", 1)],
            Vec::new(),
        )
        .unwrap();
    // Replace one, remove another, add a third, and remove one that does not exist.
    store
        .record_stats(
            &cx(),
            WorkspaceId(1),
            vec![stat("a", 5), stat("c", 3)],
            vec![path("b"), path("never")],
        )
        .unwrap();
    assert_eq!(
        stats_of(store, 1, &["a", "b", "c"]),
        [Some(stat("a", 5)), None, Some(stat("c", 3))]
    );

    // Exactly the limit across both lists is one accepted batch.
    let half = BATCH_LIMIT / 2;
    let upserts: Vec<StatRecord> = (0..half).map(|i| stat(&format!("u{i}"), 7)).collect();
    let removals: Vec<WorkspacePath> = std::iter::once(path("a"))
        .chain((1..BATCH_LIMIT - half).map(|i| path(&format!("none{i}"))))
        .collect();
    store
        .record_stats(&cx(), WorkspaceId(1), upserts, removals)
        .unwrap();
    assert_eq!(
        stats_of(store, 1, &["a", "u0"]),
        [None, Some(stat("u0", 7))]
    );

    // One past it is refused whole.
    let upserts: Vec<StatRecord> = (0..=half).map(|i| stat(&format!("v{i}"), 7)).collect();
    let removals: Vec<WorkspacePath> = std::iter::once(path("c"))
        .chain((1..BATCH_LIMIT - half).map(|i| path(&format!("none{i}"))))
        .collect();
    assert_eq!(
        store.record_stats(&cx(), WorkspaceId(1), upserts, removals),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(stats_of(store, 1, &["c", "v0"]), [Some(stat("c", 3)), None]);
}

#[test]
fn record_stats_for_an_unregistered_workspace_is_a_constraint_failure_and_a_mid_batch_fault_rolls_back()
 {
    let scratch = Scratch::new("stats-constraint");
    let store = scratch.hashes();
    let outcome = store.record_stats(&cx(), WorkspaceId(7), vec![stat("a", 1)], Vec::new());
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );

    register(&scratch, 1, None);
    store
        .record_stats(&cx(), WorkspaceId(1), vec![stat("keep", 1)], Vec::new())
        .unwrap();
    scratch
        .raw()
        .execute_batch(
            "CREATE TRIGGER fail_size_9 BEFORE INSERT ON stats WHEN NEW.size = 9 \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let outcome = store.record_stats(
        &cx(),
        WorkspaceId(1),
        vec![stat("first", 1), stat("faulty", 9)],
        vec![path("keep")],
    );
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
    assert_eq!(
        stats_of(store, 1, &["keep", "first", "faulty"]),
        [Some(stat("keep", 1)), None, None]
    );
}

#[test]
fn forget_workspace_refuses_a_live_workspace_and_finds_nothing_for_an_unknown_one() {
    let scratch = Scratch::new("stats-forget-live");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    fill_stats(store, 1, 0, 3);
    let outcome = store.forget_workspace(&cx(), WorkspaceId(1), 10);
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
    assert_eq!(
        stats_of(store, 1, &["f/000000"]),
        [Some(stat("f/000000", 0))]
    );
    assert_eq!(store.forget_workspace(&cx(), WorkspaceId(99), 10), Ok(true));
}

#[test]
fn forget_workspace_deletes_at_most_limit_rows_per_call_and_true_means_none_are_left() {
    let scratch = Scratch::new("stats-forget");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    register(&scratch, 2, None);
    let n = u64::try_from(BATCH_LIMIT).unwrap() + 10;
    fill_stats(store, 1, 0, n);
    fill_stats(store, 2, 0, 3);
    register(&scratch, 1, Some(START));

    let remaining = |store: &dyn HashCacheStore| -> usize {
        // Present paths among all those written, read a page at a time.
        let all: Vec<WorkspacePath> = (0..n).map(|i| path(&format!("f/{i:06}"))).collect();
        all.chunks(PAGE_LIMIT as usize)
            .map(|chunk| {
                store
                    .stats(&cx(), WorkspaceId(1), chunk)
                    .unwrap()
                    .iter()
                    .filter(|s| s.is_some())
                    .count()
            })
            .sum()
    };
    assert_eq!(store.forget_workspace(&cx(), WorkspaceId(1), 4), Ok(false));
    assert_eq!(remaining(store), BATCH_LIMIT + 6);
    // A limit of zero is treated as one.
    assert_eq!(store.forget_workspace(&cx(), WorkspaceId(1), 0), Ok(false));
    assert_eq!(remaining(store), BATCH_LIMIT + 5);
    // A limit above the batch limit is clamped to it.
    assert_eq!(
        store.forget_workspace(&cx(), WorkspaceId(1), u32::MAX),
        Ok(false)
    );
    assert_eq!(remaining(store), 5);
    // Exactly what is left: nothing remains, and the call says so.
    assert_eq!(store.forget_workspace(&cx(), WorkspaceId(1), 5), Ok(true));
    assert_eq!(remaining(store), 0);
    assert_eq!(store.forget_workspace(&cx(), WorkspaceId(1), 5), Ok(true));
    // The other workspace's rows are untouched.
    assert_eq!(
        stats_of(store, 2, &["f/000002"]),
        [Some(stat("f/000002", 2))]
    );
}

#[test]
fn prune_retired_refuses_a_workspace_with_stat_rows_until_forget_workspace_drains_them() {
    let scratch = Scratch::new("stats-prune");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    fill_stats(store, 1, 0, 5);
    register(&scratch, 1, Some(START));
    // Another retired workspace in the same page, with no rows: it is held back too, since
    // the whole transaction rolls back.
    register(&scratch, 2, Some(START));
    let registry = scratch.registry();
    let prune = || registry.update(&cx(), |tx| tx.prune_retired(Timestamp(START + 1), 10));
    let outcome = prune();
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
    for id in [1, 2] {
        let record = registry
            .view(&cx(), move |r| r.workspace(WorkspaceId(id)))
            .unwrap();
        assert!(record.is_some(), "workspace {id} was deleted");
    }
    assert_eq!(
        stats_of(store, 1, &["f/000004"]),
        [Some(stat("f/000004", 4))]
    );

    let mut calls = 0;
    while !store.forget_workspace(&cx(), WorkspaceId(1), 2).unwrap() {
        calls += 1;
        assert!(calls < 10);
    }
    assert_eq!(calls, 2, "five rows two at a time: false, false, then true");
    let pruned = prune().unwrap();
    assert_eq!(pruned, [WorkspaceId(1), WorkspaceId(2)]);
    let record = registry
        .view(&cx(), |r| r.workspace(WorkspaceId(1)))
        .unwrap();
    assert_eq!(record, None);
}

#[test]
fn calls_with_an_interrupted_context_run_nothing() {
    let scratch = Scratch::new("hashes-interrupted");
    let store = scratch.hashes();
    register(&scratch, 1, None);
    fill_stats(store, 1, 0, 2);
    register(&scratch, 1, Some(START));
    scratch.set_time(START + 10);
    for context in interrupted() {
        let refused = |outcome: Result<(), StoreError>| {
            assert!(
                matches!(outcome, Err(StoreError::Interrupted(_))),
                "{outcome:?}"
            );
        };
        refused(
            store
                .stats(&context, WorkspaceId(1), &[path("a")])
                .map(drop),
        );
        refused(store.record_stats(
            &context,
            WorkspaceId(1),
            vec![stat("new", 1)],
            vec![path("f/000000")],
        ));
        refused(
            store
                .forget_workspace(&context, WorkspaceId(1), 10)
                .map(drop),
        );
    }
    assert_eq!(
        stats_of(store, 1, &["f/000000", "f/000001", "new"]),
        [Some(stat("f/000000", 0)), Some(stat("f/000001", 1)), None]
    );
}

#[test]
fn record_stats_for_a_retired_workspace_is_refused_and_writes_nothing() {
    let scratch = Scratch::new("stats-retired");
    let store = scratch.hashes();
    register(&scratch, 1, Some(START));
    let outcome = store.record_stats(&cx(), WorkspaceId(1), vec![stat("a", 1)], Vec::new());
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
    assert_eq!(stats_of(store, 1, &["a"]), [None]);
}
