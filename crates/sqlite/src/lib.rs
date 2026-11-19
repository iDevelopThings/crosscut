//! SQLite storage for Crosscut's durable service metadata.
//!
//! One database file, one writer thread and a pool of read-only connections behind fair
//! queues ([`db`], [`fair`]), with schema migration ([`migrate`]), column codecs ([`codec`])
//! and row mapping ([`rows`]) shared by every store. Each store declares only its schema step and queries on top of them: the
//! registry now; the fact, view and edit-journal stores of later milestones the same way,
//! as further `impl`s on [`SqliteStore`] and further entries in [`SCHEMA`].

mod codec;
mod db;
mod error;
mod fair;
mod migrate;
mod registry;
mod rows;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::path::Path;

use crosscut_contracts::store::StoreResult;

pub use db::DatabaseOptions;

/// Migration steps in order; step `n` produces schema version `n`.
const SCHEMA: &[&str] = &[registry::SCHEMA_V1];

/// Every store interface this crate implements, over one database file.
pub struct SqliteStore {
    db: db::Database,
}

impl SqliteStore {
    /// Opens or creates the database file with default options and migrates it.
    pub fn open(path: &Path) -> StoreResult<Self> {
        Self::open_with(path, &DatabaseOptions::default())
    }

    /// Fails with `Incompatible` for a file written by a newer schema, leaving it untouched,
    /// and with `Corrupt` for a file that is not a database.
    pub fn open_with(path: &Path, options: &DatabaseOptions) -> StoreResult<Self> {
        Ok(Self {
            db: db::Database::open(path, options, SCHEMA)?,
        })
    }
}
