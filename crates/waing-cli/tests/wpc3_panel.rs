#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Build waing, waing-bots-host and waing-runner together first.
//! Exercise a private installation with a real host and runner. Only the
//! provider is simulated, on a loopback socket that counts every connection.
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    os::fd::FromRawFd,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::sleep,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(15);

struct Install {
    _dir: tempfile::TempDir,
    home: PathBuf,
    provider: TcpListener,
}

impl Install {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wpc3-")
            .tempdir_in(crate::socket_scratch::root())
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        fs::create_dir(home.join("bin")).unwrap();
        let cli = std::env::var_os("WAING_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
        for name in ["waing", "waing-bots-host", "waing-runner"] {
            let src = cli.with_file_name(name);
            fs::copy(&src, home.join("bin").join(name))
                .unwrap_or_else(|e| panic!("install {src:?}: {e}"));
        }
        #[cfg(feature = "bots-only")]
        fs::copy(env!("CARGO_BIN_EXE_waing-bots"), home.join("bin/waing-bots")).unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        provider.set_nonblocking(true).unwrap();
        Self {
            _dir: dir,
            home,
            provider,
        }
    }

    fn command(&self) -> Command {
        self.command_for("waing")
    }

    fn command_for(&self, name: &str) -> Command {
        let mut cmd = Command::new(self.home.join("bin").join(name));
        cmd.current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env(
                "WAING_TEST_LOOPBACK_PORT",
                self.provider.local_addr().unwrap().port().to_string(),
            );
        cmd
    }

    fn cli(&self, action: &str, input: Value) -> Value {
        let mut child = self
            .command()
            .args(["bots", "--action", action, "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if !input.is_null() {
            serde_json::to_writer(child.stdin.take().unwrap(), &input).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "bots {action}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn list(&self) -> Value {
        self.cli("list", Value::Null)
    }

    fn app(&self) -> App {
        let mut cmd = self.command();
        cmd.args([
            "--provider",
            "openai",
            "--model",
            "gpt-5.4",
            "--approve",
            "--no-session",
        ])
        .env("OPENAI_API_KEY", "synthetic-loopback-only");
        App::start(cmd)
    }

    // Accept exactly one request at the point where a send is expected. Leave
    // the listener open between turns so even a late duplicate is observable.
    fn answer(&self, app: &App, reply: &str) -> Value {
        self.respond(Some(app), &[
            json!({"type":"response.output_text.delta","delta":reply}),
            json!({"type":"response.completed","response":{"id":format!("resp_{reply}"),"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":reply}]}]}}),
        ])["input"].clone()
    }

    fn respond(&self, app: Option<&App>, frames: &[Value]) -> Value {
        let deadline = Instant::now() + WAIT;
        let mut stream = loop {
            match self.provider.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "no provider request: {}",
                        app.map(App::text).unwrap_or_default()
                    );
                    sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("loopback: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let (mut headers, mut byte) = (vec![], [0]);
        while !headers.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let headers = String::from_utf8(headers).unwrap().to_lowercase();
        assert!(headers.starts_with("post /v1/responses "));
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for frame in frames {
            write!(stream, "data: {frame}\n\n").unwrap();
        }
        body
    }

    fn no_request(&self) {
        assert!(
            matches!(self.provider.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
            "unexpected provider connection"
        );
    }

    #[cfg(target_os = "linux")]
    fn stop_host(&self) {
        // The host and runners start separate sessions. Match only binaries
        // installed in this test's randomly named private directory.
        let prefix = self.home.display().to_string().replace('.', "[.]");
        let _ = Command::new("/usr/bin/pkill")
            .args([
                "-f",
                &format!("^{prefix}/bin/(waing-bots-host serve(-app|-managed)?|waing-runner) "),
            ])
            .status();
    }

    #[cfg(target_os = "macos")]
    fn stop_host(&self) {
        let socket = self.home.join(".waing/agent/bots/host.sock");
        if self.stop_peer(&socket, "waing-bots-host") {
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline && self.host_running() {
                sleep(Duration::from_millis(20));
            }
        }
    }

    // The sandbox cannot enumerate processes. Only signal a peer of a private
    // fixture socket whose executable is the copy belonging to this install.
    #[cfg(target_os = "macos")]
    fn stop_peer(&self, socket: &std::path::Path, binary: &str) -> bool {
        use std::os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, fs::{FileTypeExt, MetadataExt}, net::UnixStream},
        };

        let Ok(meta) = fs::symlink_metadata(socket) else { return false };
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        // The host publishes its private socket via a second hard link.
        // Each engine binds its session socket directly.
        let links = match binary {
            "waing-bots-host" => 2,
            "waing-runner" => 1,
            _ => return false,
        };
        if !meta.file_type().is_socket() || meta.uid() != uid || meta.nlink() != links {
            return false;
        }
        let Ok(peer) = UnixStream::connect(socket) else { return false };
        let (mut user, mut group) = (0, 0);
        // SAFETY: the peer is open and both outputs are writable.
        if unsafe { libc::getpeereid(peer.as_raw_fd(), &mut user, &mut group) } != 0 || user != uid {
            return false;
        }
        let mut pid: libc::pid_t = 0;
        let size = std::mem::size_of_val(&pid) as libc::socklen_t;
        let mut len = size;
        // SAFETY: peer stays open and the buffer holds exactly one pid_t.
        let rc = unsafe {
            libc::getsockopt(peer.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID,
                std::ptr::addr_of_mut!(pid).cast(), &mut len)
        };
        if rc != 0 || len != size || pid <= 1 {
            return false;
        }
        let mut path = [0u8; 4096];
        // SAFETY: path is writable for the supplied buffer length.
        let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        let expected = self.home.join("bin").join(binary);
        if n <= 0 || path.get(..n as usize) != Some(expected.as_os_str().as_bytes()) {
            return false;
        }
        // SAFETY: the peer remains open and the PID and executable match.
        unsafe { libc::kill(pid, libc::SIGTERM) == 0 }
    }

    // Only final teardown may end a surviving runner. Mid-test host crashes
    // deliberately leave it available for the replacement host to reattach.
    #[cfg(target_os = "macos")]
    fn stop_runners(&self) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let engines = self.home.join(".waing/agent/bots/engines");
        let entries = match fs::read_dir(&engines) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if !entry.file_type()?.is_dir() || name.len() != 32
                || !name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
            {
                continue;
            }
            let dir = File::open(entry.path())?;
            let released = || match dir.try_lock_shared() {
                Ok(()) => Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                Err(std::fs::TryLockError::Error(e)) => Err(e),
            };
            if released()? {
                continue;
            }

            // Use the same short Darwin path as the supervisor. The full
            // temporary path can exceed the Unix socket address limit.
            let meta = dir.metadata()?;
            let short = PathBuf::from(format!("/.vol/{}/{}", meta.dev(), meta.ino()));
            let pinned = short.metadata()?;
            if (pinned.dev(), pinned.ino()) != (meta.dev(), meta.ino()) {
                return Err(std::io::Error::other("session directory changed"));
            }
            for socket in fs::read_dir(&short)? {
                let socket = socket?;
                let name = socket.file_name();
                let Some(name) = name.to_str() else { continue };
                let generation = name.strip_prefix("engine-")
                    .and_then(|s| s.strip_suffix(".sock"))
                    .and_then(|s| s.parse::<u64>().ok());
                if (name == "engine.sock" || generation.is_some_and(|g| g > 1))
                    && self.stop_peer(&socket.path(), "waing-runner")
                {
                    break;
                }
            }
            let deadline = Instant::now() + WAIT;
            while !released()? {
                if Instant::now() >= deadline {
                    return Err(std::io::Error::other("runner retained session lease"));
                }
                sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }

    fn host_running(&self) -> bool {
        // store::open keeps the exclusive directory lock in Host.directory.
        // ipc::Endpoint can replace host.lock while that writer is still alive.
        // Probe the stable directory without renewing the listener lease.
        let state = self.home.join(".waing/agent/bots");
        let dir = match File::open(state) {
            Ok(dir) => dir,
            Err(e) if e.kind() == ErrorKind::NotFound => return false,
            Err(e) => panic!("open fixture state: {e}"),
        };
        match dir.try_lock_shared() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(e)) => panic!("probe host lock: {e}"),
        }
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        self.stop_host();
        #[cfg(target_os = "macos")]
        if let Err(error) = self.stop_runners() {
            if !std::thread::panicking() {
                panic!("fixture runner cleanup failed: {error}");
            }
            eprintln!("fixture runner cleanup failed: {error}");
        }
    }
}

struct App {
    child: Child,
    master: File,
    seen: Arc<Mutex<Vec<u8>>>,
}

impl App {
    fn start(cmd: Command) -> Self {
        Self::start_until(cmd, "waing>")
    }

    fn start_until(mut cmd: Command, expected: &str) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 160,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty supplies two fresh descriptors transferred to File.
        let (master, slave) = unsafe {
            let none = std::ptr::null_mut();
            assert_eq!(
                libc::openpty(&mut master, &mut slave, none, none.cast(), &mut size),
                0
            );
            for fd in [master, slave] {
                assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let end = || Stdio::from(slave.try_clone().unwrap());
        let child = cmd
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .unwrap();
        let seen = Arc::new(Mutex::new(vec![]));
        let (mut reader, log) = (master.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                log.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        let app = Self {
            child,
            master,
            seen,
        };
        app.wait(expected);
        app
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    // A redraw can also include the previous main-chat notices above the
    // active panel. Only the transcript below the title belongs to this chat.
    fn transcript(&self, title: &str) -> String {
        self.text()
            .rsplit_once(title)
            .unwrap()
            .1
            .split_once("Send message")
            .unwrap()
            .0
            .to_owned()
    }

    fn wait(&self, expected: &str) {
        let deadline = Instant::now() + WAIT;
        while !self.text().contains(expected) {
            assert!(
                Instant::now() < deadline,
                "expected {expected:?}, saw {:?}",
                self.text()
            );
            sleep(Duration::from_millis(20));
        }
    }

    fn press(&mut self, keys: &str) {
        self.seen.lock().unwrap().clear();
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    fn step(&mut self, keys: &str, expected: &str) {
        self.press(keys);
        self.wait(expected);
        // Panels discard input until the terminal has fallen quiet.
        sleep(Duration::from_millis(300));
    }

    fn settings(&mut self) {
        self.step("/bots\r", "Settings");
        self.step("\x1b[B\r", "Bots · Settings");
    }

    fn atlas(&mut self) {
        self.step("/bots\r", "Settings");
        self.step("\r", "Bots · List");
        self.wait("Atlas");
        self.step("\r", "Bots · Atlas");
        self.wait("Open Home");
    }

    fn open_home(&mut self) {
        self.atlas();
        self.step("\r", "Home · Atlas");
        self.wait("Send message");
    }

    fn compose(&mut self) {
        self.step("\r", "Message for Atlas");
    }

    fn send(&mut self, install: &Install, question: &str, reply: &str) -> Value {
        self.compose();
        install.no_request();
        self.press(&format!("{question}\r"));
        let input = install.answer(self, reply);
        self.wait(reply);
        self.wait("waing>");
        install.no_request();
        input
    }

    fn exit(mut self) {
        self.press("/exit\r");
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "exit: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "exit: {:?}", self.text());
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn create_and_typed_rename_save_the_same_bot_as_the_cli() {
    let panel = Install::new();
    let mut app = panel.app();
    app.settings();
    app.step("\x1b[B\r", "Created New bot");
    let made = panel.list();
    assert_eq!(made["bots"].as_array().unwrap().len(), 1);
    assert_eq!(made["bots"][0]["name"], "New bot");
    assert_eq!(made["bots"][0]["paused"], false);

    app.settings();
    app.wait("Pause New bot");
    app.step("\x1b[B\x1b[B\x1b[B\r", "New name");
    app.step("Atlas\r", "Renamed Atlas");
    app.exit();
    let mut from_panel = panel.list();
    assert_eq!(from_panel["bots"][0]["id"], made["bots"][0]["id"]);
    assert_eq!(from_panel["bots"][0]["name"], "Atlas");
    panel.no_request();

    let script = Install::new();
    let bot = script.cli("bots.create", json!({"name":""}));
    script.cli(
        "bots.update",
        json!({"botId":bot["bot"]["id"],"updates":{"name":"Atlas"}}),
    );
    let mut from_cli = script.list();
    for view in [&mut from_panel, &mut from_cli] {
        view["bots"][0].as_object_mut().unwrap().remove("id");
    }
    assert_eq!(from_panel["bots"], from_cli["bots"]);
    assert_eq!(from_panel["enabled"], from_cli["enabled"]);
    script.no_request();
}

#[test]
fn home_reopens_after_process_death_and_continues_without_repeating_a_send() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.open_home();
    let first = app.send(&install, "first-planet", "orbit-one");
    assert!(first.to_string().contains("first-planet"));
    let before = install.list();
    drop(app); // SIGKILL, without /exit
    install.stop_host();

    let mut reopened = install.app();
    reopened.open_home();
    let after = install.list();
    assert_ne!(before["host"]["instance"], after["host"]["instance"]);
    assert_eq!(before["bots"], after["bots"]);
    let shown = reopened.transcript("Home · Atlas");
    assert!(shown.contains("first-planet"), "{shown}");
    assert_eq!(shown.matches("orbit-one").count(), 1, "{shown}");
    let next = reopened.send(&install, "second-planet", "orbit-two");
    reopened.exit();
    let history = next.to_string();
    for text in ["first-planet", "orbit-one", "second-planet"] {
        assert_eq!(history.matches(text).count(), 1, "{history}");
    }
    install.no_request();
}

#[test]
fn skip_stops_a_send_in_an_already_open_peer_until_switched_on() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut peer = install.app();
    peer.open_home();
    peer.compose();

    let mut owner = install.app();
    owner.settings();
    owner.step("\r", "Confirm");
    // A confirmation takes a typed answer; Enter alone cancels (UI-19).
    owner.step("1\r", "Bots are off");
    assert_eq!(install.list()["enabled"], false);
    peer.step("should-never-run\r", "Bots are off");
    peer.exit();
    install.no_request();

    owner.settings();
    owner.wait("Bots are off");
    owner.step("\r", "Bots are on");
    assert_eq!(install.list()["enabled"], true);
    owner.open_home();
    assert!(!owner.text().contains("should-never-run"));
    let sent = owner.send(&install, "after-switch", "enabled-reply");
    assert!(sent.to_string().contains("after-switch"));
    assert!(!sent.to_string().contains("should-never-run"));
    owner.exit();
    install.no_request();
}

#[test]
fn last_peer_releases_the_host_and_reopening_preserves_the_roster() {
    let install = Install::new();
    let mut first = install.app();
    first.settings();
    first.step("\x1b[B\r", "Created New bot");
    let initial = install.list();
    assert_eq!(initial["bots"][0]["name"], "New bot");
    assert!(install.host_running());

    let mut second = install.app();
    second.settings();
    second.wait("Pause New bot");
    second.wait("0 unfinished");
    second.step("\x1b", "waing>");
    assert_eq!(install.list()["host"], initial["host"]);
    first.exit();
    // A single remaining peer protects the host even while idle.
    sleep(Duration::from_millis(3500));
    assert!(install.host_running());
    assert_eq!(install.list()["host"], initial["host"]);
    drop(second); // SIGKILL must release the last lease too.
    let deadline = Instant::now() + Duration::from_secs(8);
    while install.host_running() {
        assert!(Instant::now() < deadline, "host survived both peers");
        sleep(Duration::from_millis(100));
    }

    let mut reopened = install.app();
    reopened.settings();
    reopened.wait("Pause New bot");
    let current = install.list();
    assert_ne!(current["host"], initial["host"]);
    assert_eq!(current["bots"], initial["bots"]);
    reopened.step("\x1b", "waing>");
    reopened.exit();
    install.no_request();
}

#[test]
fn escape_discards_typed_rename_without_prompting_or_mutating() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.settings();
    let before = install.list();
    app.step("\x1b[B\x1b[B\x1b[B\r", "New name");
    app.step("discard-me", "discard-me");
    app.step("\x1b", "waing>");
    // A leaked draft would prefix this command and submit a main-chat turn.
    app.settings();
    app.wait("Pause Atlas");
    app.step("\x1b", "waing>");
    app.exit();
    let after = install.list();
    assert_eq!(after["bots"], before["bots"]);
    assert_eq!(after["revision"], before["revision"]);
    install.no_request();
}

#[test]
fn avatar_is_saved_and_shown_on_reopen_without_calling_a_provider() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.settings();
    app.wait("Avatar");
    app.step("\x1b[B\x1b[B\x1b[B\x1b[B\x1b[B\r", "New avatar");
    app.step("mascot:A1\r", "Updated avatar");
    app.exit();

    let mut reopened = install.app();
    reopened.settings();
    reopened.wait("mascot:A1");
    reopened.step("\x1b", "waing>");
    reopened.exit();
    install.no_request();
}

#[test]
fn side_chat_and_home_keep_separate_histories() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.open_home();
    app.send(&install, "home-question", "home-answer");

    app.atlas();
    app.wait("New side chat");
    app.step("\x1b[B\r", "Created side chat");
    app.atlas();
    app.step("\x1b[B\x1b[B\r", "Side chat · Atlas");
    app.wait("Send message");
    assert!(!app.transcript("Side chat · Atlas").contains("home-answer"));
    let side = app
        .send(&install, "side-question", "side-answer")
        .to_string();
    assert!(side.contains("side-question"));
    assert!(!side.contains("home-question") && !side.contains("home-answer"));

    app.open_home();
    let shown = app.transcript("Home · Atlas");
    assert!(
        shown.contains("home-answer") && !shown.contains("side-answer"),
        "{shown}"
    );
    let home = app
        .send(&install, "home-followup", "home-again")
        .to_string();
    assert!(home.contains("home-answer") && home.contains("home-followup"));
    assert!(!home.contains("side-question") && !home.contains("side-answer"));
    app.exit();
    install.no_request();
}

#[test]
fn killing_the_app_and_host_during_a_provider_call_preserves_the_claim_without_retry() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.open_home();
    app.compose();
    app.press("pending-planet\r");
    let deadline = Instant::now() + WAIT;
    let mut socket = loop {
        match install.provider.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no provider request");
                sleep(Duration::from_millis(15));
            }
            Err(e) => panic!("{e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let mut received = Vec::new();
    while !received
        .windows("pending-planet".len())
        .any(|s| s == b"pending-planet")
    {
        let mut buf = [0; 2048];
        let n = socket.read(&mut buf).unwrap();
        assert!(n > 0 && received.len() < 1 << 20);
        received.extend_from_slice(&buf[..n]);
    }
    // Keep the session directory open so unlinking the temporary home cannot
    // hide a runner that still owns the exclusive directory lease.
    #[cfg(target_os = "macos")]
    let session = {
        let engines = install.home.join(".waing/agent/bots/engines");
        let mut active = fs::read_dir(engines).unwrap().filter_map(|entry| {
            let path = entry.unwrap().path();
            if !path.join("engine.sock").exists() {
                return None;
            }
            let dir = File::open(path).unwrap();
            matches!(dir.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock))
                .then_some(dir)
        });
        let session = active.next().expect("pending request has a live runner");
        assert!(active.next().is_none(), "unexpected second active session");
        session
    };
    drop(app);
    install.stop_host();
    drop(socket);
    let mut reopened = install.app();
    reopened.open_home();
    let transcript = reopened.transcript("Home · Atlas");
    assert_eq!(transcript.matches("pending-planet").count(), 1);
    assert!(
        transcript.contains("Unconfirmed") || transcript.contains("Interrupted"),
        "{transcript}"
    );
    install.no_request();
    reopened.step("\x1b", "waing>");
    reopened.exit();
    install.no_request();
    #[cfg(target_os = "macos")]
    {
        drop(install);
        session.try_lock_shared().expect("runner survived fixture teardown");
    }
}

#[test]
fn making_a_side_chat_home_retires_an_already_open_composer() {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut stale = install.app();
    stale.open_home();
    stale.compose();
    let mut owner = install.app();
    owner.atlas();
    owner.step("\x1b[B\r", "Created side chat");
    owner.atlas();
    owner.step("\x1b[B\x1b[B\r", "Side chat · Atlas");
    owner.send(&install, "new-place", "side-only");
    owner.atlas();
    owner.step("\x1b[B\x1b[B\r", "Side chat · Atlas");
    owner.step("\x1b[B\r", "Confirm");
    owner.step("1\r", "Updated Home");
    stale.step("must-not-leak\r", "chat_replaced");
    install.no_request();
    stale.exit();
    owner.exit();
    install.stop_host();
    let mut reopened = install.app();
    reopened.open_home();
    let visible = reopened.transcript("Home · Atlas");
    assert!(visible.contains("side-only") && !visible.contains("must-not-leak"));
    reopened.step("\x1b", "waing>");
    reopened.exit();
    install.no_request();
}

#[path = "wpc5/items.rs"]
mod item_controls;

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;

#[test]
fn bare_terminal_requires_explicit_setup_and_starts_offline_chat() {
    let install = Install::new();
    let mut app = App::start_until(install.command(), "Choose a session");
    app.wait("Choose a session");
    app.step("offline\r", "waing>");
    app.step("offline first turn\r", "offline first turn");
    app.exit();
    install.no_request();

    let mut cancelled = App::start_until(install.command(), "Choose a session");
    cancelled.wait("Choose a session");
    cancelled.press("cancel\r");
    let deadline = Instant::now() + WAIT;
    while cancelled.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(20));
    }
    install.no_request();
}

#[test]
fn named_chat_keeps_two_turns_and_never_resends_on_reopen() {
    let install = Install::new();
    for name in ["Atlas", "Iris"] {
        install.cli("bots.create", json!({"name":name}));
    }
    let open = |name: &str| {
        let mut command = install.command();
        command.args(["bots", "chat", name, "--approve", "--provider", "openai", "--model", "gpt-5.4"]);
        App::start_until(command, "Home ·")
    };
    let mut atlas = open("Atlas");
    for (question, reply) in [("one", "answer-one"), ("two", "answer-two")] {
        atlas.press(&format!("{question}\r"));
        install.answer(&atlas, reply);
        atlas.wait(reply);
    }
    atlas.exit();
    let iris = open("Iris");
    assert!(!iris.text().contains("answer-one"));
    iris.exit();
    let reopened = open("Atlas");
    reopened.wait("answer-one");
    reopened.wait("answer-two");
    reopened.exit();
    install.no_request();
}

#[cfg(feature = "bots-only")]
#[test]
fn a_managed_recipient_replies_once_after_the_approving_client_exits() {
    let install = Install::new();
    let mut host = Command::new(install.home.join("bin/waing-bots-host"))
        .env_clear().current_dir(&install.home)
        .arg("serve-managed").arg(install.home.join(".waing/agent"))
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().unwrap();
    let deadline = Instant::now() + WAIT;
    while !install.home.join(".waing/agent/bots/host.sock").exists() {
        assert!(Instant::now() < deadline && host.try_wait().unwrap().is_none());
        sleep(Duration::from_millis(20));
    }
    let run = |args: &[&str], input: Value, success: bool| {
        let mut child = install.command_for("waing-bots").args(["bots"]).args(args)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        if !input.is_null() {
            serde_json::to_writer(child.stdin.take().unwrap(), &input).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let call = |args: &[&str]| run(args, Value::Null, true);
    let create = |name: &str| {
        let bot = run(&["create"], json!({"name":name}), true)["bot"]["id"].as_str().unwrap().to_owned();
        let session = call(&["home", &bot])["session"].clone();
        (bot, session)
    };
    let (atlas, _) = create("Atlas");
    let (iris, session) = create("Iris");
    let item = "a".repeat(32);
    call(&["orchestration", "item", "add", "--board", &atlas, "--operation-id", &item, "--text", "Check totals"]);
    let transfer = call(&["orchestration", "item", "reassign", &item, "--board", &atlas, "--expected-version", "0", "--to", "bot:Iris"]);
    let message = &transfer["handoff"]["message_id"];
    let inbox = |bot: &str| call(&["orchestration", "inbox", "--board", bot])["messages"].clone();
    assert_eq!(inbox(&iris)[0]["message_id"], *message);
    let request = json!({"botId":iris,"sessionId":session,"itemId":item,"messageId":message});
    let approve = ["handoff-approve","--approve","--provider","openai","--model","gpt-5.4","--mail-tools"];
    run(&approve[..6], request.clone(), false);
    let mut wrong = request.clone();
    wrong["itemId"] = json!("b".repeat(32));
    assert!(run(&approve, wrong, false)["error"].is_string());
    install.no_request();
    assert_eq!(run(&approve, request.clone(), true)["delivery"], "reserved");
    let complete = |output: Value| json!({"type":"response.completed","response":{"status":"completed","output":[output]}});
    let first = install.respond(None, &[complete(json!({"type":"function_call","call_id":"answer",
        "name":"bot_mail_reply","arguments":json!({"body":"I have it"}).to_string()}))]);
    assert!(first["tools"].as_array().unwrap().iter().any(|tool| tool["name"]=="bot_mail_reply"));
    install.respond(None, &[complete(json!({"type":"message","content":[{"type":"output_text","text":"Handoff accepted"}]}))]);
    let replies = inbox(&atlas);
    assert_eq!(replies.as_array().unwrap().len(), 1);
    assert_eq!(replies[0]["root"], *message);
    assert_eq!(replies[0]["itemId"], item);
    assert_eq!(replies[0]["body"], "I have it");
    let database = rusqlite::Connection::open_with_flags(
        install.home.join(".waing/agent/bots/bots.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let settled: bool = database.query_row(
            "SELECT state='settled' AND receipt IS NOT NULL FROM bot_mail_delivery WHERE message=?",
            [message.as_str().unwrap()], |row| row.get(0)).unwrap();
        if settled { break; }
        assert!(Instant::now() < deadline, "missing delivery receipt");
        sleep(Duration::from_millis(20));
    }
    assert!(run(&approve, request.clone(), false)["error"].is_string());
    install.no_request();
    let status = Command::new(install.home.join("bin/waing-bots-host")).env_clear()
        .arg("service-status").arg(install.home.join(".waing/agent")).output().unwrap();
    let data: Value = serde_json::from_slice(&status.stdout).unwrap();
    let stop = Command::new(install.home.join("bin/waing-bots-host")).env_clear()
        .arg("service-stop").arg(install.home.join(".waing/agent"))
        .arg(data["instance"].as_str().unwrap()).output().unwrap();
    assert!(stop.status.success());
    assert!(host.wait().unwrap().success());
    let engine = install.home.join(".waing/agent/bots/engines").join(session.as_str().unwrap());
    assert!(engine.join("sdk.sqlite3").is_file());
    assert!(!engine.join("engine.sock").exists(), "a stopped service left a dead engine endpoint");
}
