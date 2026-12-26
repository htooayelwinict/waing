//! Gate 26.14: direct spawn refusal and role admission through the CLI.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(20);
const NO_CHILDREN: &str = "No subagents have been spawned in this session.";
const DUPLICATE: &str = "Subagent spawn blocked: this same role and goal already ran in this turn. \
    Use the existing child result, summarize the blocker, or ask the user before retrying.";
const TURN_LIMIT: &str = "Subagent spawn blocked: already spawned 3 subagents in this turn. \
    Summarize the existing child results and ask the user before launching another wave.";

struct Request {
    socket: TcpStream,
    body: Value,
}

impl Request {
    fn output(&self, id: &str) -> &str {
        let mut results = self.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == id);
        let result = results
            .next()
            .unwrap_or_else(|| panic!("expected parent result for {id}, got {}", self.body));
        assert!(results.next().is_none(), "duplicate result for {id}");
        result["output"].as_str().unwrap()
    }

    fn offered(&self) -> Vec<&str> {
        self.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect()
    }

    fn reply(mut self, item: Value) {
        let mut data = String::new();
        if item["type"] == "message" {
            let delta =
                json!({"type":"response.output_text.delta","delta":item["content"][0]["text"]});
            data.push_str(&format!("data: {delta}\n\n"));
        }
        let done = json!({"type":"response.completed","response":{
            "id":"resp","status":"completed","output":[item]
        }});
        data.push_str(&format!("data: {done}\n\n"));
        write!(
            self.socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        )
        .unwrap();
    }

    fn say(self, text: &str) {
        self.reply(json!({"type":"message","content":[{"type":"output_text","text":text}]}));
    }

    fn call(self, id: &str, name: &str, args: Value) {
        self.reply(
            json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
            "name":name,"arguments":args.to_string(),"status":"completed"}),
        );
    }

    fn spawn(self, id: &str, role: &str, goal: &str, context: &str) {
        self.call(
            id,
            "spawn_subagent",
            json!({"role":role,"goal":goal,"contextPack":context,"wait":true}),
        );
    }
}

struct Fixture {
    home: tempfile::TempDir,
    server: TcpListener,
}

impl Fixture {
    fn new(effects: &[&str]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join(".waing/agent");
        fs::create_dir_all(&agent).unwrap();
        fs::write(
            agent.join("settings.json"),
            json!({
                "toolPolicy":{"mode":"enforce","autoAllowEffects":effects},
                "retry":{"enabled":false},
                "modelRoles":{"worker":"openai/gpt-5.4-mini"}
            })
            .to_string(),
        )
        .unwrap();
        Self {
            home,
            server: TcpListener::bind("127.0.0.1:0").unwrap(),
        }
    }

    fn refused_role(&self) {
        let roles = self.home.path().join(".waing/agent/roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(
            roles.join("auditor.json"),
            r#"{"name":"auditor","resultSchema":{"properties":{"answer":{"$ref":"https://example.invalid/schema"}}}}"#,
        )
        .unwrap();
    }

    fn request(&self) -> Request {
        let mut fd = libc::pollfd {
            fd: self.server.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one initialized entry and the listener owns its descriptor.
        let ready = unsafe { libc::poll(&mut fd, 1, LIMIT.as_millis() as i32) };
        assert_eq!(ready, 1, "missing loopback request");
        let (socket, _) = self.server.accept().unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.set_write_timeout(Some(LIMIT)).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        Request {
            socket,
            body: serde_json::from_slice(&bytes).unwrap(),
        }
    }

    fn parent(&self) -> Request {
        let request = self.request();
        assert_eq!(
            request.body["model"], "gpt-5.4",
            "expected a parent request: {}",
            request.body
        );
        request
    }

    fn cli(&self) -> Cli {
        Cli::start(self.home.path(), self.server.local_addr().unwrap().port())
    }

    fn assert_no_extra_requests(&self) {
        self.server.set_nonblocking(true).unwrap();
        assert_eq!(
            self.server.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "unexpected extra provider request"
        );
    }
}

struct Cli {
    process: Child,
    input: File,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
    cursor: usize,
}

impl Cli {
    fn start(home: &Path, port: u16) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 28,
            ws_col: 160,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty fills two new descriptors which the Files take over.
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
        let tty = || Stdio::from(slave.try_clone().unwrap());
        let process = Command::new(env!("CARGO_BIN_EXE_waing"))
            .args([
                "--provider",
                "openai",
                "--model",
                "gpt-5.4",
                "--approve",
                "--no-session",
                "--tools",
                "read,spawn_subagent,list_subagents",
            ])
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("OPENAI_API_KEY", "synthetic-key-for-tests-0123456789")
            .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
            .current_dir(home)
            .stdin(tty())
            .stdout(tty())
            .stderr(tty())
            .spawn()
            .unwrap();
        let mut reader = master.try_clone().unwrap();
        let (send, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if send.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut cli = Self {
            process,
            input: master,
            output,
            seen: vec![],
            cursor: 0,
        };
        cli.show("waing>");
        cli
    }

    fn show(&mut self, marker: &str) {
        self.show_before(marker, Instant::now() + LIMIT)
            .unwrap_or_else(|error| {
                panic!(
                    "waiting for {marker:?}: {error}; {}",
                    String::from_utf8_lossy(&self.seen)
                )
            });
    }

    fn show_before(&mut self, marker: &str, deadline: Instant) -> Result<(), mpsc::RecvTimeoutError> {
        loop {
            if let Some(offset) = self.seen[self.cursor..]
                .windows(marker.len())
                .position(|bytes| bytes == marker.as_bytes())
            {
                self.cursor += offset + marker.len();
                return Ok(());
            }
            let more = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            self.seen.extend(more);
        }
    }

    fn answer_spawn_approval(&mut self, choice: &str) {
        const ROW_END: &str = "\x1b[0m\x1b]8;;\x07";
        const PROBE_WAIT: Duration = Duration::from_millis(250);
        let entry = |text: &str| {
            format!("Type 1-3, then Enter (Enter alone cancels): {text}{ROW_END}\x1b[?2026l")
        };
        self.show("Tool approval: spawn_subagent");
        self.show(&format!("1. allow once{ROW_END}"));
        self.show(&format!("3. deny{ROW_END}"));
        self.show(&entry(""));

        // The first frame precedes the input drain. Only a typed redraw proves
        // the panel is accepting edits. Backspace then '?' is idempotent, and
        // each acknowledgment wait gives the 100 ms drain time to go quiet.
        let probe = entry("?");
        let deadline = Instant::now() + LIMIT;
        loop {
            self.input.write_all(b"\x7f?").unwrap();
            match self.show_before(&probe, deadline.min(Instant::now() + PROBE_WAIT)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(error) => panic!(
                    "waiting for spawn approval to echo the probe: {error}; {}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }

        write!(self.input, "\x7f{choice}").unwrap();
        self.show(&entry(choice));
        self.enter("");
    }

    fn enter(&mut self, line: &str) {
        write!(self.input, "{line}\r").unwrap();
    }

    fn finish(mut self, marker: &str) {
        self.show(marker);
        self.enter("/exit");
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "CLI did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn a_disabled_turn_refuses_a_direct_spawn_without_creating_a_task() {
    let fixture = Fixture::new(&["read", "write", "execute", "network"]);
    let mut cli = fixture.cli();
    cli.enter("Check the note without subagents");
    let request = fixture.parent();
    let offered: Vec<_> = request.offered().into_iter().map(str::to_owned).collect();
    request.spawn("disabled", "reader", "Read the note", "");
    let refused = fixture.parent();
    assert_eq!(
        refused.output("disabled"),
        "Tool spawn_subagent not found. Available tools: read"
    );
    assert_eq!(offered, ["read"]);
    refused.say("The spawn was unavailable.");

    cli.show("The spawn was unavailable.");
    cli.enter("Check the task roster");
    fixture.parent().call("roster", "list_subagents", json!({}));
    let listed = fixture.parent();
    assert_eq!(listed.output("roster"), NO_CHILDREN);
    listed.say("The roster was empty.");
    cli.finish("The roster was empty.");
    fixture.assert_no_extra_requests();
}

#[test]
fn denying_the_parent_spawn_leaves_no_child_request_or_task() {
    let fixture = Fixture::new(&["read"]);
    let mut cli = fixture.cli();
    cli.enter("Check the note");
    let request = fixture.parent();
    assert!(request.offered().contains(&"spawn_subagent"));
    request.spawn("denied", "reader", "Read the note", "");

    cli.answer_spawn_approval("3");
    let refused = fixture.parent();
    assert_eq!(
        refused.output("denied"),
        "Tool policy denied spawn_subagent (approval_denied)"
    );
    refused.call("roster", "list_subagents", json!({}));
    let listed = fixture.parent();
    assert_eq!(listed.output("roster"), NO_CHILDREN);
    listed.say("No child was created.");
    cli.finish("No child was created.");
    fixture.assert_no_extra_requests();
}

#[test]
fn role_refusal_spends_no_budget_and_turn_limits_precede_role_resolution() {
    let fixture = Fixture::new(&["read", "write", "execute", "network"]);
    fixture.refused_role();
    let mut cli = fixture.cli();
    cli.enter("Check the samples");

    fixture
        .parent()
        .spawn("refused", "auditor", "Audit the samples", "");
    let mut parent = fixture.parent();
    assert_eq!(parent.output("refused"), "Unsupported result schema");

    // Wait for each child to settle so the thread limit cannot explain a block.
    for (id, goal) in [
        ("1", "Read amber"),
        ("2", "Read birch"),
        ("3", "Read cobalt"),
    ] {
        parent.spawn(id, "reader", goal, "Local notes");
        let child = fixture.request();
        assert_eq!(
            child.body["model"], "gpt-5.4-mini",
            "expected child for {goal}"
        );
        assert!(
            child.body["input"].to_string().contains(goal),
            "{}",
            child.body
        );
        child.say("Sample checked.");
        parent = fixture.parent();
        assert_eq!(
            parent.output(id),
            format!(
                "Subagent subagent-{id}\nrole: reader\nbackend: internal\nstatus: completed\nsummary: Sample checked."
            )
        );
    }

    // The turn is full. The replay is still a duplicate, and the same refused
    // role and goal now report the turn limit before they reach role resolution.
    parent.spawn("duplicate", "Reader", " READ   AMBER ", " local   NOTES ");
    let duplicate = fixture.parent();
    assert_eq!(duplicate.output("duplicate"), DUPLICATE);
    duplicate.spawn("limited", "auditor", "Audit the samples", "");
    let limited = fixture.parent();
    assert_eq!(limited.output("limited"), TURN_LIMIT);
    limited.call("roster", "list_subagents", json!({}));
    let listed = fixture.parent();
    assert_eq!(
        listed.output("roster"),
        "Subagents:\n- subagent-1 [internal] reader: completed - Read amber\n\
         - subagent-2 [internal] reader: completed - Read birch\n\
         - subagent-3 [internal] reader: completed - Read cobalt"
    );
    listed.say("The three samples were checked.");
    cli.finish("The three samples were checked.");
    fixture.assert_no_extra_requests();
}
