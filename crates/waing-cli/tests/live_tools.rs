#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! OpenAI chats with Waing's tools, end to end through the program against a
//! local fake OpenAI server. No network. Set WAING_BIN to check a packaged
//! binary instead of the one Cargo built.
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LIVE: [&str; 5] = [
    "--provider",
    "openai",
    "--model",
    "gpt-5.4",
    "--approve",
];
/// Not a credential. The loopback client never sends it anywhere.
const KEY: &str = "synthetic-key-for-tests";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}

/// A fake OpenAI Responses server. Each request gets the next reply; None
/// keeps that request open without an answer.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
    heads: Arc<Mutex<Vec<String>>>,
    _held: Arc<Mutex<Vec<TcpStream>>>,
}
fn serve(replies: Vec<Option<Vec<Value>>>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (bodies, heads, held) = (
        Arc::new(Mutex::new(vec![])),
        Arc::new(Mutex::new(vec![])),
        Arc::new(Mutex::new(vec![])),
    );
    let (b, h, k) = (bodies.clone(), heads.clone(), held.clone());
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let (mut head, mut byte) = (vec![], [0]);
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let length: usize = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            h.lock().unwrap().push(head);
            b.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
            let Some(frames) = reply else {
                k.lock().unwrap().push(socket);
                continue;
            };
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            for f in frames {
                let _ = write!(socket, "data: {f}\n\n");
            }
        }
    });
    Server {
        port,
        bodies,
        heads,
        _held: held,
    }
}
impl Server {
    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
    fn wait(&self, count: usize) {
        let end = Instant::now() + Duration::from_secs(15);
        while self.bodies.lock().unwrap().len() < count {
            assert!(Instant::now() < end, "requests: {:?}", self.bodies());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
fn said(text: &str) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ])
}
fn call(name: &str, arguments: Value) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":"fc_1","call_id":"call_1","name":name,"arguments":arguments.to_string(),"status":"completed"}
        ]}}),
    ])
}
fn shell() -> Option<Vec<Value>> {
    call("bash", json!({"command":"printf ran >> count.txt && printf ok-$((40+2))"}))
}
/// The tool result the model was sent for call_1.
fn result(body: &Value) -> Value {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output" && i["call_id"] == "call_1")
        .unwrap_or_else(|| panic!("no result in {body}"))["output"]
        .clone()
}
fn runs(home: &Path) -> usize {
    std::fs::read_to_string(home.join("count.txt"))
        .map(|s| s.matches("ran").count())
        .unwrap_or(0)
}

fn command(home: &Path, port: u16, args: &[&str]) -> Command {
    let mut c = Command::new(bin());
    c.args(LIVE)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", KEY)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home);
    c
}
fn run(home: &Path, port: u16, args: &[&str], input: &str) -> Output {
    let mut child = command(home, port, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

/// The program on a private pseudo-terminal.
struct Terminal {
    child: Child,
    master: File,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Terminal {
    fn start(home: &Path, port: u16, args: &[&str]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 100,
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
        let child = command(home, port, args)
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
        let t = Self {
            child,
            master,
            seen,
        };
        t.wait("prompt", |t| t.text().contains("waing>"));
        t
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }
    fn wait(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while !ready(self) {
            assert!(Instant::now() < end, "{what}: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn press(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }
    fn signal(&self, number: i32) {
        // SAFETY: the child is ours and has not been waited for.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, number) }, 0);
    }
    fn finish(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < end, "still running: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
const PANEL: &str = "Tool approval: bash";
/// The typed answer for "allow once". Enter alone refuses.
const ALLOW_ONCE: &str = "1\r";
impl Terminal {
    /// Wait for the panel, then for longer than the panel's input drain, so
    /// the keys count as an answer typed after it appeared.
    fn panel(&self) {
        self.wait("panel", |t| t.text().contains(PANEL));
        std::thread::sleep(Duration::from_millis(400));
    }
}

#[test]
fn the_request_carries_the_allowed_tools_and_waing_instructions() {
    let (_dir, home) = home();
    let server = serve(vec![said("hi"), said("hello")]);
    let out = run(&home, server.port, &["--tools", "read,bash", "--no-session", "hello"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    // No tools only when asked; without a flag the default four are offered
    // (compose.rs, `without_a_tools_flag_the_chat_has_the_reference_four`).
    let out = run(&home, server.port, &["--no-tools", "--no-session", "hello"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let [tools, none] = <[Value; 2]>::try_from(server.bodies()).unwrap();
    let names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["type"].clone(), t["name"].clone()))
        .collect();
    assert_eq!(
        names,
        [(json!("function"), json!("read")), (json!("function"), json!("bash"))]
    );
    assert_eq!(tools["tools"][1]["parameters"]["required"], json!(["command"]));
    let instructions = tools["input"][0]["content"].as_str().unwrap();
    for part in [
        "operating inside Waing",
        "Available tools:\n- read: Read file contents\n- bash: ",
        "Use read to examine files instead of cat or sed.",
        &format!("Current working directory: {}", home.display()),
    ] {
        assert!(instructions.contains(part), "{part}: {instructions}");
    }
    assert!(none.get("tools").is_none(), "{none}");
    let plain = none["input"][0]["content"].as_str().unwrap();
    assert!(plain.contains("Available tools:\n(none)"), "{plain}");
    for (head, body) in server.heads.lock().unwrap().iter().zip(server.bodies()) {
        assert!(!head.contains(KEY) && !body.to_string().contains(KEY));
    }
}

#[test]
fn only_tools_the_executor_has_are_offered() {
    let (_dir, home) = home();
    let server = serve(vec![]);
    let out = run(&home, server.port, &["--tools", "read,echo", "--no-session", "hi"], "");
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("echo"), "{said}");
    assert!(server.bodies().is_empty(), "nothing was sent");
}

#[test]
fn a_read_runs_without_a_panel_and_its_result_goes_back() {
    let (_dir, home) = home();
    std::fs::write(home.join("note.txt"), "tulip\n").unwrap();
    let server = serve(vec![call("read", json!({"path":"note.txt"})), said("It says tulip.")]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "read,bash", "--no-session"]);
    t.press("read my note\r");
    t.wait("answer", |t| t.text().contains("It says tulip."));
    assert!(!t.text().contains("Tool approval"), "{}", t.text());
    let bodies = server.bodies();
    assert!(result(&bodies[1]).as_str().unwrap().contains("tulip"), "{}", bodies[1]);
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}

#[test]
fn approve_runs_the_command_once_and_the_result_goes_back() {
    let (_dir, home) = home();
    let server = serve(vec![shell(), said("Done.")]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "read,bash", "--no-session"]);
    t.press("count it\r");
    t.panel();
    let shown = t.text();
    assert!(shown.contains("executable=printf"), "{shown}");
    assert!(shown.contains("printf ran >> count.txt"), "the call is shown: {shown}");
    assert_eq!(runs(&home), 0, "nothing runs before the answer");
    t.press(ALLOW_ONCE);
    t.wait("answer", |t| t.text().contains("Done."));
    assert_eq!(runs(&home), 1);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(result(&bodies[1]).as_str().map(str::trim), Some("ok-42"), "{}", bodies[1]);
    let call = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap()
        .clone();
    // The call goes back with the provider's item ID, as from the reference (L1-4).
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["id"], "fc_1", "{call}");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(runs(&home), 1);
}

/// UI-19. A person typing a draft presses Enter just as the panel appears,
/// or uses the editor's own keys without looking: Up then Enter sends the
/// last prompt again. None of that may approve the call.
#[test]
fn enter_typed_with_a_draft_does_not_approve() {
    // Each case: how long the panel has been up, what is typed, and the
    // pause before Enter. The first three arrive with the panel; the pause
    // is longer than the panel's input drain, so the Enter counts as typed
    // after the panel was drawn. The others arrive well after the drain.
    for (settled, draft, pause) in [
        (0, "and then ", 150),
        (0, "x", 400),
        (0, "", 400),
        (400, "\x1b[A", 150),
        (400, "\x1b[A\x1b[A", 150),
        (400, "\x1b[B", 150),
        (400, "retry step 1", 150),
    ] {
        let (_dir, home) = home();
        let server = serve(vec![shell(), said("Understood.")]);
        let mut t = Terminal::start(&home, server.port, &["--tools", "bash", "--no-session"]);
        t.press("count it\r");
        t.wait("panel", |t| t.text().contains(PANEL));
        std::thread::sleep(Duration::from_millis(settled));
        t.press(draft);
        std::thread::sleep(Duration::from_millis(pause));
        // Python's panel reads a blank entry, or one that names no choice,
        // as a refusal; so does this one. On a busy machine the first Enter
        // can still fall inside the panel's input drain and be dropped,
        // which approves nothing either, so Enter is pressed until the
        // refusal shows. Enter alone can never do anything else.
        let end = Instant::now() + Duration::from_secs(15);
        while !t.text().contains("Understood.") {
            assert!(Instant::now() < end, "no refusal: {}", t.text());
            t.press("\r");
            std::thread::sleep(Duration::from_millis(300));
        }
        assert_eq!(runs(&home), 0, "{draft:?} after {pause} ms");
        assert_eq!(
            result(&server.bodies()[1]),
            "Tool policy denied bash (approval_denied)"
        );
        let shown = t.text();
        assert!(shown.contains("3. deny"), "the choices are numbered: {shown}");
        assert!(shown.contains("Enter alone"), "the panel says how to answer: {shown}");
        t.press("/exit\r");
        assert_eq!(t.finish(), Some(0));
        assert_eq!(runs(&home), 0);
    }
}

#[test]
fn deny_and_escape_run_nothing_and_the_model_is_told() {
    for keys in ["3\r", "deny\r", "\x1b"] {
        let (_dir, home) = home();
        let server = serve(vec![shell(), said("Understood.")]);
        let mut t = Terminal::start(&home, server.port, &["--tools", "bash", "--no-session"]);
        t.press("count it\r");
        t.panel();
        t.press(keys);
        t.wait("answer", |t| t.text().contains("Understood."));
        assert_eq!(runs(&home), 0, "{keys:?}");
        assert_eq!(
            result(&server.bodies()[1]),
            "Tool policy denied bash (approval_denied)"
        );
        t.press("/exit\r");
        assert_eq!(t.finish(), Some(0));
        assert_eq!(runs(&home), 0);
    }
}

#[test]
fn a_closed_terminal_runs_nothing_and_asks_nothing_more() {
    let (_dir, home) = home();
    let server = serve(vec![shell(), said("never")]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "bash", "--no-session"]);
    t.press("count it\r");
    t.panel();
    t.signal(libc::SIGHUP);
    assert_eq!(t.finish(), Some(128 + libc::SIGHUP));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(runs(&home), 0);
    assert_eq!(server.bodies().len(), 1, "no request after the terminal closed");
}

#[test]
fn modes_without_a_terminal_refuse_tools_that_need_approval() {
    for (args, input) in [
        (vec!["--tools", "bash", "--no-session", "count it"], ""),
        (vec!["--mode", "json", "--tools", "bash", "--no-session", "count it"], ""),
        (vec!["--tools", "bash", "--no-session"], "count it\n"),
    ] {
        let (_dir, home) = home();
        let server = serve(vec![shell(), said("I could not run it.")]);
        let out = run(&home, server.port, &args, input);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        assert!(
            stderr.contains("bash needs approval") && stderr.contains("terminal"),
            "{args:?} {stderr}"
        );
        // A chat that does not go to OpenAI always says so.
        let notice = format!("127.0.0.1:{}, not api.openai.com", server.port);
        assert_eq!(stderr.matches(&notice).count(), 1, "{args:?} {stderr}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("I could not run it."));
        assert_eq!(runs(&home), 0, "{args:?}");
        assert_eq!(
            result(&server.bodies()[1]),
            "Tool policy denied bash (approval_unavailable)"
        );
    }
}

#[test]
fn a_kill_after_the_tool_ran_keeps_the_turn_once_and_runs_nothing_again() {
    let (_dir, home) = home();
    let session = ["--tools", "bash", "--session", "chat.jsonl"];
    let server = serve(vec![shell(), None]);
    let mut t = Terminal::start(&home, server.port, &session);
    t.press("count it\r");
    t.panel();
    t.press(ALLOW_ONCE);
    // The tool ran and its result is on the way to the model.
    server.wait(2);
    assert_eq!(runs(&home), 1);
    t.signal(libc::SIGKILL);
    t.finish();

    let again = serve(vec![said("fine"), said("still fine")]);
    let out = run(&home, again.port, &[&session[..], &["after"]].concat(), "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // A tool ran, so only a person can close the turn. Until then each
    // opening says so and names the command.
    assert_eq!(stderr.matches("A previous turn was interrupted").count(), 1, "{stderr}");
    assert!(stderr.contains("waing --resolve-interrupted"), "{stderr}");
    let out = run(&home, again.port, &[&session[..], &["later"]].concat(), "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("A previous turn was interrupted").count(), 1, "{stderr}");
    assert_eq!(runs(&home), 1, "the command never ran again");
    assert_eq!(server.bodies().len(), 2, "nothing was sent again");
    // The next requests hold the call at most once and never ask to run it.
    for body in again.bodies() {
        let text = body.to_string();
        assert!(text.matches("printf ran").count() <= 1, "{text}");
    }
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert_eq!(saved.matches("native_interrupted_turn").count(), 1, "{saved}");
    for word in ["after", "later", "fine", "still fine"] {
        assert_eq!(saved.matches(&format!("\"{word}\"")).count(), 1, "{word}: {saved}");
    }
    // The turn's record is kept until the person resolves it.
    let journals = || std::fs::read_dir(&home).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".native-")).count();
    assert_eq!(journals(), 1);
    let out = Command::new(bin()).args(["--resolve-interrupted", "chat.jsonl"]).env_clear().env("HOME", &home).current_dir(&home).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(journals(), 0);
}

#[test]
fn two_turns_recall_the_first_through_the_program() {
    let (_dir, home) = home();
    let server = serve(vec![said("answer one"), said("answer two")]);
    let out = run(&home, server.port, &["--session", "chat.jsonl"], "first question\nsecond question\n");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    let second = bodies[1]["input"].to_string();
    for text in ["first question", "answer one", "second question"] {
        assert_eq!(second.matches(text).count(), 1, "{text}: {second}");
    }
}

#[test]
fn the_key_never_leaves_through_a_tool_result() {
    let (_dir, home) = home();
    std::fs::write(home.join(".env"), format!("OPENAI_API_KEY={KEY}\n")).unwrap();
    let server = serve(vec![call("read", json!({"path":".env"})), said("Read it.")]);
    let out = run(&home, server.port, &["--tools", "read", "--session", "chat.jsonl", "show my env"], "");
    // A file holding the key needs an approval, which print mode cannot ask
    // for (WP4, W2-9). The terminal case, with redaction as the second
    // layer, is in chat_controls.rs.
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let bodies = server.bodies();
    let sent = result(&bodies[1]);
    assert_eq!(sent, "Tool policy denied read (approval_unavailable)");
    for body in &bodies {
        assert!(!body.to_string().contains(KEY), "{body}");
    }
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(!saved.contains(KEY), "{saved}");
}

/// Design acceptance 3 on the interactive screen: text that looks like a
/// credential to a pattern, such as code, is shown as it was said, and it is
/// in the chat file as it was said.
#[test]
fn code_like_text_is_shown_on_the_screen_as_it_was_said() {
    const SAID: &str = "def login(password: str): self.max_tokens = max_tokens";
    let (_dir, home) = home();
    let server = serve(vec![said(SAID)]);
    let mut t = Terminal::start(&home, server.port, &["--session", "chat.jsonl"]);
    t.press("show api_key=abc123\r");
    t.wait("the reply", |t| t.text().contains(SAID));
    let screen = t.text();
    assert!(screen.contains("api_key=abc123"), "{screen:?}");
    assert!(!screen.contains("[REDACTED]"), "{screen:?}");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(saved.contains(SAID) && saved.contains("show api_key=abc123"), "{saved}");
    assert!(!saved.contains("[REDACTED]"), "{saved}");
}

/// Every tool call in a request has exactly one result, and every result a call.
fn paired(body: &Value) {
    let items = body["input"].as_array().unwrap();
    let ids = |kind: &str| -> Vec<String> {
        let of = items.iter().filter(|i| i["type"] == kind);
        of.map(|i| i["call_id"].as_str().unwrap().to_owned()).collect()
    };
    let (mut calls, mut results) = (ids("function_call"), ids("function_call_output"));
    calls.sort();
    results.sort();
    assert_eq!(calls, results, "{body}");
    calls.dedup();
    assert_eq!(calls.len(), results.len(), "a call is answered twice: {body}");
}

const INTERRUPTED: &str = "A previous turn was interrupted";

/// WP4b slice 2. A chat stopped while an approval panel waits: the waiting
/// call never runs, nothing is sent twice, and the chat opens again as a
/// chat the provider accepts.
#[test]
fn a_stop_at_a_waiting_panel_runs_nothing_and_reopens_cleanly() {
    for signal in [libc::SIGKILL, libc::SIGHUP, libc::SIGTERM] {
        let (_dir, home) = home();
        let session = ["--tools", "bash", "--session", "chat.jsonl"];
        let server = serve(vec![shell(), said("never")]);
        let mut t = Terminal::start(&home, server.port, &session);
        t.press("count it\r");
        t.panel();
        t.signal(signal);
        t.finish();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(runs(&home), 0, "signal {signal}");
        assert_eq!(server.bodies().len(), 1, "signal {signal}: nothing after the stop");

        // The chat opens on a terminal with no panel left over from the stop.
        let again = serve(vec![said("fine"), said("still fine"), said("all fine")]);
        let mut t = Terminal::start(&home, again.port, &session);
        std::thread::sleep(Duration::from_millis(400));
        let screen = t.text();
        assert!(!screen.contains(PANEL), "signal {signal}: {screen:?}");
        assert!(screen.matches(INTERRUPTED).count() <= 1, "{screen:?}");
        t.press("after\r");
        t.wait("the reply", |t| t.text().contains("fine"));
        t.press("/exit\r");
        assert_eq!(t.finish(), Some(0), "signal {signal}");
        // And once more without a terminal. A turn the stop left unsettled
        // is announced at each start, once, until the person resolves it
        // (WP-R1 slice A); after that nothing is announced.
        let out = run(&home, again.port, &[&session[..], &["later"]].concat(), "");
        assert_eq!(out.status.code(), Some(0), "signal {signal}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.matches(INTERRUPTED).count() <= 1, "signal {signal}: {stderr}");
        if stderr.contains(INTERRUPTED) {
            let out = run(&home, again.port, &["--resolve-interrupted", "chat.jsonl"], "");
            assert_eq!(out.status.code(), Some(0), "signal {signal}: {out:?}");
        }
        let out = run(&home, again.port, &[&session[..], &["last"]].concat(), "");
        assert_eq!(out.status.code(), Some(0), "signal {signal}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(INTERRUPTED), "signal {signal}: {stderr}");

        assert_eq!(runs(&home), 0, "signal {signal}: the waiting call never ran");
        assert_eq!(server.bodies().len(), 1, "signal {signal}: nothing was sent again");
        let bodies = again.bodies();
        assert_eq!(bodies.len(), 3, "signal {signal}");
        for body in &bodies {
            paired(body);
            // No request offers the waiting call as one still to run.
            assert!(body.to_string().matches("printf ran").count() <= 1, "{body}");
        }
        let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
        for word in ["after", "later", "last", "fine", "still fine", "all fine"] {
            assert_eq!(saved.matches(&format!("\"{word}\"")).count(), 1, "signal {signal} {word}: {saved}");
        }
        let left = std::fs::read_dir(&home).unwrap();
        let left: Vec<_> = left
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".native-"))
            .collect();
        assert!(left.is_empty(), "signal {signal}: {left:?}");
    }
}

/// WP-R1's contract for the same stop (slice B2): the turn is in the chat as
/// far as it got, the prompt and the call that waited, and the next request
/// carries both, with the call answered `No result provided`. A kill leaves
/// the turn unsettled: it is announced once and recorded once, and the record
/// holds no prompt, because the prompt is an ordinary message in the chat.
#[test]
fn a_stop_at_a_waiting_panel_keeps_the_turn_as_far_as_it_got() {
    for signal in [libc::SIGKILL, libc::SIGHUP, libc::SIGTERM] {
        let (_dir, home) = home();
        let session = ["--tools", "bash", "--session", "chat.jsonl"];
        let server = serve(vec![shell(), said("never")]);
        let mut t = Terminal::start(&home, server.port, &session);
        t.press("count the files\r");
        t.panel();
        t.signal(signal);
        t.finish();
        let again = serve(vec![said("fine")]);
        let out = run(&home, again.port, &[&session[..], &["after"]].concat(), "");
        assert_eq!(out.status.code(), Some(0), "signal {signal}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let notices = stderr.matches(INTERRUPTED).count();
        let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
        let rows: Vec<Value> = saved.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let records: Vec<&Value> = rows
            .iter()
            .filter(|r| r["customType"] == "native_interrupted_turn")
            .collect();
        assert_eq!(saved.matches("count the files").count(), 1, "signal {signal}: {saved}");
        assert_eq!(records.len(), notices, "signal {signal}: {stderr}");
        if signal == libc::SIGKILL {
            assert_eq!(notices, 1, "{stderr}");
            assert_eq!(records[0]["data"]["reason"], "interrupted", "{saved}");
        }
        let bodies = again.bodies();
        assert_eq!(bodies.len(), 1, "signal {signal}");
        paired(&bodies[0]);
        let text = bodies[0].to_string();
        assert!(text.contains("count the files"), "signal {signal}: {text}");
        assert_eq!(text.matches("printf ran").count(), 1, "signal {signal}: {saved}");
        if signal == libc::SIGKILL {
            assert!(text.contains("No result provided"), "{text}");
        }
        assert_eq!(server.bodies().len(), 1, "signal {signal}: nothing was sent again");
        assert_eq!(runs(&home), 0, "signal {signal}: the waiting call never ran");
    }
}

#[path = "live_tools/managed_jobs.rs"] mod managed_jobs;
