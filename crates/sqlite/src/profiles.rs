//! Interned extraction profiles: one `profiles` row per profile ever stored, referred to by
//! its integer ID from `facts` and `entries`. There are a handful, one per plugin, dialect
//! and version combination, so the table is never collected.
//!
//! | Operation | Index |
//! |---|---|
//! | [`find`], and the probe inside [`intern`] | the `UNIQUE` index over every column |
//! | [`load`] | primary key |
//!
//! [`Interner`] and [`Loaded`] cache them for the length of one transaction or read, so a
//! batch or a page resolves each distinct profile once.

use std::collections::HashMap;
use std::sync::LazyLock;

use crosscut_contracts::graph::ExtractionProfile;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::store::{StoreError, StoreResult};
use rusqlite::{Connection, Transaction};

use crate::rows::{Columns, Record, Shape, insert, query_one, query_value, select};

impl Shape for ExtractionProfile {
    const TABLE: &'static str = "profiles";
    const COLUMNS: &'static [&'static str] = &[
        "language",
        "dialect",
        "grammar_version",
        "rules_version",
        "extractor_version",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            language: LanguageId(c.next()?),
            dialect: c.next()?,
            grammar_version: c.next()?,
            rules_version: c.next()?,
            extractor_version: c.next()?,
        })
    }
}

impl Record for ExtractionProfile {
    /// The `UNIQUE` columns: a profile is its whole value. The `id` is assigned on insert.
    const KEY: &'static [&'static str] = Self::COLUMNS;

    type Values<'a> = (&'a str, &'a str, &'a str, u32, u32);

    fn values(&self) -> Self::Values<'_> {
        (
            &self.language.0,
            &self.dialect,
            &self.grammar_version,
            self.rules_version,
            self.extractor_version,
        )
    }
}

const FIND: &str = "SELECT id FROM profiles WHERE language = ?1 AND dialect = ?2 \
     AND grammar_version = ?3 AND rules_version = ?4 AND extractor_version = ?5";
static INSERT: LazyLock<String> =
    LazyLock::new(|| format!("{} RETURNING id", insert::<ExtractionProfile>()));
static LOAD: LazyLock<String> = LazyLock::new(|| select::<ExtractionProfile>("WHERE id = ?1"));

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("profile_find", FIND.to_owned()),
        ("profile_insert", INSERT.clone()),
        ("profile_load", LOAD.clone()),
    ]
}

/// The ID of `profile`, if any record was ever stored under it. A read: an unknown profile
/// simply has no facts, and nothing is created.
pub(crate) fn find(conn: &Connection, profile: &ExtractionProfile) -> StoreResult<Option<i64>> {
    query_value(conn, FIND, profile.values())
}

/// The ID of `profile`, inserting it first if it is new. Only inside a write transaction.
pub(crate) fn intern(tx: &Transaction<'_>, profile: &ExtractionProfile) -> StoreResult<i64> {
    if let Some(id) = find(tx, profile)? {
        return Ok(id);
    }
    query_value(tx, &INSERT, profile.values())?
        .ok_or_else(|| StoreError::Internal("inserting a profile returned no ID".into()))
}

/// The profile with this ID. A missing one is `Corrupt`: every stored ID comes from a row
/// that refers to it by foreign key.
pub(crate) fn load(conn: &Connection, id: i64) -> StoreResult<ExtractionProfile> {
    query_one(conn, &LOAD, [id])?
        .ok_or_else(|| StoreError::Corrupt(format!("extraction profile {id} is missing")))
}

/// Interned IDs of the profiles one write transaction meets, each interned once.
#[derive(Default)]
pub(crate) struct Interner(HashMap<ExtractionProfile, i64>);

impl Interner {
    pub fn id(&mut self, tx: &Transaction<'_>, profile: &ExtractionProfile) -> StoreResult<i64> {
        if let Some(id) = self.0.get(profile) {
            return Ok(*id);
        }
        let id = intern(tx, profile)?;
        self.0.insert(profile.clone(), id);
        Ok(id)
    }
}

/// The profiles one read meets, each loaded once: a page of entries names a handful.
#[derive(Default)]
pub(crate) struct Loaded(HashMap<i64, ExtractionProfile>);

impl Loaded {
    pub fn get(&mut self, conn: &Connection, id: i64) -> StoreResult<ExtractionProfile> {
        if let Some(profile) = self.0.get(&id) {
            return Ok(profile.clone());
        }
        let profile = load(conn, id)?;
        self.0.insert(id, profile.clone());
        Ok(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Database, DatabaseOptions};
    use crate::testing::Scratch;
    use crosscut_contracts::resource::RequestContext;

    fn profile(dialect: &str) -> ExtractionProfile {
        ExtractionProfile {
            language: LanguageId("lang-a".into()),
            dialect: dialect.into(),
            grammar_version: "1.2.3".into(),
            rules_version: u32::MAX,
            extractor_version: 7,
        }
    }

    #[test]
    fn interning_is_idempotent_find_never_creates_and_load_round_trips() {
        let scratch = Scratch::new("profiles");
        let db = Database::open(
            &scratch.file("p.db"),
            &DatabaseOptions::default(),
            &crate::schema(),
        )
        .unwrap();
        let cx = RequestContext::interactive();
        let unknown = db.read(&cx, |c| find(c, &profile("x"))).unwrap();
        assert_eq!(unknown, None);
        let (a, again, b) = db
            .write(&cx, |tx| {
                Ok((
                    intern(tx, &profile("x"))?,
                    intern(tx, &profile("x"))?,
                    intern(tx, &profile("y"))?,
                ))
            })
            .unwrap();
        assert_eq!(a, again);
        assert_ne!(a, b);
        let (found, loaded, missing) = db
            .read(&cx, |c| {
                Ok((find(c, &profile("x"))?, load(c, b)?, load(c, b + 100)))
            })
            .unwrap();
        assert_eq!(found, Some(a));
        assert_eq!(loaded, profile("y"));
        assert!(
            matches!(missing, Err(StoreError::Corrupt(_))),
            "{missing:?}"
        );
    }
}
