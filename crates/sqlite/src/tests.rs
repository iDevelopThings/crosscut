//! What only the SQLite store has to show, on real database files: reopening,
//! stored encodings, the query plans of every store, real concurrency and file-level
//! failures. The store contracts themselves are the suites in `crates/sqlite/tests/`.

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
use crate::{
    SqliteStore, collect, entries, facts, hashes, journal, lookup, postings, profiles, registry,
    views,
};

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
    u32::try_from(crate::schema().len()).unwrap()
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

/// Every statement every store issues, each store contributing its own list.
fn all_statements() -> Vec<(&'static str, String)> {
    [
        registry::statements(),
        profiles::statements(),
        facts::statements(),
        hashes::statements(),
        entries::statements(),
        views::statements(),
        postings::statements(),
        collect::statements(),
        lookup::statements(),
        journal::statements(),
    ]
    .concat()
}

/// Plan steps allowed to scan a table, as (statement, step, why the scan never runs or is
/// bounded). Each names the exact step, so another scan in the same statement still fails.
const JUSTIFIED_SCANS: &[(&str, &str, &str)] = &[
    (
        "profile_insert",
        "SCAN entries",
        "foreign-key bookkeeping of an insert into a parent table: SQLite plans a scan of each          child table to clear outstanding violations, and skips it (OP_FkIfZero) unless some          are outstanding, which immediate foreign keys never leave between statements",
    ),
    (
        "profile_insert",
        "SCAN facts USING COVERING INDEX sqlite_autoindex_facts_1",
        "the same foreign-key bookkeeping, for `facts`",
    ),
];

/// Statements that must be rejected by [`served_by_index`]: each is a real statement with
/// the index it depends on taken away, or a query no index serves.
fn negative_controls() -> Vec<(&'static str, String)> {
    vec![
        (
            "negative control",
            "SELECT id FROM workspaces WHERE root = ?1".into(),
        ),
        (
            "negative control (sort)",
            "SELECT id FROM workspaces WHERE root_key = ?1 AND retired_at IS NULL \
             ORDER BY last_opened_at"
                .into(),
        ),
        (
            "negative control (fact sweep without entries_by_content)",
            "DELETE FROM facts WHERE id > ?1 AND id <= ?2 AND stored_at < ?3 \
             AND NOT EXISTS (SELECT 1 FROM entries NOT INDEXED \
             WHERE entries.content = facts.content AND entries.profile = facts.profile)"
                .into(),
        ),
        (
            "negative control (postings by name across every map)",
            "SELECT file, idx FROM defs WHERE fold = ?1".into(),
        ),
        (
            "negative control (postings in an order the key does not give)",
            "SELECT file, idx FROM defs WHERE map = ?1 AND fold >= ?2 ORDER BY name".into(),
        ),
        (
            "negative control (base gaps without entries_gaps)",
            "SELECT id FROM entries NOT INDEXED WHERE map = ?1 AND path >= ?2 AND path < ?3 \
             AND state <> 1 AND profile IS NOT NULL ORDER BY path"
                .into(),
        ),
        (
            "negative control (closed entries of every map)",
            "SELECT id FROM entries WHERE removed_seq <= ?1 AND removed_seq < 9223372036854775807"
                .into(),
        ),
        (
            // `+` keeps the term from using an index; `NOT INDEXED` does not stop the
            // planner choosing `revisions_by_base` for a table without a rowid.
            "negative control (bases referenced without revisions_by_base)",
            "SELECT id FROM maps WHERE base_key IS NOT NULL AND created_at < ?1 \
             AND NOT EXISTS (SELECT 1 FROM revisions WHERE +revisions.base = maps.id)"
                .into(),
        ),
    ]
}

/// No step scans a table or skip-scans an index, unless that step of that statement is on
/// [`JUSTIFIED_SCANS`];
/// nothing is sorted;
/// and a statement that reads rows reaches them by an index search. The one scan allowed
/// everywhere is of `rarray`, which is the statement's own parameter list.
fn served_by_index(name: &str, sql: &str, steps: &[String]) -> bool {
    let justified = |step: &str| {
        JUSTIFIED_SCANS
            .iter()
            .any(|(statement, allowed, _)| *statement == name && *allowed == step)
    };
    // A skip-scan (`ANY(column)`) is a search per distinct value of the column it skips,
    // which with statistics the planner chooses for a query that has no index of its own:
    // a scan of that column's values.
    let scans = steps.iter().any(|step| {
        (step.starts_with("SCAN ") || step.contains("(ANY("))
            && step != "SCAN CONSTANT ROW"
            && !step.starts_with("SCAN rarray VIRTUAL TABLE")
            && !justified(step)
    });
    let sorts = steps.iter().any(|step| step.contains("TEMP B-TREE"));
    let searches = steps.iter().any(|step| step.starts_with("SEARCH "));
    !scans && !sorts && (searches || sql.trim_start().starts_with("INSERT"))
}

/// Fills every table with rows whose keys are spread like real ones, then runs `ANALYZE`, so
/// the planner chooses with statistics as it will on a store in use.
fn populate_and_analyze(tx: &Connection) {
    tx.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4)
         INSERT INTO repositories
         SELECT CAST(printf('r%015d', i) AS BLOB), 'git', 'r' || i, i, randomblob(16), i, NULL,
                1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
         INSERT INTO workspaces
         SELECT CAST(printf('w%015d', i) AS BLOB), CAST(printf('r%015d', 1 + i % 4) AS BLOB),
                'primary', 'w' || i, 'w' || i, i, randomblob(16), i, 1, i,
                CASE WHEN i % 3 = 0 THEN i END FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 6)
         INSERT INTO profiles (language, dialect, grammar_version, rules_version,
                               extractor_version)
         SELECT 'lang-' || i, 'd', '1', 1, 1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
         INSERT INTO facts (content, profile, stored_at, fact_rows, error_ranges, body)
         SELECT randomblob(32), 1 + i % 6, i, 0, 0, x'01000000' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4)
         INSERT INTO maps (base_key, state, created_at, conversion) SELECT randomblob(32), 1, i, zeroblob(32) FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 6000)
         INSERT INTO entries (map, path, added_seq, removed_seq, tombstone, content, size,
                              profile, state)
         SELECT 1 + i % 4, 'p/' || i, 0, 9223372036854775807, 0,
                coalesce((SELECT content FROM facts WHERE id = i AND i % 2 = 0),
                         randomblob(32)),
                i, 1 + i % 6, i % 4 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
         INSERT INTO maps (workspace, state, created_at, last_sequence)
         SELECT CAST(printf('w%015d', i) AS BLOB), 1, i, 9 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 399)
         INSERT INTO revisions (map, sequence, base, files, overlay_len)
         SELECT 5 + i % 40, i / 40, 1 + i % 4, 1500, 20 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 3999)
         INSERT INTO entries (map, path, added_seq, removed_seq, tombstone, content, size,
                              profile, state)
         SELECT 5 + i % 40, 'o/' || (i / 40 % 20), i / 800,
                CASE WHEN i / 800 < 4 THEN i / 800 + 1 ELSE 9223372036854775807 END,
                i % 7 = 0, CASE WHEN i % 7 = 0 THEN NULL ELSE randomblob(32) END, i,
                CASE WHEN i % 7 = 0 THEN NULL ELSE 1 + i % 6 END,
                CASE WHEN i % 7 = 0 THEN 3 ELSE i % 4 END FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
         INSERT INTO defs
         SELECT 1 + i % 44, 'n' || (i % 500), 1 + i % 10000, i, 'N' || (i % 500), 'function',
                1, 2, 0, 9, 0, 0, 1, NULL, '', NULL FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
         INSERT INTO refs
         SELECT 1 + i % 44, 'N' || (i % 500), 1 + i % 10000, i, 'calls', 3, 4, 0, NULL, 'any', NULL FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
         INSERT INTO stats
         SELECT CAST(printf('w%015d', 1 + i % 40) AS BLOB), 'p/' || i,
                i, i, i, i, randomblob(32) FROM n;
         ANALYZE;",
    )
    .unwrap();
}

/// Statements an index serves, but not by the bound the design requires, each with the
/// plan step its real counterpart must show and this one must not. They show that the
/// assertions on the real statements' steps reject a seek that bounds less and filters the
/// rest.
fn bound_controls() -> Vec<(&'static str, String, &'static str)> {
    let exact = lookup::statements()
        .into_iter()
        .find(|(name, _)| *name == "defs_exact_base_stream")
        .map(|(_, sql)| sql)
        .unwrap();
    vec![(
        "bound control (exact name filtered after a fold seek)",
        exact
            .replace("x.name = ?3", "+x.name = ?3")
            .replace("ORDER BY x.file", "ORDER BY x.name, x.file"),
        EXACT_DEF_SEEK,
    )]
}

/// The plan step of an exact definition lookup: the primary key bounds map, fold and name,
/// so no case variant of the name is read.
const EXACT_DEF_SEEK: &str =
    "SEARCH x USING PRIMARY KEY (map=? AND fold=? AND name=? AND (file,idx)>(?,?))";

/// Plans every statement, every negative control and every bound control, on an empty
/// store or on one with rows and statistics.
fn plans(populated: bool) -> Vec<(&'static str, String, Vec<String>)> {
    let scratch = Scratch::new(if populated {
        "plans-analyzed"
    } else {
        "plans-empty"
    });
    let store = open(&scratch);
    store
        .db
        .write(&cx(), move |tx| {
            if populated {
                populate_and_analyze(tx);
            }
            Ok(all_statements()
                .into_iter()
                .chain(negative_controls())
                .chain(
                    bound_controls()
                        .into_iter()
                        .map(|(name, sql, _)| (name, sql)),
                )
                .map(|(name, sql)| {
                    let steps = plan(tx, &sql);
                    (name, sql, steps)
                })
                .collect())
        })
        .unwrap()
}

#[test]
fn every_statement_of_every_store_is_served_by_an_index_with_and_without_statistics() {
    for populated in [false, true] {
        let plans = plans(populated);
        let mut failures = Vec::new();
        for (name, sql, steps) in &plans {
            println!("{name} (populated: {populated}): {steps:?}");
            let ok = served_by_index(name, sql, steps);
            if name.starts_with("bound control") {
                if !ok {
                    failures.push(format!("{name} is not even served: {sql}\n  {steps:?}"));
                }
            } else if ok == name.starts_with("negative control") {
                failures.push(format!("{name}: {sql}\n  {steps:?}"));
            }
        }
        assert_eq!(
            plans.len(),
            all_statements().len() + negative_controls().len() + bound_controls().len()
        );
        assert!(
            failures.is_empty(),
            "populated: {populated}\n{}",
            failures.join("\n")
        );
        let steps_of = |wanted: &str| {
            plans
                .iter()
                .find(|(name, _, _)| *name == wanted)
                .map(|(_, _, steps)| steps.clone())
                .unwrap()
        };
        // `retired_workspaces_before` and `prune_retired` both page retired rows with this
        // one statement; it must walk the partial index in order, not search another and
        // sort.
        let retired = steps_of("retired_page");
        assert!(
            retired
                .iter()
                .any(|s| s.contains("INDEX retired_workspaces ")),
            "{retired:?}"
        );
        // Each swept row is probed through `entries_by_content`.
        let steps = steps_of("fact_sweep_delete");
        assert!(
            steps
                .iter()
                .any(|s| s.contains("INDEX entries_by_content ")),
            "fact_sweep_delete: {steps:?}"
        );
        // The view store and the lookups, each by the index the design names.
        let expected: &[(&str, &[&str])] = &[
            // The postings seeks: the primary key, the row-value cursor as the lower
            // bound and the key bound as the upper, then the entry and profile by key.
            (
                "defs_exact_base_stream",
                &[
                    EXACT_DEF_SEEK,
                    "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)",
                    "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
                ],
            ),
            ("defs_exact_overlay_stream", &[EXACT_DEF_SEEK]),
            (
                "defs_prefix_base_stream",
                &[
                    "SEARCH x USING PRIMARY KEY (map=? AND (fold,name,file,idx)>(?,?,?,?) AND fold<?)",
                    "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)",
                    "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
                ],
            ),
            (
                "defs_prefix_overlay_stream",
                &["USING PRIMARY KEY (map=? AND (fold,name,file,idx)>(?,?,?,?) AND fold<?)"],
            ),
            (
                "refs_base_stream",
                &["SEARCH x USING PRIMARY KEY (map=? AND name=? AND (file,idx)>(?,?))"],
            ),
            (
                "refs_overlay_stream",
                &["SEARCH x USING PRIMARY KEY (map=? AND name=? AND (file,idx)>(?,?))"],
            ),
            (
                "entry_newest_at",
                &["INDEX sqlite_autoindex_entries_1 (map=? AND path=? AND added_seq<?)"],
            ),
            (
                "entry_base",
                &["INDEX sqlite_autoindex_entries_1 (map=? AND path=? AND added_seq=?)"],
            ),
            (
                "entries_base_range",
                &["INDEX sqlite_autoindex_entries_1 (map=? AND path>? AND path<?)"],
            ),
            (
                "entries_overlay_at",
                &["INDEX sqlite_autoindex_entries_1 (map=? AND path>? AND path<?)"],
            ),
            (
                "entries_base_gaps",
                &["INDEX entries_gaps (map=? AND path>? AND path<?)"],
            ),
            (
                "unposted_page",
                &["INDEX entries_unposted (map=? AND id>?)"],
            ),
            (
                "closed_between",
                &[
                    "SEARCH entries USING COVERING INDEX entries_closed (map=? AND removed_seq>? AND removed_seq<?)",
                ],
            ),
            (
                "retained_below",
                &["SEARCH revisions USING PRIMARY KEY (map=? AND sequence<?)"],
            ),
            (
                "first_revision_between",
                &["SEARCH revisions USING PRIMARY KEY (map=? AND sequence>? AND sequence<?)"],
            ),
            (
                "delete_revisions_between",
                &[
                    "SEARCH revisions USING PRIMARY KEY (map=? AND sequence=?)",
                    "SEARCH revisions USING PRIMARY KEY (map=? AND sequence>? AND sequence<?)",
                ],
            ),
            (
                "doomed_by_id",
                &["SEARCH entries USING INTEGER PRIMARY KEY (rowid=?)"],
            ),
            ("deleting_base", &["INDEX bases_deleting (state=?)"]),
            (
                "unreferenced_old_base",
                &[
                    "INDEX base_maps_by_created (created_at<?)",
                    "INDEX revisions_by_base (base=?)",
                ],
            ),
            (
                "defs_chunk_through",
                &["USING PRIMARY KEY (map=? AND (fold,name,file,idx)<(?,?,?,?))"],
            ),
            (
                "refs_chunk_through",
                &["USING PRIMARY KEY (map=? AND (name,file,idx)<(?,?,?))"],
            ),
            (
                "enclosing_definition",
                &["INDEX defs_by_file (file=? AND idx=?)"],
            ),
            (
                "base_names",
                &["USING PRIMARY KEY (map=? AND (fold,name)>(?,?))"],
            ),
            (
                "overlay_names",
                &["USING PRIMARY KEY (map=? AND (fold,name)>(?,?))"],
            ),
            (
                "names_chunk_through",
                &["USING PRIMARY KEY (map=? AND (fold,name)<(?,?))"],
            ),
            (
                "view",
                &[
                    "sqlite_autoindex_maps_2 (workspace=?)",
                    "PRIMARY KEY (map=? AND sequence=?)",
                ],
            ),
        ];
        for (statement, wanted) in expected {
            let steps = steps_of(statement);
            for step in *wanted {
                assert!(
                    steps.iter().any(|s| s.contains(step)),
                    "{statement} (populated: {populated}) lacks {step:?}: {steps:?}"
                );
            }
        }
        for (control, _, step) in bound_controls() {
            let steps = steps_of(control);
            assert!(
                !steps.iter().any(|s| s.contains(step)),
                "{control} (populated: {populated}) passes the check for {step:?}: {steps:?}"
            );
        }
    }
    // Every store contributes its whole list.
    assert!(registry::statements().len() >= 17);
    assert_eq!(profiles::statements().len(), 3);
    assert_eq!(facts::statements().len(), 6);
    assert_eq!(hashes::statements().len(), 5);
    assert_eq!(entries::statements().len(), 6);
    assert_eq!(views::statements().len(), 15);
    assert_eq!(postings::statements().len(), 9);
    assert_eq!(collect::statements().len(), 23);
    assert_eq!(lookup::statements().len(), 9);
    // Every statement fits the per-connection cache with a quarter of it to spare.
    let total = all_statements().len();
    assert!(
        total * 4 <= crate::db::STATEMENT_CACHE * 3,
        "{total} statements crowd a cache of {}",
        crate::db::STATEMENT_CACHE
    );
}

/// Backs the [`JUSTIFIED_SCANS`] entries: the scans planned for an insert into `profiles`
/// are guarded by `FkIfZero`, which jumps over them while no violation is outstanding.
#[test]
fn the_justified_foreign_key_scans_are_guarded_by_fk_if_zero() {
    let scratch = Scratch::new("fk-if-zero");
    let store = open(&scratch);
    let opcodes: Vec<String> = store
        .db
        .write(&cx(), |tx| {
            let sql = profiles::statements()
                .into_iter()
                .find(|(name, _)| *name == "profile_insert")
                .map(|(_, sql)| sql)
                .unwrap();
            let mut statement = tx.prepare(&format!("EXPLAIN {sql}")).store()?;
            let mut rows = statement.raw_query();
            let mut opcodes = Vec::new();
            while let Some(row) = rows.next().store()? {
                opcodes.push(row.get::<_, String>(1).store()?);
            }
            Ok(opcodes)
        })
        .unwrap();
    let guards = opcodes.iter().filter(|op| *op == "FkIfZero").count();
    let justified = JUSTIFIED_SCANS
        .iter()
        .filter(|(statement, _, _)| *statement == "profile_insert")
        .count();
    assert!(guards >= justified, "{opcodes:?}");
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

/// A state directory of schema version 1 is carried forward: its registry rows, its fact
/// bodies of version 4 and its postings read as they were, saying nothing of what version 2
/// added.
#[test]
fn a_version_1_database_keeps_its_rows_and_postings_through_version_2() {
    use crosscut_contracts::graph::{DefinitionFact, ReferenceFact, Signature, SiteFacts};

    let scratch = Scratch::new("from-version-1");
    let path = scratch.file("registry.db");
    // One definition `Go` (a function) and one call of `x` inside it.
    let body: &[u8] = &[
        4, 1, 2, b'G', b'o', 4, 5, 2, 0, 20, 0, 0, 1, 0, 1, 1, b'x', 0, 9, 1, 0, 1, 0, 0,
    ];
    {
        let mut conn = Connection::open(&path).unwrap();
        crate::migrate::migrate(&mut conn, &crate::schema()[..1]).unwrap();
        conn.execute_batch(
            "INSERT INTO profiles VALUES (1, 'toy', 'toy', '1', 1, 5);
             INSERT INTO maps (id, base_key, conversion, state, created_at)
                 VALUES (1, zeroblob(32), zeroblob(32), 1, 0);
             INSERT INTO defs VALUES
                 (1, 'go', 1, 0, 'Go', 'function', 5, 7, 0, 20, 0, 0, 1, NULL, '');
             INSERT INTO refs VALUES (1, 'x', 1, 0, 'calls', 9, 10, 0, 0, 'any');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO facts VALUES (1, zeroblob(32), 1, 0, 2, 0, ?1)",
            [body],
        )
        .unwrap();
    }
    let store = SqliteStore::open(&path).unwrap();
    let (definitions, references, facts) = store
        .db
        .read(&cx(), |c| {
            Ok((
                crate::rows::query_many::<DefinitionFact>(
                    c,
                    &crate::rows::select::<DefinitionFact>(""),
                    [],
                )?,
                crate::rows::query_many::<ReferenceFact>(
                    c,
                    &crate::rows::select::<ReferenceFact>(""),
                    [],
                )?,
                crate::facts::fact_body(c, 1)?.unwrap(),
            ))
        })
        .unwrap();
    assert_eq!(definitions, facts.definitions);
    assert_eq!(references, facts.references);
    assert_eq!(definitions[0].name, "Go");
    assert_eq!(definitions[0].signature, Signature::default());
    assert_eq!(references[0].site, SiteFacts::default());
    let version: i64 = store
        .db
        .read(&cx(), |c| {
            c.query_row("PRAGMA user_version", [], |r| r.get(0)).store()
        })
        .unwrap();
    assert_eq!(version, 2);
}
