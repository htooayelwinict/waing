#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Termination while the session cannot act. The process under test ends by
//! signal, so the test runs itself again as a child.
#[path = "parity_interface_support/mod.rs"]
mod support;
use std::{
    fs::File,
    io::Read,
    os::fd::{FromRawFd, OwnedFd},
    os::unix::process::ExitStatusExt,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use support::*;

unsafe extern "C" {
    fn kill(process: i32, signal: i32) -> i32;
}
const CASE: &str = "PARITY_INTERFACE_STALLED";
const TERM: i32 = 15;

/// Runs only in the child, with the pseudo-terminal as standard input.
#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    // SAFETY: the parent passed an open terminal, and nothing else reads it.
    let terminal = unsafe { File::from_raw_fd(0) };
    let (mut app, _release) = App::new();
    if case == "owner" {
        app.lookup = Some(|_| {
            std::thread::sleep(Duration::from_secs(8));
            Ok(vec![])
        });
    }
    let code = waing_host::automation::run_terminal(&app, &terminal).unwrap();
    let log = app.log.into_inner().unwrap();
    if matches!(case.as_str(), "startup" | "prompt") {
        // No turn was submitted, so there is nothing to settle.
        assert_eq!(log, ["interactive true", "dispose"]);
    } else {
        assert!(
            log.ends_with(&["settled".into(), "dispose".into()]),
            "{log:?}"
        );
    }
    std::process::exit(code);
}

// A full Linux PTY can make space asynchronously even without a reader.
// Suspend slave output so the first write after entering raw mode blocks.
#[cfg(target_os = "linux")]
fn stall(slave: &File) {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn tcflow(fd: i32, action: i32) -> i32;
    }
    const TCOOFF: i32 = 0;
    // SAFETY: this is the open slave of the test's private PTY.
    assert_eq!(unsafe { tcflow(slave.as_raw_fd(), TCOOFF) }, 0);
}

// Darwin accepts writes into the queue even when output is suspended.
#[cfg(target_os = "macos")]
fn stall(slave: &File) {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::io::Write;
    let flags = fcntl_getfl(slave).unwrap();
    fcntl_setfl(slave, flags | OFlags::NONBLOCK).unwrap();
    while (&*slave).write(&[b'.'; 512]).is_ok() {}
    while (&*slave).write(b".").is_ok() {}
    fcntl_setfl(slave, flags).unwrap();
}

fn terminated(case: &str, keys: &str) -> ExitStatus {
    let (mut master, slave) = pair();
    let before = attrs(&slave);
    if case == "startup" {
        stall(&slave);
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child"])
        .env(CASE, case)
        .stdin(Stdio::from(OwnedFd::from(slave.try_clone().unwrap())))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while attrs(&slave) == before && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(2));
    }
    let mut person = Person::new(master.try_clone().unwrap());
    if case == "prompt" {
        assert!(person.expect("waing> ").contains("\x1b[?25l"));
    } else if case != "startup" {
        let _ = master.read(&mut [0; 4096]);
    }
    person.press(keys);
    std::thread::sleep(Duration::from_millis(500));
    let raw = attrs(&slave) != before;
    let sent = Instant::now();
    // SAFETY: the child is still owned here, so its process ID is not reused.
    assert_eq!(unsafe { kill(child.id() as i32, TERM) }, 0);
    let until = Instant::now() + Duration::from_secs(4);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > until {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let elapsed = sent.elapsed();
    assert!(raw, "{case}: the session never started");
    let status = status.unwrap_or_else(|| panic!("{case}: termination was ignored"));
    assert_eq!(attrs(&slave), before, "{case}: terminal left raw");
    if case == "startup" {
        // No reader freed any space until after death. The hide-cursor
        // callback is the final write in Session::start.
        let output = person.finish(|| true);
        assert!(!output.contains("\x1b[?25l"), "startup completed");
        assert!(
            elapsed >= Duration::from_secs(1),
            "did not wait for the watchdog grace period"
        );
    }
    status
}

#[test]
fn termination_does_not_wait_for_a_stalled_reader() {
    assert_eq!(terminated("output", "long\r").signal(), Some(TERM));
}

#[test]
fn termination_does_not_wait_for_a_slow_owner() {
    assert_eq!(terminated("owner", "/bots\r").signal(), Some(TERM));
}

#[test]
fn termination_does_not_wait_for_a_stalled_start() {
    assert_eq!(terminated("startup", "").signal(), Some(TERM));
}

#[test]
fn termination_at_the_prompt_returns_the_signal_exit_code() {
    assert_eq!(terminated("prompt", "").code(), Some(128 + TERM));
}

#[test]
fn a_slowly_settling_turn_still_exits_normally() {
    // The terminal is already restored, so nothing needs to end the process.
    assert_eq!(terminated("settling", "slow\r").code(), Some(128 + TERM));
}
