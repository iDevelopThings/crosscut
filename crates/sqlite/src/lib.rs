//! SQLite storage for Crosscut's durable service metadata and its rebuildable index.
//!
//! One database file, one writer thread and a pool of read-only connections behind fair
//! queues ([`db`], [`fair`]), with schema migration ([`migrate`]), column codecs ([`codec`])
//! and row mapping ([`rows`]) shared by every store. Each store declares only its tables and
//! queries on top of them, as further `impl`s on [`SqliteStore`]: the registry
//! ([`registry`], which owns its tables); extraction facts ([`facts`]), the stat cache
//! ([`hashes`]), the view store ([`views`], over [`entries`], [`postings`] and [`collect`])
//! and the name lookups ([`lookup`]), all over the tables of [`mod@schema`]. Schema version
//! 1 is both sets of tables, applied as one step.

mod codec;
mod collect;
mod coverage;
mod db;
mod entries;
mod error;
mod fact_body;
mod facts;
mod hashes;
mod hit_cursor;
mod journal;
mod lookup;
mod migrate;
mod postings;
mod profiles;
mod registry;
mod rows;
mod schema;
mod sweep;
mod views;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod view_tests;

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crosscut_contracts::scope::{Clock, Timestamp};
use crosscut_contracts::store::StoreResult;

pub use db::DatabaseOptions;

/// Schema version 1: the registry tables followed by the store tables, applied as one step.
static VERSION_1: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}{}{}",
        registry::REGISTRY_TABLES,
        schema::STORE_TABLES,
        journal::JOURNAL_TABLES
    )
});

/// Migration steps in order; step `n` produces schema version `n`.
fn schema() -> [&'static str; 2] {
    [VERSION_1.as_str(), schema::VERSION_2]
}

/// Every store interface this crate implements, over one database file.
pub struct SqliteStore {
    db: db::Database,
    /// Stamps `stored_at`, `recorded_at` and `created_at`, which collection compares with
    /// the caller's cutoffs.
    clock: Arc<dyn Clock>,
}

impl SqliteStore {
    /// Opens or creates the database file with default options and the system clock, and
    /// migrates it.
    pub fn open(path: &Path) -> StoreResult<Self> {
        Self::open_with(path, &DatabaseOptions::default())
    }

    /// Fails with `Incompatible` for a file written by a newer schema, leaving it untouched,
    /// and with `Corrupt` for a file that is not a database. Uses the system clock.
    pub fn open_with(path: &Path, options: &DatabaseOptions) -> StoreResult<Self> {
        Self::open_with_clock(path, options, Arc::new(SystemClock))
    }

    /// [`SqliteStore::open_with`] with the clock that stamps stored records, so the daemon
    /// shares its clock with the store and a test controls it.
    pub fn open_with_clock(
        path: &Path,
        options: &DatabaseOptions,
        clock: Arc<dyn Clock>,
    ) -> StoreResult<Self> {
        Ok(Self {
            db: db::Database::open(path, options, &schema())?,
            clock,
        })
    }

    /// The time to stamp a record written now.
    pub(crate) fn now(&self) -> Timestamp {
        self.clock.now()
    }
}

/// Wall-clock milliseconds since the Unix epoch. A clock set before the epoch reads as 0.
struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
    }
}
