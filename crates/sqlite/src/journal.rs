//! The edit journal (ADR 0007 §4): one `edit_journal` row per plan being applied, with one
//! `edit_operations` row per file. A record's workspace is not a foreign key: journal
//! records never hold a workspace record back, and recovery owns them.
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `begin` | `edit_journal` and `edit_operations` primary keys, one insert each |
//! | `advance` | `edit_journal` primary key; `edit_operations` primary key per conflicted path's row |
//! | `unfinished` | `edit_journal_unfinished` (finished, plan) range, then `edit_operations` primary-key range per record |
//! | `finished` | `edit_journal_by_workspace` (workspace, finished, plan) range, then as above |
//! | `remove` | both primary keys |

use crosscut_contracts::edit::{EditPlanId, JournalOperation, JournalRecord, JournalState};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::store::{EditJournalStore, StoreError, StoreResult};
use rusqlite::Connection;

use crate::SqliteStore;
use crate::codec::{After, Hash32, Id, RelativePath};
use crate::db::{check_batch, page_limit};
use crate::rows::{Columns, Shape, execute, query_many};

pub(crate) const JOURNAL_TABLES: &str = "
CREATE TABLE edit_journal (
    plan BLOB PRIMARY KEY CHECK (length(plan) = 16),
    workspace BLOB NOT NULL CHECK (length(workspace) = 16),
    state TEXT NOT NULL CHECK (state IN ('staged', 'applying', 'committed', 'rolled_back', 'conflicted')),
    finished INTEGER NOT NULL CHECK (finished IN (0, 1))
) STRICT, WITHOUT ROWID;

CREATE INDEX edit_journal_unfinished ON edit_journal (finished, plan);
CREATE INDEX edit_journal_by_workspace ON edit_journal (workspace, finished, plan);

CREATE TABLE edit_operations (
    plan BLOB NOT NULL REFERENCES edit_journal (plan),
    idx INTEGER NOT NULL,
    path TEXT NOT NULL,
    expected BLOB CHECK (expected IS NULL OR length(expected) = 32),
    replacement BLOB CHECK (replacement IS NULL OR length(replacement) = 32),
    conflicted INTEGER NOT NULL CHECK (conflicted IN (0, 1)),
    PRIMARY KEY (plan, idx)
) STRICT, WITHOUT ROWID;
";

const JOURNAL_INSERT: &str =
    "INSERT INTO edit_journal (plan, workspace, state, finished) VALUES (?1, ?2, ?3, ?4)";
const OPERATION_INSERT: &str = "INSERT INTO edit_operations \
     (plan, idx, path, expected, replacement, conflicted) VALUES (?1, ?2, ?3, ?4, ?5, 0)";
const JOURNAL_ADVANCE: &str = "UPDATE edit_journal SET state = ?2, finished = ?3 WHERE plan = ?1";
const OPERATION_CONFLICTED: &str =
    "UPDATE edit_operations SET conflicted = 1 WHERE plan = ?1 AND idx = ?2";
const JOURNAL_UNFINISHED: &str = "SELECT plan, workspace, state FROM edit_journal \
     WHERE finished = 0 AND plan > ?1 ORDER BY plan LIMIT ?2";
const JOURNAL_FINISHED: &str = "SELECT plan, workspace, state FROM edit_journal \
     WHERE workspace = ?1 AND finished = 1 ORDER BY plan LIMIT ?2";
const OPERATIONS_OF: &str = "SELECT idx, path, expected, replacement, conflicted \
     FROM edit_operations WHERE plan = ?1 ORDER BY idx";
const OPERATIONS_DELETE: &str = "DELETE FROM edit_operations WHERE plan = ?1";
const JOURNAL_DELETE: &str = "DELETE FROM edit_journal WHERE plan = ?1";

/// Every statement of this store, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    [
        ("journal_insert", JOURNAL_INSERT),
        ("operation_insert", OPERATION_INSERT),
        ("journal_advance", JOURNAL_ADVANCE),
        ("operation_conflicted", OPERATION_CONFLICTED),
        ("journal_unfinished", JOURNAL_UNFINISHED),
        ("journal_finished", JOURNAL_FINISHED),
        ("operations_of", OPERATIONS_OF),
        ("operations_delete", OPERATIONS_DELETE),
        ("journal_delete", JOURNAL_DELETE),
    ]
    .into_iter()
    .map(|(name, sql)| (name, sql.to_owned()))
    .collect()
}

fn state_code(state: &JournalState) -> (&'static str, bool) {
    match state {
        JournalState::Staged => ("staged", false),
        JournalState::Applying => ("applying", false),
        JournalState::Committed => ("committed", true),
        JournalState::RolledBack => ("rolled_back", true),
        JournalState::Conflicted { .. } => ("conflicted", true),
    }
}

struct Head {
    plan: Id,
    workspace: Id,
    state: String,
}

impl Shape for Head {
    const TABLE: &'static str = "edit_journal";
    const COLUMNS: &'static [&'static str] = &["plan", "workspace", "state"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            plan: c.next()?,
            workspace: c.next()?,
            state: c.next()?,
        })
    }
}

struct OperationRow {
    path: RelativePath,
    expected: Option<Hash32>,
    replacement: Option<Hash32>,
    conflicted: bool,
}

impl Shape for OperationRow {
    const TABLE: &'static str = "edit_operations";
    const COLUMNS: &'static [&'static str] =
        &["idx", "path", "expected", "replacement", "conflicted"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        c.skip();
        Ok(Self {
            path: c.next()?,
            expected: c.next()?,
            replacement: c.next()?,
            conflicted: c.next::<i64>()? != 0,
        })
    }
}

/// Reads each head's operations and rebuilds its record.
fn records(conn: &Connection, heads: Vec<Head>) -> StoreResult<Vec<JournalRecord>> {
    heads
        .into_iter()
        .map(|head| {
            let rows: Vec<OperationRow> = query_many(conn, OPERATIONS_OF, [head.plan])?;
            let state = match head.state.as_str() {
                "staged" => JournalState::Staged,
                "applying" => JournalState::Applying,
                "committed" => JournalState::Committed,
                "rolled_back" => JournalState::RolledBack,
                "conflicted" => JournalState::Conflicted {
                    paths: rows
                        .iter()
                        .filter(|row| row.conflicted)
                        .map(|row| row.path.0.clone())
                        .collect(),
                },
                other => {
                    return Err(StoreError::Corrupt(format!("edit journal state {other:?}")));
                }
            };
            Ok(JournalRecord {
                plan: EditPlanId(head.plan.get()),
                workspace: WorkspaceId::from(head.workspace),
                state,
                operations: rows
                    .into_iter()
                    .map(|row| JournalOperation {
                        path: row.path.0,
                        expected: row.expected.map(Into::into),
                        replacement: row.replacement.map(Into::into),
                    })
                    .collect(),
            })
        })
        .collect()
}

impl EditJournalStore for SqliteStore {
    fn begin(&self, cx: &RequestContext, record: JournalRecord) -> StoreResult<()> {
        check_batch(record.operations.len())?;
        self.db.write(cx, move |tx| {
            let plan = Id::new(record.plan.0);
            let (state, finished) = state_code(&record.state);
            execute(
                tx,
                JOURNAL_INSERT,
                (plan, Id::from(record.workspace), state, i64::from(finished)),
            )?;
            for (idx, operation) in record.operations.iter().enumerate() {
                execute(
                    tx,
                    OPERATION_INSERT,
                    (
                        plan,
                        idx as i64,
                        operation.path.as_str(),
                        operation.expected.map(Hash32::from),
                        operation.replacement.map(Hash32::from),
                    ),
                )?;
            }
            Ok(())
        })
    }

    fn advance(
        &self,
        cx: &RequestContext,
        plan: EditPlanId,
        state: JournalState,
    ) -> StoreResult<()> {
        if let JournalState::Conflicted { paths } = &state {
            check_batch(paths.len())?;
        }
        self.db.write(cx, move |tx| {
            let id = Id::new(plan.0);
            let (code, finished) = state_code(&state);
            if execute(tx, JOURNAL_ADVANCE, (id, code, i64::from(finished)))? == 0 {
                return Err(StoreError::Constraint(format!(
                    "no edit journal record for plan {:032x}",
                    plan.0
                )));
            }
            if let JournalState::Conflicted { paths } = &state {
                let rows: Vec<OperationRow> = query_many(tx, OPERATIONS_OF, [id])?;
                for (idx, row) in rows.iter().enumerate() {
                    if paths.contains(&row.path.0) {
                        execute(tx, OPERATION_CONFLICTED, (id, idx as i64))?;
                    }
                }
            }
            Ok(())
        })
    }

    fn unfinished(
        &self,
        cx: &RequestContext,
        after: Option<EditPlanId>,
        limit: u32,
    ) -> StoreResult<Vec<JournalRecord>> {
        let after = After(after.map(|plan| Id::new(plan.0)));
        self.db.read(cx, |conn| {
            let heads = query_many(conn, JOURNAL_UNFINISHED, (after, page_limit(limit)))?;
            records(conn, heads)
        })
    }

    fn finished(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<Vec<JournalRecord>> {
        self.db.read(cx, |conn| {
            let heads = query_many(
                conn,
                JOURNAL_FINISHED,
                (Id::from(workspace), page_limit(limit)),
            )?;
            records(conn, heads)
        })
    }

    fn remove(&self, cx: &RequestContext, plan: EditPlanId) -> StoreResult<()> {
        self.db.write(cx, move |tx| {
            let id = Id::new(plan.0);
            execute(tx, OPERATIONS_DELETE, [id])?;
            execute(tx, JOURNAL_DELETE, [id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use crosscut_contracts::source::{ContentId, WorkspacePath};

    fn cx() -> RequestContext {
        RequestContext::interactive()
    }

    fn record(plan: u128, workspace: u128, files: &[&str]) -> JournalRecord {
        JournalRecord {
            plan: EditPlanId(plan),
            workspace: WorkspaceId(workspace),
            state: JournalState::Staged,
            operations: files
                .iter()
                .enumerate()
                .map(|(i, path)| JournalOperation {
                    path: WorkspacePath::new(path).unwrap(),
                    expected: Some(ContentId([i as u8; 32])),
                    replacement: (i != 1).then_some(ContentId([0xF0 | i as u8; 32])),
                })
                .collect(),
        }
    }

    /// A record reads back whole at each state, unfinished ones page by plan, finished ones
    /// list per workspace with their conflicted paths, and removal deletes both tables' rows.
    #[test]
    fn records_read_back_by_state_and_workspace_and_are_removed_whole() {
        let scratch = Scratch::new("journal");
        let store = SqliteStore::open(&scratch.file("journal.db")).unwrap();
        let cx = cx();
        for plan in [3, 1, 2] {
            store
                .begin(&cx, record(plan, 7, &["a.toy", "b/c.toy", "d.toy"]))
                .unwrap();
        }
        store.begin(&cx, record(9, 8, &["x.toy"])).unwrap();
        let page = store.unfinished(&cx, None, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0], record(1, 7, &["a.toy", "b/c.toy", "d.toy"]));
        assert_eq!(page[1].plan, EditPlanId(2));
        let rest = store.unfinished(&cx, Some(EditPlanId(2)), 10).unwrap();
        let plans: Vec<u128> = rest.iter().map(|r| r.plan.0).collect();
        assert_eq!(plans, [3, 9]);

        store
            .advance(&cx, EditPlanId(1), JournalState::Applying)
            .unwrap();
        let conflicted = JournalState::Conflicted {
            paths: vec![WorkspacePath::new("d.toy").unwrap()],
        };
        store
            .advance(&cx, EditPlanId(2), conflicted.clone())
            .unwrap();
        store
            .advance(&cx, EditPlanId(3), JournalState::Committed)
            .unwrap();
        let unfinished = store.unfinished(&cx, None, 10).unwrap();
        assert_eq!(
            unfinished
                .iter()
                .map(|r| (r.plan.0, r.state.clone()))
                .collect::<Vec<_>>(),
            [(1, JournalState::Applying), (9, JournalState::Staged)]
        );
        let finished = store.finished(&cx, WorkspaceId(7), 10).unwrap();
        assert_eq!(
            finished
                .iter()
                .map(|r| (r.plan.0, r.state.clone()))
                .collect::<Vec<_>>(),
            [(2, conflicted), (3, JournalState::Committed)]
        );
        assert!(store.finished(&cx, WorkspaceId(8), 10).unwrap().is_empty());

        store.remove(&cx, EditPlanId(2)).unwrap();
        store.remove(&cx, EditPlanId(2)).unwrap();
        let finished = store.finished(&cx, WorkspaceId(7), 10).unwrap();
        assert_eq!(finished.len(), 1);
        assert!(matches!(
            store.advance(&cx, EditPlanId(2), JournalState::Applying),
            Err(StoreError::Constraint(_))
        ));
    }
}
