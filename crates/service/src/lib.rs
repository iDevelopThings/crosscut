//! Workspace registration, revisions, scheduling, query routing and edit application.
//!
//! Use provider interfaces from contracts. The daemon composition root supplies concrete implementations.

mod analysis;
mod anchors;
mod candidates;
pub mod changes;
mod edges;
pub mod edit;
pub mod graph;
mod impact;
pub mod indexer;
pub mod inputs;
mod lines;
mod links;
pub mod maintenance;
pub(crate) mod reads;
pub mod refs;
pub mod registry;
pub mod semantic;
mod slots;
pub mod snapshot;
mod unsupported;
pub mod watches;
