//! The collection calls of the view store: superseded revisions and the overlay history no
//! remaining revision sees ([`revisions`]), a retired workspace's whole overlay
//! ([`workspace`]), and base maps nothing refers to ([`bases`]). Each runs in one write
//! transaction bounded in revisions or entries and in posting rows, and reports whether
//! anything of its kind is left.
//!
//! | Operation | Index |
//! |---|---|
//! | revisions between two retained ones, oldest first, and the latest | `revisions` primary key (map, sequence) range |
//! | the retained revisions below the first one left to collect | `revisions` primary key (map, sequence) range |
//! | overlay entries closed between two retained revisions | `entries_closed` (map, removed_seq) range, covering `added_seq` |
//! | a dead entry's facts | `entries` primary key |
//! | a workspace's remaining entries | `(map, path, added_seq)` prefix |
//! | the base being deleted | `bases_deleting` |
//! | an old base no revision refers to | `base_maps_by_created` range, each probed on `revisions_by_base` |
//! | a base's postings, in chunks | `defs` / `refs` primary-key prefix (map) |

use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::store::{
    BATCH_LIMIT, KEEP_LIMIT, PAGE_LIMIT, POSTING_ROW_BATCH, StoreError, StoreResult,
};
use rusqlite::{Connection, Transaction};

use crate::codec::Millis;
use crate::postings::{Doomed, delete_entries};
use crate::rows::{Columns, Shape, execute, query_many, query_one, query_value, select};
use crate::schema::CURRENT;
use crate::{registry, views};

use std::sync::LazyLock;

/// Deletes the oldest revisions of map `?1` strictly between sequences `?2` and `?3`, at
/// most `?4`.
const DELETE_REVISIONS_BETWEEN: &str = "DELETE FROM revisions WHERE map = ?1 AND sequence IN \
     (SELECT sequence FROM revisions WHERE map = ?1 AND sequence > ?2 AND sequence < ?3 \
     ORDER BY sequence LIMIT ?4)";
/// The oldest revision of map `?1` strictly between sequences `?2` and `?3`.
const FIRST_REVISION_BETWEEN: &str = "SELECT sequence FROM revisions \
     WHERE map = ?1 AND sequence > ?2 AND sequence < ?3 ORDER BY sequence LIMIT 1";
const LATEST_SEQUENCE: &str =
    "SELECT sequence FROM revisions WHERE map = ?1 ORDER BY sequence DESC LIMIT 1";
/// The revisions of map `?1` below sequence `?2`, oldest first, at most `?3`.
const RETAINED_BELOW: &str = "SELECT sequence, overlay_len FROM revisions \
     WHERE map = ?1 AND sequence < ?2 ORDER BY sequence LIMIT ?3";
const REVISION_BELOW: &str = "SELECT 1 FROM revisions WHERE map = ?1 AND sequence < ?2 LIMIT 1";
/// The entries of map `?1` closed after sequence `?2` and at or before `?3`, in closing
/// order, at most `?4`, read from the index alone. The literal bound is the partial index's
/// own term, so the planner can prove it applies.
static CLOSED_BETWEEN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, added_seq FROM entries WHERE map = ?1 AND removed_seq > ?2 \
         AND removed_seq <= ?3 AND removed_seq < {CURRENT} ORDER BY removed_seq LIMIT ?4"
    )
});
static DOOMED_BY_ID: LazyLock<String> = LazyLock::new(|| select::<Doomed>("WHERE id = ?1"));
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

const NAMES: Chunk = Chunk {
    nth: "SELECT fold, name FROM base_names WHERE map = ?1 \
          ORDER BY fold, name LIMIT 1 OFFSET ?2",
    through: "DELETE FROM base_names WHERE map = ?1 AND (fold, name) <= (?2, ?3)",
    all: "DELETE FROM base_names WHERE map = ?1",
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

/// A `base_names` key within its map.
struct NameKey {
    fold: String,
    name: String,
}

impl Shape for NameKey {
    const TABLE: &'static str = "base_names";
    const COLUMNS: &'static [&'static str] = &["fold", "name"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            fold: c.next()?,
            name: c.next()?,
        })
    }
}

impl ChunkKey for NameKey {
    fn delete_through(&self, tx: &Transaction<'_>, through: &str, map: i64) -> StoreResult<usize> {
        execute(tx, through, (map, &self.fold, &self.name))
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
            "delete_revisions_between",
            DELETE_REVISIONS_BETWEEN.to_owned(),
        ),
        ("first_revision_between", FIRST_REVISION_BETWEEN.to_owned()),
        ("latest_sequence", LATEST_SEQUENCE.to_owned()),
        ("retained_below", RETAINED_BELOW.to_owned()),
        ("revision_below", REVISION_BELOW.to_owned()),
        ("closed_between", CLOSED_BETWEEN.clone()),
        ("doomed_by_id", DOOMED_BY_ID.clone()),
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
        ("names_chunk_nth", NAMES.nth.to_owned()),
        ("names_chunk_through", NAMES.through.to_owned()),
        ("names_chunk_all", NAMES.all.to_owned()),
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

/// A retained revision: its sequence, and how many overlay entries it holds, which bounds
/// the entries it keeps alive among those closed before the next retained revision.
struct Retained {
    sequence: i64,
    overlay_len: i64,
}

impl Shape for Retained {
    const TABLE: &'static str = "revisions";
    const COLUMNS: &'static [&'static str] = &["sequence", "overlay_len"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            sequence: c.next()?,
            overlay_len: c.next()?,
        })
    }
}

/// A closed entry as [`CLOSED_BETWEEN`] reads it from the index.
struct Closed {
    id: i64,
    added_seq: i64,
}

impl Shape for Closed {
    const TABLE: &'static str = "entries";
    const COLUMNS: &'static [&'static str] = &["id", "added_seq"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            added_seq: c.next()?,
        })
    }
}

/// One range of closed entries to examine: those closed after `after` and at or before
/// `through`, of which at most `held` are still held by the revision at `after`.
struct Gap {
    after: i64,
    through: i64,
    held: usize,
}

/// [`ViewStore::collect_revisions`](crosscut_contracts::store::ViewStore::collect_revisions).
///
/// The revisions to delete lie in the gaps between consecutive kept sequences and the
/// latest, so each gap is one range of the primary key, oldest gap first, until `limit` is
/// spent. The first revision left in a gap is the *frontier*: every revision below it that
/// remains is kept.
///
/// An entry is held by revision `r` when `added_seq <= r < removed_seq`. With the revisions
/// retained below the frontier `k0 < k1 < ...`, and the frontier (or, once every gap is
/// empty, the latest) as the last of them, the dead entries are those closed at or before
/// `k0`, and for each consecutive pair those closed in `(k_i, k_{i+1}]` and added after
/// `k_i`. Entries closed after the frontier wait for a later call.
///
/// Each pair's entries are one range of `entries_closed`, whose rows also carry
/// `added_seq`, so the entries in the range that `k_i` still holds are skipped in the index,
/// and re-read on every call. They are part of the overlay of `k_i`, so there are at most
/// its `overlay_len` of them (at most [`BATCH_LIMIT`]). Each range is read with a `LIMIT` of
/// that many rows plus the dead entries still wanted, so one call reads at most the
/// overlays of the retained revisions plus one page: `KEEP_LIMIT * BATCH_LIMIT +
/// PAGE_LIMIT + 1` index rows at worst, and as many range seeks as there are kept
/// sequences, twice.
pub(crate) fn revisions(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    keep: &[u64],
    limit: u32,
) -> StoreResult<bool> {
    if keep.len() > KEEP_LIMIT {
        return Err(StoreError::BatchTooLarge { items: keep.len() });
    }
    let Some(map) = views::overlay_of(tx, workspace)? else {
        return Ok(true);
    };
    let latest = query_value::<i64>(tx, LATEST_SEQUENCE, [map.id])?;
    let frontier = match latest {
        Some(latest) => delete_unkept(tx, map.id, keep, latest, batch(limit))?,
        None => None,
    };
    // The gaps up to the frontier, or with no revision left one gap holding every closed
    // entry.
    let gaps = match frontier.or(latest) {
        Some(upper) => {
            let below: Vec<Retained> =
                query_many(tx, RETAINED_BELOW, (map.id, upper, bind(KEEP_LIMIT + 1)))?;
            let mut gaps = Vec::with_capacity(below.len() + 1);
            let mut after = (i64::MIN, 0);
            for through in below
                .iter()
                .map(|r| (r.sequence, r.overlay_len))
                .chain([(upper, 0)])
            {
                gaps.push(Gap {
                    after: after.0,
                    through: through.0,
                    held: usize::try_from(after.1).unwrap_or(BATCH_LIMIT),
                });
                after = through;
            }
            gaps
        }
        None => vec![Gap {
            after: i64::MIN,
            through: CURRENT - 1,
            held: 0,
        }],
    };
    let (dead, mut complete) = dead_entries(tx, map.id, &gaps)?;
    let mut doomed: Vec<Doomed> = Vec::with_capacity(dead.len());
    for id in dead {
        doomed.extend(query_one::<Doomed>(tx, &DOOMED_BY_ID, [id])?);
    }
    if delete_entries(tx, map.id, &doomed)? < doomed.len() {
        complete = false;
    }
    Ok(frontier.is_none() && complete)
}

/// Deletes up to `budget` revisions of `map` below `latest` whose sequence is not in
/// `keep`, oldest first. Returns the oldest such revision left, the frontier.
fn delete_unkept(
    tx: &Transaction<'_>,
    map: i64,
    keep: &[u64],
    latest: i64,
    mut budget: usize,
) -> StoreResult<Option<i64>> {
    // A kept sequence at or above the latest, or one no stored revision can have, bounds
    // nothing; the latest closes the last gap.
    let mut bounds: Vec<i64> = keep
        .iter()
        .filter_map(|&s| i64::try_from(s).ok())
        .filter(|&s| s < latest)
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    bounds.push(latest);
    let mut after = i64::MIN;
    for before in bounds {
        if budget > 0 {
            let deleted = execute(
                tx,
                DELETE_REVISIONS_BETWEEN,
                (map, after, before, bind(budget)),
            )?;
            budget -= deleted;
        }
        if budget == 0 {
            let left = query_value::<i64>(tx, FIRST_REVISION_BETWEEN, (map, after, before))?;
            if left.is_some() {
                return Ok(left);
            }
        }
        after = before;
    }
    Ok(None)
}

/// The IDs of up to [`PAGE_LIMIT`] entries of `map` no retained revision holds, gap by gap,
/// and whether they are all there are.
fn dead_entries(tx: &Transaction<'_>, map: i64, gaps: &[Gap]) -> StoreResult<(Vec<i64>, bool)> {
    // One more than a page, to know whether a page is all there is.
    let wanted = PAGE_LIMIT as usize + 1;
    let mut dead: Vec<i64> = Vec::new();
    let mut complete = true;
    for gap in gaps {
        let window = gap.held + (wanted - dead.len());
        let closed: Vec<Closed> = query_many(
            tx,
            &CLOSED_BETWEEN,
            (map, gap.after, gap.through, bind(window)),
        )?;
        // A full window may have stopped short of the range's end.
        if closed.len() == window {
            complete = false;
        }
        let room = wanted - dead.len();
        dead.extend(
            closed
                .iter()
                .filter(|e| e.added_seq > gap.after)
                .map(|e| e.id)
                .take(room),
        );
        if dead.len() == wanted {
            dead.pop();
            return Ok((dead, false));
        }
    }
    Ok((dead, complete))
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
    let deleted = execute(
        tx,
        DELETE_REVISIONS_BETWEEN,
        (map.id, i64::MIN, CURRENT, bind(budget)),
    )?;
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
    // A chunk shorter than its budget emptied its table; each later table's chunk runs only
    // on what the ones before left of the budget.
    let defs = delete_chunk::<DefKey>(tx, &DEFS, base, POSTING_ROW_BATCH)?;
    let rest = POSTING_ROW_BATCH - defs;
    let refs = delete_chunk::<RefKey>(tx, &REFS, base, rest)?;
    let last = rest - refs;
    let names = delete_chunk::<NameKey>(tx, &NAMES, base, last)?;
    if defs < POSTING_ROW_BATCH && refs < rest && names < last {
        execute(tx, ENTRIES_CHUNK, (base, bind(batch(limit))))?;
        if !exists(tx, ANY_ENTRY, [base])? {
            execute(tx, DELETE_MAP, [base])?;
        }
    }
    Ok(next_base(tx, created_before)?.is_none())
}
