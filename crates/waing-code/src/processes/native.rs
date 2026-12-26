//! Native ports: a local child on pipes or its own terminal, and the drivers
//! built on the supervisor for the shell tool and for RPC servers. The
//! executable is selected by the trusted host, never from model arguments.
use super::{Error, Helpers, Origin, Owner, Port, Process, Signal, State};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    ffi::{CStr, OsStr, c_char, c_int, c_ulong, c_void},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
unsafe extern "C" {
    fn fchdir(fd: c_int) -> c_int;
    fn killpg(group: c_int, signal: c_int) -> c_int;
    fn waitid(kind: c_int, id: u32, info: *mut c_void, options: c_int) -> c_int;
    fn setsid() -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname_r(fd: c_int, name: *mut c_char, size: usize) -> c_int;
    fn tcgetpgrp(fd: c_int) -> c_int;
}
// The wait record and terminal requests below are known only for these.
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
compile_error!("local processes support macOS and 64-bit x86 or Arm Linux");
const INTERRUPT: c_int = 2;
const KILL: c_int = 9;
const TERMINATE: c_int = 15;
const EIO: c_int = 5;
#[cfg(target_os = "linux")]
mod os {
    use super::{c_int, c_ulong};
    pub const NOCTTY: c_int = 0o400;
    pub const SET_SIZE: c_ulong = 0x5414;
    pub const CONTROLLING: c_ulong = 0x540e;
    pub const NOWAIT: c_int = 0x0100_0000;
    pub const STATUS: usize = 6;
}
#[cfg(target_os = "macos")]
mod os {
    use super::{c_int, c_ulong};
    pub const NOCTTY: c_int = 0x20000;
    pub const SET_SIZE: c_ulong = 0x8008_7467;
    pub const CONTROLLING: c_ulong = 0x2000_7461;
    pub const NOWAIT: c_int = 0x20;
    pub const STATUS: usize = 5;
}

#[cfg(target_os = "macos")]
mod kernel {
    use super::{
        c_char, c_int, c_void, io,
        lineage::{Identity, Kernel, Look, Sent},
    };
    use std::sync::OnceLock;
    /// Helpers are found and signalled by kernel identity.
    pub const TRACKS: bool = true;
    unsafe extern "C" {
        fn getpgid(pid: c_int) -> c_int;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn proc_listallpids(buffer: *mut c_void, size: c_int) -> c_int;
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
    }
    const ESRCH: c_int = 3;
    type Send = unsafe extern "C" fn(*const [u32; 8], c_int) -> c_int;
    pub struct System;
    impl Kernel for System {
        fn list(&self) -> Option<Vec<c_int>> {
            // SAFETY: a null buffer asks only for the number of processes.
            let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
            let mut pids = vec![0 as c_int; usize::try_from(count).ok()? + 512];
            let size = c_int::try_from(size_of_val(&pids[..])).ok()?;
            // SAFETY: the size is in bytes and matches the buffer.
            let found = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), size) };
            let found = usize::try_from(found).ok()?;
            if found == 0 || found >= pids.len() {
                return None;
            }
            pids.truncate(found);
            Some(pids)
        }
        fn look(&self, pid: c_int) -> Look {
            // struct proc_uniqidentifierinfo: a 16 byte UUID, the unique ID,
            // the parent's unique ID, the PID version, then reserved fields.
            // It is absent from the public SDK. Failure means unknown.
            let mut info = [0u64; 7];
            // SAFETY: the buffer matches the size given for this flavor.
            let size = unsafe { proc_pidinfo(pid, 17, 0, info.as_mut_ptr().cast(), 56) };
            if size == 56 {
                return Look::Found(Identity {
                    pid,
                    unique: info[2],
                    parent: info[3],
                    version: info[4] as c_int,
                });
            }
            if size == 0 && io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
                Look::Gone
            } else {
                Look::Unknown
            }
        }
        fn group(&self, pid: c_int) -> c_int {
            // SAFETY: getpgid only reads process metadata.
            unsafe { getpgid(pid) }
        }
        /// The kernel compares the version itself, so there is no moment in
        /// which a reused PID could receive this signal.
        fn signal(&self, to: &Identity, signal: c_int) -> Sent {
            static SEND: OnceLock<Option<Send>> = OnceLock::new();
            let send = SEND.get_or_init(|| {
                // SAFETY: the name is a C string and -2 is RTLD_DEFAULT. A
                // symbol that exists has the signature in libproc.h.
                unsafe {
                    let name = c"proc_signal_with_audittoken".as_ptr();
                    let symbol = dlsym(-2isize as *mut c_void, name);
                    (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, Send>(symbol))
                }
            });
            let Some(send) = send else {
                return Sent::Refused;
            };
            let mut token = [0u32; 8];
            (token[5], token[7]) = (to.pid as u32, to.version as u32);
            // SAFETY: the token is the size of audit_token_t and only read.
            match unsafe { send(&token, signal) } {
                0 => Sent::Done,
                ESRCH => Sent::Gone,
                _ => Sent::Refused,
            }
        }
    }
}
/// Only the process group is tracked here. A survivor that holds the output
/// is still noticed when the output does not end.
#[cfg(target_os = "linux")]
mod kernel {
    use super::{
        c_int,
        lineage::{Identity, Kernel, Look, Sent},
    };
    /// No helper is found, so a scan proves nothing (Tools item 1).
    pub const TRACKS: bool = false;
    pub struct System;
    impl Kernel for System {
        fn list(&self) -> Option<Vec<c_int>> {
            Some(Vec::new())
        }
        fn look(&self, _: c_int) -> Look {
            Look::Gone
        }
        fn group(&self, _: c_int) -> c_int {
            0
        }
        fn signal(&self, _: &Identity, _: c_int) -> Sent {
            Sent::Refused
        }
    }
}
use kernel::System;
use lineage::Lineage;

/// Descendants known by kernel identity, never by a PID alone. The kernel
/// never reuses a unique ID, and a process keeps its parent's unique ID when
/// it is adopted. Reuse, adoption and debuggers therefore cannot fake lineage.
mod lineage {
    use super::{KILL, c_int};
    use std::collections::{HashMap, HashSet};

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Identity {
        pub pid: c_int,
        pub unique: u64,
        pub parent: u64,
        /// Changes when the PID is reused and when the process executes.
        pub version: c_int,
    }
    pub enum Look {
        Found(Identity),
        Gone,
        Unknown,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Sent {
        Done,
        Gone,
        Refused,
    }
    pub trait Kernel {
        /// None when the list is unavailable or truncated.
        fn list(&self) -> Option<Vec<c_int>>;
        fn look(&self, pid: c_int) -> Look;
        fn group(&self, pid: c_int) -> c_int;
        /// Delivered only if the PID still has this version.
        fn signal(&self, to: &Identity, signal: c_int) -> Sent;
    }
    pub const LIMIT: usize = 4096;
    struct Member {
        id: Identity,
        /// Scans since it was last seen. Zero means alive.
        absent: u8,
    }
    pub struct Lineage {
        /// None when the leader had already exited.
        root: Option<u64>,
        /// The leader could not be identified, so no scan can be complete.
        blind: bool,
        members: Vec<Member>,
        seen: Vec<Identity>,
    }
    impl Lineage {
        /// Tracks nothing; for a port whose helpers were handed on.
        pub fn empty() -> Self {
            Self {
                root: None,
                blind: false,
                members: Vec::new(),
                seen: Vec::new(),
            }
        }
        pub fn new(kernel: &impl Kernel, leader: c_int) -> Self {
            let look = kernel.look(leader);
            Self {
                root: match look {
                    Look::Found(id) => Some(id.unique),
                    _ => None,
                },
                blind: matches!(look, Look::Unknown),
                members: Vec::new(),
                seen: Vec::new(),
            }
        }
        /// Record every process whose parent is the leader or already
        /// recorded. False means that some process may have been missed.
        pub fn scan(&mut self, kernel: &impl Kernel) -> bool {
            let Some(pids) = kernel.list() else {
                return false;
            };
            let mut readable = true;
            self.seen.clear();
            for pid in pids {
                match kernel.look(pid) {
                    Look::Found(id) => self.seen.push(id),
                    Look::Gone => {}
                    Look::Unknown => readable = false,
                }
            }
            let now: HashMap<_, _> = self.seen.iter().map(|id| (id.unique, *id)).collect();
            for member in &mut self.members {
                if let Some(id) = now.get(&member.id.unique) {
                    (member.id, member.absent) = (*id, 0);
                } else if readable {
                    member.absent += 1;
                }
            }
            // A helper may fork while a scan runs and then exit. The next
            // scan still has to recognize that child by its parent.
            self.members.retain(|member| member.absent < 3);
            let mut children: HashMap<_, Vec<_>> = HashMap::new();
            for id in &self.seen {
                children.entry(id.parent).or_default().push(*id);
            }
            let mut parents: Vec<_> = self.members.iter().map(|m| m.id.unique).collect();
            parents.extend(self.root);
            let mut known: HashSet<_> = parents.iter().copied().collect();
            let mut room = true;
            while let Some(parent) = parents.pop() {
                for id in children.remove(&parent).unwrap_or_default() {
                    if self.members.len() >= LIMIT {
                        room = false;
                    } else if known.insert(id.unique) {
                        self.members.push(Member { id, absent: 0 });
                        parents.push(id.unique);
                    }
                }
            }
            readable && room && !self.blind
        }
        /// Signal recorded helpers. The group signal already reached members
        /// of the leader's group, so only a kill is repeated for them.
        pub fn signal(&self, kernel: &impl Kernel, leader: c_int, signal: c_int) {
            for member in self.members.iter().filter(|member| member.absent == 0) {
                let mut target = member.id;
                if signal != KILL && kernel.group(target.pid) == leader {
                    continue;
                }
                for _ in 0..3 {
                    if kernel.signal(&target, signal) != Sent::Gone {
                        break;
                    }
                    // An exec keeps the unique ID. Anything else is not ours.
                    match kernel.look(target.pid) {
                        Look::Found(id) if id.unique == target.unique => target = id,
                        _ => break,
                    }
                }
            }
        }
        /// Whether the last scan saw no helper and no other group member.
        pub fn ended(&self, kernel: &impl Kernel, leader: c_int) -> bool {
            self.members.iter().all(|member| member.absent > 0)
                && self
                    .seen
                    .iter()
                    .all(|id| Some(id.unique) == self.root || kernel.group(id.pid) != leader)
        }
        #[cfg(test)]
        pub fn live(&self) -> Vec<u64> {
            let live = self.members.iter().filter(|member| member.absent == 0);
            let mut live: Vec<_> = live.map(|member| member.id.unique).collect();
            live.sort();
            live
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;

        /// A process table whose signals are only recorded.
        #[derive(Default)]
        struct Fake {
            table: RefCell<Vec<(Identity, c_int)>>,
            unreadable: RefCell<Vec<c_int>>,
            unlisted: bool,
            refuse: bool,
            /// Replacements applied just before each signal is checked.
            races: RefCell<Vec<Identity>>,
            sent: RefCell<Vec<(u64, c_int)>>,
        }
        const LEADER: c_int = 10;
        fn id(pid: c_int, unique: u64, parent: u64) -> Identity {
            Identity {
                pid,
                unique,
                parent,
                version: 1,
            }
        }
        impl Fake {
            fn new(rows: &[Identity]) -> Self {
                let fake = Self::default();
                fake.put(id(LEADER, 100, 1), LEADER);
                for row in rows {
                    fake.put(*row, row.pid);
                }
                fake
            }
            fn put(&self, row: Identity, group: c_int) {
                self.end(row.pid);
                self.table.borrow_mut().push((row, group));
            }
            fn end(&self, pid: c_int) {
                self.table.borrow_mut().retain(|(id, _)| id.pid != pid);
            }
            fn sent(&self) -> Vec<(u64, c_int)> {
                let mut sent = self.sent.take();
                sent.sort();
                sent
            }
        }
        impl Kernel for Fake {
            fn list(&self) -> Option<Vec<c_int>> {
                let pids = self.table.borrow().iter().map(|(id, _)| id.pid).collect();
                (!self.unlisted).then_some(pids)
            }
            fn look(&self, pid: c_int) -> Look {
                if self.unreadable.borrow().contains(&pid) {
                    return Look::Unknown;
                }
                let table = self.table.borrow();
                match table.iter().find(|(id, _)| id.pid == pid) {
                    Some((id, _)) => Look::Found(*id),
                    None => Look::Gone,
                }
            }
            fn group(&self, pid: c_int) -> c_int {
                let table = self.table.borrow();
                table
                    .iter()
                    .find(|(id, _)| id.pid == pid)
                    .map_or(-1, |(_, group)| *group)
            }
            fn signal(&self, to: &Identity, signal: c_int) -> Sent {
                if let Some(row) = self.races.borrow_mut().pop() {
                    self.put(row, row.pid);
                }
                match self.look(to.pid) {
                    Look::Found(now) if now.version == to.version => {
                        if self.refuse {
                            return Sent::Refused;
                        }
                        self.sent.borrow_mut().push((now.unique, signal));
                        Sent::Done
                    }
                    _ => Sent::Gone,
                }
            }
        }
        fn scanned(fake: &Fake) -> Lineage {
            let mut lineage = Lineage::new(fake, LEADER);
            assert!(lineage.scan(fake));
            lineage
        }

        #[test]
        fn only_proven_descendants_are_recorded_and_signalled() {
            // Unrelated processes surround the tree. Order must not matter.
            let fake = Fake::new(&[
                id(13, 103, 102),
                id(12, 102, 100),
                id(20, 200, 1),
                id(21, 201, 200),
            ]);
            let lineage = scanned(&fake);
            assert_eq!(lineage.live(), [102, 103]);
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), [(102, KILL), (103, KILL)]);
        }

        #[test]
        fn a_reused_pid_and_its_children_are_never_adopted() {
            let fake = Fake::new(&[id(50, 150, 100)]);
            let mut lineage = scanned(&fake);
            assert_eq!(lineage.live(), [150]);
            // PID 50 now belongs to an unrelated parent with a child.
            fake.put(
                Identity {
                    version: 2,
                    ..id(50, 900, 1)
                },
                50,
            );
            fake.put(id(51, 901, 900), 51);
            lineage.signal(&fake, LEADER, KILL);
            for _ in 0..4 {
                assert!(lineage.scan(&fake));
                assert_eq!(lineage.live(), [0u64; 0]);
                lineage.signal(&fake, LEADER, KILL);
            }
            assert_eq!(fake.sent(), []);
        }

        /// The same refusal by the real kernel, on a child of this test only.
        #[cfg(target_os = "macos")]
        #[test]
        fn the_kernel_refuses_a_stale_version() {
            let system = super::super::System;
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let Look::Found(now) = system.look(child.id() as c_int) else {
                panic!("child is unreadable");
            };
            let Look::Found(me) = system.look(std::process::id() as c_int) else {
                panic!("this process is unreadable");
            };
            assert_eq!(now.parent, me.unique);
            let stale = Identity {
                version: now.version.wrapping_add(1),
                ..now
            };
            assert_eq!(system.signal(&stale, KILL), Sent::Gone);
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(child.try_wait().unwrap().is_none(), "stale signal arrived");
            assert_eq!(system.signal(&now, KILL), Sent::Done);
            assert!(!child.wait().unwrap().success());
        }

        #[test]
        fn a_replacement_between_scan_and_signal_is_refused() {
            let fake = Fake::new(&[id(50, 150, 100)]);
            let lineage = scanned(&fake);
            // Even a process that looks like another child is not the target.
            let other = Identity {
                version: 2,
                ..id(50, 151, 100)
            };
            fake.races.borrow_mut().push(other);
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), []);
        }

        #[test]
        fn an_exec_between_scan_and_signal_is_followed() {
            let fake = Fake::new(&[id(50, 150, 100)]);
            let lineage = scanned(&fake);
            let same = Identity {
                version: 2,
                ..id(50, 150, 100)
            };
            fake.races.borrow_mut().push(same);
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), [(150, KILL)]);
        }

        #[test]
        fn a_process_that_keeps_changing_is_given_up() {
            let fake = Fake::new(&[id(50, 150, 100)]);
            let lineage = scanned(&fake);
            for version in (2..50).rev() {
                let next = Identity {
                    version,
                    ..id(50, 150, 100)
                };
                fake.races.borrow_mut().push(next);
            }
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), []);
            assert!(fake.races.borrow().len() >= 45, "unbounded retries");
            assert!(!lineage.ended(&fake, LEADER));
        }

        #[test]
        fn late_children_of_an_exited_helper_keep_their_lineage() {
            let fake = Fake::new(&[id(12, 102, 100)]);
            let mut lineage = scanned(&fake);
            fake.end(LEADER);
            fake.end(12);
            fake.put(id(13, 103, 102), 13);
            assert!(lineage.scan(&fake));
            assert_eq!(lineage.live(), [103]);
            assert!(!lineage.ended(&fake, LEADER));
            fake.end(13);
            assert!(lineage.scan(&fake));
            assert!(lineage.ended(&fake, LEADER));
        }

        #[test]
        fn group_members_get_gentle_signals_once_and_kill_always() {
            let fake = Fake::new(&[id(12, 102, 100), id(13, 103, 100)]);
            fake.put(id(12, 102, 100), LEADER);
            let lineage = scanned(&fake);
            lineage.signal(&fake, LEADER, 15);
            assert_eq!(fake.sent(), [(103, 15)]);
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), [(102, KILL), (103, KILL)]);
        }

        #[test]
        fn uncertainty_is_never_complete() {
            let fake = Fake::new(&[id(12, 102, 100)]);
            let mut lineage = scanned(&fake);
            fake.unreadable.borrow_mut().push(12);
            assert!(!lineage.scan(&fake), "unreadable process");
            lineage.signal(&fake, LEADER, KILL);
            assert_eq!(fake.sent(), []);
            // It is still ours once it can be read again.
            fake.unreadable.borrow_mut().clear();
            assert!(lineage.scan(&fake));
            assert_eq!(lineage.live(), [102]);

            let unlisted = Fake {
                unlisted: true,
                ..Fake::new(&[])
            };
            assert!(!Lineage::new(&unlisted, LEADER).scan(&unlisted), "no list");

            let blind = Fake::new(&[]);
            blind.unreadable.borrow_mut().push(LEADER);
            let mut lineage = Lineage::new(&blind, LEADER);
            blind.unreadable.borrow_mut().clear();
            assert!(!lineage.scan(&blind), "leader was never identified");
        }

        #[test]
        fn refused_helpers_and_unknown_group_members_are_not_ended() {
            let fake = Fake {
                refuse: true,
                ..Fake::new(&[id(12, 102, 100)])
            };
            let lineage = scanned(&fake);
            lineage.signal(&fake, LEADER, KILL);
            assert!(!lineage.ended(&fake, LEADER));

            let fake = Fake::new(&[]);
            fake.put(id(30, 300, 1), LEADER);
            let lineage = scanned(&fake);
            assert_eq!(lineage.live(), [0u64; 0]);
            assert!(!lineage.ended(&fake, LEADER), "live group member");
        }

        #[test]
        fn cycles_and_floods_are_bounded_and_reported() {
            // A cycle cannot happen, but must not hang.
            let fake = Fake::new(&[id(12, 102, 100), id(13, 103, 104), id(14, 104, 103)]);
            assert_eq!(scanned(&fake).live(), [102]);

            let rows: Vec<_> = (0..LIMIT as c_int + 5)
                .map(|n| id(1000 + n, 1000 + n as u64, 100))
                .collect();
            let fake = Fake::default();
            fake.table.borrow_mut().push((id(LEADER, 100, 1), LEADER));
            fake.table
                .borrow_mut()
                .extend(rows.iter().map(|row| (*row, row.pid)));
            let mut lineage = Lineage::new(&fake, LEADER);
            assert!(!lineage.scan(&fake), "the bound was hidden");
            assert_eq!(lineage.live().len(), LIMIT);
        }

        #[test]
        fn many_short_lived_children_do_not_exhaust_the_bound() {
            let fake = Fake::new(&[]);
            let mut lineage = Lineage::new(&fake, LEADER);
            for round in 0..10u64 {
                let rows = (0..1000u64).map(|n| {
                    let unique = 1000 * (round + 1) + n;
                    (id(1000 + n as c_int, unique, 100), 0)
                });
                let mut table = fake.table.borrow_mut();
                table.truncate(1);
                table.extend(rows);
                drop(table);
                assert!(lineage.scan(&fake), "round {round}");
                assert_eq!(lineage.live().len(), 1000);
            }
        }
    }
}

fn nonblocking(f: &impl AsFd) -> io::Result<()> {
    fcntl_setfl(f, fcntl_getfl(f)? | OFlags::NONBLOCK)?;
    Ok(())
}
fn check(code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
fn set_size(terminal: &File, rows: u16, cols: u16) -> io::Result<()> {
    let size = [rows, cols, 0, 0];
    // SAFETY: this request reads one winsize, four unsigned shorts.
    check(unsafe { ioctl(terminal.as_raw_fd(), os::SET_SIZE, size.as_ptr()) })
}
fn open_terminal(rows: u16, cols: u16) -> io::Result<(File, File)> {
    // Opening the device directly sets close-on-exec in the same call.
    let device = |path: &OsStr| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(os::NOCTTY)
            .open(path)
    };
    let master = device(OsStr::new("/dev/ptmx"))?;
    let mut name = [0u8; 128];
    // SAFETY: the descriptor is open, and the name buffer is zeroed, larger
    // than any device path and passed with its size.
    unsafe {
        let fd = master.as_raw_fd();
        check(grantpt(fd))?;
        check(unlockpt(fd))?;
        check(ptsname_r(fd, name.as_mut_ptr().cast(), name.len()))?;
    }
    let path = CStr::from_bytes_until_nul(&name).map_err(|_| io::ErrorKind::InvalidData)?;
    let slave = device(OsStr::from_bytes(path.to_bytes()))?;
    set_size(&slave, rows, cols)?;
    Ok((master, slave))
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    /// No input, merged output.
    Shell,
    /// Piped input and output, discarded errors.
    Rpc,
    /// Piped input, merged output.
    Pipe,
    /// A new session with its own controlling terminal.
    Terminal(u16, u16),
}

/// How long the reaper keeps killing helpers of a job it took over.
const REAPER_SETTLE: Duration = Duration::from_millis(500);

/// A local child: its leader, its descriptors and the helpers recorded by
/// kernel identity. Facts and effects only; the supervisor decides.
pub struct LocalTransport {
    /// None once released.
    child: Option<Child>,
    input: Option<File>,
    output: Option<File>,
    lineage: Lineage,
    tty: bool,
    /// The leader was reaped, or is no longer provably ours. Its number and
    /// group are never used again.
    gone: bool,
}

// Match tools/bash.py:get_shell_env for authorized shell, pipe and PTY
// jobs. There is no bundled Python interpreter directory to strip here.
// The caller supplies the search path and its home and scratch directories.
fn tool_path(mode: Mode) -> io::Result<std::ffi::OsString> {
    use std::{env, path::PathBuf};

    const SYSTEM: &str = "/usr/bin:/bin";
    if mode == Mode::Rpc {
        // Host-selected RPC servers are separate from user shell jobs.
        return Ok(SYSTEM.into());
    }
    let path = env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<_> = env::split_paths(&path)
        .filter(|entry| !entry.as_os_str().is_empty())
        .collect();
    let home = env::var_os("HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let agent = match env::var_os("WAING_CODING_AGENT_DIR").filter(|p| !p.is_empty()) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            match dir.strip_prefix("~") {
                Ok(rest) => home.map(|home| home.join(rest)),
                Err(_) => Some(dir),
            }
        }
        None => home.map(|home| home.join(".waing/agent")),
    };
    if let Some(agent) = agent {
        let bin = std::path::absolute(agent)?.join("bin");
        // A colon cannot be represented in one Unix PATH component.
        if !bin.as_os_str().as_bytes().contains(&b':')
            && !entries
                .iter()
                .any(|entry| entry.as_os_str() == bin.as_os_str())
        {
            entries.insert(0, bin);
        }
    }
    if entries.is_empty() {
        // A completely empty PATH would search the workspace itself.
        return Ok(SYSTEM.into());
    }
    env::join_paths(entries).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

impl LocalTransport {
    /// Only a trusted host may choose the program. The caller authorizes the
    /// command first. The host must not reap these children itself. The
    /// terminal size is rows then columns.
    pub fn spawn(
        dir: &File,
        program: &Path,
        args: &[&str],
        terminal: Option<(u16, u16)>,
    ) -> io::Result<Self> {
        let mode = terminal.map_or(Mode::Pipe, |(rows, cols)| Mode::Terminal(rows, cols));
        Self::open(dir, program, args, mode)
    }

    pub(crate) fn open(dir: &File, program: &Path, args: &[&str], mode: Mode) -> io::Result<Self> {
        Self::open_env(dir, program, args, mode, &[])
    }

    /// `open` with variables the trusted host adds after the isolated
    /// defaults. Their values are never put in arguments, errors or logs.
    fn open_env(
        dir: &File,
        program: &Path,
        args: &[&str],
        mode: Mode,
        env: &[(String, String)],
    ) -> io::Result<Self> {
        if !program.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", tool_path(mode)?)
            .env("LANG", "C")
            .envs(env.iter().map(|(key, value)| (key, value)))
            .args(args);
        // Preserve the caller's disposable home and scratch area for user
        // jobs. Host-selected RPC servers retain their isolated environment.
        if mode != Mode::Rpc {
            for key in ["HOME", "TMPDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        let terminal = matches!(mode, Mode::Terminal(..));
        if terminal {
            command.env("TERM", "xterm-256color");
        }
        let output = if let Mode::Terminal(rows, cols) = mode {
            let (master, slave) = open_terminal(rows, cols)?;
            command
                .stdin(slave.try_clone()?)
                .stdout(slave.try_clone()?)
                .stderr(slave);
            master
        } else {
            let (reader, writer) = io::pipe()?;
            command
                .process_group(0)
                .stdin(if mode == Mode::Shell {
                    Stdio::null()
                } else {
                    Stdio::piped()
                })
                .stderr(if mode == Mode::Rpc {
                    Stdio::null()
                } else {
                    writer.try_clone()?.into()
                })
                .stdout(writer);
            File::from(OwnedFd::from(reader))
        };
        nonblocking(&output)?;
        let fd = dir.as_raw_fd();
        // SAFETY: the directory descriptor remains open through spawn. Every
        // call is async-signal-safe. Standard input is already the terminal.
        unsafe {
            command.pre_exec(move || {
                if terminal {
                    if setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    check(ioctl(0, os::CONTROLLING, 0 as c_ulong))?;
                }
                check(fchdir(fd))
            });
        }
        let mut child = command.spawn()?;
        let input = match child.stdin.take() {
            Some(stdin) => Some(File::from(OwnedFd::from(stdin))),
            None if terminal => Some(output.try_clone()?),
            None => None,
        };
        if let Some(input) = &input {
            nonblocking(input)?;
        }
        Ok(Self {
            lineage: Lineage::new(&System, child.id() as c_int),
            child: Some(child),
            input,
            output: Some(output),
            tty: terminal,
            gone: false,
        })
    }

    /// The leader's PID, with fresh proof that it is still our unreaped child,
    /// and its exit if it has exited. Nothing may use the number from anywhere
    /// else. The exit is observed without reaping, which keeps the PID and the
    /// group reserved.
    fn leader(&mut self) -> io::Result<(c_int, Option<i32>)> {
        #[repr(align(16))]
        struct Info([c_int; 32]);
        let Some(child) = &self.child else {
            return Err(io::ErrorKind::NotFound.into());
        };
        if self.gone {
            return Err(io::ErrorKind::NotFound.into());
        }
        let id = child.id();
        let mut info = Info([0; 32]);
        // SAFETY: siginfo_t is 128 bytes or less on supported systems.
        while unsafe { waitid(1, id, (&raw mut info).cast(), 1 | 4 | os::NOWAIT) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                self.gone = true;
                return Err(error);
            }
        }
        let exit = (info.0[0] != 0).then(|| {
            // macOS reports the whole exit argument here, not just a byte.
            if info.0[2] == 1 {
                info.0[os::STATUS] & 0xff
            } else {
                -1
            }
        });
        Ok((id as c_int, exit))
    }

    fn discard(&mut self) {
        let mut buf = [0; 8192];
        for _ in 0..8 {
            if !matches!(self.read(&mut buf), Ok(Some(1..))) {
                break;
            }
        }
    }
}

impl Port for LocalTransport {
    fn exit(&mut self) -> io::Result<Option<i32>> {
        self.leader().map(|(_, exit)| exit)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let Some(output) = &mut self.output else {
            return Ok(Some(0));
        };
        match output.read(buf) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            // Linux reports a terminal with no remaining writer this way.
            Err(e) if e.raw_os_error() == Some(EIO) => Ok(Some(0)),
            Err(e) => Err(e),
            Ok(n) => Ok(Some(n)),
        }
    }

    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let input = self.input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        input.write(data)
    }

    fn close_input(&mut self) {
        if !self.tty {
            self.input.take();
        }
    }

    /// The group is reached by number, which the unreaped leader reserves.
    /// Helpers are reached by kernel identity.
    fn signal(&mut self, s: Signal) -> bool {
        let signal = match s {
            Signal::Terminate => TERMINATE,
            Signal::Kill => KILL,
        };
        self.lineage.scan(&System);
        let Ok((leader, _)) = self.leader() else {
            return false;
        };
        // SAFETY: the child is proven unreaped, so its group is still ours.
        unsafe { killpg(leader, signal) };
        self.lineage.signal(&System, leader, signal);
        true
    }

    /// Ctrl-C: a terminal's foreground group, or a pipe job's own group. Never
    /// a helper in another group.
    fn interrupt(&mut self) -> bool {
        let Ok((leader, None)) = self.leader() else {
            return false;
        };
        let group = match (&self.output, self.tty) {
            // SAFETY: the descriptor is open; the call only reads.
            (Some(terminal), true) => unsafe { tcgetpgrp(terminal.as_raw_fd()) },
            _ => leader,
        };
        // A terminal's foreground group belongs to its session, which the
        // leader started and still holds.
        // SAFETY: killpg only sends a signal.
        group > 0 && unsafe { killpg(group, INTERRUPT) } == 0
    }

    fn scan(&mut self) -> Helpers {
        if !kernel::TRACKS {
            return Helpers::Untracked;
        }
        if self.child.is_none() || self.gone {
            return Helpers::Unknown;
        }
        let complete = self.lineage.scan(&System);
        let Ok((leader, _)) = self.leader() else {
            return Helpers::Unknown;
        };
        if !complete {
            Helpers::Unknown
        } else if self.lineage.ended(&System, leader) {
            Helpers::None
        } else {
            Helpers::Live
        }
    }

    fn wait(&mut self, ms: u64) -> io::Result<Option<i32>> {
        let (start, limit) = (Instant::now(), Duration::from_millis(ms));
        loop {
            if let Some(code) = self.exit()? {
                return Ok(Some(code));
            }
            if start.elapsed() >= limit {
                return Ok(None);
            }
            // A terminal's leader cannot exit on macOS until its output is read.
            self.discard();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn release(&mut self) {
        self.input.take();
        self.output.take();
        let lost = std::mem::replace(&mut self.gone, true);
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Reaped elsewhere or not provably ours: never touched again.
        if lost {
            return;
        }
        match exited(child.id()) {
            Some(true) => {
                let _ = child.wait();
            }
            // Killed but not yet exited: reap it where it cannot block us.
            Some(false) => {
                let lineage = std::mem::replace(&mut self.lineage, Lineage::empty());
                std::thread::spawn(move || reap(child, lineage));
            }
            None => {}
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        let terminal = self.output.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        set_size(terminal, rows, cols)
    }

    fn tty(&self) -> bool {
        self.tty
    }
}

/// Whether our unreaped child has exited, without reaping it.
fn exited(id: u32) -> Option<bool> {
    #[repr(align(16))]
    struct Info([c_int; 32]);
    let mut info = Info([0; 32]);
    // SAFETY: siginfo_t is 128 bytes or less on supported systems.
    while unsafe { waitid(1, id, (&raw mut info).cast(), 1 | 4 | os::NOWAIT) } != 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
    Some(info.0[0] != 0)
}

/// Wait for a killed leader on its own thread, kill the helpers it left by
/// kernel identity until a clean scan or the bound, then reap it.
fn reap(mut child: Child, mut lineage: Lineage) {
    let id = child.id();
    while exited(id) == Some(false) {
        // SAFETY: the child is unreaped, so its group is still ours.
        unsafe { killpg(id as c_int, KILL) };
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    while start.elapsed() < REAPER_SETTLE {
        let complete = lineage.scan(&System);
        if complete && lineage.ended(&System, id as c_int) {
            break;
        }
        // SAFETY: still unreaped, so the group is ours.
        unsafe { killpg(id as c_int, KILL) };
        lineage.signal(&System, id as c_int, KILL);
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.wait();
}

impl Drop for LocalTransport {
    /// A port dropped without its supervisor still leaves nothing running.
    fn drop(&mut self) {
        if self.child.is_some() && !self.gone {
            self.signal(Signal::Kill);
        }
        self.release();
    }
}

/// A trusted RPC server on pipes, supervised by the same machine as any job.
/// Its helpers are always ended with it. Time is measured from its start.
pub struct Rpc {
    job: Process<LocalTransport>,
    start: Instant,
}

fn server_owner() -> Owner {
    Owner {
        app: "server".into(),
        workspace: "server".into(),
        origin: Origin::Agent,
    }
}

impl Rpc {
    pub(crate) fn spawn(dir: &File, program: &Path, args: &[&str]) -> io::Result<Self> {
        Self::spawn_env(dir, program, args, &[])
    }

    /// `spawn` with variables added to the server's isolated environment.
    pub(crate) fn spawn_env(
        dir: &File,
        program: &Path,
        args: &[&str],
        env: &[(String, String)],
    ) -> io::Result<Self> {
        let port = LocalTransport::open_env(dir, program, args, Mode::Rpc, env)?;
        let job = Process::new(
            server_owner(),
            "proc_00000000000000000000000000000000",
            port,
            u64::MAX,
            None,
            1,
        )
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?
        .strict();
        Ok(Self {
            job,
            start: Instant::now(),
        })
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn turn(&mut self, drained: bool) {
        let now = self.now();
        let _ = self.job.tick(now, drained, false);
    }

    /// Queue what fits and deliver what the server takes now. `WouldBlock`
    /// when the queue is full; `BrokenPipe` once its input is closed.
    pub(crate) fn send(&mut self, data: &[u8]) -> io::Result<usize> {
        self.turn(false);
        if !self.job.accepts_input() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let n = data.len().min(self.job.room()).min(16384);
        if n == 0 && !data.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        match self.job.input(&server_owner(), &data[..n], false) {
            // The write inside broke the input: the server will not read.
            Ok(_) if !self.job.accepts_input() => Err(io::ErrorKind::BrokenPipe.into()),
            Ok(n) => Ok(n),
            Err(Error::InputLimit) => Err(io::ErrorKind::WouldBlock.into()),
            Err(_) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Raw output. None: nothing is ready. Some(0): the server has closed it.
    pub(crate) fn receive(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        if self.job.closed() {
            return Ok(Some(0));
        }
        let read = self.job.port().read(buf);
        self.turn(matches!(read, Ok(Some(0))));
        read
    }

    /// The server's exit, once it has exited.
    pub(crate) fn exit(&mut self) -> io::Result<Option<i32>> {
        self.turn(false);
        match self.job.exit_code() {
            Some(code) => Ok(Some(code)),
            None if self.job.closed() => Err(io::ErrorKind::Other.into()),
            None => Ok(None),
        }
    }

    /// Whether it still runs and takes input.
    pub(crate) fn running(&mut self) -> bool {
        self.turn(false);
        self.job.accepts_input()
    }

    pub(crate) fn close_input(&mut self) {
        let _ = self.job.input(&server_owner(), &[], true);
    }

    /// Ask it to finish: close its input, wait up to `grace`, then TERM and
    /// another `grace`, then end it as `close` does.
    pub(crate) fn finish(&mut self, grace: Duration) {
        self.close_input();
        for terminate in [false, true] {
            if terminate {
                let now = self.now();
                let _ = self.job.stop(&server_owner(), Signal::Terminate, now);
            }
            let end = Instant::now() + grace;
            while !self.job.closed() && self.job.exit_code().is_none() && Instant::now() < end {
                let mut buf = [0; 8192];
                let _ = self.receive(&mut buf);
                std::thread::sleep(Duration::from_millis(2));
            }
            if self.job.exit_code().is_some() {
                break;
            }
        }
        self.close();
    }

    /// End it and everything it started, now and bounded.
    pub(crate) fn close(&mut self) {
        if !self.job.closed() {
            let now = self.now();
            let _ = self.job.stop(&server_owner(), Signal::Kill, now);
            self.job.close();
        }
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) fn shell(
    dir: &File,
    command: &str,
    timeout: Option<Duration>,
    abort: impl Fn() -> bool,
    update: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let port = LocalTransport::open(
        dir,
        Path::new("/bin/bash"),
        &["--noprofile", "--norc", "-c", command],
        Mode::Shell,
    )
    .map_err(|_| "Shell launch failed")?;
    let owner = Owner {
        app: "shell".into(),
        workspace: "shell".into(),
        origin: Origin::Agent,
    };
    let mut job = Process::new(
        owner.clone(),
        "proc_00000000000000000000000000000000",
        port,
        u64::MAX,
        timeout.map(|t| (t.as_millis() as u64).max(1)),
        51200,
    )
    .map_err(|_| "Shell launch failed")?;
    // bash.py:411: one empty update when the command has started. Then the
    // output so far, at most once per interval (bash.py:384-409), and what
    // is left when the command ends (bash.py:418-420).
    update("");
    let (mut told, mut last) = (0, None::<Instant>);
    let result = loop {
        if abort() {
            let _ = job.stop(&owner, Signal::Kill, now());
            job.close();
            break Err("Operation aborted".into());
        }
        let state = match job.advance(now(), false) {
            Ok(state) => state,
            Err(Error::OutputLimit) => break Err("Shell output limit exceeded".into()),
            Err(_) => break Err("Shell settlement failed".into()),
        };
        let text = job.text();
        let ended = matches!(state, State::Exited(_) | State::TimedOut);
        if text.len() != told && (ended || last.is_none_or(|at| at.elapsed() >= UPDATE_EVERY)) {
            update(text);
            (told, last) = (text.len(), Some(Instant::now()));
        }
        match state {
            State::Exited(0) => break Ok(text.to_owned()),
            State::Exited(code) => break Err(format!("{text}\nCommand exited with code {code}")),
            State::TimedOut => {
                break Err(format!(
                    "{text}\nCommand timed out after {} seconds",
                    timeout.unwrap_or_default().as_secs_f64()
                ));
            }
            State::Terminated | State::Failed => break Err("Shell settlement failed".into()),
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
    };
    job.close();
    // bash.py:438-439: what came since the last update is told on every way
    // out, an abort and a failure included.
    if job.text().len() != told {
        update(job.text());
    }
    let report = |text: String| match job.cleanup_incomplete() {
        true => format!("{text}\n{INCOMPLETE}"),
        false => text,
    };
    result.map(report).map_err(report)
}

/// bash.py BASH_UPDATE_THROTTLE_SECONDS.
const UPDATE_EVERY: Duration = Duration::from_millis(100);
const INCOMPLETE: &str = "Some processes may still be running because cleanup was incomplete.";

#[cfg(test)]
mod rpc_tests {
    use super::*;

    fn server(script: &str) -> Rpc {
        let dir = File::open("/").unwrap();
        Rpc::spawn(&dir, Path::new("/bin/sh"), &["-c", script]).unwrap()
    }

    /// A server gets the variables its host adds on top of the isolated
    /// defaults, and nothing else of the host's environment.
    #[test]
    fn a_server_gets_the_added_variables_and_nothing_else_of_the_host() {
        let dir = File::open("/").unwrap();
        let env = [("MCP_ADDED".to_owned(), "one two".to_owned())];
        let mut rpc = Rpc::spawn_env(&dir, Path::new("/usr/bin/env"), &[], &env).unwrap();
        let (start, mut seen, mut buf) = (Instant::now(), vec![], [0; 4096]);
        loop {
            match rpc.receive(&mut buf) {
                Ok(Some(0)) => break,
                Ok(Some(n)) => seen.extend_from_slice(&buf[..n]),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(start.elapsed() < Duration::from_secs(5), "never ended");
        }
        let seen = String::from_utf8(seen).unwrap();
        let mut names: Vec<&str> = seen.lines().filter_map(|l| l.split('=').next()).collect();
        names.sort_unstable();
        assert_eq!(names, ["LANG", "MCP_ADDED", "PATH"], "{seen}");
        assert!(seen.lines().any(|l| l == "MCP_ADDED=one two"), "{seen}");
        assert!(seen.lines().any(|l| l == "LANG=C"), "{seen}");
    }

    /// A server that has exited refuses input at once, as a broken pipe,
    /// so a caller does not wait out its whole request timeout.
    #[test]
    fn a_server_that_exited_refuses_input_as_a_broken_pipe() {
        let mut rpc = server("exit 0");
        let start = Instant::now();
        while rpc.exit().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(5), "never exited");
            std::thread::sleep(Duration::from_millis(5));
        }
        let error = rpc.send(b"{}\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// A running server that closed its input refuses it the same way.
    #[test]
    fn a_server_that_closed_its_input_refuses_input_as_a_broken_pipe() {
        let mut rpc = server("exec 0<&-; echo ready; exec sleep 5");
        let start = Instant::now();
        let mut buf = [0; 64];
        while !matches!(rpc.receive(&mut buf), Ok(Some(n)) if n > 0) {
            assert!(start.elapsed() < Duration::from_secs(5), "never ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut result = rpc.send(b"{}\n");
        while result.is_ok() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "input never broke"
            );
            std::thread::sleep(Duration::from_millis(5));
            result = rpc.send(b"{}\n");
        }
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(rpc.exit().unwrap().is_none(), "the server still runs");
    }
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    // K2-S4 (bash.py:438-439): what a command printed since the last update
    // is told when the command is aborted. "two" arrives inside the 100 ms
    // between updates. The abort comes one round after the marker is seen:
    // the round that saw it has read everything written before it, so the
    // test does not depend on how the reader was scheduled.
    #[test]
    fn an_aborted_command_tells_the_output_since_the_last_update() {
        let home = tempfile::tempdir().unwrap();
        let dir = File::open(home.path()).unwrap();
        let marker = home.path().join("stop");
        let seen = std::cell::Cell::new(false);
        let mut updates = Vec::new();
        let result = shell(
            &dir,
            "echo one; sleep 0.02; echo two; sleep 0.02; touch stop; sleep 5",
            None,
            || seen.replace(seen.get() || marker.exists()),
            &mut |text| updates.push(text.to_owned()),
        );
        assert!(
            result.as_ref().is_err_and(|e| e.starts_with("Operation aborted")),
            "{result:?}"
        );
        // Nothing is told twice, whichever update carried "two".
        assert!(updates.windows(2).all(|w| w[0] != w[1]), "{updates:?}");
        assert_eq!(updates.last().map(String::as_str), Some("one\ntwo\n"));
    }
}
