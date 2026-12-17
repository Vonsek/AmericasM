//! Platform features for server owners and script authors (4.0, stream P-platform).
//!
//! - [`protect`]: encrypted ("protected") resources and licence keys (P13).
//! - [`pure`]: pure mode, a server can refuse players who run extra client mods (P14).
//! - [`bans`]: hashed player keys and the platform-wide ban check (P15).
//! - [`screenshot`]: the rules for script-requested screenshots (P7).
//! - [`password`]: password hashing for scripts (P3).

#![forbid(unsafe_code)]

pub mod bans;
pub mod password;
pub mod protect;
pub mod pure;
pub mod screenshot;
