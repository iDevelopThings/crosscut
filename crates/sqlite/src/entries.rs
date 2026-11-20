//! Entries of file maps, and the view of one revision over them: the keyed probes for one
//! path, the path-ordered streams of a base and of an overlay, and their merge. The view
//! store ([`views`](crate::views)) and the name lookups ([`lookup`](crate::lookup)) both read
//! through these, so the storage model of [`schema`](crate::schema) is interpreted once.
//!
//! Index behind each statement:
//!
//! | Statement | Index |
//! |---|---|
//! | [`View`] resolution | `maps.workspace` unique, then `revisions` primary key |
//! | `NEWEST_AT` (overlay probe of one path) | `(map, path, added_seq)`, newest first, one row |
//! | `BASE_ENTRY` (base probe of one path) | `(map, path, added_seq)`, one row |
//! | `BASE_RANGE` (base stream) | `(map, path, added_seq)` range on `path` |
//! | `BASE_GAPS` (base gap stream) | `entries_gaps` range on `path` |
//! | `OVERLAY_AT` (overlay stream at `s`) | `(map, path, added_seq)` range on `path`; versions outside `s` filtered |

use std::sync::LazyLock;

use crosscut_contracts::revision::FileEntry;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{StoreError, StoreResult};
use rusqlite::{Connection, Statement};

use crate::codec::{Below, Bits64, Hash32, Id, RelativePath};
use crate::profiles::Loaded;
use crate::rows::{Columns, Lazy, Record, Shape, query_one, select};
use crate::schema::{CURRENT, state};

/// A revision sequence as stored. [`CURRENT`] and above cannot be stored: `CURRENT` marks an
/// entry that no revision has closed.
pub(crate) fn sequence(value: u64) -> StoreResult<i64> {
    i64::try_from(value)
        .ok()
        .filter(|s| *s < CURRENT)
        .ok_or_else(|| {
            StoreError::Unrepresentable(format!("revision sequence {value} is not below {CURRENT}"))
        })
}

/// One stored entry.
#[derive(Clone, Debug)]
pub(crate) struct EntryRow {
    pub id: i64,
    pub path: WorkspacePath,
    pub added: i64,
    pub removed: i64,
    /// `None` for a tombstone.
    pub content: Option<Hash32>,
    pub size: u64,
    pub profile: Option<i64>,
    pub state: i64,
}

impl Shape for EntryRow {
    const TABLE: &'static str = "entries";
    const COLUMNS: &'static [&'static str] = &[
        "id",
        "path",
        "added_seq",
        "removed_seq",
        "content",
        "size",
        "profile",
        "state",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            path: c.next::<RelativePath>()?.0,
            added: c.next()?,
            removed: c.next()?,
            content: c.next()?,
            size: c.next::<Bits64>()?.0,
            profile: c.next()?,
            state: c.next()?,
        })
    }
}

impl EntryRow {
    /// Whether this overlay entry is in the overlay of revision `s`.
    pub fn holds(&self, s: i64) -> bool {
        self.added <= s && s < self.removed
    }

    pub fn is_tombstone(&self) -> bool {
        self.content.is_none()
    }

    /// Whether the file is a coverage gap: one with structural rules that is not posted, or
    /// is posted with unreadable ranges. A file no rules apply to has no symbols to miss, and
    /// a tombstone has no profile.
    pub fn is_gap(&self) -> bool {
        self.profile.is_some() && self.state != state::POSTED
    }

    /// The file this entry describes; `None` for a tombstone.
    pub fn file(self, conn: &Connection, profiles: &mut Loaded) -> StoreResult<Option<FileEntry>> {
        let Some(content) = self.content else {
            return Ok(None);
        };
        let extraction = match self.profile {
            Some(id) => Some(profiles.get(conn, id)?),
            None => None,
        };
        Ok(Some(FileEntry {
            path: self.path,
            content: content.into(),
            size: self.size,
            extraction,
        }))
    }
}

/// An entry as inserted: `removed_seq` is [`CURRENT`]. A tombstone has no content and no
/// profile.
pub(crate) struct NewEntry {
    pub map: i64,
    pub path: String,
    pub added: i64,
    pub content: Option<Hash32>,
    pub size: u64,
    pub profile: Option<i64>,
}

impl NewEntry {
    /// The state a new entry starts in: unposted when it has facts to post, else nothing to
    /// post, so a file with no profile and a tombstone never join the unposted list.
    fn state(&self) -> i64 {
        match (self.content, self.profile) {
            (Some(_), Some(_)) => state::UNPOSTED,
            _ => state::NOTHING_TO_POST,
        }
    }
}

impl Shape for NewEntry {
    const TABLE: &'static str = "entries";
    const COLUMNS: &'static [&'static str] = &[
        "map",
        "path",
        "added_seq",
        "removed_seq",
        "tombstone",
        "content",
        "size",
        "profile",
        "state",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        let map = c.next()?;
        let path = c.next()?;
        let added = c.next()?;
        c.skip(); // removed_seq
        c.skip(); // tombstone, which is `content IS NULL`
        Ok(Self {
            map,
            path,
            added,
            content: c.next()?,
            size: c.next::<Bits64>()?.0,
            profile: c.next()?,
        })
    }
}

impl Record for NewEntry {
    const KEY: &'static [&'static str] = &["map", "path", "added_seq"];

    type Values<'a> = (
        i64,
        &'a str,
        i64,
        i64,
        bool,
        Option<Hash32>,
        Bits64,
        Option<i64>,
        i64,
    );

    fn values(&self) -> Self::Values<'_> {
        (
            self.map,
            &self.path,
            self.added,
            CURRENT,
            self.content.is_none(),
            self.content,
            Bits64(self.size),
            self.profile,
            self.state(),
        )
    }
}

/// One stored revision of a workspace, resolved for reading: its overlay map, its base map
/// if any, and the totals fixed when it was published.
#[derive(Clone, Copy, Debug)]
pub(crate) struct View {
    pub overlay: i64,
    pub seq: i64,
    pub base: Option<i64>,
    pub files: u64,
    pub overlay_len: u32,
}

impl Shape for View {
    const TABLE: &'static str = "revisions";
    const COLUMNS: &'static [&'static str] = &["map", "sequence", "base", "files", "overlay_len"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            overlay: c.next()?,
            seq: c.next()?,
            base: c.next()?,
            files: c.next::<Bits64>()?.0,
            overlay_len: c.next()?,
        })
    }
}

const VIEW: &str = "SELECT r.map, r.sequence, r.base, r.files, r.overlay_len \
     FROM maps AS m JOIN revisions AS r ON r.map = m.id \
     WHERE m.workspace = ?1 AND r.sequence = ?2";
/// The newest version of a path added at or before `?3`; the only one that can hold `?3`.
static NEWEST_AT: LazyLock<String> = LazyLock::new(|| {
    select::<EntryRow>(
        "WHERE map = ?1 AND path = ?2 AND added_seq <= ?3 ORDER BY added_seq DESC LIMIT 1",
    )
});
static BASE_ENTRY: LazyLock<String> =
    LazyLock::new(|| select::<EntryRow>("WHERE map = ?1 AND path = ?2 AND added_seq = 0"));
static BASE_RANGE: LazyLock<String> = LazyLock::new(|| {
    select::<EntryRow>("WHERE map = ?1 AND path >= ?2 AND path < ?3 ORDER BY path")
});
/// The terms `state <> 1 AND profile IS NOT NULL` are the partial index's own, so the planner
/// can prove it applies.
static BASE_GAPS: LazyLock<String> = LazyLock::new(|| {
    select::<EntryRow>(
        "WHERE map = ?1 AND path >= ?2 AND path < ?3 AND state <> 1 AND profile IS NOT NULL \
         ORDER BY path",
    )
});
static OVERLAY_AT: LazyLock<String> = LazyLock::new(|| {
    select::<EntryRow>(
        "WHERE map = ?1 AND path >= ?2 AND path < ?3 \
         AND added_seq <= ?4 AND removed_seq > ?4 ORDER BY path",
    )
});

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("view", VIEW.to_owned()),
        ("entry_newest_at", NEWEST_AT.clone()),
        ("entry_base", BASE_ENTRY.clone()),
        ("entries_base_range", BASE_RANGE.clone()),
        ("entries_base_gaps", BASE_GAPS.clone()),
        ("entries_overlay_at", OVERLAY_AT.clone()),
    ]
}

/// The newest entry of `path` in `map` added at or before `at`, whether or not it still
/// holds `at`.
pub(crate) fn newest_at(
    conn: &Connection,
    map: i64,
    path: &str,
    at: i64,
) -> StoreResult<Option<EntryRow>> {
    query_one(conn, &NEWEST_AT, (map, path, at))
}

/// The entry of `path` in the base `map`.
pub(crate) fn base_entry(conn: &Connection, map: i64, path: &str) -> StoreResult<Option<EntryRow>> {
    query_one(conn, &BASE_ENTRY, (map, path))
}

/// Resolves a revision. One that is not stored, including one of a workspace that has no
/// revisions, is [`StoreError::Constraint`].
pub(crate) fn view(conn: &Connection, revision: WorkspaceRevision) -> StoreResult<View> {
    let seq = sequence(revision.sequence)?;
    query_one(conn, VIEW, (Id::from(revision.workspace_id), seq))?.ok_or_else(|| {
        StoreError::Constraint(format!(
            "revision {} of workspace {:032x} is not stored",
            revision.sequence, revision.workspace_id.0
        ))
    })
}

impl View {
    /// The overlay's entry for `path` at this revision, a tombstone included.
    pub fn overlay_entry(&self, conn: &Connection, path: &str) -> StoreResult<Option<EntryRow>> {
        if self.overlay_len == 0 {
            return Ok(None);
        }
        Ok(newest_at(conn, self.overlay, path, self.seq)?.filter(|e| e.holds(self.seq)))
    }

    /// The view's entry for `path`: the overlay's if it holds one (a tombstone is no file),
    /// else the base's.
    pub fn entry(&self, conn: &Connection, path: &str) -> StoreResult<Option<EntryRow>> {
        if let Some(entry) = self.overlay_entry(conn, path)? {
            return Ok((!entry.is_tombstone()).then_some(entry));
        }
        match self.base {
            Some(base) => base_entry(conn, base, path),
            None => Ok(None),
        }
    }
}

/// A half-open range of paths, `[lo, hi)`, as bound to the stream statements.
pub(crate) struct PathRange {
    pub lo: String,
    pub hi: Below,
}

/// The paths after `after` (exclusive) beneath the directory `under`. The smallest path
/// after `p` is `p` followed by NUL, so an exclusive start becomes an inclusive one and one
/// `path >= ?` serves both; a directory `d` is `[d/, d0)`, `0` being the character after `/`.
pub(crate) fn path_range(
    under: Option<&WorkspacePath>,
    after: Option<&WorkspacePath>,
) -> PathRange {
    let (mut lo, hi) = match under {
        Some(dir) => (
            format!("{}/", dir.as_str()),
            Below(Some(format!("{}0", dir.as_str()))),
        ),
        None => (String::new(), Below(None)),
    };
    if let Some(after) = after {
        let start = format!("{}\0", after.as_str());
        if start > lo {
            lo = start;
        }
    }
    PathRange { lo, hi }
}

/// The statements of the two path-ordered streams of a view: the base's, and the overlay's
/// at the view's revision. A caller prepares them, then opens [`Streams`] over them.
pub(crate) struct StreamStatements<'c> {
    base: rusqlite::CachedStatement<'c>,
    overlay: rusqlite::CachedStatement<'c>,
}

/// Which base list a merge reads: every file, or only the gaps.
#[derive(Clone, Copy)]
pub(crate) enum BaseList {
    Files,
    Gaps,
}

impl<'c> StreamStatements<'c> {
    pub fn prepare(conn: &'c Connection, list: BaseList) -> StoreResult<Self> {
        use crate::error::SqlResultExt;
        let base = match list {
            BaseList::Files => &*BASE_RANGE,
            BaseList::Gaps => &*BASE_GAPS,
        };
        Ok(Self {
            base: conn.prepare_cached(base).store()?,
            overlay: conn.prepare_cached(&OVERLAY_AT).store()?,
        })
    }

    /// Opens both streams over `range`. A view without a base has an empty base stream.
    pub fn open<'s>(
        &'s mut self,
        view: &View,
        range: &PathRange,
    ) -> StoreResult<(Lazy<'s, EntryRow>, Lazy<'s, EntryRow>)> {
        let base = match view.base {
            Some(map) => open(&mut self.base, (map, &range.lo, &range.hi))?,
            None => Lazy::empty(),
        };
        let overlay = open(
            &mut self.overlay,
            (view.overlay, &range.lo, &range.hi, view.seq),
        )?;
        Ok((base, overlay))
    }
}

fn open<'s>(
    statement: &'s mut Statement<'_>,
    params: impl rusqlite::Params,
) -> StoreResult<Lazy<'s, EntryRow>> {
    Lazy::open(statement, params)
}

/// What a merge step yields.
pub(crate) enum Merged {
    /// A base row whose path the overlay does not hold.
    Base(EntryRow),
    /// An overlay row, which replaces the base row of the same path if there is one.
    Overlay(EntryRow),
}

/// Merges a base stream and an overlay stream by path, the overlay winning on an equal
/// path, until `emit` returns `false` or both end. Each stream is read only as far as the
/// merge has consumed it, plus one row.
pub(crate) fn merge(
    base: &mut Lazy<'_, EntryRow>,
    overlay: &mut Lazy<'_, EntryRow>,
    mut emit: impl FnMut(Merged) -> StoreResult<bool>,
) -> StoreResult<()> {
    loop {
        let order = match (base.peek()?, overlay.peek()?) {
            (None, None) => return Ok(()),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(b), Some(o)) => b.path.cmp(&o.path),
        };
        let step = match order {
            std::cmp::Ordering::Less => Merged::Base(take(base)?),
            std::cmp::Ordering::Equal => {
                take(base)?;
                Merged::Overlay(take(overlay)?)
            }
            std::cmp::Ordering::Greater => Merged::Overlay(take(overlay)?),
        };
        if !emit(step)? {
            return Ok(());
        }
    }
}

fn take(stream: &mut Lazy<'_, EntryRow>) -> StoreResult<EntryRow> {
    stream
        .take()?
        .ok_or_else(|| StoreError::Internal("a peeked row was gone".into()))
}
