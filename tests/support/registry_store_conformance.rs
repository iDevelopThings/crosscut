//! The [`RegistryStore`] contract of `crates/contracts/src/store.rs`, as one suite that every
//! implementation runs, so a test double cannot drift from the real store unnoticed.
//!
//! Written only against `crosscut_contracts`. Shared through
//! `#[path = "<relative path to this file>"] #[macro_use] mod <name>;` by
//! `crates/sqlite/tests/registry_conformance.rs` (the SQLite store) and
//! `crates/service/tests/registry.rs` (the in-memory store the service suite runs on). The
//! includer then invokes [`registry_store_conformance!`] once, which makes one named test per
//! case below in a module of its choosing, so every case runs, by name, in both crates.
//!
//! Counting rule the cases pin down, which both stores implement: a transaction's batch is
//! one item per `put_repository` and `put_workspace` and one per workspace `prune_retired`
//! deletes; a nested list is bounded by [`BATCH_LIMIT`] on its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryId, RepositoryKind, RootIdentity,
    Timestamp, WorkspaceId,
};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, OpenedCursor, PAGE_LIMIT, RegistryRead, RegistryStore, RegistryTransaction,
    RepositoryRecord, StoreError, StoreResult, WorkspaceRecord,
};

/// Makes a new, empty store for one case.
pub type Make<'a> = &'a dyn Fn() -> Arc<dyn RegistryStore>;

/// `registry_store_conformance!(module, suite, make)` defines `mod module` with one `#[test]`
/// per case, each calling `suite::case(&make)`. `suite` is the name this file was included
/// under and `make` a `fn() -> Arc<dyn RegistryStore>`, both in the invoking module.
macro_rules! registry_store_conformance {
    ($module:ident, $suite:ident, $make:ident) => {
        registry_store_conformance!(@cases $module $suite $make [
            repositories_are_found_by_id_and_by_kind_plus_the_whole_anchor_identity,
            workspaces_by_identity_lists_live_first_then_latest_retired_within_one_repository_and_incarnation,
            live_workspaces_at_ignores_case_and_separators_and_skips_retired_records,
            repositories_page_in_id_order_including_high_bit_ids,
            live_workspaces_in_pages_one_repositorys_live_workspaces_in_id_order_with_their_nested_lists,
            live_workspaces_opened_before_is_oldest_first_continues_within_equal_times_and_excludes_the_bound,
            a_put_replaces_the_record_by_id_including_its_whole_nested_list_in_order,
            a_page_limit_of_zero_returns_nothing_and_a_larger_limit_is_clamped,
            prune_takes_at_most_limit_oldest_retirement_first_and_a_short_result_means_none_are_left,
            retired_workspaces_before_lists_exactly_what_prune_then_deletes_in_order,
            prune_deletes_repositories_left_unused_and_keeps_one_with_a_child_or_a_workspace,
            prune_with_a_limit_above_the_batch_limit_is_refused_and_deletes_nothing,
            a_transaction_past_the_batch_limit_is_refused_and_rolled_back,
            a_nested_list_past_the_batch_limit_is_refused_and_nothing_is_written,
            a_write_breaking_a_reference_is_a_constraint_failure_and_rolls_back_the_whole_job,
            a_job_that_returns_an_error_rolls_back_every_write_and_the_next_job_runs,
            a_job_that_panics_rolls_back_and_is_reported_as_internal,
            a_transaction_reads_its_own_writes,
            a_read_sees_one_state_while_a_transaction_commits_during_it,
            calls_with_an_interrupted_context_run_nothing
        ]);
    };
    (@cases $module:ident $suite:ident $make:ident [$($case:ident),* $(,)?]) => {
        mod $module {
            $(
                #[test]
                fn $case() {
                    super::$suite::$case(&super::$make);
                }
            )*
        }
    };
}

// ---------------------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------------------

fn cx() -> RequestContext {
    RequestContext::interactive()
}

/// The low 64 bits, for deriving distinct test values from an ID.
fn low64(id: u128) -> u64 {
    u64::try_from(id & u128::from(u64::MAX)).expect("masked to 64 bits")
}

fn identity(seed: u64) -> RootIdentity {
    RootIdentity {
        volume_serial: seed.wrapping_add(0x1234),
        file_id: u128::from(seed) + 0x10_0000,
        created_ticks: seed.wrapping_add(1_000),
    }
}

fn repo(id: u128) -> RepositoryRecord {
    RepositoryRecord {
        id: RepositoryId(id),
        kind: RepositoryKind::Git,
        anchor: PathBuf::from(format!(r"C:\src\repo{id}\.git")),
        anchor_identity: identity(low64(id)),
        parent: None,
        created_at: Timestamp(10),
    }
}

fn child_repo(id: u128, parent: u128) -> RepositoryRecord {
    RepositoryRecord {
        parent: Some(RepositoryId(parent)),
        ..repo(id)
    }
}

fn workspace(id: u128, repository: u128, root: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: WorkspaceId(id),
        repository: RepositoryId(repository),
        kind: CheckoutKind::Primary,
        root: PathBuf::from(root),
        identity: identity(low64(id).wrapping_add(1_000)),
        nested: Vec::new(),
        created_at: Timestamp(20),
        last_opened_at: Timestamp(30),
        retired_at: None,
    }
}

fn retired(record: WorkspaceRecord, at: u64) -> WorkspaceRecord {
    WorkspaceRecord {
        retired_at: Some(Timestamp(at)),
        ..record
    }
}

fn opened(record: WorkspaceRecord, at: u64) -> WorkspaceRecord {
    WorkspaceRecord {
        last_opened_at: Timestamp(at),
        ..record
    }
}

fn nested(path: &str, kind: NestedKind) -> NestedCheckout {
    NestedCheckout {
        relative_root: WorkspacePath::new(path).unwrap(),
        kind,
    }
}

fn ids(records: &[WorkspaceRecord]) -> Vec<u128> {
    records.iter().map(|w| w.id.0).collect()
}

fn batch() -> u32 {
    u32::try_from(BATCH_LIMIT).unwrap()
}

// ---------------------------------------------------------------------------------------
// Store access
// ---------------------------------------------------------------------------------------

/// One write of a case's setup.
#[derive(Clone)]
enum Put {
    Repo(RepositoryRecord),
    Ws(WorkspaceRecord),
}

fn put_all(tx: &mut dyn RegistryTransaction, puts: &[Put]) -> StoreResult<()> {
    for put in puts {
        match put {
            Put::Repo(record) => tx.put_repository(record)?,
            Put::Ws(record) => tx.put_workspace(record)?,
        }
    }
    Ok(())
}

/// Applies `puts` in one transaction.
fn apply(store: &dyn RegistryStore, puts: Vec<Put>) -> StoreResult<()> {
    store.update(&cx(), move |tx| put_all(tx, &puts))
}

/// Applies `puts` in order, in as many transactions of at most [`BATCH_LIMIT`] as it takes.
fn apply_batched(store: &dyn RegistryStore, puts: Vec<Put>) {
    for chunk in puts.chunks(BATCH_LIMIT) {
        apply(store, chunk.to_vec()).unwrap();
    }
}

fn view<T>(store: &dyn RegistryStore, job: impl FnOnce(&dyn RegistryRead) -> StoreResult<T>) -> T {
    store.view(&cx(), job).unwrap()
}

fn repository(store: &dyn RegistryStore, id: u128) -> Option<RepositoryRecord> {
    view(store, |r| r.repository(RepositoryId(id)))
}

fn workspace_of(store: &dyn RegistryStore, id: u128) -> Option<WorkspaceRecord> {
    view(store, |r| r.workspace(WorkspaceId(id)))
}

fn prune(store: &dyn RegistryStore, before: u64, limit: u32) -> StoreResult<Vec<u128>> {
    let pruned = store.update(&cx(), move |tx| tx.prune_retired(Timestamp(before), limit))?;
    Ok(pruned.iter().map(|id| id.0).collect())
}

// ---------------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------------

pub fn repositories_are_found_by_id_and_by_kind_plus_the_whole_anchor_identity(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let git = repo(1);
    // The same directory registered as the anchor of both kinds.
    let plain = RepositoryRecord {
        kind: RepositoryKind::Plain,
        anchor_identity: git.anchor_identity,
        ..repo(2)
    };
    apply(
        store,
        vec![Put::Repo(git.clone()), Put::Repo(plain.clone())],
    )
    .unwrap();

    assert_eq!(repository(store, 1), Some(git.clone()));
    assert_eq!(repository(store, 99), None);
    let by_anchor =
        |kind, anchor: RootIdentity| view(store, move |r| r.repository_by_anchor(kind, &anchor));
    assert_eq!(
        by_anchor(RepositoryKind::Git, git.anchor_identity),
        Some(git.clone())
    );
    assert_eq!(
        by_anchor(RepositoryKind::Plain, git.anchor_identity),
        Some(plain)
    );
    // A repository deleted and recloned at the same path is a different repository.
    let recloned = RootIdentity {
        created_ticks: git.anchor_identity.created_ticks + 1,
        ..git.anchor_identity
    };
    assert_eq!(by_anchor(RepositoryKind::Git, recloned), None);
    let other_volume = RootIdentity {
        volume_serial: git.anchor_identity.volume_serial + 1,
        ..git.anchor_identity
    };
    assert_eq!(by_anchor(RepositoryKind::Git, other_volume), None);
}

pub fn workspaces_by_identity_lists_live_first_then_latest_retired_within_one_repository_and_incarnation(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    let shared = identity(500);
    let mk = |id, repository, retired_at: Option<u64>| WorkspaceRecord {
        identity: shared,
        retired_at: retired_at.map(Timestamp),
        ..workspace(id, repository, &format!(r"C:\w\{id}"))
    };
    // IDs chosen so that ID order is not the expected order.
    let old_retired = mk(1, 1, Some(10));
    let new_retired = mk(u128::MAX, 1, Some(20));
    let mut live = mk(3, 1, None);
    live.nested = vec![nested("sub", NestedKind::Submodule)];
    let elsewhere = mk(4, 2, None);
    let mut other_incarnation = mk(5, 1, None);
    other_incarnation.identity.created_ticks += 1;
    let mut other_file = mk(6, 1, None);
    other_file.identity.file_id += 1;
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Repo(repo(2)),
            Put::Ws(old_retired),
            Put::Ws(new_retired),
            Put::Ws(live.clone()),
            Put::Ws(elsewhere),
            Put::Ws(other_incarnation),
            Put::Ws(other_file),
        ],
    )
    .unwrap();

    let found = view(store, |r| {
        r.workspaces_by_identity(RepositoryId(1), &shared)
    });
    assert_eq!(ids(&found), [3, u128::MAX, 1]);
    assert_eq!(found[0], live, "with its nested list");
    assert_eq!(
        ids(&view(store, |r| r
            .workspaces_by_identity(RepositoryId(2), &shared))),
        [4]
    );
    assert_eq!(
        view(store, |r| r
            .workspaces_by_identity(RepositoryId(3), &shared)),
        Vec::new()
    );
}

pub fn live_workspaces_at_ignores_case_and_separators_and_skips_retired_records(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let mut live = workspace(1, 1, r"C:\Work\Engine");
    live.nested = vec![nested("lib", NestedKind::Repository)];
    let gone = retired(workspace(2, 1, r"c:\work\ENGINE"), 5);
    let other = workspace(3, 1, r"C:\Work\Engine2");
    let parent = workspace(4, 1, r"C:\Work");
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Ws(live.clone()),
            Put::Ws(gone),
            Put::Ws(other),
            Put::Ws(parent),
        ],
    )
    .unwrap();

    assert_eq!(
        view(store, |r| r
            .live_workspaces_at(Path::new("c:/WORK/engine/"))),
        vec![live]
    );
    assert_eq!(
        ids(&view(store, |r| r.live_workspaces_at(Path::new(r"C:\work")))),
        [4]
    );
    assert_eq!(
        view(store, |r| r.live_workspaces_at(Path::new(r"C:\Elsewhere"))),
        Vec::new()
    );
}

pub fn repositories_page_in_id_order_including_high_bit_ids(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let all: Vec<u128> = vec![5, 1 << 127, 2, u128::MAX, 9, (1 << 64) + 1, 1 << 63];
    apply(store, all.iter().map(|id| Put::Repo(repo(*id))).collect()).unwrap();
    let page = |after: Option<u128>, limit| -> Vec<u128> {
        view(store, |r| r.repositories(after.map(RepositoryId), limit))
            .iter()
            .map(|r| r.id.0)
            .collect()
    };
    assert_eq!(page(None, 2), [2, 5]);
    assert_eq!(page(Some(5), 2), [9, 1 << 63]);
    assert_eq!(page(Some(1 << 63), 2), [(1 << 64) + 1, 1 << 127]);
    assert_eq!(page(Some(1 << 127), 2), [u128::MAX]);
    assert_eq!(page(Some(u128::MAX), 2), Vec::<u128>::new());
    // `after` need not be a stored ID.
    assert_eq!(page(Some(3), 1), [5]);
    assert_eq!(
        page(None, 100),
        [2, 5, 9, 1 << 63, (1 << 64) + 1, 1 << 127, u128::MAX]
    );
    assert_eq!(repository(store, u128::MAX), Some(repo(u128::MAX)));
}

pub fn live_workspaces_in_pages_one_repositorys_live_workspaces_in_id_order_with_their_nested_lists(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    let mut puts = vec![Put::Repo(repo(1)), Put::Repo(repo(2))];
    let mut records = Vec::new();
    for (id, lists) in [(u128::MAX, 2), (4, 0), (1 << 127, 3), (1, 1), (3, 2)] {
        let mut record = workspace(id, 1, &format!(r"C:\w\{id}"));
        // Different lengths, including none, and not in path order, so each list must come
        // back as its own and in its stored order.
        record.nested = (0..lists)
            .map(|n| nested(&format!("n{}/{}", id % 1000, 9 - n), NestedKind::Submodule))
            .collect();
        puts.push(Put::Ws(record.clone()));
        records.push(record);
    }
    puts.push(Put::Ws(retired(workspace(2, 1, r"C:\w\2"), 1)));
    puts.push(Put::Ws(workspace(9, 2, r"C:\w\9")));
    apply(store, puts).unwrap();
    records.sort_by_key(|record| record.id.0);

    let first = view(store, |r| r.live_workspaces_in(RepositoryId(1), None, 3));
    assert_eq!(first, records[..3]);
    let rest = view(store, |r| {
        r.live_workspaces_in(RepositoryId(1), Some(first[2].id), 3)
    });
    assert_eq!(rest, records[3..]);
    assert_eq!(ids(&rest), [1 << 127, u128::MAX]);
    assert_eq!(
        view(store, |r| r.live_workspaces_in(
            RepositoryId(1),
            Some(WorkspaceId(u128::MAX)),
            3
        )),
        Vec::new()
    );
    assert_eq!(
        ids(&view(store, |r| r.live_workspaces_in(
            RepositoryId(2),
            None,
            10
        ))),
        [9]
    );
}

pub fn live_workspaces_opened_before_is_oldest_first_continues_within_equal_times_and_excludes_the_bound(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    let mut with_nested = opened(workspace(u128::MAX, 1, r"C:\a"), 10);
    with_nested.nested = vec![nested("lib", NestedKind::Repository)];
    let records = [
        opened(workspace(1, 1, r"C:\b"), 50),
        with_nested,
        opened(workspace(2, 1, r"C:\c"), 10),
        opened(workspace(1 << 127, 2, r"C:\h"), 10),
        opened(workspace(6, 2, r"C:\d"), 20),
        retired(opened(workspace(4, 1, r"C:\e"), 5), 7),
        // At the bound: excluded.
        opened(workspace(5, 1, r"C:\f"), 60),
        opened(workspace(8, 1, r"C:\g"), 900),
        opened(workspace(7, 1, r"C:\z"), 0),
    ];
    let mut puts = vec![Put::Repo(repo(1)), Put::Repo(repo(2))];
    puts.extend(records.iter().cloned().map(Put::Ws));
    apply(store, puts).unwrap();

    let page = |after: Option<OpenedCursor>, limit| {
        view(store, move |r| {
            r.live_workspaces_opened_before(Timestamp(60), after, limit)
        })
    };
    let cursor = |record: &WorkspaceRecord| OpenedCursor {
        last_opened_at: record.last_opened_at,
        workspace: record.id,
    };
    assert_eq!(
        ids(&page(None, 10)),
        [7, 2, 1 << 127, u128::MAX, 6, 1],
        "time first, then ID order; retired and the bound excluded"
    );
    let first = page(None, 3);
    assert_eq!(ids(&first), [7, 2, 1 << 127]);
    // A cursor between records of the same time continues within that time.
    let second = page(Some(cursor(&first[2])), 2);
    assert_eq!(ids(&second), [u128::MAX, 6]);
    assert_eq!(second[0], records[1], "with its nested list");
    assert_eq!(ids(&page(Some(cursor(&second[1])), 2)), [1]);
    assert_eq!(page(Some(cursor(&records[0])), 2), Vec::new());
    // The cursor need not name a stored record.
    let between = OpenedCursor {
        last_opened_at: Timestamp(10),
        workspace: WorkspaceId(3),
    };
    assert_eq!(ids(&page(Some(between), 10)), [1 << 127, u128::MAX, 6, 1]);
    let bound_zero = view(store, |r| {
        r.live_workspaces_opened_before(Timestamp(0), None, 10)
    });
    assert_eq!(bound_zero, Vec::new());
}

pub fn a_put_replaces_the_record_by_id_including_its_whole_nested_list_in_order(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let mut record = workspace(1, 1, r"C:\src\Engine");
    // Not path order, so the store must keep the list's own order.
    record.nested = vec![
        nested("vendor/zeta", NestedKind::Submodule),
        nested("libs/alpha", NestedKind::Repository),
        nested("libs/beta", NestedKind::Submodule),
    ];
    let neighbour = WorkspaceRecord {
        nested: vec![nested("libs/alpha", NestedKind::Submodule)],
        ..workspace(2, 1, r"C:\src\Other")
    };
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Ws(record.clone()),
            Put::Ws(neighbour.clone()),
        ],
    )
    .unwrap();
    assert_eq!(workspace_of(store, 1), Some(record.clone()));

    // Shorter, reordered, every attribute changed.
    let replaced = WorkspaceRecord {
        nested: vec![
            nested("libs/beta", NestedKind::Repository),
            nested("vendor/zeta", NestedKind::Submodule),
        ],
        root: PathBuf::from(r"C:\moved\Engine"),
        kind: CheckoutKind::LinkedWorktree,
        last_opened_at: Timestamp(99),
        retired_at: Some(Timestamp(100)),
        ..record.clone()
    };
    apply(store, vec![Put::Ws(replaced.clone())]).unwrap();
    assert_eq!(workspace_of(store, 1), Some(replaced.clone()));
    let emptied = WorkspaceRecord {
        nested: Vec::new(),
        ..replaced
    };
    apply(store, vec![Put::Ws(emptied.clone())]).unwrap();
    assert_eq!(workspace_of(store, 1), Some(emptied));
    assert_eq!(
        workspace_of(store, 2),
        Some(neighbour),
        "another record's list is untouched"
    );

    let moved = RepositoryRecord {
        anchor: PathBuf::from(r"C:\moved\.git"),
        parent: None,
        ..repo(1)
    };
    apply(store, vec![Put::Repo(moved.clone())]).unwrap();
    assert_eq!(repository(store, 1), Some(moved));
    assert_eq!(view(store, |r| r.repositories(None, 10)).len(), 1);
}

pub fn a_page_limit_of_zero_returns_nothing_and_a_larger_limit_is_clamped(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let extra = 5;
    let total = u128::from(PAGE_LIMIT + extra);
    let mut puts: Vec<Put> = (1..=total).map(|id| Put::Repo(repo(id))).collect();
    puts.extend((1..=total).map(|id| Put::Ws(opened(workspace(id, 1, &format!(r"C:\w\{id}")), 1))));
    apply_batched(store, puts);
    let page = usize::try_from(PAGE_LIMIT).unwrap();
    let extra = usize::try_from(extra).unwrap();

    assert_eq!(view(store, |r| r.repositories(None, 0)), Vec::new());
    assert_eq!(
        view(store, |r| r.live_workspaces_in(RepositoryId(1), None, 0)),
        Vec::new()
    );
    assert_eq!(
        view(store, |r| r.live_workspaces_opened_before(
            Timestamp(2),
            None,
            0
        )),
        Vec::new()
    );

    let first = view(store, |r| r.repositories(None, u32::MAX));
    assert_eq!(first.len(), page);
    let rest = view(store, |r| {
        r.repositories(first.last().map(|r| r.id), u32::MAX)
    });
    assert_eq!(rest.len(), extra);

    let first = view(store, |r| {
        r.live_workspaces_in(RepositoryId(1), None, u32::MAX)
    });
    assert_eq!(first.len(), page);
    let rest = view(store, |r| {
        r.live_workspaces_in(RepositoryId(1), first.last().map(|w| w.id), u32::MAX)
    });
    assert_eq!(rest.len(), extra);

    let first = view(store, |r| {
        r.live_workspaces_opened_before(Timestamp(2), None, u32::MAX)
    });
    assert_eq!(first.len(), page);
    let after = first.last().map(|w| OpenedCursor {
        last_opened_at: w.last_opened_at,
        workspace: w.id,
    });
    let rest = view(store, |r| {
        r.live_workspaces_opened_before(Timestamp(2), after, u32::MAX)
    });
    assert_eq!(rest.len(), extra);
}

// ---------------------------------------------------------------------------------------
// Pruning
// ---------------------------------------------------------------------------------------

pub fn prune_takes_at_most_limit_oldest_retirement_first_and_a_short_result_means_none_are_left(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    let mut puts = vec![Put::Repo(repo(20))];
    for (id, at) in [(1, 300), (u128::MAX, 100), (3, 200), (0, 100), (5, 900)] {
        puts.push(Put::Ws(retired(
            workspace(id, 20, &format!(r"C:\p\{id}")),
            at,
        )));
    }
    puts.push(Put::Ws(workspace(6, 20, r"C:\p\live")));
    apply(store, puts).unwrap();

    // Oldest retirement first, then ID.
    assert_eq!(prune(store, 500, 2), Ok(vec![0, u128::MAX]));
    assert_eq!(workspace_of(store, 0), None);
    assert!(workspace_of(store, 3).is_some());
    assert_eq!(prune(store, 500, 1), Ok(vec![3]));
    // Fewer than the limit: nothing retired before the cutoff is left.
    assert_eq!(prune(store, 500, 2), Ok(vec![1]));
    assert_eq!(prune(store, 500, 2), Ok(Vec::new()));
    assert_eq!(prune(store, 500, 0), Ok(Vec::new()));
    // Retired at the cutoff is not before it.
    assert_eq!(prune(store, 900, 2), Ok(Vec::new()));
    assert!(workspace_of(store, 5).is_some());
    assert!(workspace_of(store, 6).is_some());
    assert!(repository(store, 20).is_some());
    assert_eq!(prune(store, 901, 2), Ok(vec![5]));
}

pub fn retired_workspaces_before_lists_exactly_what_prune_then_deletes_in_order(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let list = |before: u64, limit: u32| -> Vec<u128> {
        view(store, |r| {
            r.retired_workspaces_before(Timestamp(before), limit)
        })
        .iter()
        .map(|id| id.0)
        .collect()
    };
    let mut puts = vec![Put::Repo(repo(1))];
    // IDs chosen so that ID order is not the expected order.
    for (id, at) in [
        (1, 300),
        (u128::MAX, 100),
        (3, 200),
        (0, 100),
        (5, 900),
        (8, 950),
    ] {
        puts.push(Put::Ws(retired(
            workspace(id, 1, &format!(r"C:\r\{id}")),
            at,
        )));
    }
    // Live and opened long before the cutoff: not retired, so never listed.
    puts.push(Put::Ws(opened(workspace(6, 1, r"C:\r\live"), 1)));
    apply(store, puts).unwrap();

    // Oldest retirement first, then ID; retired at or after the cutoff and live excluded.
    assert_eq!(list(900, 10), [0, u128::MAX, 3, 1]);
    assert_eq!(list(900, 0), Vec::<u128>::new());
    assert_eq!(list(0, 10), Vec::<u128>::new());
    assert_eq!(list(901, 10), [0, u128::MAX, 3, 1, 5]);

    // In one transaction the listing is exactly what the prune with the same arguments
    // deletes, in the same order.
    assert_eq!(list(900, 2), [0, u128::MAX]);
    let (listed, pruned) = store
        .update(&cx(), |tx| {
            let listed = tx.retired_workspaces_before(Timestamp(900), 2)?;
            let pruned = tx.prune_retired(Timestamp(900), 2)?;
            Ok((listed, pruned))
        })
        .unwrap();
    assert_eq!(listed, pruned);
    assert_eq!(
        pruned.iter().map(|id| id.0).collect::<Vec<_>>(),
        [0, u128::MAX]
    );
    assert_eq!(list(900, 10), [3, 1]);
    assert_eq!(prune(store, 900, 10), Ok(vec![3, 1]));
    assert_eq!(list(900, 10), Vec::<u128>::new());
    assert!(workspace_of(store, 5).is_some());
    assert!(workspace_of(store, 6).is_some());

    // A limit above `PAGE_LIMIT` is clamped, and the clamped page is still what a prune of
    // that many deletes.
    let extra = 5;
    let crowd = u128::from(PAGE_LIMIT + extra);
    apply_batched(
        store,
        (1..=crowd)
            .map(|n| {
                Put::Ws(retired(
                    workspace(10_000 + n, 1, &format!(r"C:\crowd\{n}")),
                    1,
                ))
            })
            .collect(),
    );
    let first = list(2, u32::MAX);
    assert_eq!(first.len(), usize::try_from(PAGE_LIMIT).unwrap());
    assert_eq!(prune(store, 2, PAGE_LIMIT.min(batch())), Ok(first));
    assert_eq!(list(2, u32::MAX).len(), usize::try_from(extra).unwrap());
}

pub fn prune_deletes_repositories_left_unused_and_keeps_one_with_a_child_or_a_workspace(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    // 1: superproject with no workspace of its own, whose only child 2 holds only an old
    //    retired workspace; both go.
    // 3: superproject whose children are 4 (pruned empty) and 5 (keeps a live workspace);
    //    3 and 5 stay, 4 goes.
    // 6: an old retired and a live workspace; stays.
    // 7: only a workspace retired after the cutoff; stays.
    let mut old_sub = retired(workspace(20, 2, r"C:\s\lib"), 100);
    old_sub.nested = vec![nested("deep", NestedKind::Submodule)];
    let live_in_5 = workspace(50, 5, r"C:\five");
    let live_in_6 = workspace(61, 6, r"C:\six");
    let recent_in_7 = retired(workspace(70, 7, r"C:\seven"), 1_000);
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Repo(child_repo(2, 1)),
            Put::Repo(repo(3)),
            Put::Repo(child_repo(4, 3)),
            Put::Repo(child_repo(5, 3)),
            Put::Repo(repo(6)),
            Put::Repo(repo(7)),
            Put::Ws(old_sub),
            Put::Ws(retired(workspace(40, 4, r"C:\four"), 50)),
            Put::Ws(live_in_5.clone()),
            Put::Ws(retired(workspace(60, 6, r"C:\six-old"), 60)),
            Put::Ws(live_in_6.clone()),
            Put::Ws(recent_in_7.clone()),
        ],
    )
    .unwrap();

    assert_eq!(prune(store, 500, 100), Ok(vec![40, 60, 20]));
    for gone in [1, 2, 4] {
        assert_eq!(repository(store, gone), None, "repository {gone}");
    }
    for kept in [3, 5, 6, 7] {
        assert!(repository(store, kept).is_some(), "repository {kept}");
    }
    assert_eq!(workspace_of(store, 50), Some(live_in_5));
    assert_eq!(workspace_of(store, 61), Some(live_in_6));
    assert_eq!(workspace_of(store, 70), Some(recent_in_7));
    assert_eq!(prune(store, 500, 100), Ok(Vec::new()));
}

pub fn prune_with_a_limit_above_the_batch_limit_is_refused_and_deletes_nothing(make: Make<'_>) {
    let store = make();
    let store = &*store;
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Ws(retired(workspace(1, 1, r"C:\r"), 1)),
        ],
    )
    .unwrap();
    assert_eq!(
        prune(store, 500, batch() + 1),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert!(workspace_of(store, 1).is_some());
    assert!(repository(store, 1).is_some());
    assert_eq!(prune(store, 500, batch()), Ok(vec![1]));
    assert_eq!(repository(store, 1), None);
}

// ---------------------------------------------------------------------------------------
// Batches and atomicity
// ---------------------------------------------------------------------------------------

pub fn a_transaction_past_the_batch_limit_is_refused_and_rolled_back(make: Make<'_>) {
    let store = make();
    let store = &*store;
    // Exactly the limit is accepted.
    let mut puts = vec![Put::Repo(repo(1))];
    puts.extend(
        (1..u128::from(batch())).map(|id| Put::Ws(workspace(id, 1, &format!(r"C:\w\{id}")))),
    );
    assert_eq!(puts.len(), BATCH_LIMIT);
    apply(store, puts).unwrap();

    // One more put is refused, and nothing it wrote stays.
    let mut puts = vec![Put::Repo(repo(2))];
    puts.extend(
        (0..u128::from(batch())).map(|n| Put::Ws(workspace(10_000 + n, 2, &format!(r"C:\x\{n}")))),
    );
    assert_eq!(
        apply(store, puts),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(repository(store, 2), None);
    assert_eq!(workspace_of(store, 10_000), None);

    // Workspaces a prune deletes count toward the same batch as the puts before it.
    apply(
        store,
        vec![
            Put::Ws(retired(workspace(1, 1, r"C:\w\1"), 1)),
            Put::Ws(retired(workspace(2, 1, r"C:\w\2"), 1)),
        ],
    )
    .unwrap();
    let result = store.update(&cx(), |tx| {
        for id in 0..u128::from(batch()) - 1 {
            tx.put_repository(&repo(20_000 + id))?;
        }
        tx.prune_retired(Timestamp(2), 2)
    });
    assert_eq!(
        result,
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(repository(store, 20_000), None);
    assert!(workspace_of(store, 1).is_some());
    assert!(workspace_of(store, 2).is_some());
}

pub fn a_nested_list_past_the_batch_limit_is_refused_and_nothing_is_written(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let mut crowded = workspace(2, 1, r"C:\crowded");
    crowded.nested = (0..=BATCH_LIMIT)
        .map(|n| nested(&format!("n{n}"), NestedKind::Submodule))
        .collect();
    assert_eq!(
        apply(store, vec![Put::Repo(repo(1)), Put::Ws(crowded.clone())]),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(repository(store, 1), None);
    assert_eq!(workspace_of(store, 2), None);

    crowded.nested.pop();
    apply(store, vec![Put::Repo(repo(1)), Put::Ws(crowded.clone())]).unwrap();
    assert_eq!(workspace_of(store, 2), Some(crowded));
}

pub fn a_write_breaking_a_reference_is_a_constraint_failure_and_rolls_back_the_whole_job(
    make: Make<'_>,
) {
    let store = make();
    let store = &*store;
    let constraint = |result: StoreResult<()>| {
        assert!(
            matches!(result, Err(StoreError::Constraint(_))),
            "{result:?}"
        );
    };
    // A workspace naming a missing repository, after a put that succeeded.
    constraint(apply(
        store,
        vec![Put::Repo(repo(1)), Put::Ws(workspace(10, 77, r"C:\w"))],
    ));
    // A repository naming a missing parent.
    constraint(apply(
        store,
        vec![Put::Repo(repo(2)), Put::Repo(child_repo(3, 99))],
    ));
    // Two nested checkouts at one path.
    let mut doubled = workspace(11, 1, r"C:\w");
    doubled.nested = vec![
        nested("a", NestedKind::Submodule),
        nested("a", NestedKind::Repository),
    ];
    constraint(apply(store, vec![Put::Repo(repo(1)), Put::Ws(doubled)]));
    for id in [1, 2, 3] {
        assert_eq!(repository(store, id), None, "repository {id}");
    }
    assert_eq!(workspace_of(store, 10), None);
    assert_eq!(workspace_of(store, 11), None);
}

pub fn a_job_that_returns_an_error_rolls_back_every_write_and_the_next_job_runs(make: Make<'_>) {
    let store = make();
    let store = &*store;
    apply(
        store,
        vec![
            Put::Repo(repo(1)),
            Put::Ws(workspace(1, 1, r"C:\kept")),
            Put::Ws(retired(workspace(2, 1, r"C:\old"), 1)),
        ],
    )
    .unwrap();
    let before = workspace_of(store, 1);

    let failed = store.update(&cx(), |tx| {
        tx.put_repository(&repo(5))?;
        tx.put_workspace(&workspace(50, 5, r"C:\new"))?;
        tx.put_workspace(&retired(workspace(1, 1, r"C:\kept"), 9))?;
        tx.prune_retired(Timestamp(5), 10)?;
        Err::<(), _>(StoreError::Constraint("refused by the job".into()))
    });
    assert_eq!(
        failed,
        Err(StoreError::Constraint("refused by the job".into()))
    );
    assert_eq!(repository(store, 5), None);
    assert_eq!(workspace_of(store, 50), None);
    assert_eq!(
        workspace_of(store, 1),
        before,
        "the replaced record is as it was"
    );
    assert!(
        workspace_of(store, 2).is_some(),
        "the pruned record is back"
    );

    apply(store, vec![Put::Repo(repo(3))]).unwrap();
    assert_eq!(repository(store, 3), Some(repo(3)));
}

pub fn a_job_that_panics_rolls_back_and_is_reported_as_internal(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let panicked = store.update(&cx(), |tx| -> StoreResult<()> {
        tx.put_repository(&repo(2))?;
        tx.put_workspace(&workspace(20, 2, r"C:\x"))?;
        panic!("the job failed");
    });
    assert!(
        matches!(panicked, Err(StoreError::Internal(_))),
        "{panicked:?}"
    );
    assert_eq!(repository(store, 2), None);
    assert_eq!(workspace_of(store, 20), None);
    apply(store, vec![Put::Repo(repo(3))]).unwrap();
    assert_eq!(repository(store, 3), Some(repo(3)));
}

pub fn a_transaction_reads_its_own_writes(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let mut record = workspace(1, 1, r"C:\Mine");
    record.nested = vec![nested("lib", NestedKind::Submodule)];
    let expected = record.clone();
    let seen = store
        .update(&cx(), move |tx| {
            tx.put_repository(&repo(1))?;
            tx.put_workspace(&record)?;
            let by_id = tx.workspace(WorkspaceId(1))?;
            let at = tx.live_workspaces_at(Path::new(r"c:\mine"))?;
            let by_anchor =
                tx.repository_by_anchor(RepositoryKind::Git, &repo(1).anchor_identity)?;
            tx.put_workspace(&retired(record.clone(), 5))?;
            let at_after_retiring = tx.live_workspaces_at(Path::new(r"c:\mine"))?;
            Ok((by_id, at, by_anchor, at_after_retiring))
        })
        .unwrap();
    assert_eq!(seen.0, Some(expected.clone()));
    assert_eq!(seen.1, vec![expected]);
    assert_eq!(seen.2, Some(repo(1)));
    assert_eq!(seen.3, Vec::new());
}

pub fn a_read_sees_one_state_while_a_transaction_commits_during_it(make: Make<'_>) {
    let store = make();
    apply(&*store, vec![Put::Repo(repo(1))]).unwrap();
    let writer = store.clone();
    let (first, second) = store
        .view(&cx(), move |r| {
            let first = r.repositories(None, 10)?;
            // Another caller commits while this read is in progress; it must not wait for
            // the read, and the read must not see it.
            let (done, finished) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(apply(&*writer, vec![Put::Repo(repo(2))]));
            });
            let committed = finished
                .recv_timeout(Duration::from_secs(10))
                .expect("a write waited for a read");
            assert_eq!(committed, Ok(()));
            let second = (r.repositories(None, 10)?, r.repository(RepositoryId(2))?);
            Ok((first, second))
        })
        .unwrap();
    assert_eq!(first, vec![repo(1)]);
    assert_eq!(second, (vec![repo(1)], None));
    assert_eq!(repository(&*store, 2), Some(repo(2)));
}

/// A signal that has already fired.
struct Fired;

impl CancelSignal for Fired {
    fn is_cancelled(&self) -> bool {
        true
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

pub fn calls_with_an_interrupted_context_run_nothing(make: Make<'_>) {
    let store = make();
    let store = &*store;
    let cancelled = RequestContext {
        cancel: Arc::new(Fired),
        ..RequestContext::background()
    };
    let late = RequestContext {
        deadline: Some(Instant::now()),
        ..RequestContext::interactive()
    };
    for (context, why) in [
        (cancelled, Interruption::Cancelled),
        (late, Interruption::DeadlineExceeded),
    ] {
        let wrote = store.update(&context, |tx| tx.put_repository(&repo(1)));
        assert_eq!(wrote, Err(StoreError::Interrupted(why)));
        let mut ran = false;
        let read = store.read(&context, &mut |_: &dyn RegistryRead| {
            ran = true;
            Ok(())
        });
        assert_eq!(read, Err(StoreError::Interrupted(why)));
        assert!(!ran, "an interrupted read ran its job");
    }
    assert_eq!(repository(store, 1), None);
}
