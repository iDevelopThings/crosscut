//! The one place a SQLite failure becomes a [`StoreError`].

use std::error::Error as StdError;
use std::fmt;

use crosscut_contracts::store::{StoreError, StoreResult};
use rusqlite::ErrorCode;

/// A value a codec refused to write because the column cannot hold it faithfully. Carried
/// through `rusqlite::Error::ToSqlConversionFailure` and mapped to
/// [`StoreError::Unrepresentable`].
#[derive(Debug)]
pub(crate) struct Unrepresentable(pub String);

/// A stored value a codec could not decode. Carried through
/// `rusqlite::Error::FromSqlConversionFailure` and mapped to [`StoreError::Corrupt`].
#[derive(Debug)]
pub(crate) struct Undecodable(pub String);

impl fmt::Display for Unrepresentable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Undecodable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for Unrepresentable {}
impl StdError for Undecodable {}

/// Converts `rusqlite` results at every call site: `statement.execute(..).store()?`.
pub(crate) trait SqlResultExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> SqlResultExt<T> for rusqlite::Result<T> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// Failures of the file or of a stored value keep their own kinds. Anything SQLite or
/// `rusqlite` does not classify further (generic `SQLITE_ERROR`, API misuse, a syntax error,
/// a wrong parameter count) is a defect in this crate's SQL, so it is `Internal`, never
/// `Corrupt`: a caller must not conclude the user's database is damaged.
pub(crate) fn store_error(error: rusqlite::Error) -> StoreError {
    use rusqlite::Error as E;
    match error {
        E::SqliteFailure(failure, message) => {
            let detail = message.unwrap_or_else(|| failure.to_string());
            match failure.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::Busy,
                ErrorCode::ConstraintViolation => StoreError::Constraint(detail),
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StoreError::Corrupt(detail),
                ErrorCode::TooBig => StoreError::Unrepresentable(detail),
                ErrorCode::SystemIoFailure
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
                | ErrorCode::PermissionDenied
                | ErrorCode::ReadOnly
                | ErrorCode::OutOfMemory
                | ErrorCode::NoLargeFileSupport
                | ErrorCode::FileLockingProtocolFailed => StoreError::Io(detail),
                _ => StoreError::Internal(detail),
            }
        }
        E::ToSqlConversionFailure(inner) => match inner.downcast::<Unrepresentable>() {
            Ok(value) => StoreError::Unrepresentable(value.0),
            Err(other) => StoreError::Unrepresentable(other.to_string()),
        },
        E::FromSqlConversionFailure(column, _, inner) => {
            StoreError::Corrupt(format!("column {column}: {inner}"))
        }
        E::IntegralValueOutOfRange(column, value) => {
            StoreError::Corrupt(format!("column {column}: {value} is out of range"))
        }
        E::Utf8Error(..) | E::InvalidColumnType(..) => StoreError::Corrupt(error.to_string()),
        E::InvalidPath(path) => {
            StoreError::Unrepresentable(format!("database path {}", path.display()))
        }
        other => StoreError::Internal(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Unrepresentable, store_error};
    use crosscut_contracts::store::StoreError;
    use rusqlite::ffi;

    fn failure(code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(ffi::Error::new(code), Some("detail".into()))
    }

    #[test]
    fn sqlite_result_codes_map_to_their_store_error_kind() {
        assert_eq!(store_error(failure(ffi::SQLITE_BUSY)), StoreError::Busy);
        assert_eq!(store_error(failure(ffi::SQLITE_LOCKED)), StoreError::Busy);
        assert_eq!(
            store_error(failure(ffi::SQLITE_CONSTRAINT_FOREIGNKEY)),
            StoreError::Constraint("detail".into())
        );
        assert_eq!(
            store_error(failure(ffi::SQLITE_NOTADB)),
            StoreError::Corrupt("detail".into())
        );
        assert_eq!(
            store_error(failure(ffi::SQLITE_CORRUPT)),
            StoreError::Corrupt("detail".into())
        );
        assert_eq!(
            store_error(failure(ffi::SQLITE_FULL)),
            StoreError::Io("detail".into())
        );
        assert_eq!(
            store_error(failure(ffi::SQLITE_IOERR_WRITE)),
            StoreError::Io("detail".into())
        );
        // Unclassified results are defects in this crate's SQL, not damage to the file.
        for code in [ffi::SQLITE_ERROR, ffi::SQLITE_MISUSE, ffi::SQLITE_INTERNAL] {
            assert_eq!(
                store_error(failure(code)),
                StoreError::Internal("detail".into()),
                "result code {code}"
            );
        }
    }

    #[test]
    fn a_statement_that_does_not_match_the_schema_is_internal_and_a_bad_stored_value_is_corrupt() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (n INTEGER NOT NULL) STRICT; INSERT INTO t VALUES (1);")
            .unwrap();
        let no_such_column = conn
            .query_row("SELECT missing FROM t", [], |row| row.get::<_, i64>(0))
            .unwrap_err();
        assert!(
            matches!(store_error(no_such_column), StoreError::Internal(_)),
            "an unknown column"
        );
        let parameters = conn
            .execute("INSERT INTO t (n) VALUES (?1)", [1, 2])
            .unwrap_err();
        assert!(
            matches!(store_error(parameters), StoreError::Internal(_)),
            "a mismatched parameter count"
        );
        let decoded = conn
            .query_row("SELECT n FROM t", [], |row| row.get::<_, String>(0))
            .unwrap_err();
        assert!(
            matches!(store_error(decoded), StoreError::Corrupt(_)),
            "a stored value of the wrong type"
        );
    }

    #[test]
    fn a_codec_refusal_is_unrepresentable_with_its_message() {
        let error = rusqlite::Error::ToSqlConversionFailure(Box::new(Unrepresentable(
            "not Unicode".into(),
        )));
        assert_eq!(
            store_error(error),
            StoreError::Unrepresentable("not Unicode".into())
        );
    }
}
