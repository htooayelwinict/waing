use crate::{Host, Result, fault};
use waing_bots_wire::{Actor, Command, MAX_BODY, read_frame};
use nix::unistd::geteuid;
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use waing_host::openai::OpenAi;

mod chats;
pub(crate) mod steering;
pub(crate) mod sharing;
pub(crate) mod identity;
pub(crate) mod rooms;
mod owner_items;
pub mod composio;
use crate::bot_mcp::panel as tools;
mod devices;
pub mod webhooks;
mod google;
#[cfg(feature = "google")]
pub use google::signin::GoogleSignIn;
#[cfg(feature="google")]
pub(crate) use google::upload::GoogleUpload;
#[cfg(feature = "google")]
pub use google::poll::{GoogleTrigger,GoogleWatch};
pub(crate) mod trackers;
#[cfg(test)]
mod tracker_cases;
pub(crate) mod discord;
pub(crate) mod slack;
#[cfg(test)]
mod slack_cases;
pub(crate) mod lark;
mod telegram_setup;
mod work;
pub use work::{coding,runtime as coding_runtime,driver::Driver as WorkDriver};
mod managed_run;
pub use managed_run::ManagedRun;
mod schedules;
pub mod authority;
pub mod service;
#[cfg(test)]
#[path = "memory/owner_tests.rs"]
mod memory_owner_tests;

fn denied<T>(_: T) -> waing_bots_wire::Fault {
    fault("access_denied")
}

// Sync the chain even on retry. Another first launch may have created an
// ancestor but not yet persisted the corresponding directory entry.
fn sync_profile_ancestors(profile: &Path) -> Result<()> {
    for parent in profile.ancestors().skip(1) {
        // An ancestor we cannot write (e.g. a search-only /home) cannot
        // contain a directory entry created by this launch.
        match nix::unistd::access(parent, nix::unistd::AccessFlags::W_OK) {
            Err(nix::errno::Errno::EACCES | nix::errno::Errno::EROFS) => break,
            Err(e) => return Err(denied(e)),
            Ok(()) => (),
        }
        #[cfg(test)]
        if FAIL_ANCESTOR.with_borrow(|p| p.as_deref() == Some(parent)) {
            return Err(fault("storage_error"));
        }
        let dir = File::open(parent).map_err(denied)?;
        dir.sync_all().map_err(|_| fault("storage_error"))?;
        if dir.metadata().map_err(denied)?.uid() != geteuid().as_raw() {
            break;
        }
    }
    Ok(())
}

pub(crate) fn state_dir(root: &Path, create: bool) -> Result<PathBuf> {
    if create {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(denied)?;
    }
    let meta = root.symlink_metadata().map_err(denied)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(fault("access_denied"));
    }
    let profile = root.canonicalize().map_err(denied)?;
    let state = profile.join("bots");
    if create {
        sync_profile_ancestors(&profile)?;
        match fs::DirBuilder::new().mode(0o700).create(&state) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(denied(e)),
            _ => (),
        }
    }
    let meta = state.symlink_metadata().map_err(denied)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(fault("access_denied"));
    }
    if create {
        #[cfg(test)]
        if FAIL_AGENT_SYNC.get() {
            return Err(fault("storage_error"));
        }
        File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| fault("storage_error"))?;
    }
    Ok(state)
}

/// Pin the same directory for the lock, database, sockets and every home operation.
/// Only dedicated processes may change cwd. Embedders keep an open directory
/// handle and use its short OS path, even if the original profile moves.
pub(crate) fn pin_state(root: &Path, dedicated: bool) -> Result<(PathBuf, File)> {
    let state = state_dir(root, true)?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(&state)
        .map_err(denied)?;
    let meta = directory.metadata().map_err(denied)?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(fault("access_denied"));
    }
    let pinned = if dedicated {
        nix::unistd::fchdir(&directory).map_err(denied)?;
        ".".into()
    } else {
        short_path(&directory)?
    };
    Ok((pinned, directory))
}

pub(crate) fn short_path(directory: &File) -> Result<PathBuf> {
    let meta = directory.metadata().map_err(denied)?;
    let pinned: PathBuf = {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            format!("/proc/self/fd/{}", directory.as_raw_fd()).into()
        }
        #[cfg(target_os = "macos")]
        {
            format!("/.vol/{}/{}", meta.dev(), meta.ino()).into()
        }
    };
    let actual = pinned.metadata().map_err(denied)?;
    if (actual.dev(), actual.ino()) != (meta.dev(), meta.ino()) {
        return Err(fault("access_denied"));
    }
    Ok(pinned)
}

#[test]
fn resolved_directory_tracks_the_open_directory_after_rename() {
    let profile = crate::test_profile();
    let old = profile.path().join("bots");
    let moved = profile.path().join("moved");
    fs::create_dir(&old).unwrap();
    let directory = File::open(&old).unwrap();
    fs::rename(&old, &moved).unwrap();
    fs::create_dir(&old).unwrap();
    assert_eq!(resolved_directory(&directory).unwrap(), moved.canonicalize().unwrap());
}

pub(crate) fn resolved_directory(directory: &File) -> Result<PathBuf> {
    // macOS /.vol addresses an inode, but its lexical parent isn't the profile.
    #[cfg(target_os = "macos")]
    let path = {
        use nix::libc;
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        let mut bytes = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH expects a live descriptor and PATH_MAX writable bytes.
        if unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETPATH, bytes.as_mut_ptr()) } == -1 {
            return Err(denied(std::io::Error::last_os_error()));
        }
        let name = std::ffi::CStr::from_bytes_until_nul(&bytes).map_err(denied)?;
        PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
    };
    #[cfg(target_os = "linux")]
    let path = short_path(directory)?.canonicalize().map_err(denied)?;
    let pinned = directory.metadata().map_err(denied)?;
    let current = path.symlink_metadata().map_err(denied)?;
    if !path.is_absolute() || !current.is_dir()
        || (current.dev(), current.ino()) != (pinned.dev(), pinned.ino())
    {
        return Err(fault("access_denied"));
    }
    Ok(path)
}

pub(crate) fn private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)
        .map_err(denied)?;
    let meta = file.metadata().map_err(denied)?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(fault("access_denied"));
    }
    Ok(file)
}

// A hot journal may be opened even by a read. Never allow SQLite to
// follow an alias or overwrite a multiply linked user file.
pub(crate) fn check_database(state: &Path, database: &File) -> Result<()> {
    check_private_db(state, "bots.sqlite3", database)
}

pub(crate) fn check_private_db(state: &Path, name: &str, database: &File) -> Result<()> {
    let pinned = database.metadata().map_err(denied)?;
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let path = state.join(format!("{name}{suffix}"));
        match path.symlink_metadata() {
            Ok(m)
                if m.is_file()
                    && m.uid() == geteuid().as_raw()
                    && m.nlink() == 1
                    && m.mode() & 0o077 == 0 =>
            {
                if suffix.is_empty() && (m.dev(), m.ino()) != (pinned.dev(), pinned.ino()) {
                    return Err(fault("storage_error"));
                }
            }
            Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err(fault("access_denied")),
        }
    }
    Ok(())
}

const PUBLIC: &str = "host.sock";

#[cfg(test)]
thread_local! {
    static ROTATE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[test]
fn disappearing_pair_before_connect_is_retryable() {
    let temp = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let dir = temp.path();
    let name = "a".repeat(32);
    let private = dir.join(format!(".host-{name}.sock"));
    let _listener = UnixListener::bind(&private).unwrap();
    fs::hard_link(&private, dir.join(PUBLIC)).unwrap();
    let key = socket_key(&private).unwrap().unwrap();
    let lock = private_file(&dir.join("host.lock")).unwrap();
    Endpoint {
        private: private.clone(),
        key,
    }
    .record(&lock, &name)
    .unwrap();
    ROTATE.set(Some(private));
    assert_eq!(published(dir, &lock).unwrap_err().code, "host_offline");
}

fn socket_key(path: &Path) -> Result<Option<(u64, u64)>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == geteuid().as_raw() => {
            #[cfg(test)]
            if let Some(private) = ROTATE.take() {
                fs::remove_file(path).unwrap();
                fs::remove_file(private).unwrap();
            }
            Ok(Some((meta.dev(), meta.ino())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(fault("access_denied")),
    }
}

// The writer records its private socket name before publishing a hard link.
// An unexpected replacement is never connected to or unlinked.
type SocketKey = (u64, u64);
struct Endpoint {
    private: PathBuf,
    key: SocketKey,
}

impl Endpoint {
    fn recorded(lock: &File) -> Result<Option<Self>> {
        use std::os::unix::fs::FileExt;
        let mut data = [0; 48];
        let len = lock.metadata().map_err(denied)?.len();
        if len == 0 {
            return Ok(None);
        }
        if len != data.len() as u64
            || lock.read_at(&mut data, 0).map_err(denied)? != data.len()
            || !data[..32].iter().all(u8::is_ascii_hexdigit)
            || data[40..].iter().all(|&b| b == 0)
        {
            return Err(denied(()));
        }
        let name = std::str::from_utf8(&data[..32]).map_err(denied)?;
        let mut dev = u64::from_be_bytes(data[32..40].try_into().map_err(denied)?);
        let ino = u64::from_be_bytes(data[40..48].try_into().map_err(denied)?);
        let private = PathBuf::from(format!(".host-{name}.sock"));
        let current = lock.metadata().map_err(denied)?.dev();
        // Remounts can renumber devices. Require both socket links on the
        // record's current filesystem with the original inode before adopting.
        if current != dev
            && socket_key(&private)? == Some((current, ino))
            && socket_key(Path::new(PUBLIC))? == Some((current, ino))
        {
            dev = current;
        }
        Ok(Some(Self {
            private,
            key: (dev, ino),
        }))
    }

    fn check(&self, path: &Path) -> Result<bool> {
        match socket_key(path)? {
            None => Ok(false),
            Some(key) if key == self.key => Ok(true),
            _ => Err(fault("access_denied")),
        }
    }

    fn clear_stale(lock: &File) -> Result<()> {
        let public = Path::new(PUBLIC);
        let Some(old) = Self::recorded(lock)? else {
            return if socket_key(public)?.is_none() {
                Ok(())
            } else {
                Err(denied(()))
            };
        };
        let linked = old.check(public)?;
        let anchored = old.check(&old.private)?;
        if linked {
            fs::remove_file(public).map_err(denied)?;
        }
        if anchored {
            fs::remove_file(old.private).map_err(denied)?;
        }
        Ok(())
    }

    fn record(&self, lock: &File, instance: &str) -> Result<()> {
        use std::os::unix::fs::FileExt;
        Self::recorded(lock)?;
        let mut data = [0; 48];
        data[..32].copy_from_slice(instance.as_bytes());
        data[32..40].copy_from_slice(&self.key.0.to_be_bytes());
        data[40..].copy_from_slice(&self.key.1.to_be_bytes());
        lock.write_all_at(&data, 0).map_err(denied)?;
        lock.sync_all().map_err(denied)
    }

    fn bind(host: &Host, mode: Mode) -> Result<(UnixListener, Self)> {
        let private = PathBuf::from(format!(".host-{}.sock", host.instance));
        let listener = UnixListener::bind(&private).map_err(denied)?;
        let key = socket_key(&private)?.ok_or_else(|| denied(()))?;
        let endpoint = Self { private, key };
        if let Err(error) = endpoint.publish(host, mode) {
            if matches!(endpoint.check(&endpoint.private), Ok(true)) {
                let _ = fs::remove_file(&endpoint.private);
            }
            return Err(error);
        }
        Ok((listener, endpoint))
    }

    fn new_record(&self, host: &Host, mode: Mode) -> Result<tempfile::NamedTempFile> {
        let tmp = tempfile::NamedTempFile::new_in(short_path(&host.directory)?).map_err(denied)?;
        // Mark only the lifetime of this personal listener. The record format
        // and the exclusive directory lock used by all writers stay unchanged.
        // Acquire before publishing, including when replacing a lost record.
        if mode == Mode::Personal {
            tmp.as_file().try_lock().map_err(denied)?;
        }
        self.record(tmp.as_file(), &host.instance)?;
        Ok(tmp)
    }

    fn publish(&self, host: &Host, mode: Mode) -> Result<()> {
        let mut record = host.lock.lock().map_err(denied)?;
        let tmp = self.new_record(host, mode)?;
        Self::recorded(&record)?;
        let pinned = record.metadata().map_err(denied)?;
        let live = fs::symlink_metadata("host.lock").map_err(denied)?;
        if (pinned.dev(), pinned.ino()) != (live.dev(), live.ino()) || live.nlink() != 1 {
            return Err(denied(()));
        }
        *record = tmp.persist("host.lock").map_err(denied)?;
        host.directory.sync_all().map_err(denied)?;
        fs::hard_link(&self.private, PUBLIC).map_err(denied)
    }
    fn repair(&self) -> Result<bool> {
        let public = Path::new(PUBLIC);
        let (src, dest) = match (self.check(public)?, self.check(&self.private)?) {
            (true, true) => return Ok(true),
            (false, false) => return Ok(false),
            (true, false) => (public, self.private.as_path()),
            (false, true) => (self.private.as_path(), public),
        };
        fs::hard_link(src, dest).map_err(denied)?;
        Ok(true)
    }
}

fn published(state: &Path, lock: &File) -> Result<(PathBuf, SocketKey)> {
    let record_file = lock.metadata().map_err(denied)?;
    let active = state
        .join("host.lock")
        .symlink_metadata()
        .map_err(|_| fault("host_offline"))?;
    if (active.dev(), active.ino()) != (record_file.dev(), record_file.ino()) {
        return Err(fault("host_offline"));
    }
    let public = state.join(PUBLIC);
    let key = socket_key(&public)?.ok_or_else(|| fault("host_offline"))?;
    let record = Endpoint::recorded(lock)?.ok_or_else(|| denied(()))?;
    let private = state.join(record.private);
    let anchor = socket_key(&private)?;
    // The lock holder removes the old public link first during rotation.
    // A gap or a new identity is retryable only before any bytes were sent.
    if socket_key(&public)? != Some(key) || anchor.is_none() {
        return Err(fault("host_offline"));
    }
    if record.key != key || anchor != Some(key) {
        return Err(denied(()));
    }
    Ok((private, key))
}

pub(crate) fn check_endpoint(state: &Path) -> Result<()> {
    socket_key(&state.join(PUBLIC)).map(|_| ())
}

fn authorize(peer: u32) -> Result<()> {
    if peer != geteuid().as_raw() {
        return Err(fault("access_denied"));
    }
    Ok(())
}

/// The engine peer is also bound to the process recorded at launch.
/// UID and the signed challenge are independently required.
#[cfg(target_os = "linux")]
pub(crate) fn engine_pid(stream: &UnixStream) -> Result<u32> {
    let peer = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(denied)?;
    peer.pid().try_into().map_err(denied)
}

#[cfg(target_os = "macos")]
pub(crate) fn engine_pid(stream: &UnixStream) -> Result<u32> {
    use nix::libc::{self, pid_t, socklen_t};
    use std::os::fd::AsRawFd;
    let mut pid: pid_t = 0;
    let size = std::mem::size_of_val(&pid) as socklen_t;
    let mut len = size;
    // SAFETY: the socket remains borrowed and the output buffer is exactly one pid_t.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            std::ptr::addr_of_mut!(pid).cast(),
            &mut len,
        )
    };
    if rc != 0 || len != size || pid <= 0 {
        return Err(fault("access_denied"));
    }
    Ok(pid as u32)
}

pub(crate) fn verify(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "macos")]
    let uid = nix::unistd::getpeereid(stream).map_err(denied)?.0.as_raw();
    #[cfg(target_os = "linux")]
    let uid = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(denied)?
        .uid();
    authorize(uid)?;
    let timeout = Some(Duration::from_secs(3));
    stream.set_read_timeout(timeout).map_err(denied)?;
    stream.set_write_timeout(timeout).map_err(denied)
}

fn io_failure(_: std::io::Error) -> waing_bots_wire::Fault {
    fault("transport_error")
}

fn transfer(input: &mut impl Read, output: &mut impl Write) -> Result<()> {
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix).map_err(io_failure)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len > MAX_BODY {
        return Err(fault("frame_too_large"));
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).map_err(io_failure)?;
    output.write_all(&prefix).map_err(io_failure)?;
    output.write_all(&bytes).map_err(io_failure)
}

#[cfg(test)]
thread_local! {
    static BEFORE_CONNECT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

fn connect(state: &Path, lock: &File) -> Result<UnixStream> {
    let endpoint = published(state, lock)?;
    #[cfg(test)]
    if let Some(f) = BEFORE_CONNECT.take() {
        f();
    }
    let stream = UnixStream::connect(&endpoint.0).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            fault("host_offline")
        }
        _ => denied(e),
    })?;
    verify(&stream)?;
    if published(state, lock)? != endpoint {
        return Err(fault("host_offline"));
    }
    Ok(stream)
}

/// A one-shot helper lets even long directory names use a relative socket path.
pub fn exchange(root: &Path) -> Result<()> {
    exchange_bound(root, None)
}

pub fn exchange_roster(root: &Path, roster: &str) -> Result<()> {
    exchange_checked(root, Exchange::Roster(roster), false)
}

// The bootstrap contains credentials. Only the verified roster-bound exchange
// can forward it. It is never part of the journalled JSON request.
pub fn exchange_provider(root: &Path, roster: &str) -> Result<()> {
    exchange_checked(root, Exchange::Provider(roster), false)
}

pub fn exchange_bound(root: &Path, expected: Option<&str>) -> Result<()> {
    exchange_checked(root, Exchange::Instance(expected), false)
}

pub enum Exchange<'a> {
    Instance(Option<&'a str>),
    Roster(&'a str),
    Provider(&'a str),
}

/// Standard clients must start their usual services after a personal host drains.
pub fn exchange_standard(root: &Path, binding: Exchange<'_>) -> Result<()> {
    exchange_checked(root, binding, true)
}

fn exchange_checked(root: &Path, binding: Exchange<'_>, standard: bool) -> Result<()> {
    let (expected, roster, provider) = match binding {
        Exchange::Instance(id) => (id, None, false),
        Exchange::Roster(id) => (None, Some(id), false),
        Exchange::Provider(id) => (None, Some(id), true),
    };
    if !root.join("bots").try_exists().map_err(denied)? {
        return Err(fault(if roster.is_some() || expected.is_some() {
            "stale_revision"
        } else {
            "host_offline"
        }));
    }
    let state = state_dir(root, false)?;
    check_endpoint(&state)?;
    std::env::set_current_dir(&state).map_err(denied)?;
    if let Some(id) = roster {
        crate::store::check_roster(Path::new("."), id)?;
    }
    if socket_key(Path::new(PUBLIC))?.is_none() {
        return Err(fault("host_offline"));
    }
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open("host.lock")
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                fault("host_offline")
            } else {
                denied(e)
            }
        })?;
    if standard {
        // A connection would reset the personal host's idle timer. Wait on
        // its pinned record before connecting or reading a provider bootstrap.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match lock.try_lock_shared() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(fs::TryLockError::WouldBlock) => return Err(fault("personal_host_active")),
                Err(fs::TryLockError::Error(e)) => return Err(denied(e)),
            }
        }
    }
    let mut stream = connect(Path::new("."), &lock)?;
    if let Some(instance) = expected {
        let endpoint = published(Path::new("."), &lock)?;
        if endpoint.0.file_name() != Some(std::ffi::OsStr::new(&format!(".host-{instance}.sock"))) {
            return Err(fault("stale_revision"));
        }
    }
    if let Some(id) = roster {
        crate::store::check_roster(Path::new("."), id)?;
    }
    // Confirm the peer is serving this exact profile before handing it the
    // caller's frame, even when the other socket belongs to the same UID.
    let profile = crate::store::profile_id(Path::new("."))?;
    let directory = File::open(".").map_err(denied)?;
    stream
        .write_all(&profile_header(&directory, &profile)?)
        .map_err(io_failure)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(io_failure)?;
    let mut answer = [0];
    stream.read_exact(&mut answer).map_err(io_failure)?;
    if answer != [1] {
        return Err(fault("stale_revision"));
    }
    let mut input = std::io::stdin().lock();
    if provider {
        let client = OpenAi::receive(&mut input).map_err(io_failure)?;
        stream.write_all(b"BOP1").map_err(io_failure)?;
        client.bootstrap(&mut stream).map_err(io_failure)?;
    }
    transfer(&mut input, &mut stream)?;
    // The response includes execution time, including SQLite's busy timeout.
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(io_failure)?;
    transfer(&mut stream, &mut std::io::stdout().lock())
}

pub(crate) struct DeadlineStream<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        // Darwin can reject SO_RCVTIMEO after a peer closes with data
        // still buffered. This reader owns the stream, so readiness is stable.
        use nix::poll::{PollFd, PollFlags, poll};
        use std::os::fd::AsFd;
        let mut fds = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
        let millis = u16::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(u16::MAX);
        if poll(&mut fds, millis)? == 0 {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.read(buf)
    }
}

impl<'a> DeadlineStream<'a> {
    pub(crate) fn limit(&mut self, deadline: Instant) {
        self.deadline = self.deadline.min(deadline);
    }
    pub(crate) fn exchange(stream: &'a mut UnixStream) -> Self {
        Self {
            stream,
            deadline: Instant::now() + Duration::from_secs(3),
        }
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn profile_header(directory: &File, roster: &[u8]) -> Result<[u8; 52]> {
    let stat = directory.metadata().map_err(denied)?;
    let mut header = [0; 52];
    header[..4].copy_from_slice(b"TRV1");
    header[4..12].copy_from_slice(&stat.dev().to_be_bytes());
    header[12..20].copy_from_slice(&stat.ino().to_be_bytes());
    header[20..].copy_from_slice(roster);
    Ok(header)
}

pub(crate) fn owner(bot: &str) -> Actor {
    Actor {
        bot: bot.into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    }
}

fn panel(
    host: &Host,
    q: &Value,
    client: Option<OpenAi>,
    telegram: &telegram::State,
) -> Result<Value> {
    use crate::{session_adapter::EXECUTOR, turns::Audience};
    let invalid = || fault("invalid_request");
    let field = |k: &str| q[k].as_str().ok_or_else(invalid);
    let action = field("panel")?;
    if field("roster")? != host.roster_id {
        return Err(fault("stale_revision"));
    }
    if matches!(action, "namedHome" | "namedSend" | "namedResume") {
        return chats::named(host, q, client);
    }
    if action == "orchestration" {
        if client.is_some() || q.as_object().is_none_or(|m| m.len()!=5) {
            return Err(invalid());
        }
        let req = waing_bots_wire::orchestration::Request::parse(&q["request"])?;
        let bot = field("bot")?;
        let session = host.chats(bot, Audience::Owner).list(false)?.into_iter()
            .find(|c| c.home && c.visible && !c.retired && !c.background)
            .ok_or_else(|| fault("chat_missing"))?;
        let data = host.owner_orchestration(bot, &session.id, field("op")?, &req)?;
        return Ok(json!({"panel":action,"data":data}));
    }
    if action == "room-run" {
        return rooms::runner::run(host,q,client.ok_or_else(||fault("provider_required"))?);
    }
    if action == "schedule-run" {
        return schedules::execute(host,q,client.ok_or_else(||fault("provider_required"))?);
    }
    if action == "memory-run" {
        return crate::memory::manual::handle(host,q,client.ok_or_else(||fault("provider_required"))?);
    }
    if action == "deliver" {
        let tools = q.get("mail_tools").is_some();
        if q.as_object().is_none_or(|m| m.len()!=5+usize::from(tools))
            || (tools && q["mail_tools"] != true) {
            return Err(invalid());
        }
        let client = client.ok_or_else(|| fault("provider_required"))?;
        let data = if tools {
            host.deliver_mail_with_tools(field("bot")?,field("session")?,field("message_id")?,client)?
        } else {
            host.deliver_mail(field("bot")?,field("session")?,field("message_id")?,Some(client))?
        };
        return Ok(json!({"panel":action,"data":data}));
    }
    if matches!(action, "sharing" | "google" | "github" | "linear" | "webhooks" | "devices" | "tools" | "composio" | "identity" | "discord" | "slack" | "lark" | "chats" | "rooms" | "telegram" | "items" | "work" | "memory" | "schedules") {
        let workspace = action == "google" && cfg!(feature = "google") && q["workspace"] == true;
        if client.is_some() || q.as_object().is_none_or(|m| m.len() != if workspace { 5 } else { 4 })
            || !q["request"].is_object() || !q["bot"].is_string()
        {
            return Err(invalid());
        }
        return match action {
            "sharing" => sharing::handle(host, q),
            "identity" => identity::handle(host, q),
            "rooms" => rooms::handle(host, q),
            "telegram" => telegram_setup::handle(host, q, telegram),
            "lark" => lark::handle(host, q),
            "slack" => slack::handle(host, q),
            "discord" => discord::handle(host, q),
            "github" | "linear" => trackers::handle(host,q),
            "google" => google::handle(host, q),
            "webhooks" => webhooks::handle(host, q),
            "devices" => devices::handle(host, q),
            "tools" => tools::handle(host, q),
            "composio" => composio::handle(host, q),
            "items" => owner_items::handle(host, q),
            "work" => work::handle(host, q),
            "memory" => crate::memory::panel::handle(host, q),
            "schedules" => schedules::handle(host, q),
            _ => chats::handle(host, q),
        };
    }
    if action == "sidebar" {
        if client.is_some() || q.as_object().is_none_or(|m| m.len() != 4)
            || !q["revision"].is_u64() || !q["view"].is_object()
        {
            return Err(invalid());
        }
        return Ok(json!({"panel":action,"data":host.owner_sidebar(q)?}));
    }
    let bot = field("bot")?;
    let keys: &[&str] = match action {
        "status" | "detail" | "activity" | "home" | "side" => &[],
        "newItem" => &["session", "op", "text"],
        "closedItems" | "snoozedItems" => &["before"],
        "itemTargets" => &[],
        "itemView" => &["item"],
        "itemEdit" => &["item", "stamp", "change", "value"],
        "avatar" | "outfit" => &["text"],
        "reset" => &["session"],
        "adopt" => &["session", "next"],
        "send" => &["session", "op", "text"],
        "resume" | "kickoff" => &["session", "op"],
        _ => return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.len() != 3 + keys.len()
        || keys.iter().any(|k| !q[*k].is_string())
    {
        return Err(invalid());
    }
    let actor = owner(bot);
    let status = host.bot_status(&actor)?;
    let mut summary = json!({"enabled":status.enabled,"paused":status.paused,"revision":status.revision,"unfinished":status.unfinished});
    if !matches!(action, "status" | "detail" | "activity") {
        host.check_bot_start(bot)?
    }
    let chats = host.chats(bot, Audience::Owner);
    let data = match action {
        "status" => summary,
        "activity"=>activity(host,bot,telegram)?,
        "newItem"=>crate::items::panel::create(host,bot,field("session")?,field("op")?,field("text")?)?,
        "closedItems"|"snoozedItems"=>crate::items::panel::page(host,bot,action=="closedItems",field("before")?)?,
        "itemTargets"=>crate::items::panel::targets(host,bot)?,
        "itemView"=>crate::items::panel::show(host,bot,field("item")?)?,
        "itemEdit"=>crate::items::panel::edit(host,bot,field("item")?,field("stamp")?,field("change")?,field("value")?)?,
        "home"=>json!({"id":chats.home(EXECUTOR)?.id}),
        "side"=>json!({"id":chats.side(EXECUTOR,EXECUTOR,&[],false)?.id}),
        "reset"=>json!({"id":chats.reset(field("session")?,EXECUTOR,None,false)?.id}),
        "adopt"=>json!({"id":chats.adopt(field("session")?,field("next")?,EXECUTOR,false)?.id}),
        "avatar"|"outfit"=>host.with_recovery(&format!("picture:{bot}"),||{
            let p=host.picture(bot)?;
            let text=Some(field("text")?.trim()).filter(|t|!t.is_empty());
            let (avatar,outfit)=if action=="avatar"{(text,p.outfit.as_deref())}else{(p.avatar.as_deref(),text)};
            let saved=host.set_picture(bot,avatar,outfit,p.color.as_deref(),None)?;
            Ok(json!({"avatar":saved.avatar.unwrap_or_default(),"outfit":saved.outfit.unwrap_or_default()}))
        })?,
        "send" | "resume" | "kickoff" => {
            let client=if action=="kickoff"{client}else{client.or_else(test_client)}
                .ok_or_else(||fault("provider_required"))?;
            let text=if action=="send"{Some(field("text")?)}else{None};
            chat::send(host,&actor,field("session")?,field("op")?,text,action=="kickoff",client.with_max_retries(0))?
        }
        "detail"=> {
            let p=host.picture(bot)?;
            summary["avatar"]=json!(p.avatar.unwrap_or_default());
            summary["outfit"]=json!(p.outfit.unwrap_or_default());
            summary["agent"]=json!(host.bot_launch(bot)?.agent);
            let active=status.enabled && !status.paused;
            // Bind every field to an actual root before showing the snapshot.
            // Resolving Home at submission would follow a replacement blindly.
            if active && !chats.list(false)?.iter().any(|r| r.home && r.visible) {
                chats.home(EXECUTOR)?;
            }
            let client=client.or_else(test_client);
            let mut rows=vec![];
            for root in chats.list(false)?.into_iter().filter(|c|!c.retired && !c.background && c.visible).take(50) {
                let mut messages=chats.messages(&root.id)?;
                let mut resume=None;
                if active && messages.iter().any(|m|matches!(m.state.as_str(),"claimed"|"queued"))
                   && let Ok(unsent)=chat::refresh(host,&actor,&root.id,client.clone()) {
                    resume=unsent;
                    messages=chats.messages(&root.id)?;
                }
                let mut row=json!({"id":root.id,"home":root.home,"title":visible_text(&root.title),"unread":root.unread,"history":history(&messages)});
                if let Some(op)=resume {row["resume"]=json!(op)}
                rows.push(row);
            }
            summary["chats"]=json!(rows);
            summary["unfinished"]=json!(host.bot_status(&actor)?.unfinished);
            summary
        }
        _ => return Err(invalid()),
    };
    Ok(json!({"panel":action,"data":data}))
}

// The production app starts the host with a cleared environment. Only a
// separately launched fixture host has a loopback provider by default.
fn test_client() -> Option<OpenAi> {
    OpenAi::loopback(
        "gpt-5.4",
        std::env::var("WAING_TEST_LOOPBACK_PORT")
            .ok()?
            .parse()
            .ok()?,
    )
    .ok()
}

pub(crate) fn visible_text(text: &str) -> String {
    if crate::groups::secret_like(text) {
        return "[redacted]".into();
    }
    text.chars().take(1200).collect()
}

// Leave room for titles, JSON escaping and the rest of the roster fields.
// Keep the newest complete pairs instead of breaking every control on overflow.
pub(crate) fn history(messages: &[crate::chats::Message]) -> String {
    let mut history = Vec::new();
    let mut remaining = MAX_BODY / 80;
    for m in messages.iter().rev().take(20) {
        let text = m.body["text"].as_str().unwrap_or_default();
        let answer = match m.state.as_str() {
            "terminal" => m
                .result
                .as_deref()
                .and_then(|v| chat::reply(v).ok())
                .unwrap_or_else(|| "Interrupted".into()),
            "refused" => "Refused".into(),
            "queued" => "Queued".into(),
            _ => "Unconfirmed".into(),
        };
        let pair = if m.state == "status" && m.body["kind"] == "status" {
            visible_text(text)
        } else {
            format!("You · {}\nBot · {}", visible_text(text), visible_text(&answer))
        };
        let size = json!(pair).to_string().len();
        if size > remaining {
            break;
        }
        remaining -= size;
        history.push(pair);
    }
    if history.len() < messages.len() {
        history.push("Earlier messages omitted".into())
    }
    history.reverse();
    history.join("\n")
}

fn activity(host: &Host, bot: &str, telegram: &telegram::State) -> Result<Value> {
    use crate::{groups::db, turns::Audience};
    let mut data = telegram.activity(host, bot)?;
    // The domain APIs look up known IDs. Discover only this bot's room,
    // reservation and history keys before asking those APIs for their state.
    let (rooms,mut work,records)=host.lifecycle(|t|{
        crate::chats::owner_home(t, bot)?;
        // A bot also owns each teammate's private chats. A room linked to such
        // a chat cannot supply item, worker or schedule rows to the owner view.
        let scope = "WITH owned AS (
            SELECT r.id, r.rowid AS position FROM rooms r LEFT JOIN bot_chats c ON c.id=r.id
            WHERE r.bot=?1 AND (c.id IS NULL OR (c.bot=?1 AND c.viewer='owner' AND NOT c.background))
        )";
        let mut keys=t.prepare(&format!("{scope} SELECT id FROM owned ORDER BY position DESC LIMIT 50")).map_err(db)?;
        let rooms=keys.query_map([bot],|r|r.get::<_,String>(0)).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        let mut keys=t.prepare(&format!("{scope} SELECT i.title,w.gen,w.report IS NOT NULL FROM work w JOIN work_items i ON i.id=w.item JOIN owned r ON r.id=i.room ORDER BY w.id DESC LIMIT 50")).map_err(db)?;
        let work=keys.query_map([bot],|r|{
            let state=if r.get::<_,bool>(2)?{"reported"}else{"reserved"};
            Ok(json!({"title":visible_text(&r.get::<_,String>(0)?),"generation":r.get::<_,i64>(1)?,"state":state}))
        }).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        let mut keys=t.prepare(&format!("{scope} SELECT h.id,h.rule FROM histories h JOIN owned r ON r.id=h.room ORDER BY h.latest DESC,h.id DESC LIMIT 50")).map_err(db)?;
        let records=keys.query_map([bot],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?))).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        Ok((rooms,work,records))
    })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(denied)?
        .as_millis() as i64;
    let mut items = vec![];
    let mut groups = Vec::new();
    for room in rooms {
        let pending = host.pending(&room, &Audience::Owner)?;
        groups.push(json!({"name":visible_text(&room),"pending":pending.len()}));
        if items.len() >= 50 {
            continue;
        }
        for id in host
            .inbox_at(&room, &Audience::Owner, now)?
            .into_iter()
            .take(50 - items.len())
        {
            let title:String=host.connection()?.query_row("SELECT i.title FROM work_items i JOIN rooms r ON r.id=i.room WHERE i.id=? AND r.bot=?",rusqlite::params![id,bot],|r|r.get(0)).map_err(db)?;
            let (rev, status, _) = host.item(&id)?;
            items.push(json!({"id":id,"title":visible_text(&title),"status":format!("{status:?}"),"revision":rev,"unread":host.unread(&id,&Audience::Owner)?}));
        }
    }
    for root in host
        .chats(bot, Audience::Owner)
        .list(false)?
        .into_iter()
        .filter(|c| c.visible && !c.background && !c.retired)
        .take(50)
    {
        for w in host
            .address_work(bot, "chat", &root.id)?
            .into_iter()
            .take(50 - work.len())
        {
            work.push(json!({"title":if root.home{"Home"}else{"Side chat"},"state":if w.current{"current"}else{"linked"},"generation":w.at.generation}));
        }
    }
    let mut history = vec![];
    for (id, rule) in records {
        let (count, _, canceled) = host.history(id)?;
        let (state, _) = host.dispatch_result(id)?;
        history.push(json!({"rule":visible_text(&rule),"status":if canceled{"cancelled"}else{&state},"events":count}));
        if let Some(reply) = host.scheduled_reply(id)? {
            data["replies"]
                .as_array_mut()
                .ok_or_else(|| fault("storage_error"))?
                .push(telegram::reply_row(reply));
        }
    }
    let (rev, memory) = host.memory(bot, &Audience::Owner)?;
    let changes: Vec<_> = host
        .memory_history(bot, &Audience::Owner, now)?
        .into_iter()
        .take(20)
        .map(|r| json!({"by":r.by,"added":r.added.len(),"removed":r.removed.len()}))
        .collect();
    data["rooms"] = json!(groups);
    data["memory"] = json!({"revision":rev,"text":visible_text(&memory),"changes":changes});
    data["items"] = json!(items);
    data["work"] = json!(work);
    data["history"] = json!(history);
    Ok(data)
}

#[cfg(test)]
fn handle(host: &Host, stream: &mut UnixStream) -> Result<Value> {
    handle_inner(&Arc::new(host.clone()), stream, &telegram::State::default(), None, None)
}

fn handle_inner(host: &Arc<Host>, stream: &mut UnixStream, telegram: &telegram::State,
    managed: Option<&service::Control>, activity: Option<&std::sync::Mutex<Instant>>) -> Result<Value> {
    let mut reader = DeadlineStream {
        stream,
        deadline: Instant::now() + Duration::from_secs(3),
    };
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix).map_err(io_failure)?;
    if &prefix == b"SVC1" {
        return managed.ok_or_else(|| fault("foreground_active"))?.handle(host, &mut reader);
    }
    // Owner requests cannot be served by a foreground host. They are
    // discovery probes from its perspective, even in a non-Google build.
    if &prefix == b"GOW1" && managed.is_none() {
        return Err(fault("foreground_active"));
    }
    if let Some(last) = activity {
        *last.lock().map_err(|_| fault("host_busy"))? = Instant::now();
    }
    if managed.is_some_and(service::Control::draining) { return Err(fault("host_busy")); }
    #[cfg(feature="google")]
    if &prefix == b"GOW1" {
        return managed.ok_or_else(||fault("foreground_active"))?.google(host,&mut reader);
    }
    let request = if &prefix == b"TRV1" {
        let mut binding = [0; 48];
        reader.read_exact(&mut binding).map_err(io_failure)?;
        let expected = profile_header(&host.directory, host.roster_id.as_bytes())?;
        let matched = binding == expected[4..];
        reader
            .stream
            .write_all(&[u8::from(matched)])
            .map_err(io_failure)?;
        if !matched {
            return Err(fault("stale_revision"));
        }
        // Panel requests are only accepted after the profile handshake.
        // Re-encoding rejects duplicate keys and noncanonical envelopes.
        let mut frame = Vec::new();
        reader.read_exact(&mut prefix).map_err(io_failure)?;
        let client = if &prefix == b"BOP1" {
            let client = OpenAi::receive(&mut reader).map_err(io_failure)?;
            reader.read_exact(&mut prefix).map_err(io_failure)?;
            Some(client.with_max_retries(0))
        } else {
            None
        };
        transfer(&mut prefix.as_slice().chain(&mut reader), &mut frame)?;
        if let Ok(q) = serde_json::from_slice::<Value>(&frame[4..])
            && q.get("panel").is_some()
        {
            if waing_bots_wire::canonical(&q).as_bytes() != &frame[4..] {
                return Err(fault("invalid_request"));
            }
            if matches!(q["panel"].as_str(), Some("schedule-approve" | "schedule-revoke")) {
                return managed.ok_or_else(|| fault("admission_refused"))?.schedule(host, &q, client);
            }
            if q["panel"] == "handoff-approve" {
                return managed.ok_or_else(|| fault("admission_refused"))?.handoff(
                    host, &q, client.ok_or_else(|| fault("provider_required"))?);
            }
            return panel(host, &q, client, telegram);
        }
        waing_bots_wire::decode(&frame)?
    } else {
        read_frame(&mut prefix.as_slice().chain(reader))?
    };
    let actor = owner(request.target());
    let cmd = Command { actor, request };
    match host.execute_owner_command(cmd) {
        Ok((receipt, view)) => Ok(json!({"receipt":receipt,"view":view})),
        Err(e) if e.committed => Ok(json!({"error": e.code, "committed": true})),
        Err(e) => Err(e),
    }
}

/// Enter the private directory once, before starting any connection threads.
pub fn serve(root: &Path) -> Result<()> {
    listen(root, Mode::Standalone)
}

/// An app-managed host exits once the last app and all accepted requests leave.
/// A standalone service keeps its original lifetime.
pub fn serve_app(root: &Path) -> Result<()> {
    listen(root, Mode::App)
}

/// Same lifetime as the managed app, without starting any connector.
pub fn serve_personal(root: &Path) -> Result<()> {
    listen(root, Mode::Personal)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Standalone,
    Managed,
    App,
    Personal,
}

/// The trusted process owns per-rule consent. Nothing supplied through a
/// panel or timer can create a provider or select an executable.
pub trait ScheduleAuthority: Send+Sync {
    fn grants(&self) -> usize { 0 }
    #[cfg(feature="google")]
    fn poll_sources(&self,_host:&Host,_now_seconds:i64) {}
    #[cfg(feature="google")]
    fn schedule_sources(&self,_host:&Host,_tick:Option<i64>)->bool {false}
    fn approved(&self,host:&Host,run:i64)
        -> Option<(crate::schedules::ScheduleConsent,crate::schedules::ScheduleRuntime)>;
    fn settled(&self,run:i64,result:Result<Value>);

    /// Return at most one due and separately approved memory action per
    /// minute. A schedule grant never authorizes background memory.
    fn approved_memory(&self,_host:&Host,_now_ms:i64)
        -> Option<(crate::memory::background::Consent,crate::memory::background::Runtime)> { None }
    fn memory_settled(&self,_operation:&str,_result:Result<Value>) {}
}

/// Use the same profile lock and endpoint as the standalone owner. The
/// process may install private sessions after recovery, before publication.
pub fn serve_embedded(root:&Path,authority:Option<Arc<dyn ScheduleAuthority>>,
    initialize:impl FnOnce(&Host)->Result<()>) -> Result<()> {
    listen_with(root,Mode::Standalone,authority,initialize)
}

fn listen(root: &Path, mode: Mode) -> Result<()> {
    listen_with(root,mode,None,|_| Ok(()))
}

fn listen_with(root:&Path, mode:Mode, authority:Option<Arc<dyn ScheduleAuthority>>,
    initialize:impl FnOnce(&Host)->Result<()>) -> Result<()> {
    let profile = std::path::absolute(root).map_err(denied)?;
    let host = crate::store::open(root, true)?;
    // A bot an interrupted import or confirmation half made goes before anyone can use it.
    host.finish_interrupted_imports(&crate::turns::Audience::Owner)?;
    initialize(&host)?;
    // A standard UI can outlive its host. Only clients of the same mode
    // keep a replacement alive. The directory lock still guards all writes.
    let lease = match mode {
        Mode::Standalone | Mode::Managed => None,
        Mode::App => Some(private_file(Path::new("apps.lock"))?),
        Mode::Personal => Some(private_file(Path::new("personal-apps.lock"))?),
    };
    // Wake a leased listener after a handler drops its host reference.
    // Otherwise another passive frame can arrive before an idle poll
    // times out, even when the two handlers never overlap.
    let completion = if lease.is_some() {
        let (reader, writer) = UnixStream::pair().map_err(io_failure)?;
        reader.set_nonblocking(true).map_err(io_failure)?;
        writer.set_nonblocking(true).map_err(io_failure)?;
        Some((reader, Arc::new(writer)))
    } else {
        None
    };
    let last = Arc::new(std::sync::Mutex::new(Instant::now()));
    use nix::poll::{PollFd, PollFlags, poll};
    use std::os::fd::AsFd;
    Endpoint::clear_stale(&*host.lock.lock().map_err(denied)?)?;
    let (mut listener, mut endpoint) = Endpoint::bind(&host, mode)?;
    let telegram = if mode == Mode::App {
        telegram::start(&host, &profile)
    } else {
        telegram::State::default()
    };
    let host = Arc::new(host);
    let managed = (mode == Mode::Managed).then(|| Arc::new(service::Control::new(authority.clone())));
    if managed.is_some() { service::record("ready"); }
    let mut draining = None;
    let mut schedule_clock = schedules::Clock::new(&host);
    if let Some(authority) = managed.as_ref().and_then(|control| control.authority()).or(authority) {
        schedule_clock.install(authority);
    }
    let mut swept = Instant::now();
    // One strong reference per in-flight frame plus this listener's own reference.
    const MAX_CLIENTS: usize = 16;
    loop {
        // The directory lock outlives the routing record. Republish only a
        // missing record, never overwrite a substituted file at the old name.
        if matches!(fs::symlink_metadata("host.lock"),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            let mut record = host.lock.lock().map_err(denied)?;
            let tmp = endpoint.new_record(&host, mode)?;
            *record = tmp.persist_noclobber("host.lock").map_err(denied)?;
            host.directory.sync_all().map_err(denied)?;
        }
        // Never overwrite a replacement link. Missing links can be recreated
        // from a verified survivor, or a fresh listener if both names vanished.
        if matches!(endpoint.repair(), Ok(false)) {
            (listener, endpoint) = Endpoint::bind(&host, mode)?;
        }
        if swept.elapsed()>=Duration::from_secs(1) {
            swept=Instant::now();
            if Arc::strong_count(&host)==1 {identity::transfer::sweep(&host,swept);}
            sharing::transfer::sweep(&host,swept);
            #[cfg(feature="google")]
            google::sweep_downloads(&host,swept);
            #[cfg(feature="google")]
            if let Some(control)=&managed {control.maintain_google(&host);}
        }
        if managed.as_deref().is_some_and(service::Control::draining) {
            let deadline = *draining.get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
            if Arc::strong_count(&host) == 1 {
                if let Err(error) = crate::supervisor::clear_stopped_endpoints(&host) {
                    service::record("recovery_required");
                    return Err(error);
                }
                Endpoint::clear_stale(&*host.lock.lock().map_err(denied)?)?;
                service::record("stopped");
                return Ok(());
            }
            if Instant::now() >= deadline {
                service::record("recovery_required");
                return Err(fault("recovery_required"));
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        schedule_clock.poll(&host);
        let mut events = vec![PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
        let mut timeout = 250u16;
        if let (Some(lease), Some((reader, _))) = (&lease, &completion) {
            events.push(PollFd::new(reader.as_fd(), PollFlags::POLLIN));
            // Sample references first so the final handler cannot update
            // activity and disappear between the timestamp and exit checks.
            let busy = Arc::strong_count(&host) != 1;
            let idle = last.lock().map_err(|_| fault("host_busy"))?.elapsed();
            let remaining = Duration::from_secs(2).saturating_sub(idle);
            if !remaining.is_zero() {
                timeout = remaining.as_millis().clamp(1, 250) as u16;
            } else if !busy && lease.try_lock().is_ok() {
                // Check the backlog under the exclusive application lease.
                timeout = 0;
            }
        }
        let ready = poll(&mut events, timeout);
        if timeout == 0 {
            if matches!(ready, Ok(0)) {
                return Ok(());
            }
            if let Some(lease) = &lease {
                lease.unlock().map_err(denied)?;
            }
        }
        match ready {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return Err(fault("transport_error")),
            Ok(_) => (),
        }
        if let Some((reader, _)) = &completion
            && events[1].revents().is_some_and(|flags| flags.contains(PollFlags::POLLIN))
        {
            let mut signals = [0; 256];
            match (&*reader).read(&mut signals) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_failure(e)),
                Ok(_) => (),
            }
        }
        // A completion alone is never a reason to block in accept().
        if !events[0].revents().is_some_and(|flags| flags.contains(PollFlags::POLLIN)) {
            continue;
        }
        // Leave pending connections in the bounded socket backlog until a
        // worker can read them. Dropping an accepted frame loses its outcome.
        if Arc::strong_count(&host) > MAX_CLIENTS {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let (mut stream, _) = listener.accept().map_err(io_failure)?;
        if verify(&stream).is_err() {
            continue;
        }
        let wake = completion.as_ref().map(|(_, writer)| Arc::clone(writer));
        let activity = Arc::clone(&last);
        let telegram = telegram.clone();
        let managed = managed.clone();
        let host = Arc::clone(&host);
        std::thread::Builder::new()
            .spawn(move || {
                let response = handle_inner(&host, &mut stream, &telegram, managed.as_deref(), Some(&activity))
                    .unwrap_or_else(|e| json!({"error":e.code}));
                let mut bytes = serde_json::to_vec(&response).expect("json value");
                if bytes.len() > MAX_BODY {
                    bytes = br#"{"error":"frame_too_large"}"#.to_vec();
                }
                if stream
                    .write_all(&(bytes.len() as u32).to_be_bytes())
                    .is_ok()
                {
                    let _ = stream.write_all(&bytes);
                }
                drop(host);
                if let Some(writer) = wake {
                    // Nonblocking. A full buffer already has a wake pending.
                    let _ = (&*writer).write_all(&[1]);
                }
            })
            .map_err(io_failure)?;
    }
}

#[test]
fn foreign_peer() {
    assert_eq!(
        authorize(geteuid().as_raw() ^ 1).unwrap_err().code,
        "access_denied"
    );
}

#[test]
fn slow_delete_does_not_block_unrelated_ipc() {
    use std::sync::mpsc;
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let call = |payload: Value| {
        let data = payload.to_string();
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        a.write_all(data.as_bytes()).unwrap();
        handle(&host, &mut b)
    };
    let first=call(json!({"action":"bots.create","name":"A","expected_revision":0,"operation_id":"a","target":"local","major":1})).unwrap();
    let (entered, waiting) = mpsc::channel();
    let (release, park) = mpsc::channel();
    let (send, reply) = mpsc::channel();
    std::thread::scope(|s| {
        let run = &call;
        let busy_id = first["view"]["bot"]["id"].clone();
        let deletion=s.spawn(move ||{
            crate::homes::AFTER_TREE.set(Some(Box::new(move||{
                entered.send(()).unwrap();
                park.recv_timeout(Duration::from_secs(8)).unwrap();
            })));
            run(json!({"action":"bots.delete","target":first["view"]["bot"]["id"],"delete_folder":true,"expected_revision":1,"major":1,"operation_id":"remove"}))
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        let (statuses, completed) = mpsc::channel();
        for i in 0..16 {
            let bot = busy_id.clone();
            let tx = statuses.clone();
            s.spawn(move || {
                let operation = if i % 2 == 0 { "remove".to_string() } else { format!("other-{i}") };
                let response = run(json!({"action":"bots.delete","target":bot,"delete_folder":true,"expected_revision":1,"major":1,"operation_id":operation}));
                let _ = tx.send(response);
            });
        }
        let busy = (0..16)
            .map(|_| completed.recv_timeout(Duration::from_secs(2)))
            .collect::<std::result::Result<Vec<_>, _>>();
        s.spawn(move ||{
            let list=run(json!({"action":"bots.list","target":"local","major":1,"operation_id":"read","expected_revision":0}));
            let other=run(json!({"action":"bots.create","name":"B","target":"local","major":1,"operation_id":"b","expected_revision":1}));
            send.send((list,other)).unwrap();
        });
        let result = reply.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        let (list, other) = result.expect("independent requests waited for recursive deletion");
        assert!(list.is_ok() && other.is_ok());
        for response in busy.expect("one slow bot exhausted the client pool") {
            assert_eq!(response.unwrap_err().code, "host_busy");
        }
        assert_eq!(deletion.join().unwrap().unwrap_err().code, "stale_revision");
    });
}

#[test]
fn swapped_socket_before_connect_never_receives_request() {
    let temp = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let dir = temp.path();
    let name = "a".repeat(32);
    let private = dir.join(format!(".host-{name}.sock"));
    let _listener = UnixListener::bind(&private).unwrap();
    fs::hard_link(&private, dir.join(PUBLIC)).unwrap();
    let key = socket_key(&private).unwrap().unwrap();
    let lock = private_file(&dir.join("host.lock")).unwrap();
    Endpoint {
        private: private.clone(),
        key,
    }
    .record(&lock, &name)
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    BEFORE_CONNECT.set(Some(Box::new(move || {
        fs::remove_file(&private).unwrap();
        tx.send(UnixListener::bind(private).unwrap()).unwrap();
    })));
    let result = connect(dir, &lock);
    let mut peer = rx.recv().unwrap().accept().unwrap().0;
    assert_eq!(result.unwrap_err().code, "access_denied");
    assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
}

#[test]
fn update_refuses_copy_of_home_across_commit_and_replay() {
    for committed in [false, true] {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let call = |payload: &Value| {
            let data = payload.to_string();
            let (mut a, mut b) = UnixStream::pair().unwrap();
            a.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
            a.write_all(data.as_bytes()).unwrap();
            handle(&host, &mut b)
        };
        let first = call(&json!({"action":"bots.create","name":"Original","expected_revision":0,"operation_id":"a","target":"local","major":1})).unwrap();
        let id = first["view"]["bot"]["id"].as_str().unwrap();
        let home = dir.path().join("bots/homes").join(id);
        let moved = dir.path().join("moved");
        let source = home.clone();
        let target = moved.clone();
        let marker = fs::read(home.join("bot.json")).unwrap();
        let swap: Box<dyn FnOnce()> = Box::new(move || {
            fs::rename(&source, &target).unwrap();
            fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
            fs::copy(target.join("bot.json"), source.join("bot.json")).unwrap();
        });
        if committed {
            crate::store::AFTER_COMMIT.set(Some(swap));
        } else {
            crate::homes::AFTER_PREPARATION.set(Some(swap));
        }
        let update = json!({"action":"bots.update","name":"New","target":id,"expected_revision":1,"operation_id":"b","major":1});
        let result = call(&update);
        assert_eq!(fs::read(home.join("bot.json")).unwrap(), marker);
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
        if committed {
            let failure = json!({"error":"home_conflict","committed":true});
            assert_eq!(result.unwrap(), failure);
            assert_eq!(call(&update).unwrap(), failure);
        } else {
            assert_eq!(result.unwrap_err().code, "home_conflict");
        }
        let count:i64=host.db.lock().unwrap().query_row("SELECT count(*) FROM home_changes WHERE id=?1 AND operation_id='b' AND change='update'",[id],|r|r.get(0)).unwrap();
        assert_eq!(count, i64::from(committed));
        fs::rename(&home, dir.path().join("copy")).unwrap();
        fs::rename(&moved, &home).unwrap();
        assert_eq!(call(&update).unwrap()["view"]["bot"]["name"], "New");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(home.join("bot.json")).unwrap()).unwrap()["name"],
            "New"
        );
    }
}

#[cfg(test)]
thread_local! { static FAIL_AGENT_SYNC: std::cell::Cell<bool> = const {std::cell::Cell::new(false)}; }

#[test]
fn host_requires_durable_state_directory_entry() {
    let root = crate::test_profile();
    FAIL_AGENT_SYNC.set(true);
    for _ in 0..2 {
        assert!(crate::open(root.path()).is_err());
    }
    FAIL_AGENT_SYNC.set(false);
    assert!(crate::open(root.path()).is_ok());
}

#[cfg(test)]
thread_local! {static FAIL_ANCESTOR:std::cell::RefCell<Option<PathBuf>>=const {std::cell::RefCell::new(None)};}

#[test]
fn nested_profile_requires_durable_ancestors() {
    for relative in ["", "profile", "profile/more"] {
        let root = crate::test_profile();
        let path = root.path().join("profile/more/agent");
        FAIL_ANCESTOR.set(Some(root.path().canonicalize().unwrap().join(relative)));
        let result = crate::open(&path);
        FAIL_ANCESTOR.set(None);
        assert!(matches!(result,Err(e) if e.code=="storage_error"));
        assert!(!path.join("bots/bots.sqlite3").exists());
        assert!(crate::open(&path).is_ok());
    }
}

#[test]
fn exchange_deadline_survives_progress() {
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let mut exchange = DeadlineStream {
        stream: &mut stream,
        deadline: Instant::now() + Duration::from_secs(3),
    };
    peer.write_all(b"ab").unwrap();
    exchange.read_exact(&mut [0]).unwrap();
    exchange.deadline = Instant::now();
    assert_eq!(
        exchange.read_exact(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    assert_eq!(
        exchange.write_all(b"c").unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
}

pub(crate) mod chat {
    use crate::{
        Host, RecoveryState, Result,
        chats::Chats,
        fault,
        supervisor::{Attempt, Supervisor, storage},
        identity::JobState,
        turns::{Audience, Card, Scope},
    };
    use waing_bots_wire::Actor;
    use rusqlite::params;
    use serde_json::{Value, json};
    use std::{
        process::Child,
        thread,
        time::{Duration, Instant},
    };
    use waing_host::openai::OpenAi;

    // Only a handle returned by this launch may be signalled and reaped.
    // A surviving runner from a previous host is authenticated by Supervisor.
    pub(super) struct Runner(pub(super) Child);
    impl Drop for Runner {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub(crate) fn runner() -> Result<std::path::PathBuf> {
        waing_bots_wire::native::sibling("waing-runner")
            .map_err(|_| fault("engine_unavailable"))
    }

    pub(super) fn connect(s: &Supervisor, a: &Attempt) -> Result<Option<Runner>> {
        match s.recover_detached(a, &runner()?) {
            Ok(child) => Ok(Some(Runner(child))),
            Err(e) if e.code == "session_busy" => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn owner_chat<'a>(host: &'a Host, actor: &'a Actor, session: &str) -> Result<Chats<'a>> {
        host.bot_status(actor)?;
        let chats = host.chats(&actor.bot, Audience::Owner);
        let chat = chats
            .list(true)?
            .into_iter()
            .find(|chat| chat.id == session)
            .ok_or_else(|| fault("chat_missing"))?;
        if chat.retired || chat.background || !chat.visible {
            return Err(fault("chat_replaced"));
        }
        if chat.agent != crate::session_adapter::EXECUTOR {
            return Err(fault("unsupported_agent"));
        }
        Ok(chats)
    }

    pub(crate) fn reply(result: &str) -> Result<String> {
        let failed = || fault("provider_error");
        let trace: Value = serde_json::from_str(result).map_err(|_| failed())?;
        if let Some(text) = trace["panel_reply"].as_str() {
            return Ok(text.to_owned());
        }
        let last = trace["transcript"]
            .as_array()
            .and_then(|v| v.last())
            .ok_or_else(failed)?;
        if trace["cancelled"] != false
            || last["role"] != "assistant"
            || last["stop_reason"] != "stop"
        {
            return Err(failed());
        }
        trace["result"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                if crate::groups::secret_like(s) {
                    "[redacted]".to_owned()
                } else {
                    s.to_owned()
                }
            })
            .ok_or_else(failed)
    }

    // The signed session owns the engine trace. Chat history only needs
    // the same safe reply that the panel showed, or a fixed failure marker.
    fn owner_scope(actor: &Actor, session: &str) -> Scope {
        Scope { host: actor.host.clone(), bot: actor.bot.clone(), session: session.into(), audience: Audience::Owner }
    }

    fn finish(host: &Host, actor: &Actor, chats: &Chats<'_>, session: &str, op: &str, raw: &str) -> Result<()> {
        let answer = reply(raw).ok();
        let projection = json!({"panel_reply":answer});
        chats.finish(session, op, &projection.to_string())?;
        // Release setup work only on a matching confirmed settlement. A
        // lost response or local timeout leaves the original claim intact.
        let scope = owner_scope(actor, session);
        if host.in_first_run(&scope)? {
            let state = if answer.as_deref().is_some_and(|text| !text.trim().is_empty()) {
                JobState::Answered
            } else {
                JobState::EndedSilent
            };
            if !host.kickoff_observed(&scope, op, state)? && state == JobState::Answered {
                host.first_reply(&scope, true)?;
            }
        }
        Ok(())
    }

    // A receipt counts once, including after recovery compacted its request.
    // Rebuild the exact request so recovery_state can verify its signed binding.
    pub(crate) fn request(host: &Host, a: &Attempt, actor: &Actor, op: &str, text: &str) -> Result<Value> {
        let (count, accepted): (i64, Option<i64>) = host.connection()?.query_row(
            "SELECT count(receipt),max(CASE WHEN op=?3 THEN json_extract(receipt,'$.revision') END)
             FROM engine_intents WHERE session=?1 AND generation=?2",
            params![a.session, a.generation, op], |r| Ok((r.get(0)?,r.get(1)?))
        ).map_err(storage)?;
        let revision = match accepted {
            None => count,
            Some(n) if (1..=count).contains(&n) => n - 1,
            _ => return Err(fault("recovery_required")),
        };
        Ok(
            json!({"major":1,"method":"submit","target":actor.bot,"generation":a.generation,
            "operation_id":op,"turn_id":op,"expected_revision":revision,"payload":text}),
        )
    }

    // Reconcile can drain a queue. Never let a read dispatch an unsent intent,
    // nor let a send on this panel accidentally dispatch someone else's work.
    pub(crate) fn observe(host: &Host, s: &Supervisor, a: &Attempt, op: &str) -> Result<Option<String>> {
        let blocked: bool = host
            .connection()?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=?
             AND receipt IS NULL AND refusal IS NULL AND (dispatched!=1 OR op!=?))",
                params![a.session, a.generation, op],
                |r| r.get(0),
            )
            .map_err(storage)?;
        if blocked {
            return Err(fault("recovery_required"));
        }
        // A result can arrive between two pages of the signed snapshot. Retry
        // only the observation. The supervisor fences previously dispatched IDs.
        for n in 0..3 {
            match s.reconcile(a) {
                Ok(_) => return s.settlement(a, op),
                Err(e) if e.code == "recovery_required" && n < 2 => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
        Err(fault("recovery_required"))
    }

    pub(super) fn refresh(
        host: &Host,
        actor: &Actor,
        session: &str,
        client: Option<OpenAi>,
    ) -> Result<Option<String>> {
        let Some(client) = client else {
            return Ok(None);
        };
        host.with_recovery(&format!("panel:{session}"), || {
            let chats = owner_chat(host, actor, session)?;
            let Some(message) = chats.messages(session)?.into_iter().find(|m| {
                matches!(m.state.as_str(), "claimed" | "queued")
                    && m.body["sender"] == "owner"
                    && !m.body["mail"].as_bool().unwrap_or(true)
                    && m.body["claim"] == false
                    && m.body["connector"] == false
                    && m.body["editing"] == false
                    && m.body["returned"] == false
                    && m.body["hold"].is_null()
                    && m.id.len() == 32
            }) else {
                return Ok(None);
            };
            let text = message.body["text"]
                .as_str()
                .ok_or_else(|| fault("recovery_required"))?;
            let s = Supervisor::openai(host, client)?;
            let a = s.attach(session)?;
            let op = &message.id;
            let req = request(host, &a, actor, op, text)?;
            let raw = match s.recovery_state(&a, actor, &req) {
                Ok(RecoveryState::Settled { .. } | RecoveryState::Cancelled) => {
                    s.settlement(&a, op)?
                }
                Ok(RecoveryState::Uncertain | RecoveryState::Accepted | RecoveryState::Running) => {
                    host.check_bot_start(&actor.bot)?;
                    let _child = connect(&s, &a)?;
                    observe(host, &s, &a, op)?
                }
                Ok(RecoveryState::Unsent) => return Ok(Some(op.clone())),
                Ok(_) => return Ok(None),
                Err(e) if e.code == "turn_missing" => return Ok(Some(op.clone())),
                Err(e) => return Err(e),
            };
            if let Some(result) = raw {
                finish(host, actor, &chats, session, op, &result)?;
            }
            Ok(None)
        })
    }

    pub(super) fn validate_text(text: &str) -> Result<()> {
        if text.trim().is_empty() || text.len() > waing_bots_wire::MAX_BODY / 8
            || crate::groups::secret_like(text)
        {
            return Err(fault("invalid_request"));
        }
        Ok(())
    }

    pub(super) fn check_order(messages: &[crate::chats::Message], op: &str) -> Result<()> {
        let mut head = false;
        for m in messages.iter().filter(|m| matches!(m.state.as_str(), "claimed" | "queued")) {
            if m.id == op {
                head = true;
            } else if !head || m.state != "queued" || !m.owner_follow_up() {
                return Err(fault("session_busy"));
            }
        }
        Ok(())
    }

    // A replacement Home may contain only never-dispatched follow-ups moved
    // from an older root. Never recreate an attempt for a local or claimed card.
    pub(super) fn fresh_carried_queue(
        messages: &[crate::chats::Message], session: &str, op: &str,
    ) -> bool {
        messages.first().is_some_and(|m| m.id == op) && messages.iter().all(|m| {
            m.state == "queued" && m.owner_follow_up() && m.body["queuedFrom"] != session
        })
    }

    pub(super) fn send(
        host: &Host,
        actor: &Actor,
        session: &str,
        op: &str,
        submitted: Option<&str>,
        setup: bool,
        client: OpenAi,
    ) -> Result<Value> {
        if op.len() != 32 || !op.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(fault("invalid_request"));
        }
        // Distinct from Supervisor's inner session gate. A competing client
        // gets session_busy without creating a card or starting a second runner.
        host.with_recovery(&format!("panel:{session}"), || {
            let chats = owner_chat(host, actor, session)?;
            host.check_bot_start(&actor.bot)?;
            let messages = chats.messages(session)?;
            let previous = messages.iter().find(|m| m.id == op);
            let scope = owner_scope(actor, session);
            let job = if setup {
                let job = host.owner_setup(&scope, op)?;
                if job.state == JobState::Rejected {
                    return Err(fault("admission_refused"));
                }
                Some(job)
            } else {
                None
            };
            let submitted = job.as_ref().map(|j| j.text.as_str()).or(submitted);
            let text = match submitted {
                Some(text) => text,
                None => previous
                    .filter(|m| {
                        matches!(m.state.as_str(), "claimed" | "queued")
                            && m.body["claim"] == false
                            && m.body["connector"] == false
                            && m.body["mail"] == false
                            && m.body["returned"] == false
                            && m.body["editing"] == false
                            && (m.body["hold"].is_null() || m.owner_follow_up())
                    })
                    .and_then(|m| m.body["text"].as_str())
                    .ok_or_else(|| fault("stale_revision"))?,
            };
            validate_text(text)?;
            if let Some(m) = previous {
                if m.body["text"] != text || m.body["sender"] != "owner" {
                    return Err(fault("operation_conflict"));
                }
                if m.state == "refused" {
                    return Err(fault("admission_refused"));
                }
                if matches!(m.state.as_str(), "queued" | "claimed") && m.body.get("queuedFrom").is_some() {
                    if m.state == "queued" && submitted.is_some() {
                        return Err(fault("stale_revision"));
                    }
                    chats.verify_follow_up(session, m)?;
                }
            }
            let s = Supervisor::openai(host, client)?;
            let exists: bool = host
                .connection()?
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=?)",
                    [session],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            let (a, mut child) = if exists {
                (s.attach(session)?, None)
            } else {
                if !messages.is_empty()
                    && !(submitted.is_none() && fresh_carried_queue(&messages, session, op))
                {
                    return Err(fault("recovery_required"));
                }
                let (a, child) = s.launch_chat(&runner()?, actor, session)?;
                (a, Some(Runner(child)))
            };
            let req = request(host, &a, actor, op, text)?;
            let prior = match s.recovery_state(&a, actor, &req) {
                Ok(state) => Some(state),
                Err(e) if e.code == "turn_missing" => None,
                Err(e) => return Err(e),
            };
            if submitted.is_none() && !matches!(prior, None | Some(RecoveryState::Unsent)) {
                return Err(fault("stale_revision"));
            }
            if matches!(
                prior,
                Some(RecoveryState::Settled { .. } | RecoveryState::Cancelled)
            ) {
                let raw = s
                    .settlement(&a, op)?
                    .ok_or_else(|| fault("recovery_required"))?;
                finish(host, actor, &chats, session, op, &raw)?;
                return Ok(json!({"reply":reply(&raw)?}));
            }
            if previous.is_some_and(|m| m.state == "terminal")
                || matches!(prior, Some(RecoveryState::Refused(_)))
            {
                return Err(fault("recovery_required"));
            }
            check_order(&messages, op)?;
            if child.is_none() {
                child = connect(&s, &a)?;
            }
            let _child = child;
            let claimed = previous.is_some_and(|m| m.state == "claimed");
            if prior.is_some() && !claimed {
                return Err(fault("recovery_required"));
            }
            if !claimed {
                let card = Card {
                    id: op,
                    text,
                    sender: "owner",
                    ..Default::default()
                };
                if !previous.is_some_and(|m| m.owner_follow_up()) {
                    chats.enqueue(session, &card, false, false)?;
                }
                if previous.is_some_and(|m| m.restart_held || m.body["hold"] == "send_failed") {
                    chats.resume_card(session, op)?;
                }
                if chats.claim(session, op)?.is_none() {
                    return Err(fault("session_busy"));
                }
            }
            if matches!(prior, None | Some(RecoveryState::Unsent)) {
                s.admit(&a, actor, &req)?;
            }
            if job.is_some() {
                host.kickoff_observed(&scope, op, JobState::Accepted)?;
            }
            // A disconnected exchange helper doesn't cancel an accepted turn.
            // Keep the owning handler alive through the provider's timeout.
            let wait = || {
                let steering = super::steering::Active::open(host,&actor.bot,session,op)?;
                let deadline = Instant::now() + Duration::from_secs(130);
                loop {
                    if let Some(raw) = observe(host, &s, &a, op)? {
                        finish(host, actor, &chats, session, op, &raw)?;
                        return Ok(json!({"reply":reply(&raw)?}));
                    }
                    if Instant::now() >= deadline {
                        return Err(fault("recovery_required"));
                    }
                    steering.forward(&s,&a);
                    thread::sleep(Duration::from_millis(100));
                }
            };
            if matches!(prior, None | Some(RecoveryState::Unsent | RecoveryState::Accepted | RecoveryState::Running)) {
                host.with_owner_turn(session, op, wait)
            } else {
                wait()
            }
        })
    }
}

// The app already owns the profile lock. Keep the worker on that Host, and
// let the panel read persisted results even while a long poll is outstanding.
mod telegram {
    use crate::{
        Host, Result,
        bridge::{Agent, Ask, Binding, Bridge, ReplyState, Scheduled},
        fault,
        telegram_host::{CONFIG, OpenAiAgent, Pacing},
    };
    use waing_bots_transport::{
        Origin, PollError, Provider, Sent, Update,
        telegram::{OFFICIAL, Telegram},
    };
    use serde_json::{Value, json};
    use std::{
        fs::File,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
        sync::{Arc, Mutex, Weak},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    use waing_host::openai::OpenAi;

    #[derive(Default, Clone)]
    pub(super) struct State(Option<Arc<View>>);

    struct View {
        bot: String,
        room: String,
        account: String,
        reader: Bridge<Endpoint>,
        status: Mutex<&'static str>,
    }

    #[test]
    fn retry_only_wakes_a_stopped_poller_and_disconnect_cannot_be_overwritten() {
        let status = Mutex::new("running");
        assert!(!update_control(&status, false).unwrap());
        *status.lock().unwrap() = "conflict";
        assert!(update_control(&status, false).unwrap());
        assert_eq!(*status.lock().unwrap(), "retrying");
        assert!(!update_control(&status, false).unwrap());
        assert!(update_control(&status, true).unwrap());
        assert!(!update_control(&status, false).unwrap());
        assert_eq!(*status.lock().unwrap(), "disconnected");
    }

    fn bound(host: &Host, room: &str, bot: &str) -> Result<bool> {
        host.connection()?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM rooms r JOIN bots b ON b.id=r.bot
             WHERE r.id=? AND r.bot=?)",
                [room, bot],
                |r| r.get(0),
            )
            .map_err(crate::groups::db)
    }

    // A schedule and a provider event share the same durable state vocabulary.
    // Neither receipts nor event IDs belong in the panel.
    pub(super) fn reply_row(reply: ReplyState) -> Value {
        let state = match reply {
            ReplyState::Pending => "pending",
            ReplyState::Held => "held",
            ReplyState::Delivered(_) => "delivered",
            ReplyState::Unknown => "unknown",
            ReplyState::Refused => "refused",
            ReplyState::Denied => "denied",
            ReplyState::Expired => "expired",
            ReplyState::NotSent => "not_sent",
        };
        json!({"state":state})
    }

    fn update_control(status: &Mutex<&'static str>, disconnect: bool) -> Result<bool> {
        let mut current = status.lock().map_err(|_| fault("host_unavailable"))?;
        if disconnect {
            *current = "disconnected";
        } else if matches!(*current, "auth_error" | "conflict") {
            *current = "retrying";
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    impl State {
        fn view(&self, bot: &str, room: &str, account: &str) -> Option<&View> {
            self.0.as_deref().filter(|v| v.bot == bot && v.room == room && v.account == account)
        }

        pub(super) fn poll_state(&self, bot: &str, room: &str, account: &str) -> Result<&'static str> {
            let Some(v) = self.view(bot, room, account) else { return Ok("disconnected") };
            Ok(*v.status.lock().map_err(|_| fault("host_unavailable"))?)
        }

        pub(super) fn control(&self, bot: &str, room: &str, account: &str, disconnect: bool) -> Result<bool> {
            let Some(v) = self.view(bot, room, account) else { return Ok(false) };
            update_control(&v.status, disconnect)
        }

        pub(super) fn activity(&self, host: &Host, bot: &str) -> Result<Value> {
            let empty = || json!({"telegram":"not_configured","replies":[]});
            let Some(view) = self.0.as_ref().filter(|v| v.bot == bot) else {
                return Ok(empty());
            };
            if !bound(host, &view.room, bot)? {
                return Ok(empty());
            }
            let status = match host.check_bot_start(bot) {
                Ok(()) => *view.status.lock().map_err(|_| fault("host_unavailable"))?,
                Err(e) if matches!(e.code, "bots_disabled" | "bot_paused") => "disabled",
                Err(e) => return Err(e),
            };
            // Expose only outcome labels. Event IDs may contain private chat IDs.
            let replies: Vec<_> = view
                .reader
                .replies()?
                .into_iter()
                .rev()
                .take(50)
                .map(|(_, r)| reply_row(r))
                .collect();
            Ok(json!({"telegram":status,"replies":replies}))
        }
    }

    #[derive(Clone)]
    struct Gate {
        host: Host,
        view: Weak<View>,
    }

    impl Gate {
        fn active(&self) -> bool {
            self.view.upgrade().is_some_and(|v|
                v.status.lock().is_ok_and(|status| *status != "disconnected"))
        }

        fn wait_for_retry(&self) -> bool {
            while let Some(v) = self.view.upgrade() {
                match v.status.lock().map(|status| *status) {
                    Ok("retrying") => return true,
                    Ok("auth_error" | "conflict") => {}
                    _ => return false,
                }
                drop(v);
                thread::sleep(IDLE);
            }
            false
        }

        // Never hold the database or switch lock over a provider call.
        fn allowed(&self) -> bool {
            self.view.upgrade().is_some_and(|v| {
                self.host.check_bot_start(&v.bot).is_ok()
                    && bound(&self.host, &v.room, &v.bot).unwrap_or(false)
                    && self.active()
            })
        }

        fn publish(&self, status: &'static str) {
            if let Some(v) = self.view.upgrade()
                && let Ok(mut s) = v.status.lock()
                && *s != "disconnected"
            {
                *s = status;
            }
        }
    }

    // Only the worker owns a Telegram token. The reader has the public
    // provider account needed by Bridge::replies and cannot poll or send.
    enum Endpoint {
        Reader(String),
        Worker(Telegram, Gate),
    }
    impl Provider for Endpoint {
        fn telegram_group(&self, id: i64) -> Option<waing_bots_transport::telegram::GroupAddress> {
            match self {
                Self::Worker(provider, _) => provider.telegram_group(id),
                Self::Reader(_) => None,
            }
        }
        fn bind_topic_claims(&mut self, claims: Box<dyn waing_bots_transport::telegram::TopicClaims>) {
            if let Self::Worker(provider, _) = self {
                provider.bind_topic_claims(claims);
            }
        }
        fn origin(&self) -> &'static str {
            "telegram"
        }
        fn account(&self) -> &str {
            match self {
                Self::Reader(account) => account,
                Self::Worker(provider, _) => provider.account(),
            }
        }

        fn poll(
            &mut self,
            after: Option<i64>,
            wait: Duration,
        ) -> std::result::Result<Vec<Update>, PollError> {
            let Self::Worker(provider, gate) = self else {
                return Err(PollError::Unavailable);
            };
            if !gate.allowed() {
                return Err(PollError::Unavailable);
            }
            let result = provider.poll(after, wait);
            // A pause while blocked must not advance the cursor or admit a turn.
            if !gate.allowed() {
                return Err(PollError::Unavailable);
            }
            result
        }

        fn send(&mut self, thread: &str, text: &str) -> Sent {
            match self {
                Self::Worker(provider, gate) if gate.allowed() => provider.send(thread, text),
                _ => Sent::NotSent,
            }
        }
    }

    struct GuardedAgent(OpenAiAgent, Gate);
    impl Agent for GuardedAgent {
        fn answer(&mut self, ask: &Ask) -> Option<String> {
            if !self.1.allowed() {
                return None;
            }
            self.0.answer(ask)
        }
        fn answer_in(&mut self, ask: &Ask, session: &waing_core::SessionId) -> Option<String> {
            if !self.1.allowed() {
                return None;
            }
            self.0.answer_in(ask, session)
        }
        fn answer_operation(
            &mut self,
            ask: &Ask,
            session: &waing_core::SessionId,
            operation: waing_core::OperationId,
        ) -> Option<String> {
            if !self.1.allowed() {
                return None;
            }
            self.0.answer_operation(ask, session, operation)
        }
    }

    struct Config {
        binding: Binding,
        provider: Telegram,
        model: OpenAi,
        wait: Duration,
        schedules: Vec<Scheduled>,
    }

    fn private(root: &Path) -> Option<Value> {
        if !root.is_absolute() || !root.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(root.join(CONFIG))
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
            || meta.uid() != nix::unistd::geteuid().as_raw()
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take((1 << 20) + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 1 << 20 {
            return None;
        }
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        if value["from_store"] == true {
            // The launching app passes the exact newly persisted descriptor
            // on stdin. An earlier materialization cannot authorize a restart.
            use std::os::fd::AsFd;
            let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
            let supplied = File::from(fd).metadata().ok()?;
            if (supplied.dev(), supplied.ino()) != (meta.dev(), meta.ino()) {
                return None;
            }
        }
        Some(value)
    }

    fn text(value: &Value) -> Option<&str> {
        value
            .as_str()
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
    }

    fn port(v: &Value) -> Option<u16> {
        u16::try_from(v.as_u64()?).ok().filter(|n| *n != 0)
    }

    pub(super) fn setup_config(profile: &Path) -> Option<(Binding, Telegram)> {
        let c = config(profile)?;
        Some((c.binding,c.provider))
    }

    fn config(root: &Path) -> Option<Config> {
        let c = private(root)?;
        let t = &c["telegram"];
        let m = &c["model"];
        // Never fall through to an official provider for a misspelled local
        // destination, or use a key supplied by the store on a local peer.
        if t.as_object()?
            .keys()
            .any(|k| !matches!(k.as_str(), "token" | "loopback" | "loopback_tls"))
            || m.as_object()?
                .keys()
                .any(|k| !matches!(k.as_str(), "name" | "api_key" | "loopback"))
        {
            return None;
        }
        if c.get("from_store")
            .is_some_and(|v| v.as_bool() != Some(false))
            && (t.get("loopback").is_some()
                || t.get("loopback_tls").is_some()
                || m.get("loopback").is_some())
        {
            return None;
        }
        let origin = match (t.get("loopback"), t.get("loopback_tls")) {
            (None, None) => OFFICIAL,
            (Some(p), None) => Origin::Loopback(port(p)?),
            (None, Some(p)) => Origin::LoopbackTls(port(p)?),
            _ => return None,
        };
        let provider = Telegram::new(text(&t["token"])?, origin)?;
        let name = text(&m["name"])?;
        let model = match (m.get("loopback"), m.get("api_key")) {
            (Some(p), None) => OpenAi::loopback(name, port(p)?),
            (None, Some(key)) => OpenAi::new(name, text(key)?),
            _ => return None,
        }
        .ok()?;
        let people = c["people"]
            .as_object()?
            .iter()
            .map(|(id, person)| {
                if id.parse::<i64>().ok()? <= 0 {
                    return None;
                }
                Some((id.clone(), text(person)?.to_owned()))
            })
            .collect::<Option<Vec<_>>>()?;
        let mut schedules = Vec::new();
        if let Some(rows) = c.get("schedules") {
            for row in rows.as_array()? {
                schedules.push(Scheduled {
                    id: text(&row["id"])?.into(),
                    schedule: text(&row["schedule"])?.into(),
                    zone: match row.get("zone") {
                        None | Some(Value::Null) => None,
                        Some(z) => Some(text(z)?.into()),
                    },
                    grace: match row.get("grace_ms") {
                        None => 900_000,
                        Some(v) => i64::try_from(v.as_u64()?).ok()?,
                    },
                    prompt: text(&row["prompt"])?.into(),
                    thread: text(&row["thread"])?.into(),
                });
            }
        }
        if people.is_empty() && schedules.is_empty() {
            return None;
        }
        let binding = Binding {
            room: text(&c["room"])?.into(),
            bot: text(&c["bot"])?.into(),
            host: text(&c["host"])?.into(),
            device: text(&c["device"])?.into(),
            people,
        };
        let wait = Duration::from_secs(match c.get("poll_seconds") {
            Some(v) => v.as_u64()?.clamp(1, 50),
            None => 25,
        });
        Some(Config {
            binding,
            provider,
            model,
            wait,
            schedules,
        })
    }

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    const IDLE: Duration = Duration::from_millis(200);

    fn serve(gate: &Gate, config: Config) -> Result<()> {
        while !gate.allowed() {
            if !gate.active() {
                return Ok(());
            }
            thread::sleep(IDLE);
        }
        let mut agent = GuardedAgent(
            OpenAiAgent::for_host(config.model.with_max_retries(0), &gate.host)?,
            gate.clone(),
        );
        let mut bridge = Bridge::new(
            gate.host.clone(),
            Endpoint::Worker(config.provider, gate.clone()),
            config.binding,
            config.schedules,
            now(),
        )?;
        bridge.recover()?;
        let mut pacing = Pacing::new(Instant::now());
        while gate.active() {
            if !gate.allowed() {
                gate.publish("disabled");
                thread::sleep(IDLE);
                continue;
            }
            if bridge.tick(&mut agent, now()).is_err() {
                gate.publish("unavailable");
            }
            if !pacing.poll_due(Instant::now()) {
                thread::sleep(IDLE);
                continue;
            }
            gate.publish("running");
            let result = bridge.step(&mut agent, now(), config.wait);
            if let Some(stop) = pacing.after(&result, Instant::now()) {
                gate.publish(match stop.code {
                    "unauthorized" => "auth_error",
                    "conflict" => "conflict",
                    _ => "unavailable",
                });
                if !gate.wait_for_retry() { break; }
                pacing = Pacing::new(Instant::now());
                continue;
            }
            if result.is_err() {
                gate.publish("unavailable");
            }
        }
        Ok(())
    }

    pub(super) fn start(host: &Host, root: &Path) -> State {
        let Some(config) = config(root) else {
            return State::default();
        };
        let b = &config.binding;
        if !bound(host, &b.room, &b.bot).unwrap_or(false)
            || super::telegram_setup::disconnected(host, &b.bot, config.provider.account()).unwrap_or(true)
        {
            return State::default();
        }
        let route = Binding {
            bot: b.bot.clone(),
            room: b.room.clone(),
            host: b.host.clone(),
            device: b.device.clone(),
            people: vec![],
        };
        let Ok(reader) = Bridge::new(
            host.clone(),
            Endpoint::Reader(config.provider.account().to_owned()),
            route,
            vec![],
            now(),
        ) else {
            return State::default();
        };
        let view = Arc::new(View {
            bot: b.bot.clone(),
            room: b.room.clone(),
            account: config.provider.account().into(),
            reader,
            status: Mutex::new("starting"),
        });
        let gate = Gate {
            host: host.clone(),
            view: Arc::downgrade(&view),
        };
        let job = gate.clone();
        if thread::Builder::new()
            .name("telegram".into())
            .spawn(move || {
                if serve(&job, config).is_err() {
                    job.publish("unavailable");
                }
            })
            .is_err()
        {
            gate.publish("unavailable");
        }
        State(Some(view))
    }
}
