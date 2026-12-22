//! Name postings: the `defs` and `refs` rows derived from the facts of a posted entry, how
//! [`ViewStore::index_names`](crosscut_contracts::store::ViewStore::index_names) writes them
//! and how an entry's postings are deleted with it.
//!
//! A posting row is a definition or reference of the entry's facts, keyed by
//! `(map, name, file, idx)`, so the facts alone say which rows an entry has: deleting them
//! decodes the facts and deletes each row by its primary key, and needs no index by file.
//!
//! | Operation | Index |
//! |---|---|
//! | `index_names`: the page of unposted entries | `entries_unposted` (map, id) range |
//! | `index_names`: each entry's facts | `facts` `UNIQUE (content, profile)`, then primary key |
//! | `index_names`: each posting | `defs` / `refs` primary key |
//! | [`delete_entries`] | `facts` as above; `defs` / `refs` and `entries` primary keys |

use std::sync::LazyLock;

use crosscut_contracts::graph::{DefinitionFact, EdgeKind, FileFacts, Reach, ReferenceFact};
use crosscut_contracts::source::{ByteRange, LineSpan};
use crosscut_contracts::store::{
    IndexCursor, IndexProgress, IndexTarget, PAGE_LIMIT, POSTING_ROW_BATCH, StoreError, StoreResult,
};
use rusqlite::types::FromSqlError;
use rusqlite::{Connection, Transaction};

use crate::codec::{Code, Containers, Hash32, SymbolCode};
use crate::error::Undecodable;
use crate::fact_body::{decode_signature, decode_site, encode_signature, encode_site};
use crate::facts::{fact_body, fact_meta};
use crate::rows::{self, Columns, Record, Shape, execute, insert, query_many, select};
use crate::schema::state;
use crate::views::{overlay_of, usable_base};

/// The stored name key of a definition: its name lower-cased by Rust's full Unicode
/// mapping, never by SQL's ASCII-only `lower`, one character at a time. Lower-casing a
/// whole string is context-sensitive (a final capital sigma becomes `ς`, elsewhere `σ`),
/// so the fold of a prefix would not be a prefix of the fold of a longer name; per
/// character, `fold(a + b) == fold(a) + fold(b)`.
pub(crate) fn fold(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

/// A posting's encoded facts, `NULL` being the default.
fn posted<T: Default>(
    stored: Option<Vec<u8>>,
    decode: fn(&[u8]) -> StoreResult<T>,
) -> rusqlite::Result<T> {
    stored.map_or(Ok(T::default()), |bytes| {
        decode(&bytes).map_err(|error| {
            FromSqlError::Other(Box::new(Undecodable(format!("{error:?}")))).into()
        })
    })
}

impl Shape for DefinitionFact {
    const TABLE: &'static str = "defs";
    const COLUMNS: &'static [&'static str] = &[
        "name",
        "kind",
        "name_start",
        "name_end",
        "body_start",
        "body_end",
        "name_line",
        "body_first_line",
        "body_last_line",
        "container",
        "signature",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            name: c.next()?,
            kind: c.next::<SymbolCode>()?.0,
            name_range: ByteRange {
                start: c.next()?,
                end: c.next()?,
            },
            body_range: ByteRange {
                start: c.next()?,
                end: c.next()?,
            },
            name_line: c.next()?,
            body_lines: LineSpan {
                first: c.next()?,
                last: c.next()?,
            },
            container: c.next()?,
            signature: posted(c.next()?, decode_signature)?,
        })
    }
}

impl Shape for ReferenceFact {
    const TABLE: &'static str = "refs";
    const COLUMNS: &'static [&'static str] = &[
        "name",
        "kind",
        "range_start",
        "range_end",
        "line",
        "enclosing",
        "reach",
        "site",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            name: c.next()?,
            kind: c.next::<Code<EdgeKind>>()?.0,
            range: ByteRange {
                start: c.next()?,
                end: c.next()?,
            },
            line: c.next()?,
            enclosing: c.next()?,
            reach: c.next::<Code<Reach>>()?.0,
            site: posted(c.next()?, decode_site)?,
        })
    }
}

/// One `defs` row: definition `idx` of entry `file` of `map`.
struct DefPosting {
    map: i64,
    file: i64,
    idx: u32,
    definition: DefinitionFact,
    containers: Containers,
}

impl Shape for DefPosting {
    const TABLE: &'static str = "defs";
    const COLUMNS: &'static [&'static str] = &[
        "map",
        "fold",
        "file",
        "idx",
        "name",
        "kind",
        "name_start",
        "name_end",
        "body_start",
        "body_end",
        "name_line",
        "body_first_line",
        "body_last_line",
        "container",
        "signature",
        "containers",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        let map = c.next()?;
        c.skip(); // fold is derived from the name.
        Ok(Self {
            map,
            file: c.next()?,
            idx: c.next()?,
            definition: DefinitionFact::decode(c)?,
            containers: c.next()?,
        })
    }
}

impl Record for DefPosting {
    const KEY: &'static [&'static str] = &["map", "fold", "name", "file", "idx"];

    type Values<'a> = (
        i64,
        String,
        i64,
        u32,
        &'a str,
        SymbolCode,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        Option<u32>,
        Option<Vec<u8>>,
        &'a Containers,
    );

    fn values(&self) -> Self::Values<'_> {
        let d = &self.definition;
        (
            self.map,
            fold(&d.name),
            self.file,
            self.idx,
            &d.name,
            SymbolCode(d.kind.clone()),
            d.name_range.start,
            d.name_range.end,
            d.body_range.start,
            d.body_range.end,
            d.name_line,
            d.body_lines.first,
            d.body_lines.last,
            d.container,
            encode_signature(&d.signature),
            &self.containers,
        )
    }
}

/// One `refs` row: reference `idx` of entry `file` of `map`.
struct RefPosting {
    map: i64,
    file: i64,
    idx: u32,
    reference: ReferenceFact,
}

impl Shape for RefPosting {
    const TABLE: &'static str = "refs";
    const COLUMNS: &'static [&'static str] = &[
        "map",
        "name",
        "file",
        "idx",
        "kind",
        "range_start",
        "range_end",
        "line",
        "enclosing",
        "reach",
        "site",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        let map = c.next()?;
        let name = c.next()?;
        Ok(Self {
            map,
            file: c.next()?,
            idx: c.next()?,
            reference: ReferenceFact {
                name,
                kind: c.next::<Code<EdgeKind>>()?.0,
                range: ByteRange {
                    start: c.next()?,
                    end: c.next()?,
                },
                line: c.next()?,
                enclosing: c.next()?,
                reach: c.next::<Code<Reach>>()?.0,
                site: posted(c.next()?, decode_site)?,
            },
        })
    }
}

impl Record for RefPosting {
    const KEY: &'static [&'static str] = &["map", "name", "file", "idx"];

    type Values<'a> = (
        i64,
        &'a str,
        i64,
        u32,
        Code<EdgeKind>,
        u32,
        u32,
        u32,
        Option<u32>,
        Code<Reach>,
        Option<Vec<u8>>,
    );

    fn values(&self) -> Self::Values<'_> {
        let r = &self.reference;
        (
            self.map,
            &r.name,
            self.file,
            self.idx,
            Code(r.kind),
            r.range.start,
            r.range.end,
            r.line,
            r.enclosing,
            Code(r.reach),
            encode_site(&r.site),
        )
    }
}

/// An entry of the unposted list.
struct Unposted {
    id: i64,
    content: Hash32,
    profile: i64,
}

impl Shape for Unposted {
    const TABLE: &'static str = "entries";
    const COLUMNS: &'static [&'static str] = &["id", "content", "profile"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            content: c.next()?,
            profile: c.next()?,
        })
    }
}

/// An entry about to be deleted, with what deleting its postings needs.
pub(crate) struct Doomed {
    id: i64,
    content: Option<Hash32>,
    profile: Option<i64>,
    state: i64,
}

impl Shape for Doomed {
    const TABLE: &'static str = "entries";
    const COLUMNS: &'static [&'static str] = &["id", "content", "profile", "state"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            content: c.next()?,
            profile: c.next()?,
            state: c.next()?,
        })
    }
}

/// The terms `state = 0` are the partial index's own.
static UNPOSTED_PAGE: LazyLock<String> = LazyLock::new(|| {
    select::<Unposted>("WHERE map = ?1 AND state = 0 AND id > ?2 ORDER BY id LIMIT ?3")
});
static INSERT_DEF: LazyLock<String> = LazyLock::new(insert::<DefPosting>);
static INSERT_REF: LazyLock<String> = LazyLock::new(insert::<RefPosting>);
const INSERT_NAME: &str = "INSERT OR IGNORE INTO base_names (map, fold, name) VALUES (?1, ?2, ?3)";
const DELETE_DEF: &str =
    "DELETE FROM defs WHERE map = ?1 AND fold = ?2 AND name = ?3 AND file = ?4 AND idx = ?5";
const DELETE_REF: &str = "DELETE FROM refs WHERE map = ?1 AND name = ?2 AND file = ?3 AND idx = ?4";
const SET_STATE: &str = "UPDATE entries SET state = ?2 WHERE id = ?1";
const ADD_INDEXED: &str =
    "UPDATE maps SET indexed = indexed + ?2, with_errors = with_errors + ?3 WHERE id = ?1";
const DELETE_ENTRY: &str = "DELETE FROM entries WHERE id = ?1";

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("unposted_page", UNPOSTED_PAGE.clone()),
        ("insert_def", INSERT_DEF.clone()),
        ("insert_ref", INSERT_REF.clone()),
        ("insert_base_name", INSERT_NAME.to_owned()),
        ("delete_def", DELETE_DEF.to_owned()),
        ("delete_ref", DELETE_REF.to_owned()),
        ("set_entry_state", SET_STATE.to_owned()),
        ("add_indexed", ADD_INDEXED.to_owned()),
        ("delete_entry", DELETE_ENTRY.to_owned()),
    ]
}

/// Writes one posting row per definition and reference of `facts`, for entry `file`, and in
/// a base each definition's name to `base_names`.
fn write_postings(
    tx: &Transaction<'_>,
    map: i64,
    is_base: bool,
    file: i64,
    facts: FileFacts,
) -> StoreResult<()> {
    let containers = facts.containers().into_iter().map(Containers);
    for ((idx, definition), containers) in (0..).zip(facts.definitions).zip(containers) {
        if is_base {
            execute(
                tx,
                INSERT_NAME,
                (map, fold(&definition.name), &definition.name),
            )?;
        }
        let row = DefPosting {
            map,
            file,
            idx,
            definition,
            containers,
        };
        rows::write(tx, &INSERT_DEF, &row)?;
    }
    for (idx, reference) in (0..).zip(facts.references) {
        let row = RefPosting {
            map,
            file,
            idx,
            reference,
        };
        rows::write(tx, &INSERT_REF, &row)?;
    }
    Ok(())
}

/// Deletes the posting rows `facts` gave entry `file`, each by its primary key.
fn delete_postings(conn: &Connection, map: i64, file: i64, facts: &FileFacts) -> StoreResult<()> {
    for (idx, definition) in (0i64..).zip(&facts.definitions) {
        execute(
            conn,
            DELETE_DEF,
            (map, fold(&definition.name), &definition.name, file, idx),
        )?;
    }
    for (idx, reference) in (0i64..).zip(&facts.references) {
        execute(conn, DELETE_REF, (map, &reference.name, file, idx))?;
    }
    Ok(())
}

/// One call of [`ViewStore::index_names`](crosscut_contracts::store::ViewStore::index_names)
/// inside the writer's transaction: examines up to [`PAGE_LIMIT`] unposted entries after
/// `after` in ID order and posts whole files up to [`POSTING_ROW_BATCH`] rows. An entry whose
/// facts are not stored costs one probe and stays unposted.
pub(crate) fn index_names(
    tx: &Transaction<'_>,
    target: IndexTarget,
    after: Option<IndexCursor>,
) -> StoreResult<IndexProgress> {
    let foreign = || StoreError::ForeignCursor("the index cursor belongs to another target".into());
    let (map, is_base) = match target {
        IndexTarget::Base(key) => (usable_base(tx, key)?.id, true),
        IndexTarget::Overlay(workspace) => match overlay_of(tx, workspace)? {
            Some(overlay) => (overlay.id, false),
            None if after.is_some() => return Err(foreign()),
            None => return Ok(IndexProgress::default()),
        },
    };
    // A cursor is scoped by the target's map ID. Entry IDs are positive, so 0 is before
    // every one; a cursor this call issued is an ID.
    let from = match after {
        None => 0,
        Some(cursor) if cursor.scope == map.cast_unsigned() => cursor.position.cast_signed(),
        Some(_) => return Err(foreign()),
    };
    let page: Vec<Unposted> = query_many(tx, &UNPOSTED_PAGE, (map, from, i64::from(PAGE_LIMIT)))?;
    let full = page.len() == PAGE_LIMIT as usize;
    let (mut written, mut posted, mut with_errors) = (0usize, 0u32, 0u32);
    let mut last = None;
    let mut stopped = false;
    for entry in page {
        let Some(meta) = fact_meta(tx, entry.content.into(), entry.profile)? else {
            last = Some(entry.id);
            continue;
        };
        let rows = meta.fact_rows as usize;
        if written > 0 && written + rows > POSTING_ROW_BATCH {
            stopped = true;
            break;
        }
        let facts = fact_body(tx, meta.id)?
            .ok_or_else(|| StoreError::Internal("a fact record vanished mid-transaction".into()))?;
        write_postings(tx, map, is_base, entry.id, facts)?;
        written += rows;
        let state = if meta.error_ranges > 0 {
            with_errors += 1;
            state::POSTED_WITH_ERRORS
        } else {
            state::POSTED
        };
        execute(tx, SET_STATE, (entry.id, state))?;
        posted += 1;
        last = Some(entry.id);
    }
    if is_base && posted > 0 {
        execute(tx, ADD_INDEXED, (map, posted, with_errors))?;
    }
    let next = if stopped || full {
        last.map(|id| IndexCursor {
            scope: map.cast_unsigned(),
            position: id.cast_unsigned(),
        })
        .or(after)
    } else {
        None
    };
    Ok(IndexProgress { posted, next })
}

/// Deletes `doomed` entries of `map` in order, each with its postings, stopping before an
/// entry whose postings would take this call past [`POSTING_ROW_BATCH`] rows; the first posted
/// entry is always deleted, so a caller makes progress. Returns how many were deleted.
pub(crate) fn delete_entries(
    tx: &Transaction<'_>,
    map: i64,
    doomed: &[Doomed],
) -> StoreResult<usize> {
    let mut rows = 0usize;
    for (deleted, entry) in doomed.iter().enumerate() {
        if matches!(entry.state, state::POSTED | state::POSTED_WITH_ERRORS) {
            let missing = || {
                StoreError::Corrupt(format!(
                    "the facts of posted entry {} are not stored",
                    entry.id
                ))
            };
            let (Some(content), Some(profile)) = (entry.content, entry.profile) else {
                return Err(missing());
            };
            let meta = fact_meta(tx, content.into(), profile)?.ok_or_else(missing)?;
            let posted = meta.fact_rows as usize;
            if rows > 0 && rows + posted > POSTING_ROW_BATCH {
                return Ok(deleted);
            }
            let facts = fact_body(tx, meta.id)?.ok_or_else(missing)?;
            delete_postings(tx, map, entry.id, &facts)?;
            rows += posted;
        }
        execute(tx, DELETE_ENTRY, [entry.id])?;
    }
    Ok(doomed.len())
}
