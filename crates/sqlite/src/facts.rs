//! The fact store: one immutable record per (content, extraction profile), its
//! [`FileFacts`] encoded as one BLOB by [`fact_body`](crate::fact_body).
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `present`, `get_many`, [`fact_meta`] | `UNIQUE (content, profile)`, one probe per key; each distinct profile resolved once per call |
//! | [`fact_body`], and each body `get_many` returns | primary key |
//! | `put_many` | `UNIQUE (content, profile)` for the conflict check; the profiles index to intern |
//! | `collect_unreferenced` | primary-key range for the page; `entries_by_content` (content, profile) for each row's reference probe |
//!
//! Bodies are encoded before the write is queued and decoded after the read connection is
//! released, so neither the writer nor a pooled reader is held for the codec.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use crosscut_contracts::graph::{ExtractionProfile, FactKey, FileFacts};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::Timestamp;
use crosscut_contracts::source::ContentId;
use crosscut_contracts::store::{
    FACT_ROW_LIMIT, FactStore, PAGE_LIMIT, StoreError, StoreResult, Sweep, SweepCursor,
};
use rusqlite::Connection;

use crate::codec::{Hash32, Millis};
use crate::db::check_batch;
use crate::rows::{self, Columns, Record, Shape, insert, query_one, query_value, select};
use crate::{SqliteStore, fact_body, profiles, sweep};

/// A stored fact record, as written.
struct FactRow {
    content: Hash32,
    profile: i64,
    stored_at: Millis,
    fact_rows: i64,
    error_ranges: i64,
    body: Vec<u8>,
}

impl Shape for FactRow {
    const TABLE: &'static str = "facts";
    const COLUMNS: &'static [&'static str] = &[
        "content",
        "profile",
        "stored_at",
        "fact_rows",
        "error_ranges",
        "body",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            content: c.next()?,
            profile: c.next()?,
            stored_at: c.next()?,
            fact_rows: c.next()?,
            error_ranges: c.next()?,
            body: c.next()?,
        })
    }
}

impl Record for FactRow {
    /// The natural key; `id` is assigned on insert.
    const KEY: &'static [&'static str] = &["content", "profile"];

    type Values<'a> = (Hash32, i64, Millis, i64, i64, &'a [u8]);

    fn values(&self) -> Self::Values<'_> {
        (
            self.content,
            self.profile,
            self.stored_at,
            self.fact_rows,
            self.error_ranges,
            &self.body,
        )
    }
}

/// What the view store needs to know about a fact record without decoding it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FactMeta {
    /// The record's ID, for [`fact_body`].
    pub id: i64,
    /// Definitions plus references: the posting rows the record yields, at most
    /// [`FACT_ROW_LIMIT`].
    pub fact_rows: u32,
    /// Ranges the parser could not read; nonzero makes a posted entry a gap.
    pub error_ranges: u32,
}

impl Shape for FactMeta {
    const TABLE: &'static str = "facts";
    const COLUMNS: &'static [&'static str] = &["id", "fact_rows", "error_ranges"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            fact_rows: c.next()?,
            error_ranges: c.next()?,
        })
    }
}

const PRESENT: &str = "SELECT 1 FROM facts WHERE content = ?1 AND profile = ?2";
static META: LazyLock<String> =
    LazyLock::new(|| select::<FactMeta>("WHERE content = ?1 AND profile = ?2"));
const BODY_BY_ID: &str = "SELECT body FROM facts WHERE id = ?1";
/// Equal keys mean equal facts, so an existing record is left exactly as it is.
static INSERT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} ON CONFLICT ({}) DO NOTHING",
        insert::<FactRow>(),
        FactRow::KEY.join(", ")
    )
});
const SWEEP_PAGE: &str = "SELECT id FROM facts WHERE id > ?1 ORDER BY id LIMIT ?2";
/// A record is in use while any entry, of any map and any retained revision, names its
/// content under its profile.
const SWEEP_DELETE: &str = "DELETE FROM facts WHERE id > ?1 AND id <= ?2 AND stored_at < ?3 \
     AND NOT EXISTS (SELECT 1 FROM entries \
     WHERE entries.content = facts.content AND entries.profile = facts.profile)";

/// Every statement of this store, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("fact_present", PRESENT.to_owned()),
        ("fact_meta", META.clone()),
        ("fact_body_by_id", BODY_BY_ID.to_owned()),
        ("fact_insert", INSERT.clone()),
        ("fact_sweep_page", SWEEP_PAGE.to_owned()),
        ("fact_sweep_delete", SWEEP_DELETE.to_owned()),
    ]
}

/// The metadata of the record for `content` under the interned profile `profile`, if one is
/// stored. One probe on `UNIQUE (content, profile)`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the view store, which follows")
)]
pub(crate) fn fact_meta(
    conn: &Connection,
    content: ContentId,
    profile: i64,
) -> StoreResult<Option<FactMeta>> {
    query_one(conn, &META, (Hash32::from(content), profile))
}

/// The decoded facts of record `id`, if it is stored. One primary-key probe and a decode of
/// at most [`FACT_ROW_LIMIT`] rows; a body that does not decode is `Corrupt`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the view store, which follows")
)]
pub(crate) fn fact_body(conn: &Connection, id: i64) -> StoreResult<Option<FileFacts>> {
    query_value::<Vec<u8>>(conn, BODY_BY_ID, [id])?
        .map(|body| fact_body::decode(&body))
        .transpose()
}

/// Refuses a key list longer than [`PAGE_LIMIT`].
fn check_keys(keys: &[FactKey]) -> StoreResult<()> {
    if keys.len() > PAGE_LIMIT as usize {
        return Err(StoreError::BatchTooLarge { items: keys.len() });
    }
    Ok(())
}

/// The interned IDs of the profiles one read meets, each looked up once. A profile that was
/// never stored has no ID, and no record.
struct ProfileIds<'k>(HashMap<&'k ExtractionProfile, Option<i64>>);

impl<'k> ProfileIds<'k> {
    fn new() -> Self {
        Self(HashMap::new())
    }

    fn of(
        &mut self,
        conn: &Connection,
        profile: &'k ExtractionProfile,
    ) -> StoreResult<Option<i64>> {
        if let Some(id) = self.0.get(profile) {
            return Ok(*id);
        }
        let id = profiles::find(conn, profile)?;
        self.0.insert(profile, id);
        Ok(id)
    }

    /// The metadata of the record for `key`, if one is stored.
    fn meta(&mut self, conn: &Connection, key: &'k FactKey) -> StoreResult<Option<FactMeta>> {
        match self.of(conn, &key.profile)? {
            Some(profile) => query_one(conn, &META, (Hash32::from(key.content), profile)),
            None => Ok(None),
        }
    }
}

/// Checks the bounds of a `put_many` batch and encodes it, before anything is queued.
fn prepare(
    facts: Vec<(FactKey, FileFacts)>,
    stored_at: Timestamp,
) -> StoreResult<Vec<(ExtractionProfile, FactRow)>> {
    check_batch(facts.len())?;
    let mut total = 0usize;
    for (_, record) in &facts {
        // Unreadable ranges count toward the bound on the write, though not toward
        // `fact_rows`, which is the posting rows the record yields.
        let rows = record.definitions.len() + record.references.len() + record.error_ranges.len();
        if rows > FACT_ROW_LIMIT {
            return Err(StoreError::BatchTooLarge { items: rows });
        }
        total += rows;
    }
    if total > FACT_ROW_LIMIT {
        return Err(StoreError::BatchTooLarge { items: total });
    }
    let count =
        |n: usize| i64::try_from(n).map_err(|_| StoreError::Unrepresentable(format!("{n} rows")));
    facts
        .into_iter()
        .map(|(key, record)| {
            let row = FactRow {
                content: Hash32::from(key.content),
                // Set to the interned ID inside the transaction.
                profile: 0,
                stored_at: Millis(stored_at),
                fact_rows: count(record.definitions.len() + record.references.len())?,
                error_ranges: count(record.error_ranges.len())?,
                body: fact_body::encode(&record)?,
            };
            Ok((key.profile, row))
        })
        .collect()
}

impl FactStore for SqliteStore {
    fn present(&self, cx: &RequestContext, keys: &[FactKey]) -> StoreResult<Vec<bool>> {
        check_keys(keys)?;
        self.db.read(cx, |conn| {
            let mut profiles = ProfileIds::new();
            keys.iter()
                .map(|key| match profiles.of(conn, &key.profile)? {
                    Some(profile) => Ok(query_value::<i64>(
                        conn,
                        PRESENT,
                        (Hash32::from(key.content), profile),
                    )?
                    .is_some()),
                    None => Ok(false),
                })
                .collect()
        })
    }

    fn get_many(
        &self,
        cx: &RequestContext,
        keys: &[FactKey],
    ) -> StoreResult<Vec<Option<Arc<FileFacts>>>> {
        check_keys(keys)?;
        let bodies = self.db.read(cx, |conn| {
            let mut profiles = ProfileIds::new();
            let mut bodies: Vec<Option<Vec<u8>>> = Vec::with_capacity(keys.len());
            let mut rows = 0usize;
            for key in keys {
                let Some(meta) = profiles.meta(conn, key)? else {
                    bodies.push(None);
                    continue;
                };
                rows += meta.fact_rows as usize;
                // The first key is always answered, so a caller that re-asks makes progress.
                if rows > FACT_ROW_LIMIT && !bodies.is_empty() {
                    break;
                }
                bodies.push(query_value(conn, BODY_BY_ID, [meta.id])?);
            }
            Ok(bodies)
        })?;
        bodies
            .into_iter()
            .map(|body| {
                body.map(|bytes| fact_body::decode(&bytes).map(Arc::new))
                    .transpose()
            })
            .collect()
    }

    /// Refused before anything is queued when the batch breaks a bound or a record cannot be
    /// encoded. Inside the one transaction it interns each distinct profile once and
    /// inserts each record, a no-op for a key that already has one.
    fn put_many(&self, cx: &RequestContext, facts: Vec<(FactKey, FileFacts)>) -> StoreResult<()> {
        let rows = prepare(facts, self.now())?;
        self.db.write(cx, move |tx| {
            let mut ids: HashMap<ExtractionProfile, i64> = HashMap::new();
            for (profile, mut row) in rows {
                row.profile = match ids.get(&profile) {
                    Some(id) => *id,
                    None => {
                        let id = profiles::intern(tx, &profile)?;
                        ids.insert(profile, id);
                        id
                    }
                };
                rows::write(tx, &INSERT, &row)?;
            }
            Ok(())
        })
    }

    fn collect_unreferenced(
        &self,
        cx: &RequestContext,
        stored_before: Timestamp,
        after: Option<SweepCursor>,
        limit: u32,
    ) -> StoreResult<Sweep> {
        self.db.write(cx, move |tx| {
            sweep::step(tx, SWEEP_PAGE, SWEEP_DELETE, stored_before, after, limit)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use crosscut_contracts::graph::{DefinitionFact, SymbolKind};
    use crosscut_contracts::plugin::LanguageId;
    use crosscut_contracts::source::ByteRange;

    fn key(byte: u8) -> FactKey {
        FactKey {
            content: ContentId([byte; 32]),
            profile: ExtractionProfile {
                language: LanguageId("lang-a".into()),
                dialect: "main".into(),
                grammar_version: "1".into(),
                rules_version: 1,
                extractor_version: 1,
            },
        }
    }

    /// The helpers the view store reads with, on a record `put_many` stored.
    #[test]
    fn fact_meta_and_fact_body_read_a_stored_record_by_key_and_id() {
        let scratch = Scratch::new("fact-helpers");
        let store = SqliteStore::open(&scratch.file("facts.db")).unwrap();
        let range = ByteRange { start: 1, end: 4 };
        let facts = FileFacts {
            definitions: vec![DefinitionFact {
                name: "alpha".into(),
                kind: SymbolKind::Function,
                name_range: range,
                body_range: range,
                container: None,
            }],
            references: Vec::new(),
            error_ranges: vec![range, range],
        };
        let cx = RequestContext::interactive();
        store.put_many(&cx, vec![(key(1), facts.clone())]).unwrap();
        let (meta, body, missing, missing_body) = store
            .db
            .read(&cx, |conn| {
                let profile = profiles::find(conn, &key(1).profile)?.unwrap();
                let meta = fact_meta(conn, ContentId([1; 32]), profile)?.unwrap();
                Ok((
                    meta,
                    fact_body(conn, meta.id)?,
                    fact_meta(conn, ContentId([2; 32]), profile)?,
                    fact_body(conn, meta.id + 1)?,
                ))
            })
            .unwrap();
        assert_eq!((meta.fact_rows, meta.error_ranges), (1, 2));
        assert_eq!(body, Some(facts));
        assert_eq!(missing, None);
        assert_eq!(missing_body, None);
    }
}
