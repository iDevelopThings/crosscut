//! One step of a collection sweep, shared by every table that is collected by ID order:
//! examine the next page of IDs after a cursor, delete those of them the store's own rule
//! says are unreferenced and old, and report where the sweep continues.
//!
//! A store supplies two statements over its table:
//!
//! - `page`: `SELECT id FROM <table> WHERE id > ?1 ORDER BY id LIMIT ?2`, a range on the
//!   primary key;
//! - `delete`: `DELETE FROM <table> WHERE id > ?1 AND id <= ?2 AND <stamp> < ?3 AND NOT
//!   EXISTS (<reference probe>)`, the same range bounded by the last examined ID, so it
//!   touches exactly the examined rows, each with one indexed probe.
//!
//! The bound is on rows examined, never on rows deleted, so a sweep over a table in which
//! every row is in use costs the same as over one full of garbage.
//!
//! A cursor names the sweep that issued it by [`Scope`], and is refused by any other, so
//! an ID of one table is never read as a position in another.

use crosscut_contracts::scope::Timestamp;
use crosscut_contracts::store::{BATCH_LIMIT, Sweep, SweepCursor};
use crosscut_contracts::store::{StoreError, StoreResult};
use rusqlite::Transaction;

use crate::codec::Millis;
use crate::rows::{execute, query_values};

/// Which sweep a cursor belongs to: its [`SweepCursor::scope`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    Facts = 1,
    Blobs = 2,
}

/// The cursor as the ID it continues after. `None` is before every ID. The cast is a
/// bit-cast, so a cursor this module issued always converts back exactly. A cursor of
/// another sweep is refused.
fn after_id(scope: Scope, after: Option<SweepCursor>) -> StoreResult<i64> {
    match after {
        None => Ok(i64::MIN),
        Some(cursor) if cursor.scope == scope as u64 => Ok(cursor.position.cast_signed()),
        Some(_) => Err(StoreError::Constraint(
            "the sweep cursor belongs to another sweep".into(),
        )),
    }
}

/// Runs one step inside `tx`. `limit` is clamped to `1..=BATCH_LIMIT`: zero would examine
/// nothing and could only report the end falsely or not at all.
///
/// `next` is the last examined ID when rows remain after it, else `None`. One more ID than
/// the page is read to tell, so a sweep over `n` rows ends in exactly `ceil(n / limit)` steps.
pub(crate) fn step(
    tx: &Transaction<'_>,
    scope: Scope,
    page: &str,
    delete: &str,
    cutoff: Timestamp,
    after: Option<SweepCursor>,
    limit: u32,
) -> StoreResult<Sweep> {
    let limit = usize::try_from(limit)
        .unwrap_or(usize::MAX)
        .clamp(1, BATCH_LIMIT);
    let from = after_id(scope, after)?;
    let probe = i64::try_from(limit + 1).map_err(|_| StoreError::Internal("page size".into()))?;
    let ids: Vec<i64> = query_values(tx, page, (from, probe))?;
    let more = ids.len() > limit;
    let Some(&last) = ids[..ids.len().min(limit)].last() else {
        return Ok(Sweep::default());
    };
    let deleted = execute(tx, delete, (from, last, Millis(cutoff)))?;
    Ok(Sweep {
        deleted: u32::try_from(deleted)
            .map_err(|_| StoreError::Internal("a sweep deleted more than it examined".into()))?,
        next: more.then_some(SweepCursor {
            scope: scope as u64,
            position: last.cast_unsigned(),
        }),
    })
}
