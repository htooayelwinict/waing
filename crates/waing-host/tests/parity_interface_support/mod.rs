//! A private pseudo-terminal and a scripted session shared by interface tests.
#![allow(dead_code)] // Each test binary uses part of this module.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde_json::{Value, json};
use std::{
    ffi::{c_int, c_ulong, c_void},
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};
use waing_host::automation::*;

#[cfg_attr(target_os = "linux", link(name = "util"))]
unsafe extern "C" {
    fn openpty(
        master: *mut c_int,
        slave: *mut c_int,
        name: *mut u8,
        attrs: *const c_void,
        size: *const u16,
    ) -> c_int;
    fn tcgetattr(fd: c_int, attr: *mut c_void) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

pub fn attrs(file: &File) -> [u64; 16] {
    let mut buf = [0; 16];
    // SAFETY: 128 aligned bytes exceed Darwin and Linux termios sizes.
    assert_eq!(
        unsafe { tcgetattr(file.as_raw_fd(), buf.as_mut_ptr().cast()) },
        0
    );
    buf
}

pub fn resize(slave: &File, rows: u16, cols: u16) {
    let request = if cfg!(target_os = "macos") {
        0x80087467 as c_ulong
    } else {
        0x5414
    };
    // SAFETY: TIOCSWINSZ takes a four-ushort winsize on the private slave.
    assert_eq!(
        unsafe { ioctl(slave.as_raw_fd(), request, [rows, cols, 0, 0].as_ptr()) },
        0
    );
}

pub fn pair() -> (File, File) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two new descriptors, neither controlling.
    let (master, slave) = unsafe {
        assert_eq!(
            openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                [24, 80, 0, 0].as_ptr()
            ),
            0
        );
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
    (master, slave)
}

/// Every wait in these tests ends, even when the session under test does not.
const LIMIT: Duration = Duration::from_secs(5);

/// An owner that accepts every intent, then fails to confirm it.
#[derive(Default)]
pub struct Unsure(pub Mutex<Vec<String>>);
impl Controls for Unsure {
    fn action(&self, action: waing_host::interactive::Action) -> Reply<String> {
        self.0.lock().unwrap().push(format!("{action:?}"));
        Err(SessionError)
    }
}

pub type Lookup = fn(&App) -> Reply<Vec<String>>;

/// Replies are chosen by prompt text. "hold" waits for release or abort.
pub struct App {
    pub prompts: Mutex<Vec<String>>,
    pub release: Mutex<mpsc::Receiver<()>>,
    pub log: Mutex<Vec<String>>,
    /// Replaces the bots lookup, which belongs to the session's owner.
    pub lookup: Option<Lookup>,
    pub owner: Option<Unsure>,
}
impl App {
    pub fn new() -> (Self, mpsc::Sender<()>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                prompts: Mutex::default(),
                release: Mutex::new(rx),
                log: Mutex::default(),
                lookup: None,
                owner: None,
            },
            tx,
        )
    }
    pub fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}
pub fn say(text: &str) -> Vec<Value> {
    vec![json!({"role":"assistant","stop_reason":"stop","content":[{"type":"text","text":text}]})]
}
impl Session for App {
    fn controls(&self) -> Option<&dyn Controls> {
        self.owner.as_ref().map(|owner| owner as _)
    }
    fn bots(&self) -> Reply<Vec<String>> {
        self.lookup.map_or(Ok(vec!["Atlas".into()]), |f| f(self))
    }
    fn bind(&self, mode: &str, ui: bool) {
        self.log.lock().unwrap().push(format!("{mode} {ui}"));
    }
    fn dispose(&self) {
        self.log.lock().unwrap().push("dispose".into());
    }
    fn state(&self) -> Reply<SessionState> {
        Ok(SessionState {
            session_id: "demo".into(),
            cwd: "/fixture".into(),
            provider: "local".into(),
            model: "echo".into(),
            thinking: "off".into(),
            count: 0,
        })
    }
    fn history(&self) -> Vec<Value> {
        let mut past = vec![json!({"role":"user","content":"before"})];
        past.extend(say("earlier answer"));
        past
    }
    fn turn(
        &self,
        turn: Turn,
        cancel: &Cancellation,
        event: &mut dyn FnMut(Value),
    ) -> Reply<Vec<Value>> {
        let Turn::Prompt { text, rpc, .. } = turn else {
            panic!("unexpected continuation")
        };
        assert!(!rpc);
        self.prompts.lock().unwrap().push(text.clone());
        match text.as_str() {
            "long" => Ok(say(&("row\n".repeat(40_000) + "last row"))),
            "fail" => Err(SessionError),
            "slow" => {
                assert!(cancel.wait(LIMIT), "turn was never cancelled");
                std::thread::sleep(Duration::from_millis(1800));
                self.log.lock().unwrap().push("settled".into());
                Ok(vec![])
            }
            "stubborn" => {
                let gate = self.release.lock().unwrap();
                gate.recv_timeout(LIMIT).expect("turn was never released");
                Ok(vec![])
            }
            "panic" => panic!("scripted turn panic"),
            "retry" => {
                event(
                    json!({"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":2000}),
                );
                let gate = self.release.lock().unwrap();
                gate.recv_timeout(LIMIT).expect("retry was never released");
                event(
                    json!({"type":"auto_retry_end","success":false,"attempt":1,"finalError":"503"}),
                );
                Ok(vec![])
            }
            "hold" => {
                let gate = self.release.lock().unwrap();
                let until = Instant::now() + LIMIT;
                loop {
                    assert!(Instant::now() < until, "turn was never released or aborted");
                    if cancel.wait(Duration::from_millis(5)) {
                        self.log.lock().unwrap().push("cancelled".into());
                        return Ok(vec![]);
                    }
                    if gate.try_recv().is_ok() {
                        return Ok(say("released"));
                    }
                }
            }
            other => Ok(say(&format!("<{other}>"))),
        }
    }
    fn set_model(&self, _: &str, _: &str) -> Reply<bool> {
        Ok(false)
    }
    fn set_thinking(&self, _: &str) -> Reply<String> {
        Err(SessionError)
    }
    fn compact(&self, _: Option<&str>, _: bool) -> Reply<Value> {
        Err(SessionError)
    }
}

/// The person's side of the terminal. Dropping it hangs up, so a failed
/// assertion also ends the session under test.
pub struct Person {
    master: File,
    pub seen: String,
}
impl Person {
    pub fn new(master: File) -> Self {
        Self {
            master,
            seen: String::new(),
        }
    }
    /// Keep reading until the session ends, then return what it printed.
    pub fn finish(&mut self, ended: impl Fn() -> bool) -> String {
        let until = Instant::now() + LIMIT;
        while !ended() {
            self.pump();
            assert!(
                Instant::now() < until,
                "session did not end: {:?}",
                self.seen
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        self.pump();
        std::mem::take(&mut self.seen)
    }
    pub fn press(&mut self, keys: &str) {
        let mut rest = keys.as_bytes();
        let until = Instant::now() + LIMIT;
        while !rest.is_empty() {
            match self.master.write(rest) {
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "input queue stuck");
                    std::thread::yield_now();
                }
                Err(e) => panic!("{e}"),
            }
        }
    }
    /// Wait until a visible panel accepts answers, which takes 100 ms of quiet.
    pub fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(300));
    }
    fn pump(&mut self) {
        let mut buf = [0; 4096];
        loop {
            match self.master.read(&mut buf) {
                Ok(n) if n > 0 => self.seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                _ => return,
            }
        }
    }
    /// Wait for output containing the text. Return and forget everything read.
    pub fn expect(&mut self, text: &str) -> String {
        let until = Instant::now() + LIMIT;
        while !self.seen.contains(text) {
            // Sleeping between reads can leave the writer blocked on a full
            // PTY for most of the deadline, even when the machine is idle.
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {text:?} in {:?}", self.seen);
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            match poll(&mut fds, Some(&Timespec::try_from(left).unwrap())) {
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Err(e) => panic!("waiting for terminal output: {e}"),
                Ok(_) => {}
            }
            let events = fds[0].revents();
            let before = self.seen.len();
            self.pump();
            assert!(
                self.seen.len() > before
                    || !events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL),
                "terminal closed before {text:?}: {events:?}"
            );
        }
        std::mem::take(&mut self.seen)
    }
}

pub struct Ended<S> {
    pub code: io::Result<i32>,
    pub restored: bool,
    pub tail: String,
    pub app: S,
}

/// Run a scripted session on the slave while the closure types on the master.
pub fn session(person: impl FnOnce(&mut Person, &App, &mpsc::Sender<()>, &File)) -> Ended<App> {
    let (app, release) = App::new();
    attend(app, |p, app, slave| person(p, app, &release, slave))
}

pub fn attend<S: Session>(app: S, person: impl FnOnce(&mut Person, &S, &File)) -> Ended<S> {
    let (master, slave) = pair();
    let before = attrs(&slave);
    let mut p = Person::new(master);
    // The master stays open so the slave's attributes can still be read.
    let (code, (tail, _open)) = std::thread::scope(|s| {
        let worker = s.spawn(|| run_terminal(&app, &slave));
        // Raw mode is ready once the first prompt is drawn.
        p.expect("waing> ");
        assert_ne!(attrs(&slave), before, "terminal is not raw");
        person(&mut p, &app, &slave);
        // A failed wait must hang up, or the scope would join a live session.
        let mut p = p;
        let tail = p.finish(|| worker.is_finished());
        (worker.join().unwrap(), (tail, p))
    });
    Ended {
        code,
        restored: attrs(&slave) == before,
        tail,
        app,
    }
}
