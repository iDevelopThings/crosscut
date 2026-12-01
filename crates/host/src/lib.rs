//! Windows and Git adapter: checkout discovery, root identity, the wall clock and identifier
//! minting.
//!
//! Implements the host interfaces from `crosscut-contracts`. Root identity is the 128-bit
//! `FILE_ID_INFO` value, never the 64-bit file index. Each Git process runs in its own job
//! object so it can be stopped with its descendants. The index walk lists a workspace view's
//! files and their stat under Git's ignore rules, and takes no content from Git's index.
//! The source reader reads working files without blocking editors, and a Git tree's files as a fresh checkout writes them. The watch reads each checkout root's change notifications and synchronises a call with a cookie file (ADR 0006 §3). Base checkouts are written from a tree through the same pipeline and prepared through the job-backed process host. This crate builds for Windows only.

mod base;
mod budget;
mod changes;
mod clock;
mod identity;
mod ids;
mod probe;
mod process;
mod settings;
mod source;
mod spawn;
mod usage;
mod walk;
mod watch;
mod write;

pub use base::{
    BUDGET_FULL, BaseCheckoutOptions, BaseCheckoutStore, BaseCheckoutUsage,
    DEFAULT_DISK_BUDGET_BYTES, DEFAULT_GRACE,
};
pub use budget::{Grant, MachineBudget};
pub use clock::SystemClock;
pub use ids::RandomIds;
pub use probe::GitCheckoutProbe;
pub use settings::FileSettings;
pub use source::GitSourceReader;
pub use spawn::{Accounting, JobProcessHost};
pub use usage::ProcessTreeMeter;
pub use walk::CheckoutWalker;
pub use watch::{COOKIE_PREFIX, DirectoryWatcher, WatchOptions, is_remote};
pub use write::FileWriter;
