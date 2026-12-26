//! Offline Workspace contracts are available even in the connector-free host.
#[path = "../../../shared/google_services.rs"]
mod contract;
pub use contract::*;

#[cfg(test)]
mod tests;
