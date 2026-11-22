//! The store contracts of `crates/contracts/src/store.rs`, run against the SQLite store, each
//! case on a new database file.
//!
//! - `sqlite_conformance`: the shared [`RegistryStore`] suite, which the service tests'
//!   in-memory store runs too.
//! - [`fact_store`], [`hash_cache_store`], [`view_store`] with [`view_collection`], and
//!   [`symbol_index`]: the
//!   [`FactStore`], [`HashCacheStore`], [`ViewStore`] and [`SymbolIndex`] contracts, written
//!   only against those traits, [`RegistryStore`] for setup, and a clock the test sets, so
//!   they can become shared suites the same way. [`model`] is the brute-force model the
//!   view and lookup suites compare with.
//! - [`scale`]: an ignored run at the plan's workload that prints write hold times and
//!   lookup latencies, as evidence rather than an assertion.
//!
//! [`FactStore`]: crosscut_contracts::store::FactStore
//! [`HashCacheStore`]: crosscut_contracts::store::HashCacheStore
//! [`ViewStore`]: crosscut_contracts::store::ViewStore
//! [`SymbolIndex`]: crosscut_contracts::store::SymbolIndex

#[path = "../../../../tests/support/registry_store_conformance.rs"]
#[macro_use]
mod conformance;
mod fact_store;
mod hash_cache_store;
mod model;
mod scale;
mod support;
mod symbol_index;
mod view_collection;
mod view_store;
mod workload;

use std::sync::Arc;

use crosscut_contracts::store::RegistryStore;

fn sqlite() -> Arc<dyn RegistryStore> {
    Arc::new(support::Scratch::new("registry-conformance"))
}

registry_store_conformance!(sqlite_conformance, conformance, sqlite);
