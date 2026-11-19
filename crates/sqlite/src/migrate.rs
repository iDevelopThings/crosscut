//! Schema migration keyed on `PRAGMA user_version`. Step `n` (1-based) moves the version from
//! `n - 1` to `n` in one transaction with the version bump, so a failing step leaves the
//! database at the previous version with none of its changes.

use crosscut_contracts::store::{StoreError, StoreResult};
use rusqlite::Connection;

use crate::error::SqlResultExt;

fn user_version(conn: &Connection) -> StoreResult<u32> {
    let raw: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .store()?;
    u32::try_from(raw).map_err(|_| StoreError::Corrupt(format!("user_version is {raw}")))
}

fn supported(steps: usize) -> StoreResult<u32> {
    u32::try_from(steps).map_err(|_| StoreError::Unrepresentable("too many migrations".into()))
}

/// Fails with `Incompatible` when the file was written by a newer schema. Reads only.
pub(crate) fn refuse_newer(conn: &Connection, steps: usize) -> StoreResult<()> {
    let (found, supported) = (user_version(conn)?, supported(steps)?);
    if found > supported {
        return Err(StoreError::Incompatible { found, supported });
    }
    Ok(())
}

/// Applies the steps the database has not seen yet. Running it again is a no-op.
pub(crate) fn migrate(conn: &mut Connection, steps: &[&str]) -> StoreResult<()> {
    refuse_newer(conn, steps.len())?;
    let current = user_version(conn)?;
    for (version, sql) in (1..).zip(steps) {
        if version <= current {
            continue;
        }
        let tx = conn.transaction().store()?;
        tx.execute_batch(sql).store()?;
        tx.pragma_update(None, "user_version", version).store()?;
        tx.commit().store()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use rusqlite::OptionalExtension;

    fn table_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()
        .unwrap()
        .is_some()
    }

    #[test]
    fn migrating_twice_is_a_no_op() {
        let scratch = Scratch::new("migrate-twice");
        let steps = ["CREATE TABLE a (x INTEGER) STRICT;"];
        let mut conn = Connection::open(scratch.file("m.db")).unwrap();
        migrate(&mut conn, &steps).unwrap();
        conn.execute("INSERT INTO a (x) VALUES (1)", []).unwrap();
        // A second run would fail on CREATE TABLE if it re-ran the step.
        migrate(&mut conn, &steps).unwrap();
        assert_eq!(user_version(&conn).unwrap(), 1);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM a", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn a_failing_step_rolls_back_and_keeps_the_previous_version() {
        let scratch = Scratch::new("migrate-fail");
        let mut conn = Connection::open(scratch.file("m.db")).unwrap();
        let steps = [
            "CREATE TABLE a (x INTEGER) STRICT;",
            "CREATE TABLE b (x INTEGER) STRICT; NOT SQL;",
        ];
        assert!(migrate(&mut conn, &steps).is_err());
        assert_eq!(user_version(&conn).unwrap(), 1);
        assert!(table_exists(&conn, "a"));
        assert!(!table_exists(&conn, "b"));
    }

    #[test]
    fn a_newer_version_is_refused_as_incompatible() {
        let scratch = Scratch::new("migrate-newer");
        let mut conn = Connection::open(scratch.file("m.db")).unwrap();
        conn.pragma_update(None, "user_version", 9).unwrap();
        assert_eq!(
            migrate(&mut conn, &["CREATE TABLE a (x INTEGER) STRICT;"]),
            Err(StoreError::Incompatible {
                found: 9,
                supported: 1
            })
        );
        assert!(!table_exists(&conn, "a"));
    }
}
