//! The collection calls of the view store: superseded revisions and the overlay history no
//! remaining revision sees ([`revisions`]), a retired workspace's whole overlay
//! ([`workspace`]), and base maps nothing refers to ([`bases`]). Each runs in one write
//! transaction bounded in revisions or entries and in posting rows, and reports whether
//! anything of its kind is left.
//!
//! | Operation | Index |
//! |---|---|
//! | revisions, oldest first, and the latest | `revisions` primary key (map, sequence) |
//! | overlay entries no remaining revision sees | `entries_closed` (map, removed_seq) range |
//! | a workspace's remaining entries | `(map, path, added_seq)` prefix |
//! | the base being deleted | `bases_deleting` |
//! | an old base no revision refers to | `base_maps_by_created` range, each probed on `revisions_by_base` |
//! | a base's postings, in chunks | `defs` / `refs` primary-key prefix (map) |

use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::store::{BATCH_LIMIT, PAGE_LIMIT, POSTING_ROW_BATCH, StoreResult};
use rusqlite::{Connection, Transaction};

use crate::codec::Millis;
use crate::postings::{Doomed, delete_entries};
use crate::rows::{Columns, Shape, execute, query_many, query_one, query_value, select};
use crate::schema::CURRENT;
use crate::{registry, views};

use std::sync::LazyLock;

/// Deletes the oldest revisions of map `?1` below sequence `?2`, at most `?3`.
const DELETE_OLDEST_REVISIONS: &str = "DELETE FROM revisions WHERE map = ?1 AND sequence IN \
     (SELECT sequence FROM revisions WHERE map = ?1 AND sequence < ?2 ORDER BY sequence LIMIT ?3)";
const LATEST_SEQUENCE: &str =
    "SELECT sequence FROM revisions WHERE map = ?1 ORDER BY sequence DESC LIMIT 1";
const OLDEST_SEQUENCE: &str =
    "SELECT sequence FROM revisions WHERE map = ?1 ORDER BY sequence LIMIT 1";
const REVISION_BELOW: &str = "SELECT 1 FROM revisions WHERE map = ?1 AND sequence < ?2 LIMIT 1";
/// Closed entries no revision at or after `?2` holds. The literal bound is the partial
/// index's own term, so the planner can prove it applies.
static DEAD_ENTRIES: LazyLock<String> = LazyLock::new(|| {
    select::<Doomed>(&format!(
        "WHERE map = ?1 AND removed_seq <= ?2 AND removed_seq < {CURRENT} \
         ORDER BY removed_seq LIMIT ?3"
    ))
});
static DEAD_LEFT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM entries WHERE map = ?1 AND removed_seq <= ?2 \
         AND removed_seq < {CURRENT} LIMIT 1"
    )
});
static ENTRIES_OF_MAP: LazyLock<String> =
    LazyLock::new(|| select::<Doomed>("WHERE map = ?1 LIMIT ?2"));
const ANY_ENTRY: &str = "SELECT 1 FROM entries WHERE map = ?1 LIMIT 1";
const DELETE_MAP: &str = "DELETE FROM maps WHERE id = ?1";
const DELETING_BASE: &str = "SELECT id FROM maps WHERE state = 2 LIMIT 1";
const UNREFERENCED_OLD_BASE: &str = "SELECT id FROM maps \
     WHERE base_key IS NOT NULL AND created_at < ?1 \
     AND NOT EXISTS (SELECT 1 FROM revisions WHERE revisions.base = maps.id) \
     ORDER BY created_at, id LIMIT 1";
const MARK_DELETING: &str = "UPDATE maps SET state = 2 WHERE id = ?1";
/// The statements that delete a map's rows of one postings table in chunks, each chunk one
/// range of the primary key: find the key of the last row of the chunk, then delete
/// through it. (`DELETE ... WHERE key IN (SELECT ... LIMIT n)` plans the outer delete
/// through `defs_by_file`, re-reading a whole file's rows per row deleted.)
struct Chunk {
    /// The key of row `?2` (from 0) of map `?1`, in key order.
    nth: &'static str,
    /// Deletes map `?1`'s rows through the key `(?2, ?3, ?4)`.
    through: &'static str,
    /// Deletes all of map `?1`'s rows, when there are fewer than a chunk.
    all: &'static str,
}

const DEFS: Chunk = Chunk {
    nth: "SELECT fold, name, file, idx FROM defs WHERE map = ?1 \
          ORDER BY fold, name, file, idx LIMIT 1 OFFSET ?2",
    through: "DELETE FROM defs WHERE map = ?1 AND (fold, name, file, idx) <= (?2, ?3, ?4, ?5)",
    all: "DELETE FROM defs WHERE map = ?1",
};
const REFS: Chunk = Chunk {
    nth: "SELECT name, file, idx FROM refs WHERE map = ?1 \
          ORDER BY name, file, idx LIMIT 1 OFFSET ?2",
    through: "DELETE FROM refs WHERE map = ?1 AND (name, file, idx) <= (?2, ?3, ?4)",
    all: "DELETE FROM refs WHERE map = ?1",
};

/// The primary key of a posting row within its map, as [`Chunk::nth`] reads it.
trait ChunkKey: Shape {
    /// Deletes map `map`'s rows through this key with [`Chunk::through`].
    fn delete_through(&self, tx: &Transaction<'_>, through: &str, map: i64) -> StoreResult<usize>;
}

/// A `defs` key within its map.
struct DefKey {
    fold: String,
    name: String,
    file: i64,
    idx: i64,
}

impl Shape for DefKey {
    const TABLE: &'static str = "defs";
    const COLUMNS: &'static [&'static str] = &["fold", "name", "file", "idx"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            fold: c.next()?,
            name: c.next()?,
            file: c.next()?,
            idx: c.next()?,
        })
    }
}

impl ChunkKey for DefKey {
    fn delete_through(&self, tx: &Transaction<'_>, through: &str, map: i64) -> StoreResult<usize> {
        execute(
            tx,
            through,
            (map, &self.fold, &self.name, self.file, self.idx),
        )
    }
}

/// A `refs` key within its map.
struct RefKey {
    name: String,
    file: i64,
    idx: i64,
}

impl Shape for RefKey {
    const TABLE: &'static str = "refs";
    const COLUMNS: &'static [&'static str] = &["name", "file", "idx"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            name: c.next()?,
            file: c.next()?,
            idx: c.next()?,
        })
    }
}

impl ChunkKey for RefKey {
    fn delete_through(&self, tx: &Transaction<'_>, through: &str, map: i64) -> StoreResult<usize> {
        execute(tx, through, (map, &self.name, self.file, self.idx))
    }
}

/// Deletes up to `budget` of map `map`'s rows of one postings table. Returns how many.
fn delete_chunk<K: ChunkKey>(
    tx: &Transaction<'_>,
    chunk: &Chunk,
    map: i64,
    budget: usize,
) -> StoreResult<usize> {
    let Some(last) = budget.checked_sub(1) else {
        return Ok(0);
    };
    match query_one::<K>(tx, chunk.nth, (map, bind(last)))? {
        Some(at) => at.delete_through(tx, chunk.through, map),
        None => execute(tx, chunk.all, [map]),
    }
}
const ENTRIES_CHUNK: &str =
    "DELETE FROM entries WHERE id IN (SELECT id FROM entries WHERE map = ?1 LIMIT ?2)";

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        (
            "delete_oldest_revisions",
            DELETE_OLDEST_REVISIONS.to_owned(),
        ),
        ("latest_sequence", LATEST_SEQUENCE.to_owned()),
        ("oldest_sequence", OLDEST_SEQUENCE.to_owned()),
        ("revision_below", REVISION_BELOW.to_owned()),
        ("dead_entries", DEAD_ENTRIES.clone()),
        ("dead_left", DEAD_LEFT.clone()),
        ("entries_of_map", ENTRIES_OF_MAP.clone()),
        ("any_entry", ANY_ENTRY.to_owned()),
        ("delete_map", DELETE_MAP.to_owned()),
        ("deleting_base", DELETING_BASE.to_owned()),
        ("unreferenced_old_base", UNREFERENCED_OLD_BASE.to_owned()),
        ("mark_deleting", MARK_DELETING.to_owned()),
        ("defs_chunk_nth", DEFS.nth.to_owned()),
        ("defs_chunk_through", DEFS.through.to_owned()),
        ("defs_chunk_all", DEFS.all.to_owned()),
        ("refs_chunk_nth", REFS.nth.to_owned()),
        ("refs_chunk_through", REFS.through.to_owned()),
        ("refs_chunk_all", REFS.all.to_owned()),
        ("entries_chunk", ENTRIES_CHUNK.to_owned()),
    ]
}

/// A caller's batch size as a bound, clamped to `1..=BATCH_LIMIT`: zero would do nothing
/// and could only report the end falsely or not at all.
fn batch(limit: u32) -> usize {
    usize::try_from(limit)
        .unwrap_or(BATCH_LIMIT)
        .clamp(1, BATCH_LIMIT)
}

fn exists(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> StoreResult<bool> {
    Ok(query_value::<i64>(conn, sql, params)?.is_some())
}

fn bind(n: usize) -> i64 {
    // Every bound here is at most POSTING_ROW_BATCH.
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// [`ViewStore::collect_revisions`](crosscut_contracts::store::ViewStore::collect_revisions).
pub(crate) fn revisions(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    keep_from: u64,
    limit: u32,
) -> StoreResult<bool> {
    let Some(map) = views::overlay_of(tx, workspace)? else {
        return Ok(true);
    };
    let keep = i64::try_from(keep_from).unwrap_or(CURRENT);
    // The latest revision is never deleted, whatever `keep_from` says.
    let below = match query_value::<i64>(tx, LATEST_SEQUENCE, [map.id])? {
        Some(latest) => keep.min(latest),
        None => keep,
    };
    execute(
        tx,
        DELETE_OLDEST_REVISIONS,
        (map.id, below, bind(batch(limit))),
    )?;
    // An entry closed at or before the oldest remaining revision is held by none; with no
    // revision left, every closed entry is dead.
    let oldest = query_value::<i64>(tx, OLDEST_SEQUENCE, [map.id])?.unwrap_or(CURRENT - 1);
    let doomed: Vec<Doomed> =
        query_many(tx, &DEAD_ENTRIES, (map.id, oldest, i64::from(PAGE_LIMIT)))?;
    delete_entries(tx, map.id, &doomed)?;
    Ok(!exists(tx, REVISION_BELOW, (map.id, below))? && !exists(tx, &DEAD_LEFT, (map.id, oldest))?)
}

/// [`ViewStore::forget_workspace`](crosscut_contracts::store::ViewStore::forget_workspace).
///
/// Revisions go oldest first: a workspace revived part way then still holds its newest
/// revisions, whole, so its next publication can amend its latest. Deleting newest first
/// would leave entries the deleted revisions opened still open, and an amendment of the
/// older latest would read them as its own.
///
/// When nothing is left the overlay's map row stays, empty, holding `last_sequence`, so a
/// workspace revived before its record is pruned still cannot reuse a sequence. Pruning the
/// record deletes that row by `ON DELETE CASCADE`.
pub(crate) fn workspace(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    limit: u32,
) -> StoreResult<bool> {
    if !registry::forgettable(tx, workspace)? {
        return Ok(true);
    }
    let Some(map) = views::overlay_of(tx, workspace)? else {
        return Ok(true);
    };
    let budget = batch(limit);
    let deleted = execute(tx, DELETE_OLDEST_REVISIONS, (map.id, CURRENT, bind(budget)))?;
    if exists(tx, REVISION_BELOW, (map.id, CURRENT))? {
        return Ok(false);
    }
    let left = budget.saturating_sub(deleted).min(PAGE_LIMIT as usize);
    if left > 0 {
        let doomed: Vec<Doomed> = query_many(tx, &ENTRIES_OF_MAP, (map.id, bind(left)))?;
        delete_entries(tx, map.id, &doomed)?;
    }
    Ok(!exists(tx, ANY_ENTRY, [map.id])?)
}

/// The base to collect next: the one being deleted, else the oldest created before
/// `created_before` that no revision refers to.
fn next_base(conn: &Connection, created_before: Timestamp) -> StoreResult<Option<i64>> {
    if let Some(id) = query_value(conn, DELETING_BASE, [])? {
        return Ok(Some(id));
    }
    query_value(conn, UNREFERENCED_OLD_BASE, [Millis(created_before)])
}

/// [`ViewStore::collect_bases`](crosscut_contracts::store::ViewStore::collect_bases): one
/// base per call. Marked deleting first, so nothing can use it again; then its postings, at
/// most [`POSTING_ROW_BATCH`] rows; once none are left its entries, at most `limit`; once none
/// are left its row.
pub(crate) fn bases(
    tx: &Transaction<'_>,
    created_before: Timestamp,
    limit: u32,
) -> StoreResult<bool> {
    let Some(base) = next_base(tx, created_before)? else {
        return Ok(true);
    };
    execute(tx, MARK_DELETING, [base])?;
    // A chunk shorter than its budget emptied its table; the refs chunk runs only on what
    // the defs left of the budget.
    let defs = delete_chunk::<DefKey>(tx, &DEFS, base, POSTING_ROW_BATCH)?;
    let rest = POSTING_ROW_BATCH - defs;
    let refs = delete_chunk::<RefKey>(tx, &REFS, base, rest)?;
    if defs < POSTING_ROW_BATCH && refs < rest {
        execute(tx, ENTRIES_CHUNK, (base, bind(batch(limit))))?;
        if !exists(tx, ANY_ENTRY, [base])? {
            execute(tx, DELETE_MAP, [base])?;
        }
    }
    Ok(next_base(tx, created_before)?.is_none())
}
