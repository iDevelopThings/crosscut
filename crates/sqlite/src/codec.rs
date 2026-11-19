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

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crosscut_contracts::scope::{
    CheckoutKind, NestedKind, RepositoryId, RepositoryKind, Timestamp, WorkspaceId,
};
use crosscut_contracts::source::WorkspacePath;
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
