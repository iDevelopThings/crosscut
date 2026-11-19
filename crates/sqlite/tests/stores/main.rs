//! The store contracts of `crates/contracts/src/store.rs`, run against the SQLite store, each
//! case on a new database file.
//!
//! - `sqlite_conformance`: the shared [`RegistryStore`] suite, which the service tests'
//!   in-memory store runs too.
//! - [`fact_store`] and [`hash_cache_store`]: the [`FactStore`] and [`HashCacheStore`]
//!   contracts, written only against those traits, [`RegistryStore`] for setup, and a clock
//!   the test sets, so they can become shared suites the same way. Where a case needs
//!   `entries` rows, which only the view store will write, it inserts them through a second
//!   connection ([`support::add_entry`]).
//!
//! [`FactStore`]: crosscut_contracts::store::FactStore
//! [`HashCacheStore`]: crosscut_contracts::store::HashCacheStore

#[path = "../../../../tests/support/registry_store_conformance.rs"]
#[macro_use]
mod conformance;
mod fact_store;
mod hash_cache_store;
mod support;

use std::sync::Arc;

use crosscut_contracts::store::RegistryStore;

fn sqlite() -> Arc<dyn RegistryStore> {
    Arc::new(support::Scratch::new("registry-conformance"))
}

registry_store_conformance!(sqlite_conformance, conformance, sqlite);
