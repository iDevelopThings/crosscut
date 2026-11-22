//! Workspace registration, revisions, scheduling, query routing and edit application.
//!
//! Use provider interfaces from contracts. The daemon composition root supplies concrete implementations.

mod edges;
pub mod edit;
pub mod graph;
pub mod indexer;
pub mod inputs;
pub mod maintenance;
pub(crate) mod reads;
pub mod registry;
pub mod semantic;
mod slots;
pub mod snapshot;
pub mod watches;
