//! WP-A2 row ports. Each case names its row-table ID and the Orca case it follows; see
//! docs/superpowers/evidence/2026-12-18-wpa2-bots-rows/row-table.md.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{Host, open, turns::Audience};
use std::os::unix::fs::PermissionsExt;

fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("r", "bot").unwrap();
    h.sharing(&Audience::Owner, true, true).unwrap();
    h.membership("r", &Audience::Owner, "alice", true, 0).unwrap();
    (d, h)
}
fn alice() -> Audience {
    Audience::Teammate("alice".into())
}
macro_rules! denied {
    ($e:expr,$code:literal) => {
        assert_eq!($e.unwrap_err().code, $code)
    };
}

#[path = "orca_rows/items.rs"]
mod items;
#[path = "orca_rows/work.rs"]
mod work;
#[path = "orca_rows/memory.rs"]
mod memory;
#[path = "orca_rows/always.rs"]
mod always;
#[path = "orca_rows/waiting.rs"]
mod waiting;
#[path = "orca_rows/review.rs"]
mod review;
