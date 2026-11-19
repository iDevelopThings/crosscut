//! Windows and Git adapter: checkout discovery, root identity and identifier minting.
//!
//! Implements the host interfaces from `crosscut-contracts`. Root identity is the 128-bit
//! `FILE_ID_INFO` value, never the 64-bit file index. Walking, watching and process
//! supervision arrive in later milestones. This crate builds for Windows only.

mod identity;
mod ids;
mod probe;

pub use ids::RandomIds;
pub use probe::GitCheckoutProbe;
