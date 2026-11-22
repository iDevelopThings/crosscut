//! Shared domain identities, revision-scoped values and provider interfaces.
//!
//! Keep this crate independent of wire formats, operating systems, databases and language backends.
//! A language is an opaque value its plugin declares. Nothing here lists or branches on languages.

pub mod analysis;
pub mod anchor;
pub mod capability;
pub mod edit;
pub mod error;
pub mod evidence;
pub mod fair;
pub mod graph;
pub mod host;
pub mod manage;
pub mod plugin;
pub mod project;
pub mod resource;
pub mod revision;
pub mod scope;
pub mod semantic;
pub mod settings;
pub mod source;
pub mod store;
pub mod walk;
pub mod workspace;

use std::future::Future;
use std::pin::Pin;

/// The future type returned by object-safe asynchronous interfaces.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
