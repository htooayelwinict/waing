//! Owned pipe and PTY transports driven through the process supervisor.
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
fn owner() -> Owner {
    Owner {
        app: "a".into(),
        workspace: "w".into(),
        origin: Origin::Agent,
    }
}
fn stranger() -> Owner {
    Owner {
        origin: Origin::User,
        ..owner()
    }
}

struct Job {
    process: Process<LocalTransport>,
    start: Instant,
}
impl Job {
    fn new(dir: &Path, script: &str, terminal: Option<(u16, u16)>, timeout: Option<u64>) -> Self {
        let child = LocalTransport::spawn(
            &File::open(dir).unwrap(),
            Path::new("/bin/bash"),
            &["--noprofile", "--norc", "-c", script],
            terminal,
        )
        .expect("transport starts");
        Self {
            process: Process::new(owner(), ID, child, 0, timeout, 1 << 20).unwrap(),
            start: Instant::now(),
        }
    }
    fn step(&mut self) -> State {
        std::thread::sleep(Duration::from_millis(2));
        let ms = self.start.elapsed().as_millis() as u64;
        self.process.advance(ms, false).unwrap()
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
    fn settle(&mut self) -> State {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            let state = self.step();
            if matches!(
                state,
                State::Exited(_) | State::TimedOut | State::Terminated | State::Failed
            ) {
                return state;
            }
            assert!(
                Instant::now() < end,
                "stuck in {state:?}: {:?}",
                self.text()
            );
        }
    }
}

/// The leader's PID, for reaping our own child behind the supervisor's back.
fn leader(dir: &Path) -> i32 {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let text = fs::read_to_string(dir.join("leader")).unwrap_or_default();
        if let Ok(pid) = text.trim().parse() {
            return pid;
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn reap_elsewhere(pid: i32) {
    unsafe extern "C" {
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    // SAFETY: the status pointer is valid and the PID is our own child.
    assert_eq!(unsafe { waitpid(pid, &mut 0, 0) }, pid);
}

#[test]
fn pipe_input_is_ordered_then_closed() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(d.path(), "cat; echo end", None, None);
    assert_eq!(job.process.input(&owner(), b"first\n", false), Ok(6));
    assert_eq!(job.process.input(&owner(), b"second\n", true), Ok(7));
    assert_eq!(job.settle(), State::Exited(0));
    assert_eq!(job.text(), "first\nsecond\nend\n");
}

#[test]
fn blocked_reader_bounds_input_without_losing_accepted_bytes() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(
        d.path(),
        "until [ -e go ]; do sleep 0.02; done; wc -c",
        None,
        None,
    );
    let chunk = [b'x'; 16384];
    let mut accepted = 0;
    let refused = (0..32).find_map(|_| match job.process.input(&owner(), &chunk, false) {
        Ok(n) => {
            accepted += n;
            None
        }
        Err(e) => Some(e),
    });
    assert_eq!(refused, Some(Error::InputLimit));
    assert!(matches!(job.step(), State::Detached), "child was stopped");
    fs::write(d.path().join("go"), "").unwrap();
    while job.process.input(&owner(), b"", true) == Err(Error::InputLimit) {
        job.step();
    }
    assert_eq!(job.settle(), State::Exited(0));
    assert_eq!(job.text().trim(), accepted.to_string());
}

#[test]
fn closed_child_input_fails_and_reaps() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let mut job = Job::new(
        d.path(),
        "exec 0<&- 9>alive; printf x >&9; echo READY; while :; do sleep 0.05; done",
        None,
        None,
    );
    job.until("READY");
    let _ = job.process.input(&owner(), b"PING\n", false);
    assert_eq!(job.settle(), State::Failed);
    assert!(alive.released(1));
}

#[test]
fn unread_input_does_not_fail_a_finished_child() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(d.path(), "sleep 0.1; echo ok", None, None);
    while job.process.input(&owner(), &[b'x'; 16384], false).is_ok() {}
    assert_eq!(job.settle(), State::Exited(0));
    assert_eq!(job.text(), "ok\n");
}

#[test]
fn pty_child_has_a_controlling_terminal_and_reads_input() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(
        d.path(),
        "test -t 0 && test -t 1 && : </dev/tty && stty size; read line; echo got=$line",
        Some((30, 90)),
        None,
    );
    job.until("30 90");
    job.process.input(&owner(), b"hello\n", false).unwrap();
    assert_eq!(job.settle(), State::Exited(0));
    assert!(job.text().ends_with("got=hello\n"), "{:?}", job.text());
}

#[test]
fn pty_rejects_pipe_eof_and_keeps_input_open() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(d.path(), "read v; echo value=$v", Some((24, 80)), None);
    assert_eq!(
        job.process.input(&owner(), b"partial", true),
        Err(Error::Invalid)
    );
    job.process.input(&owner(), b"complete\n", false).unwrap();
    assert_eq!(job.settle(), State::Exited(0));
    assert!(job.text().contains("value=complete\n"), "{:?}", job.text());
}

#[test]
fn resize_updates_the_child_and_checks_owner_bounds_and_mode() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(
        d.path(),
        "echo READY; read go; stty size",
        Some((24, 80)),
        None,
    );
    job.until("READY");
    assert_eq!(
        job.process.resize(&stranger(), 40, 120),
        Err(Error::Unknown)
    );
    for (rows, cols) in [(1, 80), (201, 80), (24, 19), (24, 501)] {
        assert_eq!(
            job.process.resize(&owner(), rows, cols),
            Err(Error::Invalid)
        );
    }
    job.process.resize(&owner(), 40, 120).unwrap();
    job.process.input(&owner(), b"\n", false).unwrap();
    assert_eq!(job.settle(), State::Exited(0));
    assert!(job.text().contains("40 120"), "{:?}", job.text());
    assert_eq!(job.process.resize(&owner(), 40, 120), Err(Error::Closed));
    let mut pipe = Job::new(d.path(), "sleep 30", None, None);
    assert_eq!(pipe.process.resize(&owner(), 40, 120), Err(Error::Invalid));
}

#[test]
fn interrupt_reaches_the_child_only_for_its_owner() {
    let d = tempfile::tempdir().unwrap();
    for terminal in [None, Some((24, 80))] {
        let mut job = Job::new(
            d.path(),
            "trap 'echo caught; exit 5' INT; echo READY; while :; do sleep 0.05; done",
            terminal,
            None,
        );
        job.until("READY");
        assert_eq!(job.process.interrupt(&stranger()), Err(Error::Unknown));
        job.process.interrupt(&owner()).unwrap();
        assert_eq!(job.settle(), State::Exited(5));
        assert!(job.text().contains("caught"));
        assert_eq!(job.process.interrupt(&owner()), Err(Error::Closed));
    }
}

#[test]
fn dropping_a_pty_job_reaps_its_process_group() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!("{} & wait", hold("alive", ""));
    let job = Job::new(d.path(), &script, Some((24, 80)), None);
    alive.started(1);
    drop(job);
    assert!(alive.released(1));
}

#[test]
fn leader_exit_ends_a_descendant_on_the_same_pty() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!("{} & sleep 0.4; echo done", hold("alive", ""));
    let mut job = Job::new(d.path(), &script, Some((24, 80)), None);
    assert_eq!(job.settle(), State::Exited(0));
    assert!(job.text().contains("done"));
    assert!(alive.released(1));
}

/// Session escape is tracked on macOS only. Other systems still contain the group.
#[cfg(target_os = "macos")]
#[test]
fn timeout_reaches_a_descendant_in_its_own_session() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let helper = hold("alive", "POSIX::setsid(); $SIG{TERM}=\"IGNORE\";");
    let script = format!("{helper} >/dev/null 2>&1 & wait");
    let mut job = Job::new(d.path(), &script, None, Some(2000));
    assert_eq!(job.settle(), State::TimedOut);
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

#[test]
fn relative_programs_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let result =
        LocalTransport::spawn(&File::open(d.path()).unwrap(), Path::new("bash"), &[], None);
    assert!(result.is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidInput));
}

#[cfg(target_os = "macos")]
#[test]
fn leader_exit_still_contains_a_session_escapee_holding_output() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!(
        "{} & sleep 0.6; echo done",
        hold("alive", "POSIX::setsid();")
    );
    let mut job = Job::new(d.path(), &script, None, None);
    assert_eq!(job.settle(), State::Exited(0));
    assert_eq!(job.text(), "done\n");
    assert!(alive.released(1));
    assert!(!job.process.cleanup_incomplete());
}

#[test]
fn child_reaped_elsewhere_is_never_signalled_and_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!("{} >/dev/null 2>&1 & echo $$ > leader", hold("alive", ""));
    let mut job = Job::new(d.path(), &script, None, None);
    alive.started(1);
    reap_elsewhere(leader(d.path()));
    assert_eq!(job.settle(), State::Failed);
    assert!(job.process.cleanup_incomplete());
    drop(job);
    std::thread::sleep(Duration::from_millis(100));
    assert!(alive.held(), "a group we no longer own was signalled");
}

#[test]
fn rejected_input_does_not_discard_output_in_progress() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(
        d.path(),
        "exec 0<&-; echo READY; until [ -e go ]; do sleep 0.02; done; \
         head -c 200000 /dev/zero | tr '\\0' x; echo END; sleep 0.2",
        None,
        None,
    );
    job.until("READY");
    fs::write(d.path().join("go"), "").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // Neither the break nor a second attempt may stop the writer.
    for _ in 0..2 {
        let _ = job.process.input(&owner(), b"PING\n", false);
    }
    assert_eq!(job.settle(), State::Failed);
    let tail = job.process.page(&owner(), 200_006, 100);
    assert_eq!(tail, Ok("END\n"));
}

#[test]
fn rejected_input_leaves_timeout_and_cancel_in_force() {
    for (timeout, cancel, expected) in [
        (Some(500), false, State::TimedOut),
        (None, true, State::Terminated),
    ] {
        let d = tempfile::tempdir().unwrap();
        let child = LocalTransport::spawn(
            &File::open(d.path()).unwrap(),
            Path::new("/bin/bash"),
            &["-c", "exec 0<&-; echo READY; while :; do sleep 0.05; done"],
            None,
        )
        .unwrap();
        let mut job = Job {
            process: Process::new(owner(), ID, child, 60_000, timeout, 1 << 20).unwrap(),
            start: Instant::now(),
        };
        job.until("READY");
        let _ = job.process.input(&owner(), b"PING\n", false);
        job.step();
        let start = Instant::now();
        loop {
            let ms = job.start.elapsed().as_millis() as u64;
            let state = job.process.advance(ms, cancel).unwrap();
            if !matches!(state, State::Foreground | State::Stopping | State::Draining) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        assert_eq!(job.step(), expected);
        assert!(start.elapsed() < Duration::from_millis(900));
    }
}

#[test]
fn direct_transport_delivers_queued_input_while_polled() {
    for wait in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let script = "until [ -e go ]; do sleep 0.02; done; wc -c > size";
        let mut child = LocalTransport::spawn(
            &File::open(d.path()).unwrap(),
            Path::new("/bin/bash"),
            &["-c", script],
            None,
        )
        .unwrap();
        // Named change (supervisor rewrite): the port holds no queue. A write
        // takes only what the pipe takes, and says so.
        let mut sent = 0;
        while let Ok(n) = child.write(&[b'x'; 16384]) {
            assert!(n > 0 && n <= 16384);
            sent += n;
        }
        child.close_input();
        fs::write(d.path().join("go"), "").unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        let code = loop {
            let code = if wait { child.wait(20) } else { child.exit() };
            if let Some(code) = code.unwrap() {
                break code;
            }
            assert!(Instant::now() < end, "input never arrived, wait={wait}");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(code, 0);
        let size = fs::read_to_string(d.path().join("size")).unwrap();
        assert_eq!(size.trim(), sent.to_string());
    }
}

#[test]
fn direct_transport_reports_input_that_cannot_be_delivered() {
    let d = tempfile::tempdir().unwrap();
    let mut child = LocalTransport::spawn(
        &File::open(d.path()).unwrap(),
        Path::new("/bin/bash"),
        &["-c", "exec 0<&-; : > closed; while :; do sleep 0.05; done"],
        None,
    )
    .unwrap();
    while !d.path().join("closed").exists() {
        std::thread::sleep(Duration::from_millis(2));
    }
    // Named change (supervisor rewrite): the refusal is the write's own result.
    let refused = child.write(b"x").unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::BrokenPipe);
    assert_eq!(child.exit().unwrap(), None, "exit reports only the child");
    assert!(child.write(b"y").is_err());
}

#[test]
fn transport_bounds_input_without_the_supervisor() {
    let d = tempfile::tempdir().unwrap();
    let mut child = LocalTransport::spawn(
        &File::open(d.path()).unwrap(),
        Path::new("/bin/sleep"),
        &["30"],
        None,
    )
    .unwrap();
    // Named change (supervisor rewrite): the bound is the pipe's own; the
    // supervisor's queue is tested in tests/processes.rs.
    assert!(child.write(&[0; 70_000]).unwrap() < 70_000);
    while child.write(&[0; 16384]).is_ok() {}
    assert_eq!(
        child.write(b"x").unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    child.close_input();
    assert!(child.write(b"x").is_err(), "accepted input after the end");
}

#[test]
fn dropping_a_pty_job_with_unread_output_is_bounded() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!("echo unread; exec {}", hold("alive", ""));
    let job = Job::new(d.path(), &script, Some((24, 80)), None);
    alive.started(1);
    let (done, finished) = std::sync::mpsc::channel();
    // Dropped elsewhere so a regression fails here instead of hanging.
    let Job { process, .. } = job;
    std::thread::spawn(move || {
        drop(process);
        let _ = done.send(());
    });
    assert!(finished.recv_timeout(Duration::from_millis(1500)).is_ok());
    assert!(alive.released(1));
}

#[test]
fn pty_output_limit_stops_a_flood() {
    let d = tempfile::tempdir().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let child = LocalTransport::spawn(
            &File::open(d.path()).unwrap(),
            Path::new("/usr/bin/yes"),
            &[],
            Some((24, 80)),
        )
        .unwrap();
        let mut job = Job {
            process: Process::new(owner(), ID, child, 0, None, 64).unwrap(),
            start: Instant::now(),
        };
        let error = loop {
            let ms = job.start.elapsed().as_millis() as u64;
            match job.process.advance(ms, false) {
                Ok(_) => std::thread::sleep(Duration::from_millis(2)),
                Err(error) => break error,
            }
        };
        // KILL is immediate. Keep advancing until the exit is observed,
        // without extending the flood test's original 1.5-second deadline.
        let state = job.settle();
        let completion = job.process.completion().expect("missing flood completion");
        let recovered = completion.recover(&owner(), ID, job.text().as_bytes());
        let _ = done.send((error, state, recovered));
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_millis(1500)),
        Ok((Error::OutputLimit, State::Failed, Ok(State::Failed)))
    );
}

#[test]
fn pty_names_a_terminal_type() {
    let d = tempfile::tempdir().unwrap();
    let mut job = Job::new(d.path(), "echo type=$TERM", Some((24, 80)), None);
    assert_eq!(job.settle(), State::Exited(0));
    assert_eq!(job.text(), "type=xterm-256color\n");
}

#[test]
fn no_control_signals_a_group_after_a_foreign_reap() {
    for (control, observed) in [
        ("interrupt", false),
        ("terminate", false),
        ("kill", false),
        ("drop", false),
        ("terminate", true),
        ("kill", true),
        ("drop", true),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        // The member restores the interrupt that background jobs ignore.
        let script = format!(
            "{} >/dev/null 2>&1 & echo $$ > leader",
            hold("alive", "$SIG{INT}=\"DEFAULT\";")
        );
        let mut child = LocalTransport::spawn(
            &File::open(d.path()).unwrap(),
            Path::new("/bin/bash"),
            &["-c", &script],
            None,
        )
        .unwrap();
        alive.started(1);
        // The exit may already be cached when someone else reaps the child.
        if observed {
            while child.exit().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        reap_elsewhere(leader(d.path()));
        match control {
            "interrupt" => {
                let mut job = Process::new(owner(), ID, child, 0, None, 64).unwrap();
                assert_eq!(job.interrupt(&owner()), Err(Error::Worker));
            }
            "terminate" => assert!(!child.signal(Signal::Terminate)),
            "kill" => assert!(!child.signal(Signal::Kill)),
            _ => drop(child),
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            alive.held(),
            "{control} signalled a group we no longer own, observed={observed}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn descendant_that_escapes_after_the_leader_exits_is_contained() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let helper = hold("alive", "select undef,undef,undef,0.9; POSIX::setsid();");
    let mut job = Job::new(
        d.path(),
        &format!("{helper} & sleep 0.4; exit 3"),
        None,
        None,
    );
    assert_eq!(job.settle(), State::Exited(3));
    assert!(alive.released(1));
}

/// The leader exits at 0.4 s and the output deadline falls about 1 s later.
#[cfg(target_os = "macos")]
#[test]
fn workers_forked_while_draining_are_contained() {
    use parity_tools_support::HOLD;
    let fork = "select undef,undef,undef,0.3; my $w=fork;";
    let cases = [
        // The recorded helper stays.
        (
            format!("{fork} if(!$w){{POSIX::setsid(); {HOLD} exit}} {HOLD}"),
            2,
        ),
        // It leaves at once.
        (format!("{fork} exit if $w; POSIX::setsid(); {HOLD}"), 1),
        // Its worker then does the same, so both links appear while draining.
        (
            format!(
                "{fork} exit if $w; POSIX::setsid(); {fork} exit if $w; POSIX::setsid(); {HOLD}"
            ),
            1,
        ),
    ];
    for (body, count) in cases {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        let script = format!(
            "/usr/bin/perl -MPOSIX -e 'POSIX::setsid(); open A,\">alive\"; \
             select undef,undef,undef,0.3; {body}' & sleep 0.4"
        );
        let mut job = Job::new(d.path(), &script, None, None);
        assert_eq!(job.settle(), State::Exited(0));
        assert!(alive.released(count), "worker survived: {body}");
        assert!(!job.process.cleanup_incomplete());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn recorded_escapee_is_left_alone_after_a_foreign_reap() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!(
        "{} & echo $$ > leader; until [ -e go ]; do sleep 0.02; done",
        hold("alive", "POSIX::setsid();")
    );
    let mut job = Job::new(d.path(), &script, None, None);
    alive.started(1);
    for _ in 0..200 {
        job.step();
    }
    fs::write(d.path().join("go"), "").unwrap();
    reap_elsewhere(leader(d.path()));
    assert_eq!(job.settle(), State::Failed);
    assert!(job.process.cleanup_incomplete());
    drop(job);
    std::thread::sleep(Duration::from_millis(100));
    assert!(alive.held());
}

#[test]
fn recorded_quiet_work_survives_a_clean_exit() {
    let d = tempfile::tempdir().unwrap();
    let mut member = Held::new(d.path(), "member");
    let mut session = Held::new(d.path(), "session");
    let script = format!(
        "{} >/dev/null 2>&1 & {} >/dev/null 2>&1 & sleep 0.5; echo done",
        hold("member", ""),
        hold("session", "POSIX::setsid();")
    );
    let mut job = Job::new(d.path(), &script, None, None);
    assert_eq!(job.settle(), State::Exited(0));
    assert!(!job.process.cleanup_incomplete());
    drop(job);
    std::thread::sleep(Duration::from_millis(200));
    assert!(member.held(), "group member was stopped");
    assert!(session.held(), "session helper was stopped");
}
