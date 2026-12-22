//! Column codecs. Every store binds and reads its columns through these types, so each
//! representation is decided once:
//!
//! - [`Id`]: a 128-bit identifier as a 16-byte big-endian BLOB. Big-endian keeps BLOB order
//!   equal to numeric order, so `ORDER BY id` pages in `u128` order. [`IdList`] binds a
//!   page of them as one parameter.
//! - [`Bits64`]: a `u64` as an INTEGER through a lossless bit-cast to `i64`. Values up to
//!   `i64::MAX` read as themselves in any SQLite tool; larger values read as negative numbers
//!   and decode back exactly. Use it for values compared only for equality.
//! - [`Millis`]: a [`Timestamp`] as INTEGER milliseconds. Values above `i64::MAX` are refused,
//!   so SQL range comparisons such as `retired_at < ?` stay correct.
//! - [`PathText`] / [`StoredPath`]: a path as TEXT. A path that is not valid Unicode is
//!   refused as unrepresentable, never stored lossily.
//! - [`Code`]: a kind enum as a short TEXT code from its [`TextCode`] table.
//! - [`symbol_kind_code`] / [`symbol_kind_from_code`] ([`SymbolCode`] binds them): a
//!   [`SymbolKind`] as TEXT. It cannot be a [`TextCode`], since `Other` carries a string.
//! - [`Hash32`]: a 32-byte hash, such as a [`ContentId`], as a 32-byte BLOB.
//! - [`Below`]: the exclusive upper bound of a TEXT range, or no bound.
//! - [`Containers`]: the names a definition is inside, outermost first, as TEXT: each name
//!   as its byte length in decimal, a colon and its bytes, so any name reads back intact.

use std::borrow::Cow;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crosscut_contracts::graph::{EdgeKind, Reach, SymbolKind};
use crosscut_contracts::scope::{
    CheckoutKind, NestedKind, RepositoryId, RepositoryKind, Timestamp, WorkspaceId,
};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, Value, ValueRef};
use rusqlite::vtab::array::Array;

use crate::error::{Undecodable, Unrepresentable};

fn refuse(message: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(Unrepresentable(message)))
}

fn undecodable(message: String) -> FromSqlError {
    FromSqlError::Other(Box::new(Undecodable(message)))
}

/// A 128-bit identifier stored as 16 big-endian bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Id(pub [u8; 16]);

impl Id {
    pub fn new(value: u128) -> Self {
        Self(value.to_be_bytes())
    }

    pub fn get(self) -> u128 {
        u128::from_be_bytes(self.0)
    }
}

impl From<RepositoryId> for Id {
    fn from(id: RepositoryId) -> Self {
        Self::new(id.0)
    }
}

impl From<WorkspaceId> for Id {
    fn from(id: WorkspaceId) -> Self {
        Self::new(id.0)
    }
}

impl From<Id> for RepositoryId {
    fn from(id: Id) -> Self {
        RepositoryId(id.get())
    }
}

impl From<Id> for WorkspaceId {
    fn from(id: Id) -> Self {
        WorkspaceId(id.get())
    }
}

impl ToSql for Id {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(ValueRef::Blob(&self.0)))
    }
}

impl FromSql for Id {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let bytes = value.as_blob()?;
        <[u8; 16]>::try_from(bytes)
            .map(Self)
            .map_err(|_| FromSqlError::InvalidBlobSize {
                expected_size: 16,
                blob_size: bytes.len(),
            })
    }
}

/// The lower bound of a page that starts after `Some(id)`, or before every ID for `None`.
/// `None` binds an empty BLOB, which sorts before every 16-byte ID, so one `id > ?` query
/// serves the first page and every later one through the same index search.
#[derive(Clone, Copy, Debug)]
pub(crate) struct After(pub Option<Id>);

impl ToSql for After {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(ValueRef::Blob(match &self.0 {
            Some(id) => &id.0,
            None => &[],
        })))
    }
}

/// A list of IDs bound as one parameter of the `rarray` table-valued function, so one
/// statement serves a whole page of keys: `WHERE key IN rarray(?1)`. Each element binds as
/// [`Id`] does.
#[derive(Clone, Debug)]
pub(crate) struct IdList(Array);

impl IdList {
    pub fn new(ids: impl IntoIterator<Item = Id>) -> Self {
        Self(Rc::new(
            ids.into_iter()
                .map(|id| Value::Blob(id.0.to_vec()))
                .collect(),
        ))
    }
}

impl ToSql for IdList {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

/// A `u64` stored as INTEGER through a bit-cast to `i64`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Bits64(pub u64);

impl ToSql for Bits64 {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.cast_signed()))
    }
}

impl FromSql for Bits64 {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Ok(Self(value.as_i64()?.cast_unsigned()))
    }
}

/// A timestamp stored as INTEGER milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Millis(pub Timestamp);

impl ToSql for Millis {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        i64::try_from(self.0.0)
            .map(ToSqlOutput::from)
            .map_err(|_| refuse(format!("timestamp {} ms is beyond i64::MAX", self.0.0)))
    }
}

impl FromSql for Millis {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let raw = value.as_i64()?;
        u64::try_from(raw)
            .map(|ms| Self(Timestamp(ms)))
            .map_err(|_| FromSqlError::OutOfRange(raw))
    }
}

/// A path bound as TEXT. Refused when it is not valid Unicode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PathText<'a>(pub &'a Path);

impl ToSql for PathText<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0
            .to_str()
            .map(|text| ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes())))
            .ok_or_else(|| {
                refuse(format!(
                    "path is not valid Unicode: {}",
                    self.0.to_string_lossy()
                ))
            })
    }
}

/// A path read from TEXT.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPath(pub PathBuf);

impl FromSql for StoredPath {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value.as_str().map(|text| Self(PathBuf::from(text)))
    }
}

/// A normalized relative path read from TEXT and re-validated. It binds as its `&str`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RelativePath(pub WorkspacePath);

impl FromSql for RelativePath {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        WorkspacePath::new(text)
            .map(Self)
            .map_err(|error| undecodable(format!("relative path {text:?}: {error:?}")))
    }
}

/// An enum stored as a short TEXT code. The table is the whole mapping in both directions.
pub(crate) trait TextCode: Copy + Debug + PartialEq + 'static {
    const CODES: &'static [(Self, &'static str)];
}

/// Binds or reads a [`TextCode`] enum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Code<K>(pub K);

impl<K: TextCode> ToSql for Code<K> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        K::CODES
            .iter()
            .find(|(kind, _)| *kind == self.0)
            .map(|(_, code)| ToSqlOutput::Borrowed(ValueRef::Text(code.as_bytes())))
            .ok_or_else(|| refuse(format!("{:?} has no stored code", self.0)))
    }
}

impl<K: TextCode> FromSql for Code<K> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        K::CODES
            .iter()
            .find(|(_, code)| *code == text)
            .map(|(kind, _)| Self(*kind))
            .ok_or_else(|| undecodable(format!("unknown code {text:?}")))
    }
}

impl TextCode for RepositoryKind {
    const CODES: &'static [(Self, &'static str)] = &[(Self::Git, "git"), (Self::Plain, "plain")];
}

impl TextCode for CheckoutKind {
    const CODES: &'static [(Self, &'static str)] = &[
        (Self::Primary, "primary"),
        (Self::LinkedWorktree, "linked_worktree"),
        (Self::Submodule, "submodule"),
        (Self::Plain, "plain"),
    ];
}

impl TextCode for NestedKind {
    const CODES: &'static [(Self, &'static str)] = &[
        (Self::Submodule, "submodule"),
        (Self::Repository, "repository"),
    ];
}

impl TextCode for EdgeKind {
    const CODES: &'static [(Self, &'static str)] = &[
        (Self::Calls, "calls"),
        (Self::References, "references"),
        (Self::Imports, "imports"),
        (Self::Inherits, "inherits"),
        (Self::Implements, "implements"),
        (Self::Contains, "contains"),
    ];
}

impl TextCode for Reach {
    const CODES: &'static [(Self, &'static str)] = &[
        (Self::Any, "any"),
        (Self::Member, "member"),
        (Self::Type, "type"),
    ];
}

/// Every symbol kind but `Other`, which [`symbol_kind_from_code`] searches.
pub(crate) const BUILT_IN_SYMBOL_KINDS: [SymbolKind; 10] = SymbolKind::BUILT_IN;

/// Starts the code of [`SymbolKind::Other`], followed by its text verbatim, so any text
/// round-trips and none collides with a built-in code, none of which starts with it.
const OTHER_KIND_PREFIX: char = '+';

/// The stored TEXT code of a symbol kind: a built-in kind's [`SymbolKind::word`], or the
/// prefixed text of `Other`. Equal kinds have equal codes and different kinds different
/// codes, so a column of them can be filtered with `=`.
pub(crate) fn symbol_kind_code(kind: &SymbolKind) -> Cow<'_, str> {
    match kind {
        SymbolKind::Other(text) => Cow::Owned(format!("{OTHER_KIND_PREFIX}{text}")),
        built_in => Cow::Borrowed(built_in.word()),
    }
}

/// The inverse of [`symbol_kind_code`]; `None` for a code it never produces.
pub(crate) fn symbol_kind_from_code(code: &str) -> Option<SymbolKind> {
    if let Some(text) = code.strip_prefix(OTHER_KIND_PREFIX) {
        return Some(SymbolKind::Other(text.to_owned()));
    }
    BUILT_IN_SYMBOL_KINDS
        .into_iter()
        .find(|kind| symbol_kind_code(kind) == code)
}

/// Binds or reads a [`SymbolKind`] through [`symbol_kind_code`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SymbolCode(pub SymbolKind);

impl ToSql for SymbolCode {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match symbol_kind_code(&self.0) {
            Cow::Borrowed(code) => ToSqlOutput::Borrowed(ValueRef::Text(code.as_bytes())),
            Cow::Owned(code) => ToSqlOutput::Owned(Value::Text(code)),
        })
    }
}

impl FromSql for SymbolCode {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        symbol_kind_from_code(text)
            .map(Self)
            .ok_or_else(|| undecodable(format!("unknown symbol kind {text:?}")))
    }
}

/// The names a definition is inside, outermost first. `"6:Widget4:Size"` is `Widget`, `Size`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Containers(pub Vec<String>);

impl ToSql for Containers {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let mut text = String::new();
        for name in &self.0 {
            text.push_str(&name.len().to_string());
            text.push(':');
            text.push_str(name);
        }
        Ok(ToSqlOutput::Owned(Value::Text(text)))
    }
}

impl FromSql for Containers {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let mut rest = value.as_str()?;
        let mut names = Vec::new();
        while !rest.is_empty() {
            let name = rest
                .split_once(':')
                .and_then(|(length, tail)| {
                    let length = length.parse::<usize>().ok()?;
                    tail.get(..length).map(|name| (name, &tail[length..]))
                })
                .ok_or_else(|| undecodable(format!("malformed containers {rest:?}")))?;
            names.push(name.0.to_owned());
            rest = name.1;
        }
        Ok(Self(names))
    }
}

/// The exclusive upper bound of a range over a TEXT column: `column < ?` with this bound.
/// `None` binds an empty BLOB, which sorts after every TEXT value, so one statement serves a
/// bounded range and an unbounded one through the same index search.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Below(pub Option<String>);

impl ToSql for Below {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match &self.0 {
            Some(text) => ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes())),
            None => ToSqlOutput::Borrowed(ValueRef::Blob(&[])),
        })
    }
}

/// A 32-byte hash stored as a 32-byte BLOB.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hash32(pub [u8; 32]);

impl From<ContentId> for Hash32 {
    fn from(id: ContentId) -> Self {
        Self(id.0)
    }
}

impl From<Hash32> for ContentId {
    fn from(hash: Hash32) -> Self {
        ContentId(hash.0)
    }
}

impl ToSql for Hash32 {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(ValueRef::Blob(&self.0)))
    }
}

impl FromSql for Hash32 {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let bytes = value.as_blob()?;
        <[u8; 32]>::try_from(bytes)
            .map(Self)
            .map_err(|_| FromSqlError::InvalidBlobSize {
                expected_size: 32,
                blob_size: bytes.len(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use rusqlite::Connection;

    fn round_trip<T: ToSql, U: FromSql>(conn: &Connection, value: T) -> U {
        conn.query_row("SELECT ?1", [value], |row| row.get(0))
            .unwrap()
    }

    fn assert_codes_round_trip<K: TextCode>(conn: &Connection) {
        let mut seen = std::collections::HashSet::new();
        for (kind, code) in K::CODES {
            assert!(seen.insert(*code), "duplicate code {code}");
            let stored: String = round_trip(conn, Code(*kind));
            assert_eq!(&stored, code);
            let back: Code<K> = round_trip(conn, Code(*kind));
            assert_eq!(back.0, *kind);
        }
    }

    #[test]
    fn every_codec_round_trips_its_extreme_values() {
        let scratch = Scratch::new("codec");
        let conn = Connection::open(scratch.file("codec.db")).unwrap();
        for value in [0, 1, 1u128 << 127, u128::MAX] {
            let back: Id = round_trip(&conn, Id::new(value));
            assert_eq!(back.get(), value);
        }
        let largest_signed = i64::MAX.cast_unsigned();
        for value in [0, 7, largest_signed, largest_signed + 1, u64::MAX] {
            let back: Bits64 = round_trip(&conn, Bits64(value));
            assert_eq!(back.0, value);
        }
        // Ordinary values are readable as themselves by any SQLite tool.
        let plain: i64 = round_trip(&conn, Bits64(7));
        assert_eq!(plain, 7);
        let ms: i64 = round_trip(&conn, Millis(Timestamp(1_700_000_000_000)));
        assert_eq!(ms, 1_700_000_000_000);
        let back: Millis = round_trip(&conn, Millis(Timestamp(largest_signed)));
        assert_eq!(back.0, Timestamp(largest_signed));
        assert_codes_round_trip::<RepositoryKind>(&conn);
        assert_codes_round_trip::<CheckoutKind>(&conn);
        assert_codes_round_trip::<NestedKind>(&conn);
        assert_codes_round_trip::<EdgeKind>(&conn);
        assert_eq!(EdgeKind::CODES.len(), 6, "every edge kind has a code");
        assert_codes_round_trip::<Reach>(&conn);
        assert_eq!(Reach::CODES.len(), 3, "every reach has a code");
    }

    #[test]
    fn symbol_kind_codes_round_trip_and_other_never_collides_with_a_built_in_code() {
        let scratch = Scratch::new("codec-symbol");
        let conn = Connection::open(scratch.file("codec.db")).unwrap();
        let mut kinds: Vec<SymbolKind> = BUILT_IN_SYMBOL_KINDS.to_vec();
        // `Other` spelled like a built-in code, like the prefix, empty, and non-ASCII.
        for text in ["", "function", "+", "+function", "Ünïcödé 種類", " type"] {
            kinds.push(SymbolKind::Other(text.into()));
        }
        let mut seen = std::collections::HashSet::new();
        for kind in &kinds {
            let code = symbol_kind_code(kind).into_owned();
            assert!(seen.insert(code.clone()), "{kind:?} shares code {code:?}");
            assert_eq!(
                symbol_kind_from_code(&code).as_ref(),
                Some(kind),
                "{code:?}"
            );
            let stored: String = round_trip(&conn, SymbolCode(kind.clone()));
            assert_eq!(stored, code);
            let back: SymbolCode = round_trip(&conn, SymbolCode(kind.clone()));
            assert_eq!(&back.0, kind);
        }
        for bogus in ["", "Function", "other", "bogus"] {
            assert_eq!(symbol_kind_from_code(bogus), None, "{bogus:?}");
        }
        let unknown: rusqlite::Result<SymbolCode> =
            conn.query_row("SELECT 'bogus'", [], |row| row.get(0));
        assert!(unknown.is_err());
        let short: rusqlite::Result<Hash32> =
            conn.query_row("SELECT zeroblob(31)", [], |row| row.get(0));
        assert!(short.is_err());
        let hash: Hash32 = round_trip(&conn, Hash32([7; 32]));
        assert_eq!(hash, Hash32([7; 32]));
    }

    #[test]
    fn values_a_column_cannot_hold_are_refused_and_bad_stored_values_are_rejected() {
        let scratch = Scratch::new("codec-refuse");
        let conn = Connection::open(scratch.file("codec.db")).unwrap();
        let too_late = conn.query_row("SELECT ?1", [Millis(Timestamp(u64::MAX))], |_| Ok(()));
        assert!(matches!(
            too_late,
            Err(rusqlite::Error::ToSqlConversionFailure(_))
        ));
        let short: rusqlite::Result<Id> = conn.query_row("SELECT x'0102'", [], |row| row.get(0));
        assert!(short.is_err());
        let unknown: rusqlite::Result<Code<CheckoutKind>> =
            conn.query_row("SELECT 'bogus'", [], |row| row.get(0));
        assert!(unknown.is_err());
        let negative: rusqlite::Result<Millis> = conn.query_row("SELECT -1", [], |row| row.get(0));
        assert!(negative.is_err());
        let escaping: rusqlite::Result<RelativePath> =
            conn.query_row("SELECT '../x'", [], |row| row.get(0));
        assert!(escaping.is_err());
    }

    #[test]
    fn the_absent_upper_bound_sorts_after_every_text_and_a_present_one_bounds_it() {
        let scratch = Scratch::new("codec-below");
        let conn = Connection::open(scratch.file("codec.db")).unwrap();
        conn.execute_batch("CREATE TABLE t (s TEXT NOT NULL) STRICT;")
            .unwrap();
        let below = |text: &str, bound: Below| -> bool {
            conn.query_row("SELECT ?1 < ?2", (text, bound), |row| row.get(0))
                .unwrap()
        };
        for text in ["", "a", "\u{10FFFF}\u{10FFFF}", "zzzz"] {
            assert!(below(text, Below(None)), "{text:?}");
        }
        assert!(below("a\u{10FFFF}", Below(Some("b".into()))));
        assert!(!below("b", Below(Some("b".into()))));
        // The same comparison against a column of a strict table.
        conn.execute("INSERT INTO t VALUES ('\u{10FFFF}')", [])
            .unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT count(*) FROM t WHERE s < ?1",
                [Below(None)],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn the_empty_lower_bound_sorts_before_every_id() {
        let scratch = Scratch::new("codec-after");
        let conn = Connection::open(scratch.file("codec.db")).unwrap();
        let below: bool = conn
            .query_row("SELECT ?1 < ?2", (After(None), Id::new(0)), |row| {
                row.get(0)
            })
            .unwrap();
        assert!(below);
    }
}
