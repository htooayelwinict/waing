//! Test-only process observations for an isolated Darwin fixture.
//! A successful observation is tied to a specific launch, never a PID lookup
//! after cancellation. An unavailable observation is a test failure.
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::{fs, io, ptr};

// Darwin sys/event.h, kevent64_s. The 64-bit variant has a stable, unpacked ABI.
#[derive(Default)]
#[repr(C)]
struct Event {
    ident: u64,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: i64,
    udata: u64,
    ext: [u64; 2],
}

#[repr(C)]
struct Timeout {
    seconds: i64,
    nanoseconds: i64,
}

unsafe extern "C" {
    fn kqueue() -> i32;
    fn kevent64(
        fd: i32, changes: *const Event, count: i32, events: *mut Event, capacity: i32,
        flags: u32, timeout: *const Timeout,
    ) -> i32;
}

const EVFILT_PROC: i16 = -5;
const EV_ADD: u16 = 1;
const EV_ONESHOT: u16 = 0x10;
const EV_ERROR: u16 = 0x4000;
const NOTE_EXIT: u32 = 0x8000_0000;

pub struct Lifetime {
    queue: OwnedFd,
    pid: u32,
    exited: bool,
}

impl Lifetime {
    pub fn watch(pid: u32) -> io::Result<Self> {
        if !(2..=i32::MAX as u32).contains(&pid) {
            return Err(io::Error::other("invalid fixture pid"));
        }
        // SAFETY: no pointer arguments. On success the new descriptor is owned here.
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is the unique successful kqueue return value.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let change = Event {
            ident: u64::from(pid), filter: EVFILT_PROC, flags: EV_ADD | EV_ONESHOT,
            fflags: NOTE_EXIT, ..Event::default()
        };
        // SAFETY: the one change lives through registration. No event output requested.
        if unsafe { kevent64(fd, &change, 1, ptr::null_mut(), 0, 0, ptr::null()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { queue, pid, exited: false })
    }

    pub fn alive(&mut self) -> bool {
        if self.exited {
            return false;
        }
        let mut event = Event::default();
        let now = Timeout { seconds: 0, nanoseconds: 0 };
        loop {
            // SAFETY: the queue stays open, no changes, one writable event, valid timeout.
            let count = unsafe {
                kevent64(self.queue.as_raw_fd(), ptr::null(), 0, &mut event, 1, 0, &now)
            };
            if count == 0 {
                return true;
            }
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("could not observe fixture process: {error}");
            }
            assert_eq!(event.flags & EV_ERROR, 0, "process error {}", event.data);
            assert_eq!(event.ident, u64::from(self.pid));
            assert_eq!(event.filter, EVFILT_PROC);
            assert_ne!(event.fflags & NOTE_EXIT, 0);
            self.exited = true;
            return false;
        }
    }
}

/// A single-use handshake with the shell that will perform the delayed effect.
pub struct Launch {
    directory: PathBuf,
    stem: String,
    process: Option<Lifetime>,
    confirmed: bool,
}

impl Launch {
    pub fn new(work: &Path, marker: &str) -> Self {
        assert!(!marker.is_empty() && marker.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
        let stem = format!(".{marker}");
        for suffix in ["pid", "go", "ack"] {
            assert!(!work.join(format!("{stem}.{suffix}")).try_exists().unwrap());
        }
        Self { directory: work.into(), stem, process: None, confirmed: false }
    }

    pub fn script(&self, command: &str) -> String {
        let s = &self.stem;
        format!("echo $$ > {s}.pid; i=0; while [ ! -e {s}.go ]; do i=$((i+1)); \
            [ $i -lt 500 ] || exit 125; sleep 0.02; done; echo $$ > {s}.ack; {command}")
    }

    fn identity(&self, suffix: &str) -> Option<u32> {
        let path = self.directory.join(format!("{}.{suffix}", self.stem));
        match fs::read_to_string(&path) {
            Ok(s) if s.is_empty() => None,
            Ok(s) => Some(s.strip_suffix('\n').unwrap().parse().unwrap()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => panic!("could not read launch identity: {e}"),
        }
    }

    pub fn running(&mut self) -> bool {
        if self.confirmed {
            return self.process.as_mut().unwrap().alive();
        }
        let Some(pid) = self.identity("pid") else { return false };
        if self.process.is_none() {
            assert!(self.identity("ack").is_none());
            self.process = Some(Lifetime::watch(pid).expect("watch the test shell"));
            fs::File::create_new(self.directory.join(format!("{}.go", self.stem))).unwrap();
        }
        let Some(ack) = self.identity("ack") else { return false };
        let watch = self.process.as_mut().unwrap();
        assert_eq!((pid, ack), (watch.pid, watch.pid));
        assert!(watch.alive(), "shell exited before its launch was confirmed");
        self.confirmed = true;
        true
    }
}

use std::collections::{BTreeMap, BTreeSet};

/// Bind tmux's private job identity while its reader is armed. The production
/// waiter unlinks the FIFO before the reader exits, so never poll the directory.
#[derive(Default)]
pub struct Waiters {
    active: BTreeMap<String, Lifetime>,
    seen: BTreeSet<String>,
}

fn jobs(spool: &Path, output: &str) -> BTreeMap<String, u32> {
    let mut jobs = BTreeMap::new();
    let mut pids = BTreeSet::new();
    for line in output.lines().filter(|s| s.contains(spool.to_str().unwrap())) {
        let (_, command) = line.split_once(": exec 3< '").expect("private waiter command");
        let (fifo, rest) = command.split_once("' || exit 0;").expect("private reader");
        let path = Path::new(fifo);
        assert_eq!(path.parent(), Some(spool));
        let (base, nonce) = path.file_name().unwrap().to_str().unwrap()
            .strip_suffix(".live").unwrap().rsplit_once('.').unwrap();
        let token = base.strip_prefix("tmux-").unwrap().strip_suffix(".out").unwrap();
        for field in [token, nonce] {
            assert!(field.len() == 32 && field.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        let pid = rest.rsplit_once(", pid=").unwrap().1
            .strip_suffix(", status=0]").unwrap().parse::<u32>().unwrap();
        assert!(pids.insert(pid), "duplicate waiter pid");
        assert!(jobs.insert(fifo.to_owned(), pid).is_none(), "duplicate arm");
    }
    jobs
}

impl Waiters {
    pub fn arm(&mut self, spool: &Path, mut snapshot: impl FnMut() -> String) {
        assert!(self.live().is_empty(), "earlier reader survived rearming");
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let first = loop {
            let readers = jobs(spool, &snapshot());
            if !readers.is_empty() {
                break readers;
            }
            assert!(std::time::Instant::now() < limit, "no private tmux reader");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        for (fifo, pid) in &first {
            assert!(self.seen.insert(fifo.clone()), "reused FIFO generation");
            let watch = Lifetime::watch(*pid).expect("watch tmux reader");
            self.active.insert(fifo.clone(), watch);
        }
        assert_eq!(first, jobs(spool, &snapshot()), "reader changed during registration");
        assert_eq!(self.live().len(), first.len(), "reader already ended");
    }

    pub fn live(&mut self) -> BTreeSet<String> {
        self.active.retain(|_, process| process.alive());
        self.active.keys().cloned().collect()
    }

    pub fn remaining(&mut self, spool: &Path, mut snapshot: impl FnMut() -> String) -> usize {
        assert!(!self.seen.is_empty(), "missing waiter observation");
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let current = jobs(spool, &snapshot());
            for (fifo, pid) in &current {
                assert!(self.seen.contains(fifo), "unobserved waiter generation");
                if let Some(reader) = self.active.get(fifo) {
                    assert_eq!(reader.pid, *pid, "reader changed since arming");
                }
            }
            // Require both NOTE_EXIT for every armed PID and an empty fresh
            // job inventory. A late extra reader cannot disappear from the count.
            let count = self.live().len().max(current.len());
            if count == 0 || std::time::Instant::now() >= limit {
                return count;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
