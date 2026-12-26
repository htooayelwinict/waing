//! Engine-owned tmux sessions against a real tmux server. Each test runs its
//! own private server in a temporary directory and ends it afterwards, so the
//! user's server is never used. Gate runners set WAING_TEST_RUNNER or
//! WAING_REQUIRE_TMUX. Only local runs can skip when tmux is missing.
#![cfg(unix)]
#[allow(dead_code)]
mod parity_tools_support;
#[path = "processes_tmux/workspace_tool.rs"]
mod workspace_tool;
use parity_tools_support::{Held, hold};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use waing_host::processes::tmux::*;

fn program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    Tmux::find(&path).or_else(|| {
        [
            "/opt/homebrew/bin/tmux",
            "/usr/local/bin/tmux",
            "/usr/bin/tmux",
        ]
        .map(PathBuf::from)
        .into_iter()
        .find(|p| p.exists())
    })
}

#[test]
#[should_panic(expected = "tmux is required for gate runs")]
fn missing_tmux_fails_gate_runs() {
    let _ = Server::from_program(None, true);
}

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/macos_process.rs"]
#[allow(dead_code)]
mod macos_process;

/// A private server, ended when dropped.
struct Server {
    #[cfg(target_os = "macos")]
    observed: std::sync::Mutex<macos_process::Waiters>,
    program: PathBuf,
    socket: PathBuf,
    dir: tempfile::TempDir,
}
impl Server {
    fn new() -> Option<Self> {
        Self::from_program(
            program(),
            std::env::var_os("WAING_TEST_RUNNER").is_some()
                || std::env::var_os("WAING_REQUIRE_TMUX").is_some(),
        )
    }
    fn from_program(program: Option<PathBuf>, required: bool) -> Option<Self> {
        let Some(program) = program else {
            use std::io::Write;
            assert!(
                !required,
                "tmux is required for gate runs but was not found"
            );
            // Write directly so the skip remains visible with libtest capture.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED processes_tmux: no tmux program on PATH or in the usual places"
            );
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let spool = dir.path().join("spool");
        fs::create_dir(&spool).unwrap();
        fs::set_permissions(&spool, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        Some(Self {
            #[cfg(target_os = "macos")]
            observed: Default::default(),
            program,
            socket,
            dir,
        })
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn tmux(&self) -> Tmux {
        Tmux::new(&self.program, Some(&self.socket)).unwrap()
    }
    fn reattach(&self, record: Record) -> Result<TmuxSession, TmuxError> {
        TmuxSession::reattach(&self.tmux(), &self.path().join("spool"), record, 1 << 20)
    }
    /// A tmux command run behind the engine's back, as another user would.
    fn raw(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(&self.program)
            .args(["-f", "/dev/null", "-S"])
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into(),
        )
    }
    fn exists(&self, name: &str) -> bool {
        self.raw(&["has-session", "-t", &format!("={name}")]).0
    }
    fn start(&self, name: &str, script: &str, cap: usize) -> Result<TmuxSession, TmuxError> {
        let spool = self.path().join("spool");
        self.tmux().start(&Start {
            name,
            dir: self.path(),
            argv: &["/bin/bash", "--noprofile", "--norc", "-c", script],
            rows: 24,
            cols: 80,
            spool: &spool,
            cap,
        })
    }
    #[cfg(target_os = "macos")]
    fn reader_jobs(&self) -> String {
        let (ok, jobs) = self.raw(&["show-messages", "-J"]);
        assert!(ok, "private tmux job inventory unavailable");
        jobs
    }

    fn watch_waiter(&self) {
        #[cfg(target_os = "macos")]
        {
            // Keep this private server queryable after the last session exits.
            // Server::drop terminates it. No additional session is created.
            assert!(self.raw(&["set-option", "-s", "exit-empty", "off"]).0);
            self.observed.lock().unwrap().arm(&self.path().join("spool"), || self.reader_jobs());
        }
    }

    #[cfg(target_os = "macos")]
    fn waiters(&self) -> usize {
        self.observed.lock().unwrap().remaining(&self.path().join("spool"), || self.reader_jobs())
    }

    #[cfg(target_os = "macos")]
    fn waiter_fifos(&self) -> std::collections::BTreeSet<String> {
        self.observed.lock().unwrap().live()
    }

    #[cfg(not(target_os = "macos"))]
    /// Processes whose command line names this server's spool, such as the
    /// engine-death waiter.
    fn waiters(&self) -> usize {
        let spool = self.path().join("spool");
        let spool = spool.to_str().unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            let out = Command::new("/bin/ps")
                .args(["-ax", "-o", "command="])
                .output()
                .unwrap();
            let count = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|line| line.contains(spool))
                .count();
            if count == 0 || Instant::now() >= end {
                return count;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(target_os = "macos"))]
    /// The FIFOs named by the engine-death waiters now running.
    fn waiter_fifos(&self) -> std::collections::BTreeSet<String> {
        let spool = self.path().join("spool");
        let spool = spool.to_str().unwrap();
        let out = Command::new("/bin/ps")
            .args(["-ax", "-o", "command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split(|c: char| c.is_whitespace() || c == '\'')
            .filter(|word| word.starts_with(spool) && word.ends_with(".live"))
            .map(str::to_owned)
            .collect()
    }
    fn spool_files(&self) -> usize {
        fs::read_dir(self.path().join("spool")).unwrap().count()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.raw(&["kill-server"]);
    }
}

impl Server {
    fn home(&self) {
        assert!(
            self.raw(&[
                "new-session",
                "-d",
                "-s",
                "user",
                "-n",
                "home",
                "sleep",
                "60"
            ])
            .0
        );
    }

    fn windows(&self) -> String {
        let (ok, windows) = self.raw(&[
            "list-windows",
            "-t",
            "user",
            "-F",
            "#{window_name} #{window_active} #{pane_id}",
        ]);
        assert!(ok, "lost the user's tmux session");
        windows
    }

    fn window(&self, name: &str) -> TmuxSession {
        self.tmux()
            .start_window(&Start {
                name,
                dir: self.path(),
                argv: &[
                    "/bin/sh",
                    "-c",
                    "printf 'ready\\n'; read line; echo got=$line; exec cat",
                ],
                rows: 24,
                cols: 80,
                spool: &self.path().join("spool"),
                cap: 4096,
            })
            .unwrap()
    }
}

/// handoff/terminal.py plan_terminals and open_terminal on a private server:
/// TMUX selects new-window -d -n work -c workspace and target_of returns %1.
#[test]
fn window_matches_reference_handoff_and_survives_keep() {
    let Some(server) = Server::new() else { return };
    server.home();
    let home = server.windows();
    let mut work = server.window("work");
    until(&mut work, "ready");
    let record = work.keep();
    assert!(record.pane_id().starts_with('%'));
    assert_eq!(
        server.windows(),
        format!("{home}work 0 {}\n", record.pane_id())
    );
    let (ok, dir) = server.raw(&[
        "display-message",
        "-p",
        "-t",
        record.pane_id(),
        "#{pane_current_path}",
    ]);
    assert!(ok);
    assert_eq!(
        fs::canonicalize(dir.trim()).unwrap(),
        server.path().canonicalize().unwrap()
    );
    assert!(server.tmux().sessions().unwrap().is_empty());
    let record = serde_json::from_value(serde_json::to_value(record).unwrap()).unwrap();
    let mut work = server.reattach(record).unwrap();
    work.send("hello", true).unwrap();
    until(&mut work, "got=hello");
    assert_eq!(work.stop(), Ok(Stopped::Ended));
    assert_eq!(server.windows(), home);
    drop(work);
    assert_eq!(server.spool_files(), 0);
}

#[test]
fn window_cleanup_is_scoped_even_with_duplicate_names_and_changed_owner() {
    let Some(server) = Server::new() else { return };
    server.home();
    let home = server.windows();
    let first = server.window("work");
    let mut second = server.window("work");
    drop(first);
    assert_eq!(server.windows().lines().count(), 2);
    assert_eq!(second.status(), Ok(Status::Running));
    assert!(
        server
            .raw(&[
                "set-option",
                "-w",
                "-t",
                "user:work",
                "@waing_window_owner",
                "new-owner"
            ])
            .0
    );
    assert_eq!(second.status(), Err(TmuxError::NotOurs));
    assert_eq!(second.stop(), Err(TmuxError::NotOurs));
    drop(second);
    assert!(server.windows().starts_with(&home));
    assert_eq!(server.windows().lines().count(), 2);
}

fn text(session: &TmuxSession) -> String {
    session.page(0, 51200).unwrap().to_owned()
}
fn until(session: &mut TmuxSession, wanted: &str) {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        session.read().unwrap();
        if text(session).contains(wanted) {
            return;
        }
        assert!(
            Instant::now() < end,
            "missing {wanted:?}: {:?}",
            text(session)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn ended(session: &mut TmuxSession) -> Status {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let status = session.status().unwrap();
        if status != Status::Running {
            return status;
        }
        assert!(Instant::now() < end, "still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn round_trip_reads_ordered_output_and_detects_exit() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start(
            "round",
            "echo READY; read line; echo got=$line; exit 3",
            1 << 20,
        )
        .unwrap();
    server.watch_waiter();
    assert_eq!(s.name(), "round");
    assert!(server.waiters() > 0, "no engine-death waiter");
    until(&mut s, "READY\n");
    s.send("hello", true).unwrap();
    until(&mut s, "got=hello\n");
    assert_eq!(ended(&mut s), Status::Exited(3));
    s.read().unwrap();
    assert_eq!(text(&s), "READY\nhello\ngot=hello\n");
    assert_eq!(s.page(6, 6), Ok("hello\n"));
    assert_eq!(s.send("late", true), Err(TmuxError::Closed));
    assert_eq!(server.tmux().sessions().unwrap(), ["round"]);
    assert_eq!(s.stop(), Ok(Stopped::Ended));
    assert!(!server.exists("round"));
    assert_eq!(s.stop(), Ok(Stopped::AlreadyGone));
    assert_eq!(s.status(), Ok(Status::Gone));
    drop(s);
    assert_eq!(server.spool_files(), 0, "spool left behind");
    assert_eq!(server.waiters(), 0, "a waiter outlived its session");
}

/// Python `test_real_tmux_preserves_fast_command_output_until_explicit_stop`.
#[test]
fn fast_command_output_stays_until_an_explicit_stop() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start("fast", "printf 'TMUX-FAST-OK\\n'", 1 << 20)
        .unwrap();
    assert_eq!(ended(&mut s), Status::Exited(0));
    assert!(s.capture(50).unwrap().contains("TMUX-FAST-OK"));
    s.read().unwrap();
    assert_eq!(text(&s), "TMUX-FAST-OK\n");
    assert_eq!(server.tmux().sessions().unwrap(), ["fast"]);
    assert_eq!(s.stop(), Ok(Stopped::Ended));
    assert_eq!(server.tmux().sessions().unwrap(), Vec::<String>::new());
}

#[test]
fn an_unrelated_session_with_the_same_name_is_never_touched() {
    let Some(server) = Server::new() else { return };
    let mut alive = Held::new(server.path(), "alive");
    let script = format!("cd {:?} && exec {}", server.path(), hold("alive", ""));
    let (ok, _) = server.raw(&["new-session", "-d", "-s", "work", "/bin/sh", "-c", &script]);
    assert!(ok);
    alive.started(1);
    assert_eq!(
        server.start("work", "echo mine", 1 << 20).err(),
        Some(TmuxError::Exists)
    );
    // A session merely starting with the name is not that session either.
    let mut mine = server.start("wor", "sleep 30", 1 << 20).unwrap();
    assert_eq!(server.tmux().sessions().unwrap(), ["wor"]);
    assert_eq!(mine.stop(), Ok(Stopped::Ended));
    assert!(server.exists("work"));
    assert!(alive.held(), "the unrelated session's command was stopped");
    assert_eq!(
        server.spool_files(),
        1,
        "only the live session keeps a spool"
    );
}

/// After a server restart the same name and the same IDs belong to a session
/// the engine never started. Nothing may reach it.
#[test]
fn a_session_reusing_the_name_and_ids_after_a_restart_is_never_touched() {
    let Some(server) = Server::new() else { return };
    let mut mine = server.start("job", "sleep 30", 1 << 20).unwrap();
    let kept = server.start("kept", "sleep 30", 1 << 20).unwrap().keep();
    assert!(server.raw(&["kill-server"]).0);
    // tmux can acknowledge kill-server while the old server still accepts
    // clients. Wait for its private listener to close before reusing the IDs.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        match std::os::unix::net::UnixStream::connect(&server.socket) {
            Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => break,
            Err(e) => panic!("cannot observe private tmux shutdown: {e}"),
            Ok(stream) => drop(stream),
        }
        assert!(Instant::now() < deadline, "private tmux server still listening");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut alive = Held::new(server.path(), "alive");
    let script = format!("cd {:?} && exec {}", server.path(), hold("alive", ""));
    for (name, ids) in [("job", "$0 %0"), ("kept", "$1 %1")] {
        let (ok, created) = server.raw(&[
            "new-session", "-d", "-P", "-F", "#{session_id} #{pane_id}",
            "-s", name, "/bin/sh", "-c", &script,
        ]);
        assert!(ok, "failed to create replacement session {name}");
        assert_eq!(created.trim(), ids, "replacement IDs for {name}");
    }
    alive.started(2);
    assert_eq!(mine.send("x", true), Err(TmuxError::NotOurs));
    assert_eq!(mine.resize(30, 90), Err(TmuxError::NotOurs));
    assert_eq!(mine.capture(5), Err(TmuxError::NotOurs));
    assert_eq!(mine.stop(), Err(TmuxError::NotOurs));
    assert_eq!(server.reattach(kept).err(), Some(TmuxError::NotOurs));
    drop(mine);
    std::thread::sleep(Duration::from_millis(100));
    assert!(server.exists("job") && server.exists("kept"));
    assert!(alive.held(), "a foreign session's command was stopped");
    assert_eq!(server.tmux().sessions().unwrap(), Vec::<String>::new());
}

#[test]
fn a_dropped_handle_ends_its_session_and_command() {
    let Some(server) = Server::new() else { return };
    let mut alive = Held::new(server.path(), "alive");
    let s = server
        .start("dropped", &format!("exec {}", hold("alive", "")), 1 << 20)
        .unwrap();
    alive.started(1);
    drop(s);
    assert!(alive.released(1));
    assert!(!server.exists("dropped"));
    assert_eq!(server.spool_files(), 0);
}

#[test]
fn a_kept_session_outlives_its_handle_and_can_be_taken_back() {
    let Some(server) = Server::new() else { return };
    let mut alive = Held::new(server.path(), "alive");
    let script = format!("echo kept-output; exec {}", hold("alive", ""));
    let kept = server.start("kept", &script, 1 << 20).unwrap();
    server.watch_waiter();
    let record = kept.keep();
    assert_eq!(record.name(), "kept");
    alive.started(1);
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive.held(), "keep did not keep the command");
    let json = serde_json::to_string(&record).unwrap();
    let record: Record = serde_json::from_str(&json).unwrap();
    assert_eq!(server.waiters(), 0, "keep left a waiter behind");
    let mut s = server.reattach(record).unwrap();
    server.watch_waiter();
    until(&mut s, "kept-output\n");
    assert_eq!(s.status(), Ok(Status::Running));
    assert_eq!(s.stop(), Ok(Stopped::Ended));
    assert!(alive.released(1));
    assert_eq!(server.waiters(), 0, "stop left a waiter behind");
}

#[test]
fn input_is_typed_exactly_and_output_controls_are_removed() {
    let Some(server) = Server::new() else { return };
    let script = "stty raw -echo; printf '\\033]0;title\\007\\033[31mREADY\\033[0m\\n'; \
                  head -c 13 | od -An -tx1 | tr -s ' '";
    let mut s = server.start("exact", script, 1 << 20).unwrap();
    until(&mut s, "READY");
    s.send("a\u{3}\u{1b}[A$(x)\t\u{7f}é", false).unwrap();
    until(&mut s, " a9");
    let output = text(&s);
    assert!(output.starts_with("READY"), "{output:?}");
    assert!(
        output.contains(" 61 03 1b 5b 41 24 28 78 29 09 7f c3 a9"),
        "{output:?}"
    );
    assert!(!output.contains('\u{1b}') && !output.contains("title"));
    assert_eq!(ended(&mut s), Status::Exited(0));
}

#[test]
fn resize_reaches_the_command() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start("size", "stty size; read go; stty size", 1 << 20)
        .unwrap();
    until(&mut s, "24 80\n");
    assert_eq!(s.resize(1, 80), Err(TmuxError::Invalid));
    s.resize(40, 120).unwrap();
    s.send("", true).unwrap();
    until(&mut s, "40 120\n");
}

/// A high exit code and the corresponding signal must remain distinguishable.
/// The Python observer accepts a dead pane with either a decimal or empty
/// status. A missing field alone cannot prove how a command ended.
#[test]
fn exit_143_is_not_a_signal_or_an_unknown_exit() {
    let Some(server) = Server::new() else { return };
    let mut session = server.start("numeric", "exit 143", 4096).unwrap();
    assert_eq!(ended(&mut session), Status::Exited(143));
}

#[cfg(target_os = "linux")]
#[test]
fn pane_group_kill_preserves_the_signal() {
    let Some(server) = Server::new() else { return };
    let mut s = server.start("group", "kill -KILL 0", 4096).unwrap();
    let Status::Signalled(signal) = ended(&mut s) else {
        panic!("lost the pane group signal");
    };
    assert!(
        signal == "9" || signal.eq_ignore_ascii_case("kill"),
        "{signal}"
    );
}

#[test]
fn exit_by_signal_is_reported() {
    let Some(server) = Server::new() else { return };
    let mut s = server.start("signal", "kill -TERM $$", 1 << 20).unwrap();
    match ended(&mut s) {
        Status::Signalled(name) => assert!(!name.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn output_beyond_the_bound_is_refused_and_the_prefix_stays() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start(
            "flood",
            "while :; do printf '\\360\\237\\230\\200'; done",
            4098,
        )
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let error = loop {
        match s.read() {
            Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => break error,
        }
        assert!(Instant::now() < end, "never bounded");
    };
    assert_eq!(error, TmuxError::OutputLimit);
    assert_eq!(s.read(), Err(TmuxError::OutputLimit));
    let prefix = text(&s);
    assert_eq!(prefix.len(), 4096);
    assert!(prefix.chars().all(|c| c == '😀'));
    std::thread::sleep(Duration::from_millis(300));
    let spool = fs::read_dir(server.path().join("spool"))
        .unwrap()
        .next()
        .unwrap();
    let size = spool.unwrap().metadata().unwrap().len();
    // The kernel's file size limit, in blocks of 512 or 1024 bytes.
    assert!(size <= 2 * (4 * 4098 + 512), "spool grew to {size}");
}

#[test]
fn requests_are_checked_before_tmux_runs() {
    let missing = Tmux::new(Path::new("/nonexistent/tmux"), None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let start = |name: &str, argv: &[&str], rows: u16, spool: &Path| {
        missing
            .start(&Start {
                name,
                dir: dir.path(),
                argv,
                rows,
                cols: 80,
                spool,
                cap: 64,
            })
            .err()
    };
    let bash = ["/bin/bash", "-c", "true"];
    for name in ["", "-x", "a b", "a:b", "a.b", &"x".repeat(65)] {
        assert_eq!(
            start(name, &bash, 24, dir.path()),
            Some(TmuxError::Invalid),
            "{name}"
        );
    }
    assert_eq!(
        start("ok", &["bash"], 24, dir.path()),
        Some(TmuxError::Invalid)
    );
    assert_eq!(start("ok", &[], 24, dir.path()), Some(TmuxError::Invalid));
    assert_eq!(start("ok", &bash, 1, dir.path()), Some(TmuxError::Invalid));
    let quoted = dir.path().join("it's");
    fs::create_dir(&quoted).unwrap();
    assert_eq!(start("ok", &bash, 24, &quoted), Some(TmuxError::Invalid));
    assert_eq!(
        start("ok", &bash, 24, Path::new("spool")),
        Some(TmuxError::Invalid)
    );
    assert_eq!(
        Tmux::new(Path::new("tmux"), None).err(),
        Some(TmuxError::Invalid)
    );
    // The socket path is written into a shell command, and the spool holds
    // the ownership token in its name, so both are checked.
    assert_eq!(
        Tmux::new(Path::new("/usr/bin/tmux"), Some(Path::new("/tmp/it's"))).err(),
        Some(TmuxError::Invalid)
    );
    let open = dir.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(start("ok", &bash, 24, &open), Some(TmuxError::Invalid));
    assert_eq!(
        fs::read_dir(&open).unwrap().count(),
        0,
        "files were created"
    );
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        2,
        "files were created"
    );
}

#[test]
fn session_fields_survive_a_non_utf8_client_locale() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let Some(mut server) = Server::new() else {
        return;
    };
    // Limit the locale change to this private client, even with parallel tests.
    symlink(&server.program, server.path().join("real-tmux")).unwrap();
    server.program = server.path().join("client");
    fs::write(
        &server.program,
        "#!/bin/sh\nexport LC_ALL=C LANG=C\nexec \"${0%/*}/real-tmux\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&server.program, fs::Permissions::from_mode(0o700)).unwrap();
    let mut session = server.start("locale", "exit 17", 4096).unwrap();
    assert_eq!(ended(&mut session), Status::Exited(17));
    assert_eq!(server.tmux().sessions().unwrap(), ["locale"]);
}

#[test]
fn a_missing_server_has_no_sessions() {
    let Some(server) = Server::new() else { return };
    assert_eq!(server.tmux().sessions().unwrap(), Vec::<String>::new());
}

#[test]
fn a_command_that_fails_to_start_leaves_nothing_behind() {
    let Some(server) = Server::new() else { return };
    let spool = server.path().join("spool");
    let result = server.tmux().start(&Start {
        name: "broken",
        dir: server.path(),
        argv: &["/nonexistent/program", "arg"],
        rows: 24,
        cols: 80,
        spool: &spool,
        cap: 64,
    });
    // tmux reports a program that cannot run as an exit of the pane.
    match result {
        Ok(mut s) => {
            assert_ne!(ended(&mut s), Status::Running);
            drop(s);
        }
        Err(TmuxError::Command(_)) => {}
        Err(other) => panic!("{other:?}"),
    }
    assert!(!server.exists("broken"));
    assert_eq!(server.spool_files(), 0);
}

/// The engine dies without dropping anything. A session it started ends with
/// it; a session it kept, as a handoff does, stays.
#[test]
fn sessions_end_with_an_engine_that_dies_unless_kept() {
    let Some(server) = Server::new() else { return };
    death(&server, false);
}

#[test]
fn window_engine_death_leaves_the_parent_and_kept_sibling_alive() {
    let Some(server) = Server::new() else { return };
    server.home();
    let home = server.windows();
    death(&server, true);
    let windows = server.windows();
    assert!(windows.starts_with(&home));
    assert_eq!(windows.lines().count(), 2);
    assert!(windows.contains("kept 0 %"));
}

fn death(server: &Server, window: bool) {
    let mut doomed = Held::new(server.path(), "doomed");
    let mut kept = Held::new(server.path(), "kept");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["engine_that_dies", "--exact", "--ignored", "--nocapture"])
        .env("WP11B_TMUX_WINDOW", if window { "yes" } else { "no" })
        .env("WP11B_TMUX_DIR", server.path())
        .env("WP11B_TMUX_PROGRAM", &server.program)
        .output()
        .unwrap();
    assert!(
        !status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    doomed.started(1);
    kept.started(1);
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("STARTED"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    assert!(doomed.released(1), "the session outlived its engine");
    assert!(!server.exists("doomed"));
    std::thread::sleep(Duration::from_millis(200));
    assert!(kept.held(), "the kept session was ended");
    assert_eq!(server.exists("kept"), !window);
}

#[test]
#[ignore = "run by sessions_end_with_an_engine_that_dies_unless_kept"]
fn engine_that_dies() {
    let dir = PathBuf::from(std::env::var_os("WP11B_TMUX_DIR").unwrap());
    let program = PathBuf::from(std::env::var_os("WP11B_TMUX_PROGRAM").unwrap());
    let tmux = Tmux::new(&program, Some(&dir.join("s"))).unwrap();
    let spool = dir.join("spool");
    let start = |name: &str| {
        let script = format!(": > {name}.up; exec {}", hold(name, ""));
        let start = if std::env::var("WP11B_TMUX_WINDOW").unwrap() == "yes" {
            Tmux::start_window
        } else {
            Tmux::start
        };
        start(
            &tmux,
            &Start {
                name,
                dir: &dir,
                argv: &["/bin/sh", "-c", &script],
                rows: 24,
                cols: 80,
                spool: &spool,
                cap: 1024,
            },
        )
        .unwrap()
    };
    let doomed = start("doomed");
    let _record = start("kept").keep();
    for name in ["doomed", "kept"] {
        let end = Instant::now() + Duration::from_secs(5);
        while !dir.join(format!("{name}.up")).exists() {
            assert!(Instant::now() < end, "{name} never started");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    println!("STARTED");
    std::mem::forget(doomed);
    std::process::abort();
}

/// tmux expands formats in a working directory; a `#` there is only a name.
#[test]
fn a_directory_with_format_characters_is_used_as_named() {
    let Some(server) = Server::new() else { return };
    let dir = server.path().join("a#{session_name}#(touch pwned)b");
    fs::create_dir(&dir).unwrap();
    let spool = server.path().join("spool");
    let mut s = server
        .tmux()
        .start(&Start {
            name: "hash",
            dir: &dir,
            argv: &["/bin/sh", "-c", "pwd -P; sleep 30"],
            rows: 24,
            cols: 80,
            spool: &spool,
            cap: 1 << 20,
        })
        .unwrap();
    let expected = format!("{}\n", fs::canonicalize(&dir).unwrap().display());
    until(&mut s, "\n");
    assert_eq!(text(&s), expected);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!server.path().join("pwned").exists() && !dir.join("pwned").exists());
}

/// A stored record is checked before any of it reaches tmux or a shell.
#[test]
fn a_tampered_record_is_refused() {
    let Some(server) = Server::new() else { return };
    let record = server.start("held", "sleep 30", 1 << 20).unwrap().keep();
    let json = serde_json::to_value(&record).unwrap();
    for (field, value) in [
        ("token", "x'; touch pwned; '"),
        ("pane", "%0; touch pwned"),
        ("id", "$0' ; touch pwned"),
        ("name", "a b"),
    ] {
        let mut bad = json.clone();
        bad[field] = value.into();
        let bad: Record = serde_json::from_value(bad).unwrap();
        assert_eq!(
            server.reattach(bad).err(),
            Some(TmuxError::Invalid),
            "{field}"
        );
    }
    assert!(!server.path().join("pwned").exists());
    let mut s = server.reattach(record).unwrap();
    assert_eq!(s.stop(), Ok(Stopped::Ended));
}

/// As in the Python tool, capture returns at most the requested lines.
#[test]
fn capture_returns_at_most_the_requested_lines() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start(
            "lines",
            "for i in $(seq 1 40); do echo line$i; done",
            1 << 20,
        )
        .unwrap();
    assert_eq!(ended(&mut s), Status::Exited(0));
    let captured = s.capture(3).unwrap();
    assert!(captured.lines().count() <= 3, "{captured:?}");
    let captured = s.capture(100).unwrap();
    assert!(captured.contains("line40"), "{captured:?}");
}

/// The end of the output is settled as for a local process.
#[test]
fn output_is_settled_when_the_command_ends() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start("settle", "printf 'done\\r'; printf '\\360\\237'", 1 << 20)
        .unwrap();
    assert_eq!(ended(&mut s), Status::Exited(0));
    let end = Instant::now() + Duration::from_secs(5);
    while text(&s) != "done\n\u{fffd}" {
        assert!(Instant::now() < end, "{:?}", text(&s));
        s.read().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// tmux reads an argument ending in `;` as the end of a command. Input and
/// argv must arrive exactly, and must never run a second tmux command.
#[test]
fn a_trailing_semicolon_is_data_not_a_tmux_command() {
    let Some(server) = Server::new() else { return };
    let (ok, _) = server.raw(&["new-session", "-d", "-s", "victim", "/bin/sleep", "30"]);
    assert!(ok);
    let spool = server.path().join("spool");
    let mut words = server
        .tmux()
        .start(&Start {
            name: "words",
            dir: server.path(),
            argv: &[
                "/bin/sh",
                "-c",
                "printf '%s|' \"$@\"; echo; sleep 30",
                "x",
                "end;",
                "kill-session",
                "-t",
                "victim",
                "a\\;",
                ";",
            ],
            rows: 24,
            cols: 80,
            spool: &spool,
            cap: 1 << 20,
        })
        .unwrap();
    until(&mut words, "\n");
    assert_eq!(text(&words), "end;|kill-session|-t|victim|a\\;|;|\n");
    assert!(server.exists("victim"), "a second tmux command ran");
    let script = "stty raw -echo; echo READY; head -c 12 | od -An -c | tr -s ' '";
    let mut s = server.start("semi", script, 1 << 20).unwrap();
    until(&mut s, "READY\n");
    for word in ["abc;", "d\\;", ";", "e\\\\;"] {
        s.send(word, false).unwrap();
    }
    until(&mut s, " e ");
    assert!(
        // od -c shows each byte; a backslash appears as itself.
        text(&s).contains(" a b c ; d \\ ; ; e \\ \\ ;"),
        "{:?}",
        text(&s)
    );
    assert!(server.exists("victim"));
}

/// tmux refuses a client command longer than about 16 KiB, so input at the
/// limit, with a `;` that must be escaped, still arrives whole.
#[test]
fn input_at_the_limit_is_typed_whole() {
    let Some(server) = Server::new() else { return };
    let script = format!("stty raw -echo; echo READY; head -c {INPUT_LIMIT} | wc -c; sleep 30");
    let mut s = server.start("big", &script, 1 << 20).unwrap();
    until(&mut s, "READY\n");
    let over = "a".repeat(INPUT_LIMIT + 1);
    assert_eq!(s.send(&over, false), Err(TmuxError::Invalid));
    let text = format!("{};", "a".repeat(INPUT_LIMIT - 1));
    assert_eq!(s.send(&text, false), Ok(()));
    until(&mut s, &format!("{INPUT_LIMIT}\n"));
}

/// A session ended from outside reads as gone while the server has other
/// sessions, and its output is then settled.
#[test]
fn a_session_ended_from_outside_is_gone_while_others_remain() {
    let Some(server) = Server::new() else { return };
    let (ok, _) = server.raw(&["new-session", "-d", "-s", "other", "/bin/sleep", "30"]);
    assert!(ok);
    let mut s = server
        .start("outside", "printf 'x\\360\\237'; sleep 30", 1 << 20)
        .unwrap();
    until(&mut s, "x");
    assert!(server.raw(&["kill-session", "-t", "=outside"]).0);
    assert_eq!(s.status(), Ok(Status::Gone));
    let end = Instant::now() + Duration::from_secs(5);
    while text(&s) != "x\u{fffd}" {
        assert!(Instant::now() < end, "{:?}", text(&s));
        s.read().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.stop(), Ok(Stopped::AlreadyGone));
    assert!(server.exists("other"));
}

/// Round 2: a stop that is the first to notice a session ended from outside
/// says it had gone, and leaves the other sessions alone.
#[test]
fn a_stop_of_a_session_ended_from_outside_says_it_had_gone() {
    let Some(server) = Server::new() else { return };
    let (ok, _) = server.raw(&["new-session", "-d", "-s", "other", "/bin/sleep", "30"]);
    assert!(ok);
    let mut s = server.start("outside", "sleep 30", 1 << 20).unwrap();
    assert!(server.raw(&["kill-session", "-t", "=outside"]).0);
    assert_eq!(s.stop(), Ok(Stopped::AlreadyGone));
    assert!(server.exists("other"));
}

/// Round 2: what any probe of the pane saw is what the supervisor sees next.
/// An exit noticed while typing is not hidden by the probe interval.
#[test]
fn an_exit_seen_while_typing_is_reported_at_once() {
    use waing_host::processes::Port;
    let Some(server) = Server::new() else { return };
    for attempt in 0..6 {
        let name = format!("typed{attempt}");
        let script = format!("until [ -e go{attempt} ]; do :; done; exit 7");
        let mut s = server.start(&name, &script, 1 << 20).unwrap();
        // The probe that starts the interval: still running.
        assert_eq!(Port::exit(&mut s).unwrap(), None, "{name}");
        fs::write(server.path().join(format!("go{attempt}")), "").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while Port::write(&mut s, b"x").is_ok() {
            assert!(Instant::now() < end, "the pane never ended");
        }
        // The write saw the pane dead, so the exit is known.
        assert_eq!(Port::exit(&mut s).unwrap(), Some(7), "{name}");
    }
}

/// Output is settled after an explicit stop, as after an exit.
#[test]
fn output_is_settled_after_a_stop() {
    let Some(server) = Server::new() else { return };
    let mut s = server
        .start("stopped", "printf 'x\\360\\237'; sleep 30", 1 << 20)
        .unwrap();
    until(&mut s, "x");
    assert_eq!(s.stop(), Ok(Stopped::Ended));
    let end = Instant::now() + Duration::from_secs(5);
    while text(&s) != "x\u{fffd}" {
        assert!(Instant::now() < end, "never settled: {:?}", text(&s));
        s.read().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A session whose creation tmux did not confirm is never ended by its name,
/// which another session could hold by then. Its holder ends it by itself.
#[test]
fn an_unconfirmed_start_never_ends_a_session_by_name() {
    let Some(server) = Server::new() else { return };
    let wrapper = server.path().join("tmux-wrapper");
    let real = server.program.to_str().unwrap();
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' new-session '*) '{real}' \"$@\" > /dev/null; s=$?; echo unexpected; exit $s;; esac\nexec '{real}' \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let spool = server.path().join("spool");
    let result = Tmux::new(&wrapper, Some(&server.socket))
        .unwrap()
        .start(&Start {
            name: "unconfirmed",
            dir: server.path(),
            argv: &["/bin/sleep", "30"],
            rows: 24,
            cols: 80,
            spool: &spool,
            cap: 64,
        });
    assert!(
        matches!(result, Err(TmuxError::Command(_))),
        "{:?}",
        result.err()
    );
    assert!(server.exists("unconfirmed"), "ended by name");
    let (_, command) = server.raw(&[
        "display-message",
        "-p",
        "-t",
        "=unconfirmed:",
        "#{pane_start_command}",
    ]);
    assert!(command.contains("exec sleep 30"), "{command:?}");
    assert_eq!(server.spool_files(), 0);
}

/// Each arming of the engine-death waiter uses its own FIFO, so a waiter left
/// from an earlier arming can never answer for a later one.
#[test]
fn each_arming_of_the_waiter_uses_its_own_fifo() {
    let Some(server) = Server::new() else { return };
    let s = server.start("armed", "sleep 30", 1 << 20).unwrap();
    server.watch_waiter();
    let first = server.waiter_fifos();
    let record = s.keep();
    assert_eq!(server.waiters(), 0);
    let mut s = server.reattach(record).unwrap();
    server.watch_waiter();
    let second = server.waiter_fifos();
    assert!(
        !first.is_empty() && !second.is_empty(),
        "{first:?} {second:?}"
    );
    assert!(first.is_disjoint(&second), "{first:?} {second:?}");
    assert_eq!(s.stop(), Ok(Stopped::Ended));
}

/// A stored record names no program and no path, so a tampered one cannot
/// point the engine at another program or at a file to read or delete. The
/// host gives both again, and its spool directory must still be private.
#[test]
fn a_record_names_no_program_and_no_path() {
    let Some(server) = Server::new() else { return };
    let record = server.start("held", "sleep 30", 1 << 20).unwrap().keep();
    let json = serde_json::to_value(&record).unwrap();
    let text = json.to_string();
    assert!(!text.contains(server.path().to_str().unwrap()), "{text}");
    assert!(!text.contains(server.program.to_str().unwrap()), "{text}");
    for field in ["spool", "tmux"] {
        let mut bad = json.clone();
        bad[field] = "/etc/hosts".into();
        assert!(serde_json::from_value::<Record>(bad).is_err(), "{field}");
    }
    let open = server.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(
        TmuxSession::reattach(&server.tmux(), &open, record.clone(), 1 << 20).err(),
        Some(TmuxError::Invalid)
    );
    let mut s = server.reattach(record).unwrap();
    assert_eq!(s.stop(), Ok(Stopped::Ended));
}

mod supervised {
    use super::*;
    use waing_host::processes::{Origin, Owner, Process, State};

    const ID: &str = "proc_0123456789abcdef0123456789abcdef";
    fn owner() -> Owner {
        Owner {
            app: "a".into(),
            workspace: "w".into(),
            origin: Origin::Agent,
        }
    }
    /// Turn the machine until it reaches a final state.
    fn run(job: &mut Process<TmuxSession>) -> State {
        run_since(job, Instant::now())
    }

    fn run_since(job: &mut Process<TmuxSession>, start: Instant) -> State {
        loop {
            let state = job
                .advance(start.elapsed().as_millis() as u64, false)
                .unwrap();
            if matches!(
                state,
                State::Exited(_) | State::TimedOut | State::Terminated | State::Failed
            ) {
                return state;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "never ended: {state:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A tmux session is one more transport of the same machine: its timeout
    /// ends the session, after the token check, and its output stays.
    #[test]
    fn a_supervised_session_times_out_and_ends() {
        let Some(server) = Server::new() else { return };
        let session = server
            .start("timed", "echo ready; exec sleep 30", 1 << 20)
            .unwrap();
        server.watch_waiter();
        let mut job = Process::new(owner(), ID, session, u64::MAX, Some(500), 1 << 20).unwrap();
        assert_eq!(run(&mut job), State::TimedOut);
        assert!(!server.exists("timed"), "the session outlived its timeout");
        assert_eq!(job.page(&owner(), 0, 51200), Ok("ready\n"));
        drop(job);
        assert_eq!(server.spool_files(), 0, "spool left behind");
        assert_eq!(server.waiters(), 0, "a waiter outlived its session");
    }

    /// Input reaches the command as typed data, output is ordered, and the
    /// exit code is the command's own. The session ends with the job.
    #[test]
    fn a_supervised_session_takes_input_and_reports_its_exit() {
        let Some(server) = Server::new() else { return };
        let script = "echo READY; read line; echo got=$line; exit 3";
        let session = server.start("typed", script, 1 << 20).unwrap();
        let mut job = Process::new(owner(), ID, session, u64::MAX, None, 1 << 20).unwrap();
        // A PTY echoes as soon as it accepts input, even before the
        // shell runs. Observe the prompt before checking transcript order.
        let start = Instant::now();
        loop {
            job.advance(start.elapsed().as_millis() as u64, false)
                .unwrap();
            let page = job.page(&owner(), 0, 51200).unwrap();
            if page.ends_with("READY\n") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no prompt: {page:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(job.input(&owner(), b"hello; $(id)\n", false), Ok(13));
        assert_eq!(run_since(&mut job, start), State::Exited(3));
        assert_eq!(
            job.page(&owner(), 0, 51200),
            Ok("READY\nhello; $(id)\ngot=hello; $(id)\n")
        );
        assert!(!job.input_lost());
        assert!(!server.exists("typed"), "a finished job left its session");
        drop(job);
        assert_eq!(server.spool_files(), 0, "spool left behind");
    }

    /// A character split across two calls is typed whole once its end
    /// arrives; the first part waits in the queue.
    #[test]
    fn a_character_split_across_calls_is_typed_whole() {
        let Some(server) = Server::new() else { return };
        let script = "read line; echo got=$line";
        let session = server.start("split", script, 1 << 20).unwrap();
        let mut job = Process::new(owner(), ID, session, u64::MAX, None, 1 << 20).unwrap();
        assert_eq!(job.input(&owner(), b"a\xe2\x82", false), Ok(3));
        assert_eq!(job.input(&owner(), b"\xac\n", false), Ok(2));
        assert_eq!(run(&mut job), State::Exited(0));
        assert!(
            job.page(&owner(), 0, 51200)
                .unwrap()
                .contains("got=a\u{20ac}\n")
        );
        assert!(!job.input_lost());
    }

    #[test]
    fn direct_send_refuses_embedded_nul_before_launching_tmux() {
        let Some(server) = Server::new() else { return };
        let mut session = server
            .start("direct", "read line; echo got=$line", 4096)
            .unwrap();
        assert_eq!(session.send("bad\0", false), Err(TmuxError::Invalid));
        session.send("hello", true).unwrap();
        until(&mut session, "got=hello");
    }

    /// Python tmux send rejects non-string input and the process launcher
    /// rejects an embedded NUL. The next valid send still reaches the pane.
    #[test]
    fn invalid_tmux_input_is_refused_without_losing_a_split_character() {
        let Some(server) = Server::new() else { return };
        let session = server
            .start("valid", "read line; echo got=$line", 4096)
            .unwrap();
        let mut job = Process::new(owner(), ID, session, u64::MAX, None, 4096).unwrap();
        use waing_host::processes::Error;
        for data in [b"abc\0def".as_slice(), b"abc\xff"] {
            assert_eq!(job.input(&owner(), data, false), Err(Error::Invalid));
        }
        assert_eq!(job.input(&owner(), b"a\xe2", false), Ok(2));
        assert_eq!(job.input(&owner(), b"x", false), Err(Error::Invalid));
        assert_eq!(job.input(&owner(), b"\x82\xac\n", false), Ok(3));
        assert_eq!(run(&mut job), State::Exited(0));
        assert!(job.page(&owner(), 0, 4096).unwrap().contains("got=a€\n"));
        assert!(!job.input_lost());
    }

    /// A raw spool that fills before the filtered output does is the
    /// output limit, reported as such, not a lost session.
    #[test]
    fn a_full_spool_is_the_output_limit() {
        let Some(server) = Server::new() else { return };
        // Colour changes only: nothing survives the filter.
        let script = "while :; do printf '\\033[0m\\033[1m\\033[0m\\033[1m'; done";
        let session = server.start("full", script, 1024).unwrap();
        let mut job = Process::new(owner(), ID, session, u64::MAX, None, 1 << 20).unwrap();
        let start = Instant::now();
        let error = loop {
            match job.advance(start.elapsed().as_millis() as u64, false) {
                Err(error) => break error,
                Ok(state) => assert!(
                    !matches!(
                        state,
                        State::Exited(_) | State::Failed | State::TimedOut | State::Terminated
                    ),
                    "ended without the limit: {state:?}"
                ),
            }
            assert!(start.elapsed() < Duration::from_secs(10), "never limited");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(error, waing_host::processes::Error::OutputLimit);
        // The limit itself ended the session, not the drop below.
        assert!(!server.exists("full"), "the session outlived the limit");
        assert!(matches!(
            job.advance(start.elapsed().as_millis() as u64, false),
            Ok(State::Failed)
        ));
        assert!(job.completion().is_some(), "the limit must record the exit");
        drop(job);
    }
}
