//! Real terminal jobs: cleanup of every child, lingering helpers, lost input,
//! bounded output and the host terminal.
#![cfg(unix)]
#[allow(dead_code)]
mod parity_tools_support;
use parity_tools_support::{Held, hold};
use std::{
    fs::{self, File},
    path::Path,
    time::{Duration, Instant},
};
use waing_host::processes::*;

const ID: &str = "proc_0123456789abcdef0123456789abcdef";
const PTY: Option<(u16, u16)> = Some((24, 80));
fn owner() -> Owner {
    Owner {
        app: "a".into(),
        workspace: "w".into(),
        origin: Origin::Agent,
    }
}

struct Job {
    process: Process<LocalTransport>,
    start: Instant,
}
impl Job {
    fn new(
        dir: &Path,
        script: &str,
        terminal: Option<(u16, u16)>,
        yield_ms: u64,
        timeout: Option<u64>,
    ) -> Self {
        let child = LocalTransport::spawn(
            &File::open(dir).unwrap(),
            Path::new("/bin/bash"),
            &["--noprofile", "--norc", "-c", script],
            terminal,
        )
        .expect("transport starts");
        Self {
            process: Process::new(owner(), ID, child, yield_ms, timeout, 1 << 20).unwrap(),
            start: Instant::now(),
        }
    }
    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn step_with(&mut self, cancel: bool) -> State {
        std::thread::sleep(Duration::from_millis(2));
        let ms = self.ms();
        match self.process.advance(ms, cancel) {
            Ok(state) => state,
            Err(Error::WaitCancelled) => State::Detached,
            Err(e) => panic!("{e:?}"),
        }
    }
    fn step(&mut self) -> State {
        self.step_with(false)
    }
    fn text(&self) -> String {
        self.process.page(&owner(), 0, 51200).unwrap().to_owned()
    }
    fn until(&mut self, wanted: &str) {
        let end = Instant::now() + Duration::from_secs(5);
        while !self.text().contains(wanted) {
            assert!(
                Instant::now() < end,
                "missing {wanted:?}: {:?}",
                self.text()
            );
            self.step();
        }
    }
    fn settle_with(&mut self, cancel: bool, limit: Duration) -> State {
        let end = Instant::now() + limit;
        loop {
            let state = self.step_with(cancel);
            if terminal(state) {
                return state;
            }
            assert!(Instant::now() < end, "stuck in {state:?}");
        }
    }
    fn settle(&mut self) -> State {
        self.settle_with(false, Duration::from_secs(8))
    }
}
fn terminal(state: State) -> bool {
    matches!(
        state,
        State::Exited(_) | State::TimedOut | State::Terminated | State::Failed
    )
}

/// A helper that leaves the terminal's session and ignores TERM and hangup.
fn escapee() -> String {
    let setup = "POSIX::setsid(); $SIG{TERM}=\"IGNORE\"; $SIG{HUP}=\"IGNORE\";";
    format!("{} >/dev/null 2>&1 & wait", hold("alive", setup))
}

#[cfg(target_os = "macos")]
#[test]
fn pty_timeout_reaches_a_helper_that_left_the_session() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = Job::new(d.path(), &escapee(), PTY, 0, Some(1000));
    assert_eq!(job.settle(), State::TimedOut);
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

#[cfg(target_os = "macos")]
#[test]
fn pty_kill_reaches_a_helper_that_left_the_session() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = Job::new(d.path(), &escapee(), PTY, 0, None);
    alive.started(1);
    for _ in 0..100 {
        job.step();
    }
    let ms = job.ms();
    job.process.stop(&owner(), Signal::Kill, ms).unwrap();
    assert_eq!(job.settle(), State::Terminated);
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

#[cfg(target_os = "macos")]
#[test]
fn pty_cancel_reaches_a_helper_that_left_the_session() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = Job::new(d.path(), &escapee(), PTY, 60_000, None);
    alive.started(1);
    for _ in 0..100 {
        assert_eq!(job.step(), State::Foreground);
    }
    assert_eq!(
        job.settle_with(true, Duration::from_secs(5)),
        State::Terminated
    );
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

#[cfg(target_os = "macos")]
#[test]
fn dropping_a_pty_job_reaches_a_helper_that_left_the_session() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = Job::new(d.path(), &escapee(), PTY, 0, None);
    alive.started(1);
    for _ in 0..100 {
        job.step();
    }
    drop(job);
    assert!(alive.released(1));
}

/// Job control gives the helper its own group on the same terminal.
#[cfg(target_os = "macos")]
#[test]
fn pty_timeout_reaches_a_helper_in_another_group() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let helper = hold("alive", "$SIG{TERM}=\"IGNORE\"; $SIG{HUP}=\"IGNORE\";");
    let script = format!("set -m; {helper} >/dev/null 2>&1 & wait");
    let mut job = Job::new(d.path(), &script, PTY, 0, Some(1000));
    assert_eq!(job.settle(), State::TimedOut);
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

/// A helper in the command's own group that prints until it is stopped. It
/// ignores the hangup a terminal sends when its leader exits.
fn printer() -> String {
    let body = r#"$SIG{HUP}="IGNORE"; open A,">alive"; syswrite A,"x"; $|=1; for(1..600){print "tick\n"; select undef,undef,undef,.05; last if -e "stop"}"#;
    format!("trap '' HUP; /usr/bin/perl -e '{body}' & exit 0")
}

/// macOS revokes a terminal when its session leader exits, so there nothing
/// can keep printing to it; Linux only hangs up the foreground group.
fn lingering_modes() -> Vec<Option<(u16, u16)>> {
    if cfg!(target_os = "macos") {
        vec![None]
    } else {
        vec![None, PTY]
    }
}

/// Run until the leader has exited and the helper is still printing.
fn lingering(d: &Path, terminal: Option<(u16, u16)>, yield_ms: u64, timeout: Option<u64>) -> Job {
    let mut job = Job::new(d, &printer(), terminal, yield_ms, timeout);
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let state = job.step();
        if state == State::Draining && job.text().contains("tick\ntick\n") {
            return job;
        }
        assert!(
            Instant::now() < end,
            "never lingered: {state:?}, terminal={terminal:?}"
        );
    }
}

#[test]
fn stop_ends_a_helper_that_keeps_printing_after_the_leader_exits() {
    for terminal in lingering_modes() {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        let mut job = lingering(d.path(), terminal, 0, None);
        let ms = job.ms();
        job.process.stop(&owner(), Signal::Terminate, ms).unwrap();
        // The leader's own exit status is kept.
        assert_eq!(
            job.settle_with(false, Duration::from_secs(4)),
            State::Exited(0),
            "terminal={terminal:?}"
        );
        assert!(alive.released(1), "helper survived, terminal={terminal:?}");
    }
}

#[test]
fn timeout_ends_a_helper_that_keeps_printing_after_the_leader_exits() {
    for terminal in lingering_modes() {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        let mut job = lingering(d.path(), terminal, 0, Some(1000));
        assert_eq!(
            job.settle_with(false, Duration::from_secs(5)),
            State::Exited(0),
            "terminal={terminal:?}"
        );
        assert!(job.start.elapsed() < Duration::from_secs(5));
        assert!(alive.released(1), "helper survived, terminal={terminal:?}");
    }
}

#[test]
fn cancel_ends_a_helper_that_keeps_printing_after_a_foreground_leader_exits() {
    for terminal in lingering_modes() {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        let mut job = lingering(d.path(), terminal, 60_000, None);
        assert_eq!(
            job.settle_with(true, Duration::from_secs(4)),
            State::Exited(0),
            "terminal={terminal:?}"
        );
        assert!(alive.released(1), "helper survived, terminal={terminal:?}");
    }
}

/// Cancelling a wait on a detached job never stops it, even while it drains.
#[test]
fn cancel_leaves_a_detached_job_and_its_lingering_helper_alone() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = lingering(d.path(), None, 0, None);
    for _ in 0..50 {
        let ms = job.ms();
        assert_eq!(job.process.advance(ms, true), Err(Error::WaitCancelled));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(alive.held());
    let ms = job.ms();
    job.process.stop(&owner(), Signal::Kill, ms).unwrap();
    assert_eq!(
        job.settle_with(false, Duration::from_secs(4)),
        State::Exited(0)
    );
    assert!(alive.released(1));
}

/// Input that was accepted but could never be delivered because the child had
/// closed its input and then exited is reported, with the real exit status.
#[test]
fn accepted_input_a_finished_child_never_received_is_reported() {
    let d = tempfile::tempdir().unwrap();
    // The child waits on a FIFO, so it exits as soon as it is told to.
    let go = d.path().join("go");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&go)
            .status()
            .unwrap()
            .success()
    );
    let mut job = Job::new(
        d.path(),
        "exec 0<&-; echo READY; read _ < go",
        None,
        0,
        None,
    );
    job.until("READY");
    assert!(!job.process.input_lost());
    assert_eq!(job.process.input(&owner(), b"PING\n", false), Ok(5));
    fs::write(&go, "\n").unwrap();
    assert_eq!(job.settle(), State::Exited(0));
    assert!(job.process.input_lost(), "lost input was not reported");
    let record = job.process.completion().unwrap();
    assert!(record.input_lost());
    // A record without the loss is the same as before this field existed.
    let clean = Job::new(d.path(), "exit 0", None, 0, None);
    let mut clean = clean;
    assert_eq!(clean.settle(), State::Exited(0));
    let json = serde_json::to_value(clean.process.completion().unwrap()).unwrap();
    assert!(json.get("input_lost").is_none(), "{json}");
    assert!(!clean.process.input_lost());
}

#[test]
fn pty_output_pages_split_only_between_whole_characters() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(
        d.path(),
        // No line end: once in a few hundred runs a macOS terminal sends
        // `\r\r\n` for the last line end of its session (known issue K23).
        "for i in $(seq 1000); do printf 'a\\360\\237\\230\\200'; done; printf end",
        PTY,
        0,
        None,
    );
    assert_eq!(job.settle(), State::Exited(0));
    let text = job.text();
    assert_eq!(text.len(), 5000 + 3);
    let mut cursor = 0;
    let mut joined = String::new();
    while cursor < text.len() {
        let page = job.process.page(&owner(), cursor, 7).unwrap();
        assert!(!page.is_empty() && page.len() <= 7);
        joined.push_str(page);
        cursor += page.len();
    }
    assert_eq!(joined, text);
    // A page too small for the next character is an explicit error.
    assert_eq!(job.process.page(&owner(), 1, 3), Err(Error::Capacity));
    // A cursor inside a character is refused.
    assert_eq!(job.process.page(&owner(), 2, 8), Err(Error::Cursor));
}

#[test]
fn pty_flood_of_wide_characters_stops_at_the_bound_on_a_whole_character() {
    let d = tempfile::tempdir().unwrap();
    let child = LocalTransport::spawn(
        &File::open(d.path()).unwrap(),
        Path::new("/bin/bash"),
        &["-c", "while :; do printf '\\360\\237\\230\\200'; done"],
        PTY,
    )
    .unwrap();
    // Not a multiple of four, so the last character cannot fit.
    let mut process = Process::new(owner(), ID, child, 0, None, 4098).unwrap();
    let start = Instant::now();
    let error = loop {
        assert!(start.elapsed() < Duration::from_secs(5), "never bounded");
        match process.advance(start.elapsed().as_millis() as u64, false) {
            Ok(_) => std::thread::sleep(Duration::from_millis(2)),
            Err(error) => break error,
        }
    };
    assert_eq!(error, Error::OutputLimit);
    let text = process.page(&owner(), 0, 51200).unwrap();
    assert_eq!(text.len(), 4096);
    assert!(text.chars().all(|c| c == '😀'));
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "limit never settled"
        );
        match process
            .advance(start.elapsed().as_millis() as u64, false)
            .unwrap()
        {
            State::Stopping | State::Draining => std::thread::sleep(Duration::from_millis(5)),
            State::Failed => break,
            state => panic!("unexpected state after output limit: {state:?}"),
        }
    }
    assert!(process.completion().is_some());
    assert_eq!(process.page(&owner(), 0, 51200).unwrap().len(), 4096);
}

fn crash(inner: &str, code: &str) {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let exe = std::env::current_exe().unwrap();
    let script = format!(
        "stty -g > before; '{}' {inner} --exact --ignored --nocapture --test-threads=1 \
         > inner.log 2>&1; echo $? > status; stty -g > after",
        exe.display()
    );
    let mut job = Job::new(d.path(), &script, PTY, 0, None);
    assert_eq!(
        job.settle_with(false, Duration::from_secs(15)),
        State::Exited(0)
    );
    let read = |name: &str| fs::read_to_string(d.path().join(name)).unwrap();
    assert_eq!(read("status").trim(), code, "{}", read("inner.log"));
    assert!(
        fs::exists(d.path().join("raw")).unwrap(),
        "{}",
        read("inner.log")
    );
    let before = read("before");
    assert!(!before.trim().is_empty());
    assert_eq!(before, read("after"), "the host terminal was changed");
    // The crashed engine's own terminal hung up, which ended its command.
    assert!(alive.released(1), "the command outlived its engine");
}

/// The engine that owns a raw-mode terminal job dies. The engine runs with the
/// host terminal as its own input, so any change it made to that terminal
/// would show; the job's raw mode stays on the job's own terminal, which hangs
/// up and ends the job.
#[test]
fn host_terminal_is_unchanged_when_the_engine_crashes() {
    crash("crash_inner_abort", "134")
}

#[test]
fn host_terminal_is_unchanged_when_the_engine_is_interrupted() {
    crash("crash_inner_interrupt", "130")
}

/// Runs inside `crash`, as the engine, with the host terminal as its input.
fn crash_inner(end: impl FnOnce()) {
    let child = LocalTransport::spawn(
        &File::open(".").unwrap(),
        Path::new("/bin/bash"),
        &[
            "-c",
            &format!(
                "stty raw -echo -isig; : > raw; exec {}",
                hold("alive", "open U,\">up\"; close U;")
            ),
        ],
        PTY,
    )
    .unwrap();
    let mut process = Process::new(owner(), ID, child, 0, None, 1 << 20).unwrap();
    let start = Instant::now();
    // The holder says when it runs. An engine that died before that would
    // hang up a helper that never started, and the test would prove nothing.
    while !Path::new("up").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        process
            .advance(start.elapsed().as_millis() as u64, false)
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    end();
    unreachable!();
}

#[test]
#[ignore = "run by host_terminal_is_unchanged_when_the_engine_crashes"]
fn crash_inner_abort() {
    crash_inner(|| std::process::abort())
}

#[test]
#[ignore = "run by host_terminal_is_unchanged_when_the_engine_is_interrupted"]
fn crash_inner_interrupt() {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: this signals only the current process.
    crash_inner(|| unsafe {
        kill(std::process::id() as i32, 2);
        std::thread::sleep(Duration::from_secs(5));
    })
}

/// Tools item 23: Ctrl-C on a terminal reaches its foreground group only, not
/// a recorded helper that left the terminal's session.
#[test]
fn interrupt_on_a_terminal_reaches_only_its_foreground_group() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let setup = "POSIX::setsid(); $SIG{INT}=sub{open F,\">interrupted\"; close F};";
    let script = format!(
        "trap 'echo caught; exit 5' INT; {} >/dev/null 2>&1 & echo READY; while :; do sleep 0.05; done",
        hold("alive", setup)
    );
    let mut job = Job::new(d.path(), &script, PTY, 60_000, None);
    alive.started(1);
    job.until("READY");
    // Let the supervisor record the helper before the interrupt.
    for _ in 0..100 {
        job.step();
    }
    job.process.interrupt(&owner()).unwrap();
    assert_eq!(job.settle(), State::Exited(5));
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !d.path().join("interrupted").exists(),
        "a helper outside the terminal's foreground group was interrupted"
    );
}
