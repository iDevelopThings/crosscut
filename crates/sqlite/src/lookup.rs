//! Name lookups over one revision: two postings streams, the base map's and the workspace
//! overlay's, each one range seek on the postings primary key joined to `entries` by ID and
//! to `profiles`, read lazily in key order and merged.
//!
//! **Order and cursor.** Candidates are totally ordered by (key, name, stream with the base
//! first, file, index), where the key is the fold of a definition's name and a reference's
//! name itself, which both streams deliver without a sort; the hits of one fold come out
//! grouped by exact name. An exact lookup reads one (key, name) of the primary key, so it
//! never reads a name that differs only by case; a prefix lookup reads the fold range. A
//! [`HitCursor`] is the position of the last candidate examined. Continuing from (key,
//! name) `K`: after a base candidate the base resumes after it and the overlay at the start
//! of `K`; after an overlay candidate the base resumes after `K` entirely and the overlay
//! after it. The cursor also carries the list it belongs to and the revision, and is
//! refused for any other.
//!
//! **Cost.** Every candidate read counts as examined, whether kept or not: a base
//! candidate the overlay replaces (one probe of `(map, path, added_seq)`, skipped when the
//! revision's overlay is empty), an overlay candidate the revision does not hold, and one
//! that `kinds` or `under` rejects. A call stops at `limit` hits or
//! [`PAGE_LIMIT`] candidates examined.
//!
//! | Operation | Index |
//! |---|---|
//! | `definitions` Exact, `definitions_named` | `defs` primary key (map, fold, name, file, idx): equal on map, fold and name, range on (file, idx) from the cursor; `entries` and `profiles` primary keys |
//! | `definitions` Prefix | `defs` primary key, range on (fold, name, file, idx) from the cursor, below the fold's upper bound |
//! | `references_to` | `refs` primary key (map, name, file, idx), likewise; `defs_by_file` for each hit's enclosing definition |
//!
//! `file_facts`, `counts` and `gaps` are in [`crate::coverage`].

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use crosscut_contracts::graph::{DefinitionFact, EdgeKind, FileFacts, ReferenceFact, SymbolKind};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::FileEntry;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, DefinitionHit, GapFile, HitCursor, HitPage, IndexCounts, NameMatch, PAGE_LIMIT,
    ReferenceHit, StoreError, StoreResult, SymbolIndex,
};
use rusqlite::{Connection, ToSql};

use crate::SqliteStore;
use crate::codec::{Below, Containers, Hash32, RelativePath};
use crate::db::page_limit;
use crate::entries::{View, view};
use crate::error::SqlResultExt;
use crate::hit_cursor::{Call, Position, Stream, decode_cursor, encode_cursor};
use crate::postings::fold;
use crate::rows::{Columns, Lazy, Shape, query_one, select};

/// The columns every posting row a lookup reads starts with: its position, and what a hit
/// needs from its entry and profile.
pub(crate) struct Head {
    /// The name key: the fold for a definition, the name for a reference.
    key: String,
    /// The exact name, which orders the candidates of one fold.
    name: String,
    file: i64,
    idx: i64,
    path: WorkspacePath,
    added: i64,
    removed: i64,
    content: Hash32,
    language: String,
}

impl Head {
    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            key: c.next()?,
            name: c.next()?,
            file: c.next()?,
            idx: c.next()?,
            path: c.next::<RelativePath>()?.0,
            added: c.next()?,
            removed: c.next()?,
            content: c.next()?,
            language: c.next()?,
        })
    }
}

/// A posting row with its [`Head`].
pub(crate) trait Posting: Shape {
    fn head(&self) -> &Head;
}

/// A definition posting. Its table is the join every lookup reads from; `CROSS JOIN` fixes
/// the order, so the postings range drives and each row finds its entry and profile by
/// primary key.
struct DefRow {
    head: Head,
    definition: DefinitionFact,
    containers: Containers,
}

impl Shape for DefRow {
    const TABLE: &'static str = "defs AS x CROSS JOIN entries AS e CROSS JOIN profiles AS p";
    const COLUMNS: &'static [&'static str] = &[
        "x.fold",
        "x.name",
        "x.file",
        "x.idx",
        "e.path",
        "e.added_seq",
        "e.removed_seq",
        "e.content",
        "p.language",
        "x.name",
        "x.kind",
        "x.name_start",
        "x.name_end",
        "x.body_start",
        "x.body_end",
        "x.name_line",
        "x.body_first_line",
        "x.body_last_line",
        "x.container",
        "x.signature",
        "x.containers",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            head: Head::decode(c)?,
            definition: DefinitionFact::decode(c)?,
            containers: c.next()?,
        })
    }
}

impl Posting for DefRow {
    fn head(&self) -> &Head {
        &self.head
    }
}

struct RefRow {
    head: Head,
    reference: ReferenceFact,
}

impl Shape for RefRow {
    const TABLE: &'static str = "refs AS x CROSS JOIN entries AS e CROSS JOIN profiles AS p";
    const COLUMNS: &'static [&'static str] = &[
        "x.name",
        "x.name",
        "x.file",
        "x.idx",
        "e.path",
        "e.added_seq",
        "e.removed_seq",
        "e.content",
        "p.language",
        "x.name",
        "x.kind",
        "x.range_start",
        "x.range_end",
        "x.line",
        "x.enclosing",
        "x.reach",
        "x.site",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            head: Head::decode(c)?,
            reference: ReferenceFact::decode(c)?,
        })
    }
}

impl Posting for RefRow {
    fn head(&self) -> &Head {
        &self.head
    }
}

/// The two stream statements of one seek of a postings table: map `?1`, the `equal`
/// columns bound in order from `?2`, the row-value position of `ordered` after the next
/// parameters, exclusive, and when `below` names a column, that column below the last
/// parameter; in `ordered` order. The base and overlay statements are the same seek; the
/// overlay's carries a comment so its text differs, since both are open at once and a
/// statement cache hands each text to one borrower at a time.
fn streams<R: Shape>(equal: &[&str], ordered: &[&str], below: Option<&str>) -> [String; 2] {
    let mut n = 1;
    let mut param = || {
        n += 1;
        format!("?{n}")
    };
    let mut tail = String::from("WHERE e.id = x.file AND p.id = e.profile AND x.map = ?1");
    for column in equal {
        tail += &format!(" AND x.{column} = {}", param());
    }
    let columns: Vec<String> = ordered.iter().map(|c| format!("x.{c}")).collect();
    let positions: Vec<String> = ordered.iter().map(|_| param()).collect();
    tail += &format!(" AND ({}) > ({})", columns.join(", "), positions.join(", "));
    if let Some(column) = below {
        tail += &format!(" AND x.{column} < {}", param());
    }
    tail += &format!(" ORDER BY {}", columns.join(", "));
    let base = select::<R>(&tail);
    let overlay = format!("{base} /* overlay stream */");
    [base, overlay]
}

/// Definitions named exactly: equal on fold and name, so no case variant is read.
static DEF_EXACT: LazyLock<[String; 2]> =
    LazyLock::new(|| streams::<DefRow>(&["fold", "name"], &["file", "idx"], None));
/// Definitions by a prefix of the fold: the fold range, in (fold, name, file, idx) order.
static DEF_PREFIX: LazyLock<[String; 2]> =
    LazyLock::new(|| streams::<DefRow>(&[], &["fold", "name", "file", "idx"], Some("fold")));
static REF_EXACT: LazyLock<[String; 2]> =
    LazyLock::new(|| streams::<RefRow>(&["name"], &["file", "idx"], None));
static ENCLOSING: LazyLock<String> =
    LazyLock::new(|| select::<DefinitionFact>("WHERE file = ?1 AND idx = ?2"));

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("defs_exact_base_stream", DEF_EXACT[0].clone()),
        ("defs_exact_overlay_stream", DEF_EXACT[1].clone()),
        ("defs_prefix_base_stream", DEF_PREFIX[0].clone()),
        ("defs_prefix_overlay_stream", DEF_PREFIX[1].clone()),
        ("refs_base_stream", REF_EXACT[0].clone()),
        ("refs_overlay_stream", REF_EXACT[1].clone()),
        ("enclosing_definition", ENCLOSING.clone()),
        ("base_names", BASE_NAMES.to_owned()),
        ("overlay_names", OVERLAY_NAMES.to_owned()),
    ]
}

/// The candidates a lookup reads and the statements that read them.
struct Seek {
    statements: &'static [String; 2],
    /// The (key, name) the candidates start at.
    lo: (String, String),
    bind: Bind,
}

/// How a seek's statements take a resume position.
enum Bind {
    /// One (key, name): these values, then the (file, idx) after which to resume.
    Exact(Vec<String>),
    /// The (key, name, file, idx) after which to resume, below the key `hi`.
    Prefix(Below),
}

impl Seek {
    /// Definitions named exactly `name`: one (fold, name) of the primary key.
    fn definitions_named(name: &str) -> Self {
        let key = fold(name);
        Self {
            statements: &DEF_EXACT,
            lo: (key.clone(), name.to_owned()),
            bind: Bind::Exact(vec![key, name.to_owned()]),
        }
    }

    /// Every definition whose fold starts with the fold of `prefix`; the empty prefix is
    /// every definition.
    fn definitions_prefixed(prefix: &str) -> Self {
        let key = fold(prefix);
        Self {
            statements: &DEF_PREFIX,
            bind: Bind::Prefix(Below(upper_bound(&key))),
            lo: (key, String::new()),
        }
    }

    fn references_named(name: &str) -> Self {
        Self {
            statements: &REF_EXACT,
            lo: (name.to_owned(), name.to_owned()),
            bind: Bind::Exact(vec![name.to_owned()]),
        }
    }

    /// The parameters after the map that resume a stream after `from`, or `None` when
    /// `from` is past everything the seek reads.
    fn params<'a>(&'a self, from: &'a Position) -> Option<Vec<&'a dyn ToSql>> {
        match &self.bind {
            Bind::Exact(values) => {
                if (&from.key, &from.name) != (&self.lo.0, &self.lo.1) {
                    return None;
                }
                let mut params: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
                params.push(&from.file);
                params.push(&from.idx);
                Some(params)
            }
            Bind::Prefix(hi) => Some(vec![&from.key, &from.name, &from.file, &from.idx, hi]),
        }
    }
}

/// The smallest string above every string that starts with `prefix`: `prefix` with its last
/// character raised by one, dropping trailing characters that are already the maximum, so
/// UTF-8 byte order (which is code-point order) puts exactly the prefixed strings below
/// it. `None` when there is none, for the empty prefix or one of maximum characters only.
pub(crate) fn upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = (u32::from(last) + 1..=u32::from(char::MAX)).find_map(char::from_u32);
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// What one lookup found.
pub(crate) struct Found<R> {
    rows: Vec<R>,
    next: Option<HitCursor>,
    /// Candidates read, kept or not.
    pub examined: usize,
}

/// One lookup's parameters, besides the statements and the filter.
struct Lookup<'a> {
    view: View,
    revision: WorkspaceRevision,
    /// Who the call is, which its cursors carry.
    call: Call,
    seek: Seek,
    after: Option<&'a HitCursor>,
    limit: usize,
    max_examined: usize,
}

/// The candidate loop every lookup shares: opens both streams at their resume positions,
/// merges them in the total order, drops what the revision does not hold, keeps what
/// `keep` accepts, and stops at `limit` rows kept or `max_examined` candidates read.
fn candidates<R: Posting>(
    conn: &Connection,
    lookup: &Lookup<'_>,
    mut keep: impl FnMut(&R) -> bool,
) -> StoreResult<Found<R>> {
    let view = lookup.view;
    let resume = lookup
        .after
        .map(|cursor| decode_cursor(cursor, &lookup.call, lookup.revision))
        .transpose()?;
    let seek = &lookup.seek;
    // Where each stream resumes: after the cursor's own candidate in its own stream; at the
    // start of the cursor's (key, name) in the overlay after a base candidate; past the
    // whole (key, name) in the base after an overlay candidate.
    let start = |stream: Stream| -> Position {
        let lo = Position {
            key: seek.lo.0.clone(),
            name: seek.lo.1.clone(),
            stream,
            file: i64::MIN,
            idx: i64::MIN,
        };
        let Some(at) = &resume else {
            return lo;
        };
        if (&at.key, &at.name) < (&lo.key, &lo.name) {
            return lo;
        }
        let (file, idx) = match (at.stream, stream) {
            (Stream::Base, Stream::Base) | (Stream::Overlay, Stream::Overlay) => (at.file, at.idx),
            (Stream::Base, Stream::Overlay) => (i64::MIN, i64::MIN),
            (Stream::Overlay, Stream::Base) => (i64::MAX, i64::MAX),
        };
        Position {
            key: at.key.clone(),
            name: at.name.clone(),
            stream,
            file,
            idx,
        }
    };
    let open = |statement, map: i64, stream: Stream| -> StoreResult<Lazy<'_, R>> {
        let from = start(stream);
        match seek.params(&from) {
            Some(rest) => {
                let params = std::iter::once(&map as &dyn ToSql).chain(rest);
                Lazy::open(statement, rusqlite::params_from_iter(params))
            }
            None => Ok(Lazy::empty()),
        }
    };
    let mut base_statement = conn.prepare_cached(&seek.statements[0]).store()?;
    let mut overlay_statement = conn.prepare_cached(&seek.statements[1]).store()?;
    let mut base = match view.base {
        Some(map) => open(&mut base_statement, map, Stream::Base)?,
        None => Lazy::empty(),
    };
    let mut overlay = open(&mut overlay_statement, view.overlay, Stream::Overlay)?;
    // Whether the overlay replaces a base file, by entry ID, so a file with many candidates
    // is probed once.
    let mut shadowed: HashMap<i64, bool> = HashMap::new();
    let mut rows = Vec::new();
    let mut examined = 0;
    let mut last: Option<Position> = None;
    while rows.len() < lookup.limit && examined < lookup.max_examined {
        let stream = match (base.peek()?, overlay.peek()?) {
            (None, None) => break,
            (Some(_), None) => Stream::Base,
            (None, Some(_)) => Stream::Overlay,
            (Some(b), Some(o))
                if (&b.head().key, &b.head().name) <= (&o.head().key, &o.head().name) =>
            {
                Stream::Base
            }
            (Some(_), Some(_)) => Stream::Overlay,
        };
        let taken = match stream {
            Stream::Base => base.take()?,
            Stream::Overlay => overlay.take()?,
        };
        let row = taken.ok_or_else(|| StoreError::Internal("a peeked row was gone".into()))?;
        examined += 1;
        let head = row.head();
        last = Some(Position {
            key: head.key.clone(),
            name: head.name.clone(),
            stream,
            file: head.file,
            idx: head.idx,
        });
        let held = match stream {
            Stream::Base => match shadowed.get(&head.file) {
                Some(hidden) => !hidden,
                None => {
                    let hidden = view.overlay_entry(conn, head.path.as_str())?.is_some();
                    shadowed.insert(head.file, hidden);
                    !hidden
                }
            },
            Stream::Overlay => head.added <= view.seq && view.seq < head.removed,
        };
        if held && keep(&row) {
            rows.push(row);
        }
    }
    let exhausted = base.peek()?.is_none() && overlay.peek()?.is_none();
    let next = if exhausted {
        None
    } else {
        match last {
            Some(at) => Some(encode_cursor(&lookup.call, lookup.revision, &at)),
            None => lookup.after.cloned(),
        }
    };
    Ok(Found {
        rows,
        next,
        examined,
    })
}

fn beneath(path: &WorkspacePath, under: Option<&WorkspacePath>) -> bool {
    under.is_none_or(|dir| {
        path.as_str()
            .strip_prefix(dir.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn definition_hit(row: DefRow) -> StoreResult<DefinitionHit> {
    Ok(DefinitionHit {
        path: row.head.path,
        content: row.head.content.into(),
        language: LanguageId(row.head.language),
        index: index(row.head.idx)?,
        definition: row.definition,
        containers: row.containers.0,
    })
}

fn index(idx: i64) -> StoreResult<u32> {
    u32::try_from(idx).map_err(|_| StoreError::Corrupt(format!("posting index {idx}")))
}

fn reference_hit(conn: &Connection, row: RefRow) -> StoreResult<ReferenceHit> {
    let enclosing = match row.reference.enclosing {
        Some(at) => Some(
            query_one::<DefinitionFact>(conn, &ENCLOSING, (row.head.file, at))?.ok_or_else(
                || {
                    StoreError::Corrupt(format!(
                        "definition {at} of entry {} is missing",
                        row.head.file
                    ))
                },
            )?,
        ),
        None => None,
    };
    Ok(ReferenceHit {
        path: row.head.path,
        content: row.head.content.into(),
        language: LanguageId(row.head.language),
        index: index(row.head.idx)?,
        reference: row.reference,
        enclosing,
    })
}

/// A caller's hit limit, clamped to `1..=PAGE_LIMIT`: a page of zero hits could never
/// advance.
fn hit_limit(limit: u32) -> usize {
    usize::try_from(page_limit(limit)).unwrap_or(1).max(1)
}

const ALL: usize = PAGE_LIMIT as usize;

/// A base's distinct definition names after `(?2, ?3)`, in key order: one range of the
/// `base_names` primary key.
const BASE_NAMES: &str = "SELECT fold, name FROM base_names \
     WHERE map = ?1 AND (fold, name) > (?2, ?3) ORDER BY fold, name LIMIT ?4";
/// An overlay's: one range of the `defs` primary key, whose order makes `DISTINCT` a
/// comparison with the row before. An overlay holds at most a batch of current files.
const OVERLAY_NAMES: &str = "SELECT DISTINCT fold, name FROM defs \
     WHERE map = ?1 AND (fold, name) > (?2, ?3) ORDER BY fold, name LIMIT ?4";

/// [`SymbolIndex::definition_names`]: each map's next names, merged by key without
/// duplicates.
fn definition_names(
    conn: &Connection,
    revision: WorkspaceRevision,
    after: Option<&str>,
    limit: u32,
) -> StoreResult<Vec<String>> {
    let view = view(conn, revision)?;
    let limit = page_limit(limit).max(1);
    let (fold_after, name_after) = match after {
        Some(name) => (fold(name), name.to_owned()),
        None => (String::new(), String::new()),
    };
    let mut keys: Vec<(String, String)> = Vec::new();
    let maps = [
        view.base.map(|base| (base, BASE_NAMES)),
        (view.overlay_len > 0).then_some((view.overlay, OVERLAY_NAMES)),
    ];
    for (map, names) in maps.into_iter().flatten() {
        let mut statement = conn.prepare_cached(names).store()?;
        let rows = statement
            .query_map((map, &fold_after, &name_after, limit), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .store()?;
        for row in rows {
            keys.push(row.store()?);
        }
    }
    keys.sort_unstable();
    keys.dedup();
    keys.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(keys.into_iter().map(|(_, name)| name).collect())
}

impl SqliteStore {
    /// [`SymbolIndex::definitions`], and how many candidates it examined. Public so the
    /// daemon's tests can show that a lookup examines only its own view's candidates.
    #[allow(clippy::too_many_arguments)]
    pub fn find_definitions(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<(HitPage<DefinitionHit>, usize)> {
        let seek = match name {
            NameMatch::Exact(name) => Seek::definitions_named(name),
            NameMatch::Prefix(prefix) => Seek::definitions_prefixed(prefix),
        };
        let found = self.db.read(cx, |conn| {
            let lookup = Lookup {
                view: view(conn, revision)?,
                revision,
                call: Call::definitions(name, kinds, under),
                seek,
                after,
                limit: hit_limit(limit),
                max_examined: ALL,
            };
            candidates::<DefRow>(conn, &lookup, |row| {
                let d = &row.definition;
                (kinds.is_empty() || kinds.contains(&d.kind)) && beneath(&row.head.path, under)
            })
        })?;
        let hits = found
            .rows
            .into_iter()
            .map(definition_hit)
            .collect::<StoreResult<_>>()?;
        Ok((
            HitPage {
                hits,
                next: found.next,
            },
            found.examined,
        ))
    }

    /// [`SymbolIndex::definitions_named`], and how many candidates each name examined.
    pub(crate) fn find_definitions_named(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        names: &[String],
        limit_each: u32,
    ) -> StoreResult<Vec<(Vec<DefinitionHit>, usize)>> {
        if names.len() > PAGE_LIMIT as usize {
            return Err(StoreError::BatchTooLarge { items: names.len() });
        }
        let each = usize::try_from(limit_each).unwrap_or(usize::MAX);
        let rows = names.len().saturating_mul(each);
        if rows > BATCH_LIMIT {
            return Err(StoreError::BatchTooLarge { items: rows });
        }
        let found = self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            names
                .iter()
                .map(|name| {
                    if each == 0 {
                        return Ok(Found {
                            rows: Vec::new(),
                            next: None,
                            examined: 0,
                        });
                    }
                    let lookup = Lookup {
                        view,
                        revision,
                        // Its cursors never reach the caller.
                        call: Call::definitions(&NameMatch::Exact(name.clone()), &[], None),
                        seek: Seek::definitions_named(name),
                        after: None,
                        limit: each,
                        max_examined: each * 4,
                    };
                    candidates::<DefRow>(conn, &lookup, |_| true)
                })
                .collect::<StoreResult<Vec<_>>>()
        })?;
        found
            .into_iter()
            .map(|found| {
                let hits = found
                    .rows
                    .into_iter()
                    .map(definition_hit)
                    .collect::<StoreResult<_>>()?;
                Ok((hits, found.examined))
            })
            .collect()
    }

    /// [`SymbolIndex::references_to`], and how many candidates it examined. Public for
    /// the same tests as [`SqliteStore::find_definitions`].
    pub fn find_references(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &str,
        kinds: &[EdgeKind],
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<(HitPage<ReferenceHit>, usize)> {
        self.db.read(cx, |conn| {
            let lookup = Lookup {
                view: view(conn, revision)?,
                revision,
                call: Call::references(name, kinds),
                seek: Seek::references_named(name),
                after,
                limit: hit_limit(limit),
                max_examined: ALL,
            };
            let found = candidates::<RefRow>(conn, &lookup, |row| {
                kinds.is_empty() || kinds.contains(&row.reference.kind)
            })?;
            let hits = found
                .rows
                .into_iter()
                .map(|row| reference_hit(conn, row))
                .collect::<StoreResult<_>>()?;
            Ok((
                HitPage {
                    hits,
                    next: found.next,
                },
                found.examined,
            ))
        })
    }
}

impl SymbolIndex for SqliteStore {
    fn definitions(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<DefinitionHit>> {
        self.find_definitions(cx, revision, name, kinds, under, after, limit)
            .map(|(page, _)| page)
    }

    fn definitions_named(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        names: &[String],
        limit_each: u32,
    ) -> StoreResult<Vec<Vec<DefinitionHit>>> {
        let found = self.find_definitions_named(cx, revision, names, limit_each)?;
        Ok(found.into_iter().map(|(hits, _)| hits).collect())
    }

    fn definition_names(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<String>> {
        self.db
            .read(cx, |conn| definition_names(conn, revision, after, limit))
    }

    fn references_to(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &str,
        kinds: &[EdgeKind],
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<ReferenceHit>> {
        self.find_references(cx, revision, name, kinds, after, limit)
            .map(|(page, _)| page)
    }

    fn file_facts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>> {
        self.view_file_facts(cx, revision, path)
    }

    fn counts(&self, cx: &RequestContext, revision: WorkspaceRevision) -> StoreResult<IndexCounts> {
        self.view_counts(cx, revision)
    }

    fn gaps(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<GapFile>> {
        self.view_gaps(cx, revision, under, after, limit)
    }
}
