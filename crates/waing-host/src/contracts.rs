//! Compatibility exports for the application upgrade reader.
pub use waing_core::contracts::*;

#[cfg(unix)]
#[path = "upgrade.rs"]
pub mod upgrade;
