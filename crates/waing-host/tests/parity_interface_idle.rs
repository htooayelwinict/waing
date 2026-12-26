#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Processor time is process-wide, so one test in its own binary measures it.
#[path = "parity_interface_support/mod.rs"]
mod support;
use std::time::{Duration, Instant};
use support::*;

unsafe extern "C" {
    fn clock() -> std::ffi::c_ulong;
}
fn processor() -> Duration {
    // SAFETY: clock takes no arguments. POSIX fixes its unit at one microsecond.
    Duration::from_micros(unsafe { clock() } as u64)
}

#[test]
fn a_long_history_costs_little_processor_time() {
    session(|p, _, _, _| {
        p.press("long\r");
        p.expect("last row");
        std::thread::sleep(Duration::from_millis(300));
        let (wall, used) = (Instant::now(), processor());
        std::thread::sleep(Duration::from_millis(1000));
        let (wall, used) = (wall.elapsed(), processor() - used);
        assert!(used * 5 < wall, "used {used:?} of {wall:?} while idle");

        let used = processor();
        for _ in 0..20 {
            p.press("k");
            p.expect("k");
        }
        let used = processor() - used;
        assert!(used < Duration::from_millis(500), "20 keys used {used:?}");
        p.press("\x15/exit\r");
    });
}
