//! WP10b-26: saved history crosses a resume, the subagent supervisor does not.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(20);
const GOAL: &str = "Identify sample marigold-43";

struct Request {
    socket: TcpStream,
    body: Value,
}

impl Request {
    // Keep the connection open until its caller explicitly sends a reply.
    fn accept(server: &TcpListener) -> Self {
        let mut fd = libc::pollfd {
            fd: server.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one initialized entry and server owns its descriptor.
        let ready = unsafe { libc::poll(&mut fd, 1, LIMIT.as_millis() as i32) };
        assert_eq!(ready, 1, "missing loopback request");
        let (socket, _) = server.accept().unwrap();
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
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        let request = Self {
            socket,
            body: serde_json::from_slice(&bytes).unwrap(),
        };
        assert_eq!(
            request.output("call_old_read"),
            None,
            "old reviewer continued after replacement"
        );
        request
    }

    fn output(&self, id: &str) -> Option<&str> {
        let mut results = self.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == id);
        let output = results.next()?["output"].as_str().unwrap();
        assert!(results.next().is_none(), "duplicate result for {id}");
        Some(output)
    }

    fn reply(mut self, item: Value) {
        let mut data = String::new();
        if item["type"] == "message" {
            let delta =
                json!({"type":"response.output_text.delta","delta":item["content"][0]["text"]});
            data.push_str(&format!("data: {delta}\n\n"));
        }
        let done = json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[item]}});
        data.push_str(&format!("data: {done}\n\n"));
        write!(self.socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}", data.len()).unwrap();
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
}

fn sessions(home: &Path, folder: &Path) -> PathBuf {
    let safe = folder
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .replace('/', "-");
    home.join(format!(".waing/agent/sessions/--{safe}--"))
}
/// A saved chat in Python's format: one user and one assistant row per pair.
fn saved(home: &Path, folder: &Path, name: &str, id: &str, pairs: &[(&str, &str)]) -> PathBuf {
    let dir = sessions(home, folder);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    let mut rows = vec![
        json!({"type":"session","version":3,"id":id,"cwd":folder,"timestamp":"2026-12-18T00:00:00.000Z"}),
    ];
    let mut n: usize = 0;
    for (question, answer) in pairs {
        for (role, text) in [("user", question), ("assistant", answer)] {
            let parent = n.checked_sub(1).map(|p| format!("e{p}"));
            rows.push(json!({"type":"message","id":format!("e{n}"),"parentId":parent,"timestamp":"2026-12-18T00:00:00.000Z",
                "message":{"role":role,"content":[{"type":"text","text":text}],"stopReason":"stop"}}));
            n += 1;
        }
    }
    let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(&file, text).unwrap();
    file
}

struct Terminal {
    child: Child,
    master: File,
    pending: Vec<u8>,
}
impl Terminal {
    fn start(home: &Path, port: u16) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 160,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty returns two new descriptors owned by the files below.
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
        let bin = std::env::var_os("WAING_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
        let child = Command::new(bin)
            .args([
                "--provider",
                "openai",
                "--model",
                "gpt-5.4",
                "--approve",
                "--session",
                "aaaa",
                "--tools",
                "read,spawn_subagent,list_subagents,get_subagent_result",
            ])
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("OPENAI_API_KEY", "synthetic-key-for-tests-0123456789")
            .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
            .current_dir(home)
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .unwrap();
        Self {
            child,
            master,
            pending: vec![],
        }
    }
    fn press(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    fn read_until(&mut self, deadline: Instant) -> bool {
        let mut fd = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: master owns the descriptor throughout this single-entry poll.
        let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) };
        assert!(ready >= 0);
        if ready == 0 {
            return false;
        }
        let mut buf = [0; 4096];
        let n = self.master.read(&mut buf).expect("terminal closed");
        assert_ne!(n, 0);
        self.pending.extend_from_slice(&buf[..n]);
        true
    }

    fn shows(&mut self, text: &str) {
        let end = Instant::now() + LIMIT;
        loop {
            if let Some(pos) = self
                .pending
                .windows(text.len())
                .position(|s| s == text.as_bytes())
            {
                self.pending.drain(..pos + text.len());
                return;
            }
            assert!(
                Instant::now() < end && self.read_until(end),
                "missing {text}: {}",
                String::from_utf8_lossy(&self.pending)
            );
        }
    }

    fn resume(&mut self, id: &str, history: &str) {
        self.press("/resume\r");
        self.shows("Resume session");
        // There is exactly one other chat. The picker discards input until
        // 100 ms of quiet after drawing. Let its redraws settle before Enter.
        let end = Instant::now() + LIMIT;
        while self.read_until(Instant::now() + Duration::from_millis(250)) {
            assert!(Instant::now() < end, "picker did not settle");
        }
        self.press("\r");
        self.shows(&format!("Resumed session: {id}"));
        self.shows(history);
        self.shows("waing>");
    }

    fn exit(&mut self) {
        self.press("/exit\r");
        let end = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < end, "CLI failed to exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn check_empty(request: Request, server: &TcpListener, id: &str, prefix: &str, answer: &str) {
    let list = format!("call_{prefix}_list");
    let get = format!("call_{prefix}_get");
    request.call(&list, "list_subagents", json!({}));
    let listed = Request::accept(server);
    assert_eq!(
        listed.output(&list),
        Some("No subagents have been spawned in this session.")
    );
    listed.call(&get, "get_subagent_result", json!({"taskId":id}));
    let result = Request::accept(server);
    assert_eq!(
        result.output(&get).unwrap(),
        format!("No result is available for subagent {id}.")
    );
    result.say(answer);
}

#[test]
fn resume_round_trip_restores_history_with_fresh_supervisors() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let first = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_aaaa.jsonl",
        "aaaa",
        &[("amber chat", "AMBER-SEED")],
    );
    let second = saved(
        &home,
        &home,
        "2026-12-18T00-00-01-000Z_bbbb.jsonl",
        "bbbb",
        &[("blue chat", "BLUE-SEED")],
    );
    let settings = json!({"toolPolicy":{"mode":"enforce","autoAllowEffects":["read","write","execute","network"]},"retry":{"enabled":false}});
    std::fs::write(
        home.join(".waing/agent/settings.json"),
        settings.to_string(),
    )
    .unwrap();
    std::fs::write(home.join("sample.txt"), "marigold").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut t = Terminal::start(&home, server.local_addr().unwrap().port());
    t.shows("AMBER-SEED");
    t.shows("waing>");
    t.press("Delegate this to a reviewer agent in the background and list subagents\r");
    let initial = Request::accept(&server);
    let input = initial.body["input"].to_string();
    assert!(input.contains("AMBER-SEED") && !input.contains("BLUE-SEED"));
    initial.call(
        "call_spawn",
        "spawn_subagent",
        json!({"role":"reviewer","goal":GOAL,"wait":false}),
    );

    // Either the child or the parent's continuation may arrive first.
    let a = Request::accept(&server);
    let b = Request::accept(&server);
    let (parent, child) = if a.output("call_spawn").is_some() {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(child.output("call_spawn"), None);
    assert!(child.body["input"].to_string().contains(GOAL));
    let id = parent
        .output("call_spawn")
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Spawned subagent ")
        .unwrap()
        .to_owned();
    assert!(!id.is_empty());
    parent.call("call_running", "list_subagents", json!({}));
    let listed = Request::accept(&server);
    assert_eq!(
        listed.output("call_running").unwrap(),
        format!("Subagents:\n- {id} [internal] reviewer: running - {GOAL}")
    );
    listed.say("Amber delegated.");
    t.shows("Amber delegated.");
    child.socket.set_nonblocking(true).unwrap();
    assert_eq!(
        child.socket.peek(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    child.socket.set_nonblocking(false).unwrap();

    t.resume("bbbb", "BLUE-SEED");
    // e1207. Let the outstanding response finish with a read that ordinarily
    // needs another model turn. The old child must not request that turn.
    // delegation_tools::closing_the_parent_cancels_its_children_and_refuses_new_ones
    // checks the actual stop flag when the supervisor is dropped.
    let mut response = child.socket.try_clone().unwrap();
    child.call("call_old_read", "read", json!({"path":"sample.txt"}));
    // Synchronize on consumption of the Connection: close response, without
    // asking the CLI to interrupt an in-flight HTTP request at switch time.
    response.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(response.read(&mut [0]).unwrap(), 0);
    drop(response);
    t.press("List subagents and get the previous result in blue\r");
    let blue = Request::accept(&server);
    let input = blue.body["input"].to_string();
    assert!(input.contains("BLUE-SEED") && input.contains("previous result in blue"));
    assert!(
        !input.contains("AMBER-SEED")
            && !input.contains("Amber delegated.")
            && !input.contains(GOAL)
    );
    check_empty(blue, &server, &id, "blue", "Blue checked.");
    t.shows("Blue checked.");

    t.resume("aaaa", "Amber delegated.");
    t.press("List subagents and get the previous result in amber\r");
    let amber = Request::accept(&server);
    let input = amber.body["input"].to_string();
    assert!(
        input.contains("AMBER-SEED")
            && input.contains("Amber delegated.")
            && input.contains("previous result in amber")
    );
    assert!(!input.contains("BLUE-SEED") && !input.contains("Blue checked."));
    // The old spawn can appear in saved history. Only fresh call IDs count.
    check_empty(amber, &server, &id, "amber", "Amber checked.");
    t.shows("Amber checked.");
    t.exit();
    server.set_nonblocking(true).unwrap();
    assert_eq!(
        server.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "unexpected continuation"
    );
    let a = std::fs::read_to_string(first).unwrap();
    let b = std::fs::read_to_string(second).unwrap();
    assert!(
        a.contains("Amber delegated.")
            && a.contains("Amber checked.")
            && !a.contains("Blue checked.")
    );
    assert!(
        b.contains("Blue checked.")
            && !b.contains("Amber delegated.")
            && !b.contains("Amber checked.")
    );
}
