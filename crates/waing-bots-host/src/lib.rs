//! Local Bots service. The supervising process owns the only mutable connection.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use waing_bots_wire::Fault;
use std::path::Path;

#[cfg(feature = "extensions")]
pub mod runner {
    pub mod provider;
}
mod homes;
pub mod ipc;
mod local_db;
mod store;
pub use store::{BotStatus, Host, chats};
pub mod identity;
pub mod orchestration;

pub type Result<T> = std::result::Result<T, Fault>;

fn fault(code: &'static str) -> Fault {
    Fault::new(code)
}

pub fn open(root: &Path) -> Result<Host> {
    store::open(root, false)
}

#[cfg(test)]
fn test_profile() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

mod reconcile;
pub use reconcile::{RecoveryState, ToolOutput};
pub mod supervisor;

pub mod runs;
pub mod session_adapter;
pub mod turns;

pub mod delegation;
pub mod groups;
pub mod items;
pub mod memory;
pub mod schedules;

pub mod ingress;
pub mod outbox;
pub mod pairing;
pub mod provider_routing;
pub mod share_devices;

pub mod bot_mcp;
pub mod bridge;
pub mod telegram_host;
mod telegram_threads;
pub mod provider_host;

pub mod imports;
pub mod proposals;
pub mod sharing;

#[cfg(test)]
mod digest_pins;
#[cfg(test)]
mod recovery_cuts;

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;

#[cfg(feature = "google")]
pub mod workspace_consent;
