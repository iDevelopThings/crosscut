//! What only the SQLite registry store has to show, on real database files: reopening,
//! stored encodings, query plans, real concurrency and file-level failures. The `RegistryStore`
//! contract itself is the shared conformance suite in `tests/registry_conformance.rs`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryId, RepositoryKind, RootIdentity,
    Timestamp, WorkspaceId,
};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    PAGE_LIMIT, RegistryRead, RegistryStore, RepositoryRecord, StoreError, StoreResult,
    WorkspaceRecord,
};
use rusqlite::Connection;

use crate::error::SqlResultExt;
use crate::testing::{PATIENCE, Scratch};
use crate::{SqliteStore, registry};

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

fn retired(mut record: WorkspaceRecord, at: u64) -> WorkspaceRecord {
    record.retired_at = Some(Timestamp(at));
    record
}

fn nested(path: &str, kind: NestedKind) -> NestedCheckout {
    NestedCheckout {
        relative_root: WorkspacePath::new(path).unwrap(),
        kind,
    }
}

/// One write of a test's setup, applied in order inside one transaction.
enum Put {
    Repo(RepositoryRecord),
    Ws(WorkspaceRecord),
}

fn put_repo(record: &RepositoryRecord) -> Put {
    Put::Repo(record.clone())
}

fn put_ws(record: &WorkspaceRecord) -> Put {
    Put::Ws(record.clone())
}

fn open(scratch: &Scratch) -> SqliteStore {
    SqliteStore::open(&scratch.file("registry.db")).unwrap()
}

fn registry(store: &SqliteStore) -> &dyn RegistryStore {
    store
}

fn apply(store: &SqliteStore, puts: Vec<Put>) -> StoreResult<()> {
    registry(store).update(&cx(), move |tx| {
        for put in &puts {
            match put {
                Put::Repo(record) => tx.put_repository(record)?,
                Put::Ws(record) => tx.put_workspace(record)?,
            }
        }
        Ok(())
    })
}

fn view<T>(
    store: &SqliteStore,
    job: impl FnOnce(&dyn RegistryRead) -> StoreResult<T>,
) -> StoreResult<T> {
    registry(store).view(&cx(), job)
}

fn repository(store: &SqliteStore, id: u128) -> StoreResult<Option<RepositoryRecord>> {
    view(store, |r| r.repository(RepositoryId(id)))
}

fn workspace_of(store: &SqliteStore, id: u128) -> StoreResult<Option<WorkspaceRecord>> {
    view(store, |r| r.workspace(WorkspaceId(id)))
}

fn prune(store: &SqliteStore, before: u64, limit: u32) -> StoreResult<Vec<u128>> {
    let pruned =
        registry(store).update(&cx(), move |tx| tx.prune_retired(Timestamp(before), limit))?;
    Ok(pruned.iter().map(|id| id.0).collect())
}

fn schema_version() -> u32 {
    u32::try_from(crate::SCHEMA.len()).unwrap()
}

#[test]
fn records_survive_reopen_including_high_bit_values() {
    let scratch = Scratch::new("reopen");
    let high = u128::MAX - 3;
    let mut repository_record = repo(high);
    repository_record.anchor_identity = RootIdentity {
        volume_serial: u64::MAX - 1,
        file_id: (1 << 127) | 5,
        created_ticks: (1 << 63) | 9,
    };
    let mut child = repo(1 << 127);
    child.parent = Some(repository_record.id);
    let mut primary = workspace(u128::MAX, high, r"C:\src\Engine");
    primary.identity = RootIdentity {
        volume_serial: u64::MAX,
        file_id: u128::MAX,
        created_ticks: u64::MAX,
    };
    primary.created_at = Timestamp(1_700_000_000_000);
    primary.nested = vec![
        nested("vendor/zeta", NestedKind::Submodule),
        nested("libs/alpha", NestedKind::Repository),
        nested("libs/beta", NestedKind::Submodule),
    ];
    let gone = retired(workspace(7, high, r"C:\src\Old"), 40);
    {
        let store = open(&scratch);
        apply(
            &store,
            vec![
                put_repo(&repository_record),
                put_repo(&child),
                put_ws(&primary),
                put_ws(&gone),
            ],
        )
        .unwrap();
    }

    let store = open(&scratch);
    assert_eq!(repository(&store, high), Ok(Some(repository_record)));
    assert_eq!(repository(&store, 1 << 127), Ok(Some(child)));
    // The nested list keeps its order, which is not path order.
    assert_eq!(workspace_of(&store, u128::MAX), Ok(Some(primary.clone())));
    assert_eq!(workspace_of(&store, 7), Ok(Some(gone)));

    // Replacing the record replaces the whole nested list, shorter this time.
    primary.nested = vec![nested("libs/beta", NestedKind::Submodule)];
    apply(&store, vec![put_ws(&primary)]).unwrap();
    drop(store);
    let store = open(&scratch);
    assert_eq!(workspace_of(&store, u128::MAX), Ok(Some(primary.clone())));
    primary.nested.clear();
    apply(&store, vec![put_ws(&primary)]).unwrap();
    drop(store);
    assert_eq!(workspace_of(&open(&scratch), u128::MAX), Ok(Some(primary)));

    // Ordinary u64 values stay readable as themselves for a human or a doctor query.
    let conn = Connection::open(scratch.file("registry.db")).unwrap();
    let small: i64 = conn
        .query_row(
            "SELECT volume_serial FROM workspaces WHERE id = ?1",
            [crate::codec::Id::new(7)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(small, identity(1_007).volume_serial.cast_signed());
}

/// Runs `threads` concurrent registrations of one anchor and returns the IDs they report.
/// With `split`, each looks up in one call and creates in another, all lookups before any
/// create: the shape the store must make unnecessary.
fn register_concurrently(store: &Arc<SqliteStore>, threads: u128, split: bool) -> Vec<u128> {
    let anchor = identity(4242);
    let start = Arc::new(Barrier::new(usize::try_from(threads).unwrap()));
    let looked_up = Arc::new(Barrier::new(usize::try_from(threads).unwrap()));
    let handles: Vec<_> = (0..threads)
        .map(|n| {
            let (store, start, looked_up) = (store.clone(), start.clone(), looked_up.clone());
            std::thread::spawn(move || {
                let mut record = repo(1_000 + n);
                record.anchor_identity = anchor;
                let registry = registry(&store);
                start.wait();
                if split {
                    let found = registry
                        .view(&cx(), |r| {
                            r.repository_by_anchor(RepositoryKind::Git, &anchor)
                        })
                        .unwrap();
                    looked_up.wait();
                    if let Some(found) = found {
                        return found.id.0;
                    }
                    return registry
                        .update(&cx(), move |tx| {
                            tx.put_repository(&record)?;
                            Ok(record.id)
                        })
                        .unwrap()
                        .0;
                }
                registry
                    .update(&cx(), move |tx| {
                        if let Some(found) =
                            tx.repository_by_anchor(RepositoryKind::Git, &anchor)?
                        {
                            return Ok(found.id);
                        }
                        tx.put_repository(&record)?;
                        Ok(record.id)
                    })
                    .unwrap()
                    .0
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
fn concurrent_find_or_create_in_one_transaction_creates_one_repository_and_all_see_its_id() {
    const THREADS: u128 = 16;
    let scratch = Scratch::new("find-or-create");
    let store = Arc::new(open(&scratch));
    let reported = register_concurrently(&store, THREADS, false);
    let stored = view(&store, |r| r.repositories(None, PAGE_LIMIT)).unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(
        reported.iter().all(|id| *id == stored[0].id.0),
        "{reported:?}"
    );

    // Negative control: a lookup and a create in separate calls duplicate the record, and
    // the same assertion sees it.
    let scratch = Scratch::new("find-then-create");
    let store = Arc::new(open(&scratch));
    let reported = register_concurrently(&store, THREADS, true);
    let stored = view(&store, |r| r.repositories(None, PAGE_LIMIT)).unwrap();
    assert_eq!(stored.len(), usize::try_from(THREADS).unwrap());
    assert!(reported.iter().any(|id| *id != reported[0]));
}

#[test]
fn prune_deletes_old_retired_workspaces_their_nested_rows_and_unreferenced_repositories() {
    let scratch = Scratch::new("prune");
    let store = open(&scratch);
    // 1: superproject with no workspace of its own; 2: its submodule, whose only workspace
    // is old and retired; 3: a repository with one old retired and one live workspace;
    // 4: a repository whose only workspace was retired after the cutoff.
    let superproject = repo(1);
    let mut submodule = repo(2);
    submodule.parent = Some(superproject.id);
    let mut old_sub = retired(workspace(20, 2, r"C:\s\lib"), 100);
    old_sub.nested = vec![nested("deep", NestedKind::Submodule)];
    let old_in_3 = retired(workspace(30, 3, r"C:\three-old"), 50);
    let live_in_3 = workspace(31, 3, r"C:\three");
    let recent_in_4 = retired(workspace(40, 4, r"C:\four"), 1_000);
    apply(
        &store,
        vec![
            put_repo(&superproject),
            put_repo(&submodule),
            put_repo(&repo(3)),
            put_repo(&repo(4)),
            put_ws(&old_sub),
            put_ws(&old_in_3),
            put_ws(&live_in_3),
            put_ws(&recent_in_4),
        ],
    )
    .unwrap();

    assert_eq!(prune(&store, 500, 100), Ok(vec![30, 20]));

    assert_eq!(workspace_of(&store, 20), Ok(None));
    assert_eq!(workspace_of(&store, 30), Ok(None));
    assert_eq!(workspace_of(&store, 31), Ok(Some(live_in_3)));
    assert_eq!(workspace_of(&store, 40), Ok(Some(recent_in_4)));
    // The submodule had nothing left, and then neither had its superproject.
    assert_eq!(repository(&store, 2), Ok(None));
    assert_eq!(repository(&store, 1), Ok(None));
    assert!(repository(&store, 3).unwrap().is_some());
    assert!(repository(&store, 4).unwrap().is_some());
    let orphans: i64 = store
        .db
        .read(&cx(), |c| {
            c.query_row("SELECT count(*) FROM workspace_nested", [], |r| r.get(0))
                .store()
        })
        .unwrap();
    assert_eq!(orphans, 0);
    assert_eq!(prune(&store, 500, 100), Ok(Vec::new()));
}

fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    // Unbound parameters plan as NULL; the plan does not depend on their values.
    let mut rows = statement.raw_query();
    let mut steps = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        steps.push(row.get::<_, String>(3).unwrap());
    }
    steps
}

/// No step scans a table, and a statement that reads rows reaches them by an index search.
/// The one scan allowed is of `rarray`, which is the statement's own parameter list.
fn served_by_index(sql: &str, steps: &[String]) -> bool {
    let scans = steps.iter().any(|step| {
        step.starts_with("SCAN ")
            && step != "SCAN CONSTANT ROW"
            && !step.starts_with("SCAN rarray VIRTUAL TABLE")
    });
    let sorts = steps.iter().any(|step| step.contains("TEMP B-TREE"));
    let searches = steps.iter().any(|step| step.starts_with("SEARCH "));
    !scans && !sorts && (searches || sql.trim_start().starts_with("INSERT"))
}

#[test]
fn every_registry_statement_is_served_by_an_index() {
    let scratch = Scratch::new("plans");
    let store = open(&scratch);
    let plans = store
        .db
        .write(&cx(), |tx| {
            let mut plans: Vec<(&str, String, Vec<String>)> = registry::statements()
                .into_iter()
                .map(|(name, sql)| {
                    let steps = plan(tx, &sql);
                    (name, sql, steps)
                })
                .collect();
            // Negative controls: the same check rejects a lookup with no index behind it and
            // a page that has to be sorted.
            for (name, unindexed) in [
                (
                    "negative control",
                    "SELECT id FROM workspaces WHERE root = ?1",
                ),
                (
                    "negative control (sort)",
                    "SELECT id FROM workspaces WHERE root_key = ?1 AND retired_at IS NULL \
                     ORDER BY last_opened_at",
                ),
            ] {
                let steps = plan(tx, unindexed);
                plans.push((name, unindexed.to_owned(), steps));
            }
            Ok(plans)
        })
        .unwrap();

    let mut failures = Vec::new();
    for (name, sql, steps) in &plans {
        println!("{name}: {steps:?}");
        let ok = served_by_index(sql, steps);
        if ok == name.starts_with("negative control") {
            failures.push(format!("{name}: {sql}\n  {steps:?}"));
        }
    }
    assert_eq!(plans.len(), registry::statements().len() + 2);
    assert!(registry::statements().len() >= 16);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // `retired_workspaces_before` and `prune_retired` both page retired rows with this one
    // statement; it must walk the partial index in order, not search another and sort.
    let (_, _, retired) = plans
        .iter()
        .find(|(name, _, _)| *name == "retired_page")
        .unwrap();
    assert!(
        retired
            .iter()
            .any(|step| step.contains("INDEX retired_workspaces ")),
        "{retired:?}"
    );
}

#[test]
fn a_store_read_completes_while_a_registry_write_is_held_open_and_sees_the_old_state() {
    let scratch = Scratch::new("read-during-apply");
    // A single reader is enough: it never shares a connection with the writer.
    let options = crate::DatabaseOptions {
        readers: 1,
        ..crate::DatabaseOptions::default()
    };
    let store = Arc::new(SqliteStore::open_with(&scratch.file("registry.db"), &options).unwrap());
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    let writer = store.clone();
    let held = std::thread::spawn(move || {
        registry(&writer).update(&cx(), move |tx| {
            tx.put_repository(&repo(1))?;
            entered_tx.send(()).ok();
            release_rx.recv_timeout(PATIENCE).ok();
            Ok(())
        })
    });
    entered.recv_timeout(PATIENCE).unwrap();

    let reader = store.clone();
    let (seen_tx, seen) = mpsc::channel();
    std::thread::spawn(move || seen_tx.send(repository(&reader, 1)).ok());
    let during = seen.recv_timeout(Duration::from_secs(2));

    release.send(()).ok();
    held.join().unwrap().unwrap();
    assert_eq!(during, Ok(Ok(None)), "the read waited for the writer");
    assert_eq!(repository(&store, 1), Ok(Some(repo(1))));
}

#[test]
fn a_non_unicode_path_is_unrepresentable_and_nothing_is_stored() {
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_wide(&[0x43, 0x3a, 0x5c, 0xd800]))
    };
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(&[0x2f, 0xff]))
    };
    let scratch = Scratch::new("unicode");
    let store = open(&scratch);
    let mut bad = repo(1);
    bad.anchor = path;
    let error = apply(&store, vec![put_repo(&bad)]).unwrap_err();
    assert!(matches!(error, StoreError::Unrepresentable(_)), "{error:?}");
    assert_eq!(repository(&store, 1), Ok(None));
}

#[test]
fn a_file_that_is_not_a_database_is_corrupt() {
    let scratch = Scratch::new("garbage");
    let path = scratch.file("registry.db");
    std::fs::write(&path, vec![0x5a_u8; 8192]).unwrap();
    let error = SqliteStore::open(&path).err().unwrap();
    assert!(matches!(error, StoreError::Corrupt(_)), "{error:?}");
}

#[test]
fn a_newer_schema_is_refused_as_incompatible_and_the_file_is_left_unchanged() {
    let scratch = Scratch::new("newer");
    let path = scratch.file("registry.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE future (x INTEGER); PRAGMA user_version = 7;")
            .unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let error = SqliteStore::open(&path).err().unwrap();
    assert_eq!(
        error,
        StoreError::Incompatible {
            found: 7,
            supported: schema_version()
        }
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!scratch.file("registry.db-wal").exists());
}

#[test]
fn reopening_a_current_database_runs_no_migration_and_keeps_its_version() {
    let scratch = Scratch::new("reopen-version");
    let store = open(&scratch);
    apply(&store, vec![put_repo(&repo(1))]).unwrap();
    drop(store);
    // A re-run of step 1 would fail on CREATE TABLE.
    let store = open(&scratch);
    assert_eq!(repository(&store, 1), Ok(Some(repo(1))));
    let version: i64 = store
        .db
        .read(&cx(), |c| {
            c.query_row("PRAGMA user_version", [], |r| r.get(0)).store()
        })
        .unwrap();
    assert_eq!(version, i64::from(schema_version()));
}
