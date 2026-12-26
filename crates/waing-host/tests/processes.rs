use std::{cell::RefCell, io, rc::Rc};
use waing_host::processes::*;

const ID: &str = "proc_0123456789abcdef0123456789abcdef";
fn owner() -> Owner {
    Owner {
        app: "a".into(),
        workspace: "w".into(),
        origin: Origin::Agent,
    }
}

#[derive(Default)]
struct Child {
    exit: Option<i32>,
    signals: Vec<Signal>,
    closed: usize,
    writes: Vec<Vec<u8>>,
    eof: bool,
    zero: bool,
    unconfirmed: bool,
    stubborn: bool,
    broken: bool,
    monitor_error: bool,
    waits: Vec<u64>,
    /// The child is not reading, so writes would block.
    blocked: bool,
    /// What a scan finds; without it the double tracks no helpers.
    helpers: Option<Helpers>,
    /// A survivor keeps the output open after the kill.
    holds: bool,
}

#[derive(Clone, Default)]
struct Synthetic(Rc<RefCell<Child>>);
impl Port for Synthetic {
    fn exit(&mut self) -> io::Result<Option<i32>> {
        if std::mem::take(&mut self.0.borrow_mut().monitor_error) {
            return Err(io::ErrorKind::Other.into());
        }
        Ok(self.0.borrow().exit)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut c = self.0.borrow_mut();
        assert!(!c.eof);
        if c.broken && !c.writes.is_empty() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if c.zero {
            return Ok(0);
        }
        if c.blocked {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = data.len().min(2);
        c.writes.push(data[..n].to_vec());
        Ok(n)
    }

    /// The output ends once everything was killed, unless a survivor holds it.
    fn read(&mut self, _: &mut [u8]) -> io::Result<Option<usize>> {
        let c = self.0.borrow();
        Ok((c.signals.contains(&Signal::Kill) && !c.holds).then_some(0))
    }

    fn close_input(&mut self) {
        self.0.borrow_mut().eof = true;
    }

    fn signal(&mut self, s: Signal) -> bool {
        let mut c = self.0.borrow_mut();
        c.signals.push(s);
        if !c.unconfirmed && (s == Signal::Kill || !c.stubborn) {
            c.exit = Some(-9)
        }
        true
    }

    fn scan(&mut self) -> Helpers {
        self.0.borrow().helpers.unwrap_or(Helpers::Untracked)
    }

    fn wait(&mut self, ms: u64) -> io::Result<Option<i32>> {
        self.0.borrow_mut().waits.push(ms);
        self.exit()
    }

    fn release(&mut self) {
        self.0.borrow_mut().closed += 1
    }
}

fn job(yield_ms: u64, cap: usize) -> (Process<Synthetic>, Synthetic) {
    let c = Synthetic::default();
    let p = Process::new(owner(), ID, c.clone(), yield_ms, Some(100), cap).unwrap();
    (p, c)
}

#[test]
fn ordered() {
    let (mut p, c) = job(50, 64);
    for chunk in [
        b"A\r".as_slice(),
        b"\n\x1b[3",
        b"1m\xf0\x9f",
        b"\x98\x80\x1b]x",
        b"\x07B\r",
    ] {
        p.output(chunk).unwrap();
    }
    c.0.borrow_mut().exit = Some(0);
    p.tick(1, true, false).unwrap();
    assert_eq!(p.page(&owner(), 0, 64).unwrap(), "A\n😀B\n");
}

#[test]
fn cursor() {
    let (mut p, _) = job(0, 64);
    p.output("a😀b".as_bytes()).unwrap();
    assert_eq!(p.page(&owner(), 0, 3).unwrap(), "a");
    assert_eq!(p.page(&owner(), 2, 4), Err(Error::Cursor));
    assert_eq!(p.page(&owner(), 1, 4).unwrap(), "😀");
}

#[test]
fn overflow() {
    let (mut p, _) = job(0, 4);
    assert_eq!(p.output("ab😀".as_bytes()), Err(Error::OutputLimit));
    assert_eq!(p.page(&owner(), 0, 8).unwrap(), "ab");
    assert_eq!(p.tick(1, true, false), Ok(State::Failed));
}

#[test]
fn partial() {
    let (mut p, c) = job(0, 64);
    assert_eq!(p.input(&owner(), b"abcde", true), Ok(5));
    assert_eq!(
        c.0.borrow().writes,
        [b"ab".to_vec(), b"cd".to_vec(), b"e".to_vec()]
    );
    assert!(c.0.borrow().eof);
    assert_eq!(p.input(&owner(), b"x", false), Err(Error::Closed));
}

#[test]
fn zero() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().zero = true;
    // Named change (supervisor rewrite): accepted input is queued; a refusal
    // is reported by input_lost, and the job fails after the drain.
    assert_eq!(p.input(&owner(), b"x", false), Ok(1));
    assert!(p.input_lost());
    assert_eq!(p.tick(1, true, false), Ok(State::Detached));
    assert_eq!(p.tick(1001, true, false), Ok(State::Failed));
}

#[test]
fn limits() {
    let (mut p, c) = job(0, 64);
    assert_eq!(
        p.input(&owner(), &[0; 16385], false),
        Err(Error::InputLimit)
    );
    assert!(c.0.borrow().writes.is_empty());
}

#[test]
fn drain() {
    let (mut p, c) = job(50, 64);
    c.0.borrow_mut().exit = Some(7);
    assert_eq!(p.tick(1, false, false), Ok(State::Draining));
    p.output(b"last").unwrap();
    assert_eq!(p.tick(2, true, false), Ok(State::Exited(7)));
    assert_eq!(p.page(&owner(), 0, 4).unwrap(), "last");
    assert_eq!(p.output(b"x"), Err(Error::Closed));
}

#[test]
fn timeout() {
    let (mut p, c) = job(200, 64);
    c.0.borrow_mut().stubborn = true;
    assert_eq!(p.tick(100, false, false), Ok(State::Stopping));
    assert_eq!(p.tick(2099, false, false), Ok(State::Stopping));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    assert_eq!(p.tick(2100, true, false), Ok(State::TimedOut));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
    assert_eq!(c.0.borrow().closed, 1);
}

#[test]
fn natural() {
    let (mut p, c) = job(200, 64);
    c.0.borrow_mut().exit = Some(0);
    assert_eq!(p.tick(100, true, true), Ok(State::Exited(0)));
    drop(p);
    assert!(c.0.borrow().signals.is_empty());
    assert_eq!(c.0.borrow().closed, 1);
}

#[test]
fn foreground() {
    let (mut p, c) = job(10, 64);
    assert_eq!(p.tick(10, true, true), Ok(State::Terminated));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
}

#[test]
fn detached() {
    let (mut p, c) = job(0, 64);
    assert_eq!(p.tick(0, false, false), Ok(State::Detached));
    assert_eq!(p.tick(1, false, true), Err(Error::WaitCancelled));
    assert!(c.0.borrow().signals.is_empty());
    assert_eq!(p.tick(100, true, false), Ok(State::TimedOut));
}

#[test]
fn shutdown() {
    let (mut p, c) = job(0, 64);
    p.tick(0, false, false).unwrap();
    c.0.borrow_mut().stubborn = true;
    drop(p);
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
    assert_eq!(c.0.borrow().closed, 1);
}

#[test]
fn ownership() {
    let (mut p, c) = job(0, 64);
    let other = Owner {
        app: "b".into(),
        ..owner()
    };
    assert_eq!(p.input(&other, b"x", false), Err(Error::Unknown));
    assert!(c.0.borrow().writes.is_empty());
    assert_eq!(p.page(&other, 0, 1), Err(Error::Unknown));
}

#[test]
fn recovery() {
    for delay in [0, 50] {
        let (mut p, c) = job(delay, 64);
        p.tick(0, false, false).unwrap();
        p.output(b"done").unwrap();
        assert!(p.completion().is_none());
        c.0.borrow_mut().exit = Some(0);
        p.tick(1, true, false).unwrap();
        let record = p.completion().unwrap();
        let next = Owner {
            app: "b".into(),
            ..owner()
        };
        assert_eq!(record.recover(&next, ID, b"done"), Ok(State::Exited(0)));
        assert_eq!(record.recover(&next, ID, b"don"), Err(Error::Unknown));
        assert_eq!(
            record.recover(
                &Owner {
                    origin: Origin::User,
                    ..owner()
                },
                ID,
                b"done"
            ),
            Err(Error::Unknown)
        );
        assert_eq!(
            record.recover(
                &Owner {
                    workspace: "other".into(),
                    ..owner()
                },
                ID,
                b"done"
            ),
            Err(Error::Unknown)
        );
        assert_eq!(record.recover(&next, "other", b"done"), Err(Error::Unknown));
    }
}

fn rollback(reason: Error) {
    let c = Synthetic::default();
    c.0.borrow_mut().stubborn = true;
    let result = Process::new(owner(), ID, c.clone(), 5, None, 64)
        .unwrap()
        .handoff(|| Err(reason));
    assert!(result.is_err());
    assert_eq!(Rc::strong_count(&c.0), 1, "startup retained a transport");
    let child = c.0.borrow();
    assert_eq!(child.signals, [Signal::Terminate, Signal::Kill]);
    assert_eq!(child.waits, [2000, 2000]);
    assert!(child.exit.is_some());
    assert_eq!(child.closed, 1);
}

#[test]
fn startup_shutdown() {
    rollback(Error::Closed)
}

#[test]
fn worker_failure() {
    rollback(Error::Worker)
}

#[test]
fn live_capacity() {
    let (mut p, _) = job(0, 64);
    p.output("😀".as_bytes()).unwrap();
    for n in 1..4 {
        assert_eq!(p.page(&owner(), 0, n), Err(Error::Capacity));
    }
    assert_eq!(p.page(&owner(), 0, 4), Ok("😀"));
}

fn completed() -> Completion {
    let (mut p, c) = job(0, 64);
    p.output("😀".as_bytes()).unwrap();
    c.0.borrow_mut().exit = Some(0);
    p.tick(1, true, false).unwrap();
    p.completion().unwrap()
}

#[test]
fn durable_capacity() {
    let r = completed();
    for n in 1..4 {
        assert_eq!(r.page(&owner(), ID, "😀", 0, n), Err(Error::Capacity));
    }
    assert_eq!(r.page(&owner(), ID, "😀", 0, 4), Ok("😀"));
    assert_eq!(r.page(&owner(), ID, "😀", 1, 4), Err(Error::Cursor));
}

#[test]
fn scope() {
    let r = completed();
    assert_eq!(
        r.recover(
            &Owner {
                workspace: "other".into(),
                ..owner()
            },
            ID,
            "😀".as_bytes()
        ),
        Err(Error::Unknown)
    );
}

#[test]
fn truncated() {
    assert_eq!(completed().recover(&owner(), ID, b""), Err(Error::Unknown));
}

#[test]
fn reject_corrupt() {
    let mut v = serde_json::to_value(completed()).unwrap();
    v["state"] = serde_json::to_value(State::Detached).unwrap();
    let r: Completion = serde_json::from_value(v).unwrap();
    assert_eq!(
        r.recover(&owner(), ID, "😀".as_bytes()),
        Err(Error::Unknown)
    );
}

#[test]
fn ambiguous() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().broken = true;
    // Named change (supervisor rewrite): accepted, then reported lost.
    assert_eq!(p.input(&owner(), b"abc", true), Ok(3));
    assert!(p.input_lost());
    assert_eq!(p.input(&owner(), b"c", false), Err(Error::Closed));
    assert_eq!(c.0.borrow().writes, [b"ab"]);
    assert!(!c.0.borrow().eof);
}

#[test]
fn force() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().stubborn = true;
    p.stop(&owner(), Signal::Terminate, 0).unwrap();
    p.stop(&owner(), Signal::Kill, 1).unwrap();
    assert_eq!(p.tick(2, true, false), Ok(State::Terminated));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

#[test]
fn monitor() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().monitor_error = true;
    assert_eq!(p.tick(1, true, false), Ok(State::Failed));
    assert!(c.0.borrow().exit.is_some());
    assert_eq!(c.0.borrow().closed, 1);
}

#[test]
fn shared() {
    let budget = Budget::new(5);
    let (a, _) = job(0, 10);
    let (b, _) = job(0, 10);
    let mut a = a.with_budget(budget.clone());
    let mut b = b.with_budget(budget.clone());
    a.output(b"1234").unwrap();
    assert_eq!(b.output(b"abc"), Err(Error::OutputLimit));
    assert_eq!(b.page(&owner(), 0, 10), Ok("a"));
    assert_eq!(budget.used(), 5);
    drop(a);
    drop(b);
    assert_eq!(budget.used(), 0);
}

#[test]
fn invalid_timeout() {
    assert!(Process::new(owner(), ID, Synthetic::default(), 0, Some(0), 16).is_err());
}

#[test]
fn drain_deadline() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().exit = Some(0);
    p.tick(0, false, false).unwrap();
    p.tick(900, false, false).unwrap();
    p.output(b"late").unwrap();
    assert_eq!(p.tick(1000, false, false), Ok(State::Draining));
    // Named change (review round 2): the limit sends the kill in that turn,
    // and the job ends when its output does. This double tracks no helpers,
    // so nothing else proves the kill worked.
    assert_eq!(p.tick(2000, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals.last(), Some(&Signal::Kill));
    assert_eq!(p.tick(2001, true, false), Ok(State::Exited(0)));
    assert!(!p.cleanup_incomplete());
    assert_eq!(c.0.borrow().closed, 1);
}

#[test]
fn wrong_output() {
    assert_eq!(
        completed().recover(&owner(), ID, b"oops"),
        Err(Error::Unknown)
    );
}

#[test]
fn wrong_control() {
    let (mut p, c) = job(0, 64);
    assert_eq!(
        p.stop(
            &Owner {
                origin: Origin::User,
                ..owner()
            },
            Signal::Kill,
            1
        ),
        Err(Error::Unknown)
    );
    assert!(c.0.borrow().signals.is_empty());
}

#[test]
fn input_drain() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().zero = true;
    // Named change (supervisor rewrite): accepted, failed after the drain.
    assert_eq!(p.input(&owner(), b"abc", false), Ok(3));
    assert_eq!(p.output(b"late"), Ok(()));
    assert!(p.completion().is_none());
    assert_eq!(p.tick(2, true, false), Ok(State::Detached));
    assert_eq!(p.tick(1002, true, false), Ok(State::Failed));
    assert_eq!(p.page(&owner(), 0, 4), Ok("late"));
}

#[test]
fn unconfirmed_stop() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().unconfirmed = true;
    c.0.borrow_mut().monitor_error = true;
    assert_eq!(p.tick(1, false, false), Ok(State::Failed));
    assert!(p.completion().is_none());
    drop(p);
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
    assert_eq!(c.0.borrow().closed, 1);
}

/// A cancelled wait after the yield moment never stops the job, even if its
/// leader exited before the job was first seen.
#[test]
fn cancel_after_yield_leaves_an_early_exited_job_alone() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().exit = Some(0);
    assert_eq!(p.tick(1, false, false), Ok(State::Draining));
    p.output(b"more").unwrap();
    assert_eq!(p.tick(2, false, true), Err(Error::WaitCancelled));
    assert!(c.0.borrow().signals.is_empty());
}

/// Once stopped, a job whose output never ends still settles in bounded time.
#[test]
fn stopped_job_settles_even_if_output_never_ends() {
    let (mut p, c) = job(0, 1 << 20);
    p.tick(0, false, false).unwrap();
    p.stop(&owner(), Signal::Kill, 10).unwrap();
    assert!(c.0.borrow().exit.is_some());
    let mut ms = 10;
    let state = loop {
        p.output(b"x").unwrap();
        ms += 50;
        let state = p.tick(ms, false, false).unwrap();
        if state != State::Draining || ms > 10_000 {
            break state;
        }
    };
    assert_eq!(state, State::Terminated);
    assert!(ms <= 10 + 1000 + 50, "settled only at {ms}");
}

/// A broken input never signals inside the call. The stop comes from a turn,
/// with that turn's time, and the kill still leaves the full drain for output
/// buffered when the exit is first seen.
#[test]
fn a_kill_sent_while_input_fails_still_leaves_the_full_drain() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 1 << 20).unwrap();
    c.0.borrow_mut().stubborn = true;
    c.0.borrow_mut().broken = true;
    assert_eq!(p.input(&owner(), b"abcd", false), Ok(4));
    assert!(c.0.borrow().signals.is_empty());
    assert_eq!(p.tick(5000, false, false), Ok(State::Detached));
    assert_eq!(p.tick(6000, false, false), Ok(State::Stopping));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    assert_eq!(p.tick(8000, false, false), Ok(State::Draining));
    p.output(b"late").unwrap();
    assert_eq!(p.tick(8999, false, false), Ok(State::Draining));
    assert_eq!(p.tick(9000, false, false), Ok(State::Failed));
    assert_eq!(p.page(&owner(), 0, 4), Ok("late"));
}

/// A kill whose exit is seen late still leaves the full drain from that moment.
#[test]
fn a_kill_whose_exit_is_seen_late_still_leaves_the_full_drain() {
    let (mut p, c) = job(0, 1 << 20);
    c.0.borrow_mut().unconfirmed = true;
    p.tick(0, false, false).unwrap();
    p.stop(&owner(), Signal::Kill, 100).unwrap();
    assert_eq!(p.tick(1400, false, false), Ok(State::Stopping));
    c.0.borrow_mut().exit = Some(-9);
    assert_eq!(p.tick(1500, false, false), Ok(State::Draining));
    assert_eq!(p.tick(2500, false, false), Ok(State::Terminated));
}

/// A cancelled wait first seen after the yield moment only ends the wait,
/// whether or not the leader has exited.
#[test]
fn cancel_on_the_first_turn_after_yield_only_ends_the_wait() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 50, None, 64).unwrap();
    assert_eq!(p.tick(10, false, false), Ok(State::Foreground));
    assert_eq!(p.tick(60, false, true), Err(Error::WaitCancelled));
    assert!(c.0.borrow().signals.is_empty());
    assert_eq!(p.tick(70, false, false), Ok(State::Detached));
}

/// Tools item 5: after a TERM stop, helpers still holding the output keep the
/// rest of the grace once the leader has exited, then are killed.
#[test]
fn a_terminate_stop_keeps_its_grace_for_helpers_after_the_leader_exits() {
    let (mut p, c) = job(0, 1 << 20);
    p.tick(0, false, false).unwrap();
    p.stop(&owner(), Signal::Terminate, 10).unwrap();
    assert_eq!(p.tick(20, false, false), Ok(State::Draining));
    p.output(b"helper").unwrap();
    assert_eq!(p.tick(2000, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    p.output(b"more").unwrap();
    p.tick(2010, false, false).unwrap();
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

/// Tools item 16: a timeout's grace also survives the leader's exit.
#[test]
fn a_timeout_keeps_its_grace_for_helpers_after_the_leader_exits() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, Some(100), 1 << 20).unwrap();
    assert_eq!(p.tick(100, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    for ms in (200..2100).step_by(100) {
        p.output(b"x").unwrap();
        p.tick(ms, false, false).unwrap();
    }
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    p.output(b"x").unwrap();
    p.tick(2100, false, false).unwrap();
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

/// Tools item 7: output over its bound stops the job without waiting out a
/// grace inside the call.
#[test]
fn output_over_its_bound_stops_the_job_without_waiting() {
    let (mut p, c) = job(0, 4);
    c.0.borrow_mut().stubborn = true;
    assert_eq!(p.output(b"12345"), Err(Error::OutputLimit));
    assert!(c.0.borrow().waits.is_empty(), "{:?}", c.0.borrow().waits);
    assert_eq!(p.tick(1, true, false), Ok(State::Failed));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
}

/// Tools item 15: input the child never read is queued by the supervisor, and
/// is reported lost if the child's input closes first. The exit is kept.
#[test]
fn queued_input_lost_when_the_input_closes_is_reported() {
    let (mut p, c) = job(1000, 64);
    c.0.borrow_mut().blocked = true;
    assert_eq!(p.input(&owner(), b"abc", false), Ok(3));
    assert!(c.0.borrow().writes.is_empty());
    {
        let mut child = c.0.borrow_mut();
        child.blocked = false;
        child.broken = true;
        child.writes.push(Vec::new());
        child.exit = Some(0);
    }
    assert_eq!(p.tick(5, true, false), Ok(State::Exited(0)));
    assert!(p.input_lost());
}

/// Tools item 22: input still queued when a stop is sent is never delivered.
#[test]
fn a_stop_discards_queued_input() {
    let (mut p, c) = job(1000, 64);
    c.0.borrow_mut().blocked = true;
    c.0.borrow_mut().stubborn = true;
    assert_eq!(p.input(&owner(), b"abc", false), Ok(3));
    p.stop(&owner(), Signal::Terminate, 1).unwrap();
    c.0.borrow_mut().blocked = false;
    p.tick(2, false, false).unwrap();
    assert!(c.0.borrow().writes.is_empty(), "{:?}", c.0.borrow().writes);
    // Accepted and never delivered, so it is reported.
    assert!(p.input_lost());
}

/// Tools item 18: a helper forked at the moment of the kill is found by the
/// next scan and killed again, and the job ends only after two clean scans
/// on different ticks, counted again from zero after each live one.
/// Tools item 21: the completion says helpers were stopped.
#[test]
fn settle_needs_two_clean_scans_after_the_last_live_helper() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 1 << 20).unwrap();
    c.0.borrow_mut().helpers = Some(Helpers::Live);
    p.tick(0, false, false).unwrap();
    p.stop(&owner(), Signal::Kill, 10).unwrap();
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    // The helper forked as the leader died.
    assert_eq!(p.tick(20, true, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Kill, Signal::Kill]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(
        p.tick(40, true, false),
        Ok(State::Draining),
        "one clean scan"
    );
    assert_eq!(p.tick(45, true, false), Ok(State::Draining), "same moment");
    // Another one appears between the clean scans.
    c.0.borrow_mut().helpers = Some(Helpers::Live);
    assert_eq!(p.tick(50, true, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Kill; 3]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(
        p.tick(60, true, false),
        Ok(State::Draining),
        "count restarted"
    );
    assert_eq!(p.tick(70, true, false), Ok(State::Terminated));
    assert!(!p.cleanup_incomplete());
    assert!(p.completion().unwrap().helpers_stopped());
}

/// A job that leaves nothing behind does not claim helpers were stopped.
#[test]
fn a_clean_exit_reports_no_stopped_helpers() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 1 << 20).unwrap();
    c.0.borrow_mut().helpers = Some(Helpers::None);
    c.0.borrow_mut().exit = Some(0);
    let mut ms = 0;
    let state = loop {
        let state = p.tick(ms, true, false).unwrap();
        if state == State::Exited(0) || ms > 5000 {
            break state;
        }
        ms += 10;
    };
    assert_eq!(state, State::Exited(0));
    assert!(c.0.borrow().signals.is_empty());
    assert!(!p.completion().unwrap().helpers_stopped());
}

/// Input the child never took before it exited was accepted and never
/// delivered, so it is reported lost even though no write failed.
#[test]
fn input_still_queued_when_the_child_exits_is_reported_lost() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 1 << 20).unwrap();
    c.0.borrow_mut().blocked = true;
    assert_eq!(p.input(&owner(), b"abc", false), Ok(3));
    c.0.borrow_mut().exit = Some(0);
    assert_eq!(p.tick(10, true, false), Ok(State::Exited(0)));
    assert!(p.input_lost());
    assert!(p.completion().unwrap().input_lost());
}

/// Tools item 19: a job whose leader has exited, with a helper still
/// printing. Starts it and returns it draining at 10 ms.
fn draining(yield_ms: u64, timeout: Option<u64>) -> (Process<Synthetic>, Synthetic) {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), yield_ms, timeout, 1 << 20).unwrap();
    c.0.borrow_mut().helpers = Some(Helpers::Live);
    c.0.borrow_mut().exit = Some(0);
    p.output(b"x").unwrap();
    assert_eq!(p.tick(10, false, false), Ok(State::Draining));
    (p, c)
}

/// Tools item 19: a stop sent after the leader exits reaches the helpers at
/// once; the job does not wait for the drain limit.
#[test]
fn a_stop_after_the_exit_reaches_the_helpers_at_once() {
    let (mut p, c) = draining(u64::MAX, None);
    p.output(b"x").unwrap();
    p.stop(&owner(), Signal::Kill, 100).unwrap();
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    p.tick(110, true, false).unwrap();
    assert_eq!(p.tick(130, true, false), Ok(State::Exited(0)));
}

/// Tools item 19: a foreground cancel after the leader exits kills the
/// helpers at once.
#[test]
fn a_cancel_after_the_exit_kills_the_helpers_at_once() {
    let (mut p, c) = draining(u64::MAX, None);
    p.output(b"x").unwrap();
    // The kill ends them; the scan in the same turn finds none.
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(p.tick(100, false, true), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    assert_eq!(p.tick(110, true, false), Ok(State::Exited(0)));
}

/// Tools item 19: a timeout reached while helpers hold the output sends
/// them TERM and keeps its grace; the leader's status stands.
#[test]
fn a_timeout_reached_while_draining_stops_the_helpers() {
    let (mut p, c) = draining(u64::MAX, Some(500));
    for ms in (100..500).step_by(100) {
        p.output(b"x").unwrap();
        p.tick(ms, false, false).unwrap();
    }
    assert!(c.0.borrow().signals.is_empty());
    p.output(b"x").unwrap();
    assert_eq!(p.tick(500, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    p.tick(520, true, false).unwrap();
    assert_eq!(p.tick(540, true, false), Ok(State::Exited(0)));
    // TERM was enough, and the completion still says helpers were stopped.
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    assert!(p.completion().unwrap().helpers_stopped());
}

/// A TERM that ended the leader of a port without helper tracking is still
/// followed by KILL before the job ends: nothing proves TERM was enough.
#[test]
fn an_untracked_terminate_stop_is_followed_by_kill() {
    let (mut p, c) = job(0, 1 << 20);
    p.tick(0, false, false).unwrap();
    p.stop(&owner(), Signal::Terminate, 10).unwrap();
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    assert_eq!(p.tick(20, true, false), Ok(State::Terminated));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

/// A dropped job whose leader ended on TERM still sends KILL, for a helper
/// that ignores TERM.
#[test]
fn a_dropped_job_sends_kill_after_a_terminate() {
    let (p, c) = job(0, 1 << 20);
    drop(p);
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

/// Round 2: without helper tracking, the end of the output is the only proof
/// that the kill worked. The job waits for it and then reports a clean end.
#[test]
fn an_untracked_job_killed_at_the_drain_deadline_ends_when_its_output_does() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 64).unwrap();
    c.0.borrow_mut().exit = Some(0);
    assert_eq!(p.tick(0, false, false), Ok(State::Draining));
    assert_eq!(p.tick(1000, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    assert_eq!(p.tick(1002, true, false), Ok(State::Exited(0)));
    assert!(!p.cleanup_incomplete());
    assert!(p.completion().unwrap().helpers_stopped());
}

/// Round 2: output that outlives the kill means a survivor. The job ends at
/// its bound, one drain after the kill, and says cleanup was incomplete.
#[test]
fn an_untracked_job_whose_output_outlives_the_kill_is_reported() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), 0, None, 64).unwrap();
    c.0.borrow_mut().exit = Some(0);
    assert_eq!(p.tick(0, false, false), Ok(State::Draining));
    assert_eq!(p.tick(1000, false, false), Ok(State::Draining));
    assert_eq!(p.tick(1999, false, false), Ok(State::Draining));
    assert_eq!(p.tick(2000, false, false), Ok(State::Exited(0)));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    assert!(p.cleanup_incomplete());
}

/// Round 2: a teardown inside a call waits, bounded, for the output of a
/// port without helper tracking, and reports a survivor that holds it.
#[test]
fn a_teardown_reports_output_that_outlives_the_kill() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().holds = true;
    c.0.borrow_mut().monitor_error = true;
    let start = std::time::Instant::now();
    assert_eq!(p.tick(1, false, false), Ok(State::Failed));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
    assert!(p.cleanup_incomplete());
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
}

/// Round 2: the same teardown ends at once, with nothing to report, when the
/// kill ends the output.
#[test]
fn a_teardown_whose_kill_ends_the_output_reports_nothing() {
    let (mut p, c) = job(0, 64);
    c.0.borrow_mut().monitor_error = true;
    let start = std::time::Instant::now();
    assert_eq!(p.tick(1, false, false), Ok(State::Failed));
    assert!(!p.cleanup_incomplete());
    assert!(start.elapsed() < std::time::Duration::from_millis(400));
}

/// Round 2: a foreground cancel cuts the rest of a TERM's grace, also once
/// the leader has exited and its output has ended.
#[test]
fn a_foreground_cancel_cuts_a_terminate_grace_after_the_output_ended() {
    let c = Synthetic::default();
    let mut p = Process::new(owner(), ID, c.clone(), u64::MAX, Some(100), 1 << 20).unwrap();
    // A helper that ignores TERM.
    c.0.borrow_mut().helpers = Some(Helpers::Live);
    assert_eq!(p.tick(100, false, false), Ok(State::Draining));
    assert_eq!(p.tick(120, true, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(p.tick(200, true, true), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
    assert_eq!(p.tick(220, true, false), Ok(State::TimedOut));
}

/// Round 2: a TERM sent while draining does not move the drain limit. The
/// kill comes at the limit, not at the end of that TERM's grace.
#[test]
fn a_terminate_sent_while_draining_is_cut_at_the_drain_limit() {
    let (mut p, c) = draining(u64::MAX, None);
    p.output(b"x").unwrap();
    p.stop(&owner(), Signal::Terminate, 1500).unwrap();
    p.output(b"x").unwrap();
    assert_eq!(p.tick(2009, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate]);
    p.output(b"x").unwrap();
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(p.tick(2010, false, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Terminate, Signal::Kill]);
}

/// Round 2: input still queued when the output limit ends the job is lost.
#[test]
fn input_still_queued_at_the_output_limit_is_reported_lost() {
    let (mut p, c) = job(1000, 4);
    c.0.borrow_mut().blocked = true;
    assert_eq!(p.input(&owner(), b"abc", false), Ok(3));
    assert_eq!(p.output(b"12345"), Err(Error::OutputLimit));
    assert!(p.input_lost());
    assert!(c.0.borrow().writes.is_empty());
}

/// Python ProcessSessionService with an eight-byte spool and a transport
/// exiting only on KILL publishes failed/output_limit, -9, "12345678" to
/// both wait_terminal and the completion store (service.py:610–725).
#[test]
fn output_limit_waits_for_exit_and_publishes_the_reference_prefix() {
    let (mut p, c) = job(0, 8);
    c.0.borrow_mut().unconfirmed = true;
    c.0.borrow_mut().blocked = true;
    assert_eq!(p.tick(0, false, false), Ok(State::Detached));
    assert_eq!(p.input(&owner(), b"queued", false), Ok(6));
    assert_eq!(p.output(b"123456789"), Err(Error::OutputLimit));
    assert_eq!(c.0.borrow().signals, [Signal::Kill]);
    assert_eq!(p.advance(1, false), Ok(State::Stopping));
    assert_eq!(c.0.borrow().closed, 0);
    assert!(p.completion().is_none());
    assert_eq!(p.output(b"later"), Err(Error::Closed));
    assert_eq!(p.input(&owner(), b"later", false), Err(Error::Closed));
    c.0.borrow_mut().exit = Some(-9);
    assert_eq!(p.advance(2, false), Ok(State::Failed));
    assert_eq!(c.0.borrow().closed, 1);
    assert!(c.0.borrow().waits.is_empty());
    let completion = p.completion().unwrap();
    assert!(completion.input_lost());
    assert_eq!(p.page(&owner(), 0, 100), Ok("12345678"));
    assert_eq!(
        completion.recover(&owner(), ID, b"12345678"),
        Ok(State::Failed)
    );
}

#[test]
fn output_limit_after_exit_rescans_helpers_until_two_clean_turns() {
    let (mut p, c) = job(500, 4);
    c.0.borrow_mut().exit = Some(0);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(p.tick(0, false, false), Ok(State::Draining));
    assert_eq!(p.output(b"12345"), Err(Error::OutputLimit));
    assert_eq!(p.advance(1, false), Ok(State::Draining));
    c.0.borrow_mut().helpers = Some(Helpers::Live);
    assert_eq!(p.advance(12, false), Ok(State::Draining));
    assert_eq!(c.0.borrow().signals, [Signal::Kill, Signal::Kill]);
    c.0.borrow_mut().helpers = Some(Helpers::None);
    assert_eq!(p.advance(22, false), Ok(State::Draining));
    assert_eq!(p.advance(32, false), Ok(State::Failed));
    assert!(!p.cleanup_incomplete());
    assert!(p.completion().unwrap().helpers_stopped());
    assert!(c.0.borrow().waits.is_empty());
    assert_eq!(c.0.borrow().closed, 1);
}
