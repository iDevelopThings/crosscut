//! The [`HashCacheStore`] contract, case by case, and how its workspace rows hold back the
//! pruning of [`RegistryStore`] records.
//!
//! [`RegistryStore`]: crosscut_contracts::store::RegistryStore

use crosscut_contracts::graph::FileFacts;
use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::{
    BATCH_LIMIT, BlobKey, HashCacheStore, KnownContent, PAGE_LIMIT, StatRecord, StoreError, Sweep,
    SweepCursor,
};

use crosscut_contracts::revision::{FileChange, FileEntry};

use crate::support::{
    START, Scratch, amend, base_key, cx, interrupted, profile, register, replace, sealed_base,
};

/// A file with no extraction profile whose bytes are content `n`.
fn file_of(at: &str, n: u32) -> FileEntry {
    FileEntry {
        path: path(at),
        content: ContentId(content(n)),
        size: 1,
        extraction: None,
    }
}

fn blob(n: u32, len: usize) -> BlobKey {
    let mut id = vec![0xb0; len];
    id[..4].copy_from_slice(&n.to_be_bytes());
    BlobKey {
        blob: id,
        conversion: [1; 32],
    }
}

fn content(n: u32) -> [u8; 32] {
    let mut bytes = [0xc1; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    bytes
}

fn known(n: u32, size: u64) -> KnownContent {
    KnownContent {
        content: ContentId(content(n)),
        size,
    }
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
        content: ContentId(content(u32::try_from(n % 1000).unwrap())),
    }
}

fn lookup(store: &dyn HashCacheStore, keys: &[BlobKey]) -> Vec<Option<KnownContent>> {
    store.blob_contents(&cx(), keys).unwrap()
}

fn sweep(store: &dyn HashCacheStore, before: u64, after: Option<SweepCursor>, limit: u32) -> Sweep {
    store
        .collect_blobs(&cx(), Timestamp(before), after, limit)
        .unwrap()
}

fn sweep_all(store: &dyn HashCacheStore, before: u64, limit: u32) -> Vec<Sweep> {
    let mut steps = vec![sweep(store, before, None, limit)];
    while let Some(next) = steps.last().unwrap().next {
        steps.push(sweep(store, before, Some(next), limit));
        assert!(steps.len() < 10_000, "the sweep does not end");
    }
    steps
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
fn blob_contents_answers_one_result_per_key_in_key_order_for_both_object_id_lengths() {
    let scratch = Scratch::new("blobs-order");
    let store = scratch.hashes();
    let mut other_conversion = blob(1, 20);
    other_conversion.conversion = [2; 32];
    store
        .record_blobs(
            &cx(),
            vec![(blob(2, 32), known(2, 20)), (blob(1, 20), known(1, 10))],
        )
        .unwrap();
    let keys = [
        blob(1, 20),
        blob(9, 20),
        blob(2, 32),
        other_conversion,
        blob(2, 20),
        blob(1, 20),
    ];
    assert_eq!(
        lookup(store, &keys),
        [
            Some(known(1, 10)),
            None,
            Some(known(2, 20)),
            None,
            None,
            Some(known(1, 10))
        ]
    );
    assert!(lookup(store, &[]).is_empty());
}

#[test]
fn record_blobs_replaces_a_known_blob_and_keeps_u64_sizes_exactly() {
    let scratch = Scratch::new("blobs-upsert");
    let store = scratch.hashes();
    store
        .record_blobs(
            &cx(),
            vec![
                (blob(1, 20), known(1, 5)),
                (blob(2, 20), known(2, u64::MAX)),
            ],
        )
        .unwrap();
    store
        .record_blobs(&cx(), vec![(blob(1, 20), known(7, (1 << 63) + 1))])
        .unwrap();
    assert_eq!(
        lookup(store, &[blob(1, 20), blob(2, 20)]),
        [Some(known(7, (1 << 63) + 1)), Some(known(2, u64::MAX))]
    );
}

#[test]
fn an_object_id_of_another_length_is_unrepresentable_and_nothing_is_written() {
    let scratch = Scratch::new("blobs-length");
    let store = scratch.hashes();
    for len in [0, 1, 19, 21, 31, 33, 64] {
        let odd = BlobKey {
            blob: vec![0xb0; len],
            conversion: [1; 32],
        };
        // A valid record first, so a refusal that wrote it would show.
        let outcome = store.record_blobs(
            &cx(),
            vec![(blob(1, 20), known(1, 1)), (odd.clone(), known(2, 2))],
        );
        assert!(
            matches!(outcome, Err(StoreError::Unrepresentable(_))),
            "{len}: {outcome:?}"
        );
        let refused = store.blob_contents(&cx(), &[blob(1, 20), odd]);
        assert!(
            matches!(refused, Err(StoreError::Unrepresentable(_))),
            "{len}: {refused:?}"
        );
    }
    assert_eq!(lookup(store, &[blob(1, 20)]), [None]);
}

#[test]
fn blob_key_lists_and_batches_are_answered_at_their_limits_and_refused_one_past() {
    let scratch = Scratch::new("blobs-bounds");
    let store = scratch.hashes();
    let page = PAGE_LIMIT as usize;
    let keys: Vec<BlobKey> = (0..u32::try_from(page + 1).unwrap())
        .map(|n| blob(n, 20))
        .collect();
    assert_eq!(lookup(store, &keys[..page]).len(), page);
    assert_eq!(
        store.blob_contents(&cx(), &keys),
        Err(StoreError::BatchTooLarge { items: page + 1 })
    );

    let batch = |from: u32, n: usize| -> Vec<(BlobKey, KnownContent)> {
        (from..from + u32::try_from(n).unwrap())
            .map(|i| (blob(i, 32), known(i, u64::from(i))))
            .collect()
    };
    store.record_blobs(&cx(), batch(0, BATCH_LIMIT)).unwrap();
    let stored: Vec<BlobKey> = batch(0, BATCH_LIMIT).into_iter().map(|(k, _)| k).collect();
    assert!(lookup(store, &stored).iter().all(Option::is_some));
    assert_eq!(
        store.record_blobs(&cx(), batch(5_000, BATCH_LIMIT + 1)),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    let refused: Vec<BlobKey> = batch(5_000, BATCH_LIMIT)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert!(lookup(store, &refused).iter().all(Option::is_none));
}

#[test]
fn a_blob_sweep_deletes_only_unreferenced_records_recorded_before_the_cutoff() {
    let scratch = Scratch::new("blobs-sweep-rule");
    let store = scratch.hashes();
    let views = scratch.views();
    // At START: 1 unreferenced; 2 referenced by an entry with no profile; 3 recorded at
    // START and recorded again at the cutoff; 4 recorded at the cutoff; 5 after it.
    store
        .record_blobs(&cx(), (1..=3).map(|n| (blob(n, 20), known(n, 1))).collect())
        .unwrap();
    register(&scratch, 7, None);
    replace(
        views,
        7,
        1,
        None,
        vec![FileChange::Upsert(file_of("o/2", 2))],
    )
    .unwrap();
    let cutoff = START + 100;
    scratch.set_time(cutoff);
    store
        .record_blobs(
            &cx(),
            vec![(blob(3, 20), known(3, 1)), (blob(4, 20), known(4, 1))],
        )
        .unwrap();
    scratch.set_time(cutoff + 1);
    store
        .record_blobs(&cx(), vec![(blob(5, 20), known(5, 1))])
        .unwrap();

    let deleted: u32 = sweep_all(store, cutoff, 2).iter().map(|s| s.deleted).sum();
    assert_eq!(deleted, 1);
    let keys: Vec<BlobKey> = (1..=5).map(|n| blob(n, 20)).collect();
    let left: Vec<bool> = lookup(store, &keys).iter().map(Option::is_some).collect();
    assert_eq!(left, [false, true, true, true, true]);

    // Unreferenced and old, record 2 goes with its entry, once the revision that held it
    // is collected.
    amend(views, 7, 1, 2, vec![FileChange::Remove(path("o/2"))]).unwrap();
    assert!(
        views
            .collect_revisions(&cx(), WorkspaceId(7), 2, 10)
            .unwrap()
    );
    let later = cutoff + 10;
    assert_eq!(sweep_all(store, later, 100)[0].deleted, 4);
    assert!(lookup(store, &keys).iter().all(Option::is_none));
}

#[test]
fn a_blob_sweep_over_records_all_in_use_examines_limit_deletes_none_and_ends_in_ceil_n_over_limit_calls()
 {
    let scratch = Scratch::new("blobs-sweep-in-use");
    let store = scratch.hashes();
    store
        .record_blobs(&cx(), (0..10).map(|n| (blob(n, 20), known(n, 1))).collect())
        .unwrap();
    let files: Vec<FileEntry> = (0..10).map(|n| file_of(&format!("p/{n}"), n)).collect();
    sealed_base(scratch.views(), base_key(1), &files);
    for (limit, calls) in [(3, 4), (5, 2), (10, 1), (1, 10)] {
        let steps = sweep_all(store, START + 1, limit);
        assert_eq!(steps.len(), calls, "limit {limit}: {steps:?}");
        assert!(steps.iter().all(|s| s.deleted == 0), "{steps:?}");
    }
    let first = sweep(store, START + 1, None, u32::MAX);
    assert_eq!(
        first,
        Sweep {
            deleted: 0,
            next: None
        }
    );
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
    store
        .record_blobs(&cx(), vec![(blob(1, 20), known(1, 1))])
        .unwrap();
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
        refused(store.record_blobs(&context, vec![(blob(2, 20), known(2, 2))]));
        refused(store.blob_contents(&context, &[blob(1, 20)]).map(drop));
        refused(
            store
                .collect_blobs(&context, Timestamp(START + 100), None, 10)
                .map(drop),
        );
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
        lookup(store, &[blob(1, 20), blob(2, 20)]),
        [Some(known(1, 1)), None]
    );
    assert_eq!(
        stats_of(store, 1, &["f/000000", "f/000001", "new"]),
        [Some(stat("f/000000", 0)), Some(stat("f/000001", 1)), None]
    );
}

#[test]
fn a_sweep_cursor_is_refused_by_the_other_sweep() {
    let scratch = Scratch::new("sweep-cursor-scope");
    let store = scratch.hashes();
    let facts = scratch.facts();
    store
        .record_blobs(&cx(), (0..3).map(|n| (blob(n, 20), known(n, 1))).collect())
        .unwrap();
    let records = (0..3)
        .map(|n| {
            let f = crate::support::file(&format!("f{n}"), n, Some(profile("x")));
            (f.fact_key().unwrap(), FileFacts::default())
        })
        .collect();
    facts.put_many(&cx(), records).unwrap();
    // A cutoff before everything: the sweeps examine and keep.
    let blobs = sweep(store, 0, None, 1).next.expect("more blobs");
    let fact_cursor = facts
        .collect_unreferenced(&cx(), Timestamp(0), None, 1)
        .unwrap()
        .next
        .expect("more facts");
    let refused = |outcome: Result<Sweep, StoreError>| {
        assert!(
            matches!(outcome, Err(StoreError::Constraint(_))),
            "{outcome:?}"
        );
    };
    refused(facts.collect_unreferenced(&cx(), Timestamp(0), Some(blobs), 1));
    refused(store.collect_blobs(&cx(), Timestamp(0), Some(fact_cursor), 1));
    // Each continues with its own.
    assert!(sweep(store, 0, Some(blobs), 1).next.is_some());
    assert!(
        facts
            .collect_unreferenced(&cx(), Timestamp(0), Some(fact_cursor), 1)
            .unwrap()
            .next
            .is_some()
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
