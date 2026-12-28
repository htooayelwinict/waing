//! Managed run ownership. The CLI binary also serves as the unit's entry
//! point so the native manifest covers exactly the same executable.
use crate::orchestration::{answer, exchange, execute};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use waing_host::orchestration::{Error, Result, Supervisor};

fn unavailable() -> Error {
    Error::Conflict("managed_unavailable".into())
}
fn denied() -> Error {
    Error::Denied("approval_required".into())
}
fn current_dir(root: &Path) -> Result<()> {
    let m = root.symlink_metadata()?;
    if !m.is_dir()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || root.canonicalize()? != root
    {
        return Err(unavailable());
    }
    Ok(())
}

fn record(root: &Path, event: &str) {
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .mode(0o600)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("service.log"))
    else {
        return;
    };
    let Ok(m) = f.metadata() else { return };
    if !m.is_file()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
    {
        return;
    }
    if m.len() > 4096 {
        let _ = f.set_len(0);
    }
    let _ = writeln!(f, "{event}");
}

/// Both endpoints check the local principal in addition to the private directory.
fn peer(s: &UnixStream) -> Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    let ok = unsafe {
        let mut u: libc::ucred = std::mem::zeroed();
        let mut n = std::mem::size_of_val(&u) as libc::socklen_t;
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut u as *mut libc::ucred).cast(),
            &mut n,
        ) == 0
            && u.uid == libc::geteuid()
    };
    #[cfg(target_os = "macos")]
    let ok = unsafe {
        let (mut uid, mut gid) = (0, 0);
        libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::geteuid()
    };
    if !ok {
        return Err(denied());
    }
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(())
}

pub fn request(root: &Path, v: &Value, expected: Option<&str>) -> Result<Value> {
    current_dir(root)?;
    let mut stream = UnixStream::connect(root.join("managed.sock")).map_err(|_| unavailable())?;
    peer(&stream)?;
    let hello = receive(&mut stream)?;
    let instance = hello["instance"].as_str().ok_or_else(unavailable)?;
    if hello["waingd"] != 1
        || hello["build"] != waing_host::VERSION
        || expected.is_some_and(|id| id != instance)
    {
        return Err(unavailable());
    }
    let body = if v["action"]=="service status" || v["action"]=="service stop" {
        if v["action"]=="service stop" && expected.is_none() {
            return Err(denied());
        }
        json!({"instance":instance,"waingd":1,"control":v})
    } else {
        json!({"instance":instance,"waingd":1,"request":v})
    };
    writeln!(stream, "{body}")?;
    let response = exchange(&mut stream)?;
    if response["version"] != 1
        || response["request_id"] != v["request-id"]
        || !response["ok"].is_boolean()
    {
        return Err(unavailable());
    }
    Ok(response)
}

fn receive(stream: &mut UnixStream) -> Result<Value> {
    use std::io::{BufRead, BufReader, Read};
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut line = String::new();
    BufReader::new(stream.take(1048577)).read_line(&mut line)?;
    if line.len() > 1048576 || !line.ends_with('\n') {
        return Err(unavailable());
    }
    serde_json::from_str(&line).map_err(|_| unavailable())
}

fn stale_socket(root: &Path) -> Result<Option<(u64, u64)>> {
    current_dir(root)?;
    let path = root.join("managed.sock");
    let metadata = match path.symlink_metadata() {
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !metadata.file_type().is_socket() || metadata.uid()!=unsafe { libc::geteuid() }
        || !matches!(UnixStream::connect(&path), Err(error) if error.kind()==std::io::ErrorKind::ConnectionRefused) {
        return Err(unavailable());
    }
    let current=path.symlink_metadata()?;
    if current.dev()!=metadata.dev() || current.ino()!=metadata.ino() { return Err(unavailable()); }
    Ok(Some((metadata.dev(), metadata.ino())))
}

/// A start may encounter the old socket after the new daemon acquires
/// the supervisor lease. Only that verified endpoint may refuse a probe.
pub(crate) struct Startup {
    root: std::path::PathBuf,
    stale: Option<(u64, u64)>,
}

impl Startup {
    pub(crate) fn prepare(agent: &Path) -> Result<Self> {
        let root = agent.join("coordination");
        let stale = if root.join("managed.sock").try_exists()? {
            let lease = OpenOptions::new().read(true).write(true)
                .custom_flags(libc::O_NOFOLLOW).open(root.join("foreground.lock"))?;
            lease.try_lock().map_err(|_| unavailable())?;
            Some(stale_socket(&root)?.ok_or_else(unavailable)?)
        } else {
            None
        };
        Ok(Self { root, stale })
    }

    pub(crate) fn probe(&self, deadline: std::time::Instant) -> Result<Option<Value>> {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};
        let path = self.root.join("managed.sock");
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        current_dir(&self.root)?;
        if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(unavailable());
        }
        let identity = (metadata.dev(), metadata.ino());
        let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None).map_err(|_| unavailable())?;
        rustix::io::ioctl_fionbio(&fd, true).map_err(|_| unavailable())?;
        let address = SocketAddrUnix::new(&path).map_err(|_| unavailable())?;
        match connect(&fd, &address) {
            Ok(()) => (),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(rustix::io::Errno::CONNREFUSED) if self.stale == Some(identity) => {
                match path.symlink_metadata() {
                    Ok(m) if m.file_type().is_socket() && (m.dev(), m.ino()) == identity => return Ok(None),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    _ => return Err(unavailable()),
                }
            }
            Err(_) => return Err(unavailable()),
        }
        let mut stream = UnixStream::from(fd);
        stream.set_nonblocking(false)?;
        peer(&stream)?;
        let hello = startup_frame(&mut stream, deadline)?;
        let instance = hello["instance"].as_str().and_then(|s| s.strip_prefix("request_"));
        if hello["waingd"] != 1 || hello["build"] != waing_host::VERSION
            || !instance.is_some_and(|s| s.len() == 24
                && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        {
            return Err(unavailable());
        }
        let message = json!({"instance":hello["instance"],"waingd":1,
            "control":{"action":"service status","request-id":"service"}});
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        writeln!(stream, "{message}")?;
        let reply = startup_frame(&mut stream, deadline)?;
        let result = &reply["result"];
        if reply["version"] != 1 || reply["request_id"] != "service" || reply["ok"] != true
            || result["instance"] != hello["instance"] || !result["ready"].is_boolean()
            || !result["grants"].is_u64()
        {
            return Err(unavailable());
        }
        Ok(Some(result.clone()))
    }
}

fn remaining(deadline: std::time::Instant) -> Result<Duration> {
    let time = deadline.saturating_duration_since(std::time::Instant::now());
    if time.is_zero() { return Err(unavailable()); }
    Ok(time)
}

fn startup_frame(stream: &mut UnixStream, deadline: std::time::Instant) -> Result<Value> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = stream.read(&mut chunk)?;
        if n == 0 || bytes.len() + n > 1024 { return Err(unavailable()); }
        bytes.extend_from_slice(&chunk[..n]);
        if bytes.ends_with(b"\n") {
            return serde_json::from_slice(&bytes).map_err(|_| unavailable());
        }
    }
}

/// Only a newly acquired supervisor may replace an abandoned endpoint.
pub(crate) fn clear_stale(root:&Path, _lease:&Supervisor) -> Result<()> {
    if stale_socket(root)?.is_some() {
        fs::remove_file(root.join("managed.sock"))?;
    }
    Ok(())
}

fn offline_after_crash(root:&Path) -> bool {
    if current_dir(root).is_err() {return false;}
    let Ok(lease)=OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW)
        .open(root.join("foreground.lock")) else {return false;};
    lease.try_lock().is_ok() && stale_socket(root).is_ok_and(|stale| stale.is_some())
}

pub fn inspect(
    agent: &Path,
    stop: Option<&str>,
) -> std::result::Result<Option<Value>, &'static str> {
    let root = agent.join("coordination");
    if !root
        .join("managed.sock")
        .try_exists()
        .map_err(|_| "service_ownership_unverified")?
    {
        return Ok(None);
    }
    let q = json!({"action":if stop.is_some(){"service stop"}else{"service status"},"request-id":"service"});
    let data = match request(&root,&q,stop) {
        Ok(data) => data,
        Err(_) if stop.is_none() && offline_after_crash(&root) => return Ok(None),
        Err(_) => return Err("managed_unavailable"),
    };
    if data["ok"] != true || !data["result"]["instance"].is_string() {
        return Err("managed_unavailable");
    }
    Ok(Some(data["result"].clone()))
}

struct Owner {
    host: Supervisor,
    started: std::time::Instant,
    instance: String,
    draining: AtomicBool,
    active: Mutex<HashSet<String>>,
}

impl Owner {
    fn control(&self, v: &Value) -> Result<Value> {
        let action = v["action"].as_str().ok_or_else(denied)?;
        if matches!(action, "service status" | "service stop") {
            if action == "service stop" {
                self.draining.store(true, Ordering::Release);
                self.host.begin_drain();
            }
            return Ok(
                json!({"instance":self.instance,"ready":!self.draining.load(Ordering::Acquire),
                "ageSeconds":self.started.elapsed().as_secs(),
                "grants":self.active.lock().map_err(|_|unavailable())?.len()}),
            );
        }
        Err(denied())
    }

    fn dispatch(&self, v: &Value, id: &str) -> Result<Value> {
        let action = v["action"].as_str().ok_or_else(denied)?;
        if self.draining.load(Ordering::Acquire)
            || v.get("family").is_some()
            || v.get("model").is_some()
            || v.get("foreground").is_some()
            || v.get("tool-session").is_some()
        {
            return Err(denied());
        }
        if matches!(action, "run create" | "run list" | "run current") {
            return execute(&self.host, v, false);
        }
        let run = v["run"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(denied)?;
        if action == "run start" {
            if v["managed"] != "true" || v["approve"] != "true" {
                return Err(denied());
            }
            let mut active = self.active.lock().map_err(|_| unavailable())?;
            if self.draining.load(Ordering::Acquire) {
                return Err(unavailable());
            }
            let owner = self.host.acquire(run)?;
            owner.start_managed(id)?;
            active.insert(run.into());
            return Ok(json!({"run_id":run,"state":"running"}));
        }
        let attached = self.active.lock().map_err(|_| unavailable())?.contains(run);
        if action == "assignment" {
            if !attached {
                return Err(denied());
            }
            return assignment(&self.host.acquire(run)?, &v["binding"]);
        }
        if !attached
            && !matches!(
                action,
                "run show"
                    | "request show"
                    | "task list"
                    | "task show"
                    | "report show"
                    | "report list"
                    | "worker list"
                    | "worker show"
                    | "message inbox"
            )
        {
            return Err(denied());
        }
        let result = execute(&self.host, v, attached)?;
        if action == "run finish" {
            self.active.lock().map_err(|_| unavailable())?.remove(run);
        }
        Ok(result)
    }

    fn handle(&self, mut stream: UnixStream) -> Result<()> {
        stream.set_nonblocking(false)?;
        peer(&stream)?;
        writeln!(
            stream,
            "{}",
            json!({"waingd":1,"instance":self.instance,"build":waing_host::VERSION})
        )?;
        let body = receive(&mut stream)?;
        if body["waingd"] != 1 || body["instance"] != self.instance {
            return Err(denied());
        }
        if let Some(control) = body.get("control") {
            if body.get("request").is_some() || control["request-id"] != "service" {
                return Err(denied());
            }
            writeln!(stream,"{}",answer("service",self.control(control)))?;
            return Ok(());
        }
        let request = &body["request"];
        let id = request["request-id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or_else(denied)?;
        writeln!(stream, "{}", answer(id, self.dispatch(request, id)))?;
        Ok(())
    }
}

pub fn serve(agent: &Path) -> Result<()> {
    if !agent.is_absolute() || agent.ancestors().any(|p| p.is_symlink()) {
        return Err(denied());
    }
    let root = agent.join("coordination");
    fs::create_dir_all(agent)?;
    let host = Supervisor::open(&root, "local")?;
    current_dir(&root)?;
    let owner = Owner {
        host,
        started: std::time::Instant::now(),
        instance: Supervisor::request_id()?,
        active: Mutex::default(),
        draining: AtomicBool::new(false),
    };
    let path = root.join("managed.sock");
    clear_stale(&root, &owner.host)?;
    let listener = UnixListener::bind(&path)?;
    let initial = path.symlink_metadata()?;
    listener.set_nonblocking(true)?;
    record(&root, "ready");
    let result = std::thread::scope(|scope| -> Result<()> {
        let mut handlers: Vec<std::thread::ScopedJoinHandle<'_, ()>> = vec![];
        while !owner.draining.load(Ordering::Acquire) {
            handlers.retain(|h| !h.is_finished());
            match listener.accept() {
                Ok((stream, _)) if handlers.len() < 16 => {
                    handlers.push(scope.spawn(|| {
                        let _ = owner.handle(stream);
                    }));
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Err(e) => return Err(e.into()),
            }
        }
        record(&root, "draining");
        Ok(())
    });
    drop(listener);
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.dev() == initial.dev() && m.ino() == initial.ino())
    {
        fs::remove_file(path)?;
    }
    record(&root, "stopped");
    result
}

fn assignment(owner: &dyn waing_host::orchestration::RunOwner, v: &Value) -> Result<Value> {
    let field = |key: &str| v[key].as_str().filter(|s| !s.is_empty()).ok_or_else(denied);
    match field("operation")? {
        "task" => owner.task_record(field("task")?),
        "reserve" => {
            let intent = &v["intent"];
            let task = field("task")?;
            let root = Path::new(field("root")?);
            let request = field("request")?;
            if !root.is_absolute()
                || !request.starts_with("item:")
                || intent["spec"]["role"] != "reader"
                || intent.get("output").is_some()
                || intent.get("model").is_some()
            {
                return Err(denied());
            }
            let reservation = owner.reserve(task, root, request, intent)?;
            Ok(
                json!({"attempt":reservation.attempt_id,"worker":reservation.worker_id,"delivery":reservation.delivery_id}),
            )
        }
        "receipt" => owner.receipt(field("request")?),
        "cancel" => owner
            .cancel(field("worker")?, field("request")?)
            .map(|_| Value::Null),
        "accepted" => owner.accepted_output(field("report")?).map(|r| json!(r)),
        _ => Err(denied()),
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use std::io::BufRead;
    use std::time::Instant;

    fn profile() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path().canonicalize().unwrap();
        drop(Supervisor::open(&agent.join("coordination"), "local").unwrap());
        (temp, agent)
    }

    #[test]
    fn startup_waits_for_the_owner_to_replace_a_stale_socket() {
        let (_temp, agent) = profile();
        let root = agent.join("coordination");
        let path = root.join("managed.sock");
        drop(UnixListener::bind(&path).unwrap());
        assert_eq!(inspect(&agent, None), Ok(None));
        let startup = Startup::prepare(&agent).unwrap();
        let owner = Supervisor::open(&root, "local").unwrap();
        assert_eq!(inspect(&agent, None), Err("managed_unavailable"));
        assert!(Startup::prepare(&agent).is_err());
        let deadline = Instant::now() + Duration::from_secs(3);
        assert_eq!(startup.probe(deadline).unwrap(), None);
        assert!(path.exists());
        clear_stale(&root, &owner).unwrap();
        assert_eq!(startup.probe(deadline).unwrap(), None);
        let listener = UnixListener::bind(&path).unwrap();
        let instance = Supervisor::request_id().unwrap();
        let daemon = Owner { host: owner, instance: instance.clone(), started: Instant::now(),
            draining: AtomicBool::new(false), active: Mutex::default() };
        let thread = std::thread::spawn(move || {
            daemon.handle(listener.accept().unwrap().0).unwrap();
            assert!(!daemon.draining.load(Ordering::Acquire));
        });
        let ready = startup.probe(deadline).unwrap().unwrap();
        assert_eq!(ready["instance"], instance);
        assert_eq!(ready["ready"], true);
        assert_eq!(ready["grants"], 0);
        assert!(ready["ageSeconds"].is_u64());
        thread.join().unwrap();
    }

    #[test]
    fn startup_rejects_foreign_or_invalid_endpoints() {
        let (_temp, agent) = profile();
        let path = agent.join("coordination/managed.sock");
        let startup = Startup::prepare(&agent).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        drop(UnixListener::bind(&path).unwrap());
        assert!(startup.probe(deadline).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"foreign").unwrap();
        assert!(startup.probe(deadline).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"foreign");
        fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let thread = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            writeln!(stream,"{}",json!({"waingd":1,"instance":Supervisor::request_id().unwrap(),"build":"wrong"})).unwrap();
        });
        assert!(startup.probe(deadline).is_err());
        thread.join().unwrap();
    }

    #[test]
    fn startup_deadline_bounds_incomplete_responses() {
        let (_temp, agent) = profile();
        let startup = Startup::prepare(&agent).unwrap();
        let listener = UnixListener::bind(agent.join("coordination/managed.sock")).unwrap();
        let thread = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            writeln!(stream,"{}",json!({"waingd":1,"instance":Supervisor::request_id().unwrap(),"build":waing_host::VERSION})).unwrap();
            let mut line = String::new();
            std::io::BufReader::new(&stream).read_line(&mut line).unwrap();
            stream.write_all(b"{").unwrap();
            std::thread::sleep(Duration::from_millis(400));
        });
        let start = Instant::now();
        assert!(startup.probe(start + Duration::from_millis(150)).is_err());
        assert!(start.elapsed() < Duration::from_millis(400));
        thread.join().unwrap();
    }
}
