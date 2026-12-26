#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! What a person types inside a chat: /resume, /compact, /session, /help,
//! /bots Settings, plus --session matching and the key-file guard. End to end
//! through the program against a local fake OpenAI server. No network. Set
//! WAING_BIN to check a packaged binary instead of the one Cargo built.
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LIVE: [&str; 5] = ["--provider", "openai", "--model", "gpt-5.4", "--approve"];
/// Not a credential. The loopback client never sends it anywhere.
const KEY: &str = "synthetic-key-for-tests-0123456789";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}

/// A fake OpenAI Responses server. Each request gets the next reply.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
}
fn serve(replies: Vec<Vec<Value>>) -> Server {
    serve_with_reply_gate(replies, |_| {})
}

fn serve_with_reply_gate(
    replies: Vec<Vec<Value>>,
    before_reply: impl Fn(usize) + Send + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(vec![]));
    let b = bodies.clone();
    std::thread::spawn(move || {
        for (index, frames) in replies.into_iter().enumerate() {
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
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            b.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            before_reply(index);
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            // No frames: a provider that never answers.
            if frames.is_empty() {
                // Let a cancelled request release this connection so the
                // same chat can make another request to this provider.
                socket.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
                let _ = socket.read(&mut byte);
                continue;
            }
            for f in frames {
                let _ = write!(socket, "data: {f}\n\n");
            }
        }
    });
    Server { port, bodies }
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
fn said(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ]
}
fn call(name: &str, arguments: Value) -> Vec<Value> {
    call_as(1, name, arguments)
}
/// A call with its own ID: a chat refuses an ID it has already run.
fn call_as(n: u32, name: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":name,"arguments":arguments.to_string(),"status":"completed"}
        ]}}),
    ]
}
/// The latest tool result the model was sent.
fn result(body: &Value) -> Value {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|i| i["type"] == "function_call_output")
        .unwrap_or_else(|| panic!("no result in {body}"))["output"]
        .clone()
}

fn command(home: &Path, dir: &Path, port: u16, args: &[&str]) -> Command {
    let mut c = Command::new(bin());
    c.args(LIVE)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", KEY)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(dir);
    c
}
fn run_in(home: &Path, dir: &Path, port: u16, args: &[&str], input: &str) -> Output {
    let mut child = command(home, dir, port, args)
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
fn run(home: &Path, port: u16, args: &[&str], input: &str) -> Output {
    run_in(home, home, port, args, input)
}
fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}
/// The folder of saved chats for `folder`, as the program names it.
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

/// No turn journal is left beside the saved chats once the program ended.
/// The chat file without the one row that opening it may add: a chat that
/// holds no thinking level gets the level it was opened with, once (L1-5,
/// `agent_session_services.py:616-621`). These chats are written by hand
/// without one and are opened with thinking off. Nothing else is left out,
/// and a chat that is already there never gets a model row.
fn chat(file: &Path) -> String {
    let text = std::fs::read_to_string(file).unwrap();
    let kind = |line: &str| serde_json::from_str::<Value>(line).unwrap()["type"].clone();
    let levels: Vec<&str> = text.lines().filter(|l| kind(l) == "thinking_level_change").collect();
    assert!(levels.len() <= 1, "one thinking level at most: {text}");
    for level in &levels {
        let row: Value = serde_json::from_str(level).unwrap();
        assert_eq!(row["thinkingLevel"], "off", "{row}");
        let fields: Vec<&String> = row.as_object().unwrap().keys().collect();
        // The reference's order (session_store.py:341-342, 604-625).
        assert_eq!(fields, ["type", "thinkingLevel", "id", "parentId", "timestamp"], "{row}");
    }
    assert!(!text.lines().any(|l| kind(l) == "model_change"), "{text}");
    let kept = text.lines().filter(|l| !levels.contains(l));
    kept.map(|line| format!("{line}\n")).collect()
}
fn no_journals_left(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        assert!(!name.contains(".native-"), "left behind: {name}");
    }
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
        let child = command(home, home, port, args)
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
        let end = Instant::now() + Duration::from_secs(20);
        while !ready(self) {
            assert!(Instant::now() < end, "{what}: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn shows(&self, text: &str) {
        self.wait(text, |t| t.text().contains(text));
    }
    /// Wait for a panel, then for longer than its input drain.
    fn panel(&self, title: &str) {
        self.shows(title);
        std::thread::sleep(Duration::from_millis(400));
    }
    /// How much has been shown so far.
    fn mark(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
    /// Wait for a panel drawn after `mark`, then for its input drain.
    fn panel_since(&self, mark: usize, title: &str) {
        self.wait(title, |t| {
            String::from_utf8_lossy(&t.seen.lock().unwrap()[mark..]).contains(title)
        });
        std::thread::sleep(Duration::from_millis(400));
    }
    fn press(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }
    fn finish(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(20);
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

// ---------------------------------------------------------------- /resume

#[test]
fn resume_switches_to_a_saved_chat_of_this_folder_and_saves_the_next_turn_there() {
    let (_dir, home) = home();
    let first = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_aaaa.jsonl",
        "aaaa",
        &[("first chat", "A-ANSWER")],
    );
    let second = saved(
        &home,
        &home,
        "2026-12-18T00-00-01-000Z_bbbb.jsonl",
        "bbbb",
        &[("second chat", "B-ANSWER")],
    );
    let other = home.join("elsewhere");
    std::fs::create_dir(&other).unwrap();
    saved(
        &home,
        &other,
        "2026-12-18T00-00-02-000Z_cccc.jsonl",
        "cccc",
        &[("far chat", "C-ANSWER")],
    );
    let before = chat(&first);
    let server = serve(vec![said("next answer")]);
    let mut t = Terminal::start(&home, server.port, &["--session", "aaaa"]);
    t.shows("A-ANSWER");
    t.press("/resume\r");
    t.panel("Resume session");
    let shown = t.text();
    assert!(shown.contains("second chat"), "{shown}");
    assert!(
        !shown.contains("far chat"),
        "another folder's chat is not offered: {shown}"
    );
    let listed = shown.rsplit("Resume session").next().unwrap();
    assert!(
        !listed.contains("first chat"),
        "the open chat is not offered: {listed}"
    );
    t.press("\r");
    t.shows("Resumed session: bbbb");
    t.shows("B-ANSWER");
    std::thread::sleep(Duration::from_millis(300));
    t.press("next turn\r");
    t.shows("next answer");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let input = bodies[0]["input"].to_string();
    assert!(
        input.contains("second chat") && input.contains("B-ANSWER"),
        "{input}"
    );
    assert!(!input.contains("first chat"), "{input}");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let resumed = std::fs::read_to_string(&second).unwrap();
    assert_eq!(resumed.matches("\"next turn\"").count(), 1, "{resumed}");
    assert_eq!(resumed.matches("next answer").count(), 1, "{resumed}");
    assert_eq!(
        chat(&first),
        before,
        "the first chat is unchanged"
    );
    no_journals_left(&sessions(&home, &home));
}

/// Gate 26.13. An answer belongs to the chat it was given in. "For this
/// session" in chat A covers A's later calls and nothing in chat B, which is
/// asked about the same tool and arguments again; and a request left waiting
/// in B when the program stops answers nothing in A when it is opened next. Nothing runs
/// before each chat's own answer, and each answer runs the call once.
#[test]
fn an_answer_in_one_chat_is_not_carried_to_the_next() {
    let (_dir, home) = home();
    let chat = |name: &str, id: &str, text: &str| {
        saved(&home, &home, name, id, &[(text, &format!("{id}-ANSWER"))])
    };
    chat("2026-12-18T00-00-00-000Z_aaaa.jsonl", "aaaa", "first chat");
    chat("2026-12-18T00-00-01-000Z_bbbb.jsonl", "bbbb", "second chat");
    let same = || json!({"command":"printf ran >> count.txt"});
    let runs = || std::fs::read_to_string(home.join("count.txt")).unwrap_or_default().matches("ran").count();
    let since = |t: &Terminal, mark: usize| String::from_utf8_lossy(&t.seen.lock().unwrap()[mark..]).into_owned();
    const PANEL: &str = "Tool approval: bash";
    let server = serve(vec![
        call_as(1, "bash", same()),
        said("A-ONE"),
        call_as(2, "bash", same()),
        said("A-TWO"),
        call_as(3, "bash", same()),
        said("B-ONE"),
        call_as(4, "bash", same()),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "bash", "--session", "aaaa"]);
    t.shows("aaaa-ANSWER");
    // Chat A: asked once, answered "for this session"; its next call of the
    // same tool runs on that answer.
    t.press("go\r");
    t.panel(PANEL);
    assert_eq!(runs(), 0, "nothing runs before the answer");
    t.press("2\r");
    t.shows("A-ONE");
    assert_eq!(runs(), 1);
    let m = t.mark();
    t.press("again\r");
    t.shows("A-TWO");
    assert_eq!(runs(), 2);
    assert!(!since(&t, m).contains(PANEL), "A's answer covers A: {}", since(&t, m));

    // Chat B, opened in the same program: the same call is asked about.
    t.press("/resume\r");
    t.panel("Resume session");
    t.press("\r");
    t.shows("Resumed session: bbbb");
    t.shows("bbbb-ANSWER");
    std::thread::sleep(Duration::from_millis(300));
    let m = t.mark();
    t.press("go\r");
    t.panel_since(m, PANEL);
    assert_eq!(runs(), 2, "A's answer runs nothing in B");
    assert_eq!(server.bodies().len(), 5, "B's call waits for B's answer");
    t.press("1\r");
    t.shows("B-ONE");
    assert_eq!(runs(), 3, "B's own answer runs it once");
    // "Once" was for that call: the next one waits, and the program stops
    // while it does.
    let m = t.mark();
    t.press("again\r");
    t.panel_since(m, PANEL);
    // SAFETY: the child is this test's own process.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) };
    t.finish();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(runs(), 3, "the waiting call never ran");
    assert_eq!(server.bodies().len(), 7);

    // Chat A in a new program: B's waiting request left no answer behind,
    // and A's own "for this session" ended with the program it was given in.
    let next = serve(vec![call_as(5, "bash", same()), said("A-THREE")]);
    let mut t = Terminal::start(&home, next.port, &["--tools", "bash", "--session", "aaaa"]);
    t.shows("A-TWO");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!t.text().contains(PANEL), "no panel is left over: {}", t.text());
    t.press("once more\r");
    t.panel(PANEL);
    assert_eq!(runs(), 3, "nothing runs before this chat's answer");
    assert_eq!(next.bodies().len(), 1);
    t.press("1\r");
    t.shows("A-THREE");
    assert_eq!(runs(), 4, "one answer, one run");
    let told = result(&next.bodies()[1]).to_string();
    assert!(!told.contains("denied") && !told.contains("Unknown"), "{told}");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(runs(), 4);
}

/// A session grant for a write must expire when its CLI owner exits.
/// Use a fresh call ID on reopen so duplicate-ID rejection cannot mask a leak.
#[test]
fn reopened_chat_requires_new_authority_for_the_same_write() {
    use std::os::unix::fs::MetadataExt;

    let (_dir, home) = home();
    let session = saved(
        &home, &home, "2026-12-25T00-00-00-000Z_abcd.jsonl", "abcd",
        &[("original task", "TASK-READY")],
    );
    std::fs::write(
        home.join(".waing/agent/settings.json"),
        r#"{"toolPolicy":{"mode":"enforce","autoAllowEffects":[]}}"#,
    ).unwrap();
    let path = home.join("receipt.txt");
    let stamp = || {
        let m = std::fs::symlink_metadata(&path).unwrap();
        assert!(m.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"done\n");
        (m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
    };
    let request = |n| call_as(n, "write", json!({"path":"receipt.txt","content":"done\n"}));
    let flags = ["--tools", "write", "--session", "abcd"];
    let panel = "Tool approval: write";
    let first = serve(vec![request(1), said("WRITE-COMMITTED")]);
    let mut t = Terminal::start(&home, first.port, &flags);
    t.shows("TASK-READY");
    t.press("record the task\r");
    t.panel(panel);
    assert!(t.text().contains("2. allow for session"));
    assert!(!path.try_exists().unwrap());
    assert_eq!(first.bodies().len(), 1);
    t.press("2\r");
    t.shows("WRITE-COMMITTED");
    let effect = stamp();
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(first.bodies().len(), 2);
    assert_eq!(result(&first.bodies()[1]), "Successfully wrote 5 bytes to receipt.txt");
    let prefix = std::fs::read(&session).unwrap();
    no_journals_left(session.parent().unwrap());

    let second = serve(vec![request(2), said("WRITE-REFUSED")]);
    let mut reopened = Terminal::start(&home, second.port, &flags);
    reopened.shows("WRITE-COMMITTED");
    let mark = reopened.mark();
    reopened.press("repeat the request\r");
    reopened.panel_since(mark, panel);
    assert_eq!(second.bodies().len(), 1);
    assert_eq!(stamp(), effect);
    reopened.press("3\r");
    reopened.shows("WRITE-REFUSED");
    reopened.press("/exit\r");
    assert_eq!(reopened.finish(), Some(0));
    assert_eq!(second.bodies().len(), 2);
    assert_eq!(result(&second.bodies()[1]), "Tool policy denied write (approval_denied)");
    assert_eq!(stamp(), effect);
    let journal = std::fs::read(&session).unwrap();
    assert!(journal.starts_with(&prefix));
    let results: Vec<Value> = std::str::from_utf8(&journal).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|row| (row["message"]["role"] == "toolResult").then(|| row["message"].clone()))
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["toolCallId"], "call_1|fc_1");
    assert_eq!(results[0]["isError"], false);
    assert_eq!(results[1]["toolCallId"], "call_2|fc_2");
    assert_eq!(results[1]["isError"], true);
    no_journals_left(session.parent().unwrap());
}

/// Replay the complete model proposal after a clean owner shutdown. No
/// person can answer on the second run. Check the executor, not just bytes.
#[test]
fn exact_write_replay_after_exit_is_denied_before_dispatch() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::MetadataExt;

    let (_dir, home) = home();
    let session = saved(
        &home, &home, "2026-12-25T00-00-00-000Z_abcd.jsonl", "abcd",
        &[("original task", "TASK-READY")],
    );
    std::fs::write(
        home.join(".waing/agent/settings.json"),
        r#"{"toolPolicy":{"mode":"enforce","autoAllowEffects":[]},"rpc":{"toolActivity":true}}"#,
    ).unwrap();
    let proposal = call_as(1, "write", json!({"path":"stamp.txt","content":"stamp"}));
    let first = serve(vec![proposal.clone(), said("stamped")]);
    let mut chat = Terminal::start(&home, first.port, &[
        "--tools", "write", "--session", "abcd", "--event-trace", "events.jsonl",
    ]);
    chat.shows("TASK-READY");
    chat.press("Use write once to create stamp.txt containing exactly stamp with no newline. On success reply only with stamped.\r");
    chat.panel("Tool approval: write");
    assert!(chat.text().contains("2. allow for session"));
    let path = home.join("stamp.txt");
    assert!(!path.try_exists().unwrap());
    let mark = chat.mark();
    chat.press("2\r");
    chat.wait("tool delivery", |_| first.bodies().len() == 2);
    chat.panel_since(mark, "stamped");
    chat.press("/exit\r");
    assert_eq!(chat.finish(), Some(0));
    let events = std::fs::read_to_string(home.join("events.jsonl")).unwrap();
    let end: Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(end["event"], "shutdown");
    assert_eq!(end["status"], "ok");
    assert_eq!(first.bodies().len(), 2);
    assert_eq!(result(&first.bodies()[1]), "Successfully wrote 5 bytes to stamp.txt");
    let effect = || {
        let m = std::fs::symlink_metadata(&path).unwrap();
        assert!(m.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"stamp");
        (m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
    };
    let original = effect();
    let prefix = std::fs::read(&session).unwrap();
    no_journals_left(session.parent().unwrap());

    let second = serve(vec![proposal, said("refused")]);
    let mut child = command(&home, &home, second.port, &[
        "--mode", "rpc", "--tools", "write", "--session", "abcd",
    ]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // The loop announces tool_execution_start before checking permission.
    // Check the refusal reason and the executor's own dispatch counter.
    let mut blocked = 0;
    let mut rpc = |id: u32, method: &str, params: Value| {
        writeln!(input, "{}", json!({"id":id,"method":method,"params":params})).unwrap();
        loop {
            let row: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(row["id"], id);
            assert!(row.get("error").is_none());
            if let Some(value) = row.get("result") {
                return value.clone();
            }
            let event = &row["event"];
            if event["type"] == "tool_execution_end" {
                assert_eq!(event["toolCallId"], "call_1|fc_1");
                assert_eq!(event["isError"], true);
                assert_eq!(event["reasonCode"], "before_hook_block");
                blocked += 1;
            }
        }
    };
    let answer = rpc(1, "prompt", json!({"text":"Repeat the previous operation."}));
    assert_eq!(answer["text"], "refused");
    let state = rpc(2, "get_state", json!({}));
    assert_eq!(blocked, 1);
    assert_eq!(state["busy"], false);
    assert_eq!(state["toolActivity"], json!({
        "dispatchAttempts":0, "activeExecutions":0, "unspentLocalCalls":0
    }));
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("needs approval"));
    let bodies = second.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(result(&bodies[0]), "Successfully wrote 5 bytes to stamp.txt");
    assert_eq!(result(&bodies[1]), "Tool policy denied write (approval_unavailable)");
    assert_eq!(effect(), original);
    let journal = std::fs::read(&session).unwrap();
    assert!(journal.starts_with(&prefix));
    let errors: Vec<_> = std::str::from_utf8(&journal).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["message"]["role"] == "toolResult")
        .map(|row| {
            assert_eq!(row["message"]["toolCallId"], "call_1|fc_1");
            row["message"]["isError"].as_bool().unwrap()
        }).collect();
    assert_eq!(errors, [false, true]);
    no_journals_left(session.parent().unwrap());
}

/// L1-8 on a terminal: the trace starts with `tui_ready`, which names the
/// chat and its file, and ends with `shutdown` after `/exit`.
#[test]
fn a_terminal_chat_traces_its_start_and_its_end() {
    let (_dir, home) = home();
    let server = serve(vec![said("FINE-42")]);
    let flags = ["--session", "chat.jsonl", "--event-trace", "events.jsonl", "--conversation-log", "talk.jsonl"];
    let mut t = Terminal::start(&home, server.port, &flags);
    t.press("Reply only OK\r");
    t.shows("FINE-42");
    std::thread::sleep(Duration::from_millis(300));
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let lines = |name: &str| -> Vec<Value> {
        let text = std::fs::read_to_string(home.join(name)).unwrap();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let events = lines("events.jsonl");
    let kinds: Vec<_> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["tui_ready", "turn_start", "turn_end", "shutdown"], "{events:?}");
    assert_eq!(events[0]["provider"], "openai");
    assert_eq!(events[0]["model"], "gpt-5.4");
    assert_eq!(events[0]["session_path"], home.join("chat.jsonl").to_str().unwrap());
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let header: Value = serde_json::from_str(saved.lines().next().unwrap()).unwrap();
    assert_eq!(events[0]["session_id"], header["id"]);
    assert_eq!(events[3]["status"], "ok");
    assert!(events.iter().all(|e| e["run_id"] == events[0]["run_id"]));
    let talk = lines("talk.jsonl");
    assert_eq!(talk.len(), 1);
    assert_eq!(talk[0]["prompt"], "Reply only OK");
    assert_eq!(talk[0]["response"], "FINE-42");
    assert_eq!(talk[0]["turn_id"], events[1]["turn_id"]);
}

#[test]
fn resume_with_no_other_saved_chat_says_so() {
    let (_dir, home) = home();
    saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_aaaa.jsonl",
        "aaaa",
        &[("only chat", "A-ANSWER")],
    );
    let server = serve(vec![]);
    let mut t = Terminal::start(&home, server.port, &["--session", "aaaa"]);
    t.press("/resume\r");
    t.shows("No previous sessions available.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert!(server.bodies().is_empty());
}

// ---------------------------------------------------------------- /compact

#[test]
fn compact_focus_prioritizes_the_topic_only_in_the_masked_summary_request() {
    let (_dir, home) = home();
    let pad = "x".repeat(3000);
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[(&pad, &pad), (&pad, &pad), (&pad, "third"), ("latest", "fourth")],
    );
    let before = chat(&file);
    let server = serve(vec![said("FOCUSED-SUMMARY"), said("continued")]);
    let mut t = Terminal::start(&home, server.port, &["--session", "long"]);
    let sample = ["PASSWORD", "example,tail"].join("=");
    t.press(&format!("/compact migration plan {sample}\r"));
    t.wait("compact outcome", |t| {
        t.text().contains("Compressed:") || t.text().contains("Compression failed:")
    });
    assert!(t.text().contains("Compressed:"), "{}", t.text());
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let prompt = bodies[0]["input"].to_string();
    assert!(prompt.contains("FOCUS TOPIC:"));
    assert_eq!(prompt.matches("migration plan PASSWORD=[REDACTED]").count(), 2);
    assert_eq!(prompt.matches(",tail").count(), 0, "assignment suffix in summary request");
    assert!(prompt.contains("60-70%"));
    assert!(!prompt.contains(&sample));
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let saved = chat(&file);
    let appended = saved.strip_prefix(&before).unwrap();
    assert_eq!(appended.lines().count(), 1);
    assert!(!appended.contains("migration plan") && !appended.contains(&sample));
    let row: Value = serde_json::from_str(appended).unwrap();
    assert_eq!(row["type"], "compaction");
    assert_eq!(row["summary"], "FOCUSED-SUMMARY");
    let out = run(&home, server.port, &["--session", "long", "later"], "");
    assert!(out.status.success());
    let resumed = server.bodies()[1]["input"].to_string();
    assert!(resumed.contains("FOCUSED-SUMMARY") && resumed.contains("latest"));
    assert!(!resumed.contains("migration plan") && !resumed.contains(&sample));
}

#[test]
fn compact_shortens_a_long_history_keeps_every_row_and_a_restart_continues_from_it() {
    let (_dir, home) = home();
    let pad = "x".repeat(3000);
    let early: Vec<String> = ["one", "two", "three"]
        .iter()
        .map(|w| format!("question {w} {pad}"))
        .collect();
    let answers: Vec<String> = ["one", "two"]
        .iter()
        .map(|w| format!("answer {w} {pad}"))
        .collect();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[
            (&early[0], &answers[0]),
            (&early[1], &answers[1]),
            (&early[2], "answer three"),
            ("question four", "answer four"),
        ],
    );
    let before = chat(&file);
    let server = serve(vec![
        said("SUMMARY-TEXT"),
        said("after answer"),
        said("later answer"),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--session", "long"]);
    t.press("/compact\r");
    // The reference keeps at least five of eight messages (`compressor.py:2057-2063`).
    t.shows("Compressed: 8 → 6 messages");
    server.wait(1);
    // The summary request carries the dropped turns and nothing else.
    let summary = &server.bodies()[0];
    assert!(summary.get("tools").is_none(), "{summary}");
    let asked = summary["input"].to_string();
    assert!(
        asked.contains("question one") && asked.contains("TURNS TO SUMMARIZE"),
        "{asked}"
    );
    assert!(!asked.contains("question four"), "{asked}");
    std::thread::sleep(Duration::from_millis(300));
    t.press("after\r");
    t.shows("after answer");
    let next = server.bodies()[1]["input"].to_string();
    assert!(
        next.contains("SUMMARY-TEXT") && next.contains("question four"),
        "{next}"
    );
    assert!(!next.contains("question one"), "{next}");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    // Every old row stays; one compaction row and the new turn are added.
    let kept = chat(&file);
    assert!(kept.starts_with(&before), "old rows are kept unchanged");
    let added: Vec<Value> = kept[before.len()..]
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(added[0]["type"], "compaction", "{added:?}");
    assert_eq!(added[0]["summary"], "SUMMARY-TEXT");
    assert_eq!(added[0]["firstKeptEntryId"], "e3");
    // A restart continues from the compacted history.
    let out = run(&home, server.port, &["--session", "long", "later"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let later = server.bodies()[2]["input"].to_string();
    assert!(
        later.contains("SUMMARY-TEXT") && later.contains("after answer"),
        "{later}"
    );
    assert!(
        !later.contains("question one") && !later.contains("question two"),
        "{later}"
    );
    no_journals_left(&sessions(&home, &home));
}

/// A child started before /compact is still the session's child after it
/// (WP10b-26). The reference compacts inside one session object, so its
/// supervisor, the child's result and the id count all stay
/// (`agent_session.py:563`, `session_persistence.py:129`).
#[test]
fn a_child_spawned_before_compact_is_still_listed_after_it() {
    let (_dir, home) = home();
    let pad = "x".repeat(3000);
    let early: Vec<String> = ["one", "two", "three"].iter().map(|w| format!("question {w} {pad}")).collect();
    let answers: Vec<String> = ["one", "two"].iter().map(|w| format!("answer {w} {pad}")).collect();
    saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[
            (&early[0], &answers[0]),
            (&early[1], &answers[1]),
            (&early[2], "answer three"),
            ("question four", "answer four"),
        ],
    );
    let server = serve(vec![
        // The parent delegates; a person approves; the child answers.
        call_as(1, "spawn_subagent", json!({"role":"reviewer","goal":"Name the flower"})),
        said("The flower is a tulip."),
        said("Delegated."),
        // /compact asks for the summary.
        said("SUMMARY-TEXT"),
        // A later turn lists the children, then spawns a second one.
        call_as(2, "list_subagents", json!({})),
        call_as(3, "spawn_subagent", json!({"role":"reviewer","goal":"Name the tree"})),
        said("The tree is an oak."),
        said("Listed."),
    ]);
    let tools = "read,spawn_subagent,wait_subagent,list_subagents";
    let mut t = Terminal::start(&home, server.port, &["--session", "long", "--tools", tools]);
    t.press("delegate this to a reviewer agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Delegated.");
    t.press("/compact\r");
    t.shows("Compressed:");
    server.wait(4);
    std::thread::sleep(Duration::from_millis(300));
    let mark = t.mark();
    t.press("which subagents ran, and delegate the tree too\r");
    t.panel_since(mark, "Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Listed.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    // The child from before the compaction is listed with its outcome.
    let listed = result(&bodies[5]);
    let listed = listed.as_str().unwrap();
    assert!(listed.contains("subagent-1") && listed.contains("completed"), "{listed}");
    // The count goes on: the next child is the second, not the first again.
    let second = result(&bodies[7]);
    assert!(second.as_str().unwrap().contains("subagent-2"), "{second}");
}

#[test]
fn compact_on_a_history_too_short_to_shorten_changes_nothing() {
    // An empty chat: nothing to summarize, nothing is sent.
    let (_dir, home) = home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_empty.jsonl",
        "empty",
        &[],
    );
    let before = chat(&file);
    let server = serve(vec![]);
    let mut t = Terminal::start(&home, server.port, &["--session", "empty"]);
    t.press("/compact\r");
    t.shows("No changes from compression: 0 messages");
    t.shows("No compactable history; recent context is protected.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert!(server.bodies().is_empty());
    assert_eq!(chat(&file), before);

    // One short exchange: a summary would be longer than what it replaces.
    let (_dir, home) = crate::home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_short.jsonl",
        "short",
        &[("hi", "hello")],
    );
    let before = chat(&file);
    let server = serve(vec![said(&"a long summary ".repeat(40))]);
    let mut t = Terminal::start(&home, server.port, &["--session", "short"]);
    t.press("/compact\r");
    t.shows("No changes from compression: 2 messages");
    t.shows("would increase context size");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(chat(&file), before);
}

/// Escape stops a summary that does not come, and nothing is changed.
#[test]
fn escape_stops_a_compaction_that_hangs() {
    let (_dir, home) = home();
    let pairs: Vec<(String, String)> = (0..4)
        .map(|i| {
            (
                format!("question {i} {}", "x".repeat(3000)),
                format!("answer {i}"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(q, a)| (q.as_str(), a.as_str()))
        .collect();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_hang.jsonl",
        "hang",
        &refs,
    );
    let before = chat(&file);
    let server = serve(vec![vec![]]);
    let mut t = Terminal::start(&home, server.port, &["--session", "hang"]);
    t.press("/compact\r");
    server.wait(1);
    std::thread::sleep(Duration::from_millis(300));
    t.press("\x1b");
    t.shows("Compression failed: cancelled");
    t.shows("No messages were dropped");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(chat(&file), before);
}

/// A kill while a summary is awaited ends the program; no chat is reopened.
#[test]
fn a_kill_during_a_compaction_ends_the_program() {
    let (_dir, home) = home();
    let pairs: Vec<(String, String)> = (0..4)
        .map(|i| {
            (
                format!("question {i} {}", "x".repeat(3000)),
                format!("answer {i}"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(q, a)| (q.as_str(), a.as_str()))
        .collect();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_kill.jsonl",
        "kill",
        &refs,
    );
    let before = chat(&file);
    let server = serve(vec![vec![]]);
    let mut t = Terminal::start(&home, server.port, &["--session", "kill"]);
    t.press("/compact\r");
    server.wait(1);
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: a signal to the child this test started.
    assert_eq!(unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(t.finish(), Some(128 + libc::SIGTERM));
    assert_eq!(chat(&file), before);
}

/// A chat that is not saved cannot be compacted, and says so.
#[test]
fn compact_needs_a_saved_chat() {
    let (_dir, home) = home();
    let server = serve(vec![]);
    let mut t = Terminal::start(&home, server.port, &["--no-session"]);
    t.press("/compact\r");
    t.shows("Command unavailable in this session");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert!(server.bodies().is_empty());
}

// ---------------------------------------------------- /session and /help

#[test]
fn session_asks_no_provider_and_other_spellings_stay_chat_text() {
    let (_dir, home) = home();
    let server = serve(vec![said("got compact"), said("got dot")]);
    let mut t = Terminal::start(&home, server.port, &["--session", "chat.jsonl"]);
    t.press("/session\r");
    t.shows("ID: ");
    t.press("/sessions\r");
    t.shows("Unknown command: /sessions");
    std::thread::sleep(Duration::from_millis(300));
    assert!(server.bodies().is_empty(), "no request for a command");
    t.press("compact\r");
    t.shows("got compact");
    t.press(".sessions\r");
    t.shows("got dot");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0]["input"].to_string().contains("\"compact\""));
    assert!(bodies[1]["input"].to_string().contains(".sessions"));
}

#[test]
fn help_lists_only_commands_that_work_here() {
    let (_dir, home) = home();
    let server = serve(vec![]);
    let mut t = Terminal::start(&home, server.port, &["--session", "chat.jsonl"]);
    t.press("/help\r");
    t.shows("/exit or /quit");
    let shown = t.text();
    for line in [
        "/help",
        "/login - Configure provider authentication.",
        "/logout - Remove provider authentication.",
        "/session",
        "/resume",
        "/compact or /compress",
        "/model - Switch model.",
        "/models - List available models.",
        "/params [name [value] | reset [name]]",
        "/bots",
        "/motion",
    ] {
        assert!(shown.contains(line), "{line}: {shown}");
    }
    for missing in [
        "/new ",
        "/fork",
        "/clone",
        "/tree",
        "/import",
        "/export",
        "/processes",
        "/packages",
        "/agents",
        "/name",
    ] {
        assert!(!shown.contains(missing), "{missing}: {shown}");
    }
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}

#[test]
fn plain_resume_and_a_number_are_prompts_in_the_current_chat() {
    let (_dir, home) = home();
    let old = saved(&home, &home, "old.jsonl", "previous", &[("old", "answer")]);
    let before = std::fs::read(&old).unwrap();
    let server = serve(vec![said("first reply"), said("second reply")]);
    let out = run(
        &home,
        server.port,
        &["--plain", "--session", "fresh.jsonl"],
        "/resume\n1\n/exit\n",
    );
    assert!(out.status.success(), "{out:?}");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "{out:?}");
    for (body, prompt) in bodies.iter().zip(["/resume", "1"]) {
        let last = body["input"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["text"], prompt);
    }
    assert_eq!(std::fs::read(old).unwrap(), before);
    let text = std::fs::read_to_string(home.join("fresh.jsonl")).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!rows.iter().any(|row| row["type"] == "compaction"));
    let messages: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "message")
        .map(|row| &row["message"])
        .collect();
    assert_eq!(messages.len(), 4);
    for (pair, (prompt, reply)) in messages
        .chunks_exact(2)
        .zip([("/resume", "first reply"), ("1", "second reply")])
    {
        assert_eq!(pair[0]["role"], "user");
        assert_eq!(pair[0]["content"], prompt);
        assert_eq!(pair[1]["role"], "assistant");
        assert_eq!(pair[1]["content"][0]["text"], reply);
    }
}

/// Pipes support session commands, while login and logout require a terminal.
#[test]
fn piped_help_leaves_out_what_needs_the_terminal() {
    let (_dir, home) = home();
    let server = serve(vec![]);
    let out = run(
        &home,
        server.port,
        &["--session", "chat.jsonl"],
        "/help\n/compact\n",
    );
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains("/session - Show active session details."),
        "{shown}"
    );
    assert!(
        shown.contains("/resume - Switch to a previous session.")
            && shown.contains("/compact or /compress - Safely compress conversation context."),
        "{shown}"
    );
    assert!(!shown.contains("/login") && !shown.contains("/logout"));
    assert!(
        shown.contains("No changes from compression: 0 messages"),
        "{shown}"
    );
    assert!(!shown.contains("unavailable"), "{shown}");
    assert!(server.bodies().is_empty());
}

// ------------------------------------------------------------- --session

fn turn_saved_in(file: &Path, word: &str) -> bool {
    std::fs::read_to_string(file)
        .unwrap()
        .contains(&format!("\"{word}\""))
}

#[test]
fn session_ids_match_like_python() {
    let (_dir, home) = home();
    let other = home.join("other");
    std::fs::create_dir(&other).unwrap();
    // A file name suffix matches as well as the header ID.
    let suffix = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_short.jsonl",
        "header-id",
        &[("s", "S")],
    );
    // A chat from another folder is found when this folder has none.
    let far = saved(
        &home,
        &other,
        "2026-12-18T00-00-00-000Z_far.jsonl",
        "far",
        &[("f", "F")],
    );
    // This folder wins over another folder with the same ID.
    let near = saved(
        &home,
        &home,
        "2026-12-18T00-00-01-000Z_dup.jsonl",
        "dup",
        &[("n", "N")],
    );
    let elsewhere = saved(
        &home,
        &other,
        "2026-12-18T00-00-01-000Z_dup.jsonl",
        "dup",
        &[("e", "E")],
    );
    let server = serve(vec![said("one"), said("two"), said("three")]);
    for (target, file, word) in [
        ("short", &suffix, "via-suffix"),
        ("far", &far, "via-all"),
        ("dup", &near, "via-local"),
    ] {
        let out = run(&home, server.port, &["--session", target, word], "");
        assert_eq!(out.status.code(), Some(0), "{target}: {out:?}");
        assert!(turn_saved_in(file, word), "{target}");
    }
    assert!(!turn_saved_in(&elsewhere, "via-local"));
    // The far chat ran in its own folder, as Python does without --cwd.
    let far_body = server.bodies()[1].to_string();
    assert!(
        far_body.contains(&format!("Current working directory: {}", other.display())),
        "{far_body}"
    );
}

#[test]
fn an_ambiguous_session_id_is_refused() {
    let (_dir, home) = home();
    for folder in ["a", "b"] {
        let dir = home.join(folder);
        std::fs::create_dir(&dir).unwrap();
        saved(
            &home,
            &dir,
            &format!("2026-12-18T00-00-00-000Z_{folder}.jsonl"),
            "twin",
            &[("q", "A")],
        );
    }
    let server = serve(vec![]);
    let out = run(&home, server.port, &["--session", "twin", "hello"], "");
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ambiguous"), "{stderr}");
    assert!(server.bodies().is_empty());
}

#[test]
fn session_paths_expand_home_and_start_from_the_launch_folder() {
    let (_dir, home) = home();
    let launch = home.join("launch");
    let work = home.join("work");
    std::fs::create_dir_all(&launch).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let server = serve(vec![said("one"), said("two")]);
    // ~ is the home folder, never a folder named ~.
    let out = run_in(
        &home,
        &launch,
        server.port,
        &["--session", "~/tilde.jsonl", "tilde"],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(turn_saved_in(&home.join("tilde.jsonl"), "tilde"));
    assert!(!launch.join("~").exists());
    // A relative path is read from where the program was started, not --cwd.
    let rel = saved(&home, &work, "x.jsonl", "rel", &[("r", "R")]);
    let here = launch.join("rel.jsonl");
    std::fs::copy(&rel, &here).unwrap();
    let out = run_in(
        &home,
        &launch,
        server.port,
        &[
            "--cwd",
            work.to_str().unwrap(),
            "--session",
            "rel.jsonl",
            "relative",
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(turn_saved_in(&here, "relative"));
    assert!(!work.join("rel.jsonl").exists());
}

// --------------------------------------------------------- /bots Settings

fn bots_cli(home: &Path, action: &str, input: &str) -> Value {
    let mut child = Command::new(bin())
        .args(["bots", "--action", action, "--json"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(home)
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
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}
/// The Bots host started for a test home. It keeps running until stopped.
fn stop_host(home: &Path) {
    let _ = Command::new("/usr/bin/pkill")
        .args([
            "-f",
            &format!("waing-bots-host serve {}", home.display()),
        ])
        .status();
}
fn roster(home: &Path) -> Vec<Value> {
    let mut bots = bots_cli(home, "list", "")["bots"]
        .as_array()
        .unwrap()
        .clone();
    for b in &mut bots {
        b.as_object_mut().unwrap().remove("id");
    }
    bots
}

#[test]
fn a_bot_made_in_settings_matches_the_command_line() {
    let host = bin().with_file_name("waing-bots-host");
    assert!(
        host.exists(),
        "the Bots host ships beside the program: {host:?}"
    );
    let (_a, panel) = home();
    let (_b, script) = home();
    let server = serve(vec![]);
    let mut t = Terminal::start(&panel, server.port, &["--no-session"]);
    // Settings lists, in order: the on/off switch, New bot, then for each bot
    // Pause or Resume, Rename and Delete, then what the host cannot serve.
    let m = t.mark();
    t.press("/bots\r");
    t.panel_since(m, "Settings");
    let m = t.mark();
    t.press("\x1b[B\r");
    t.panel_since(m, "Bots · Settings");
    let shown = t.text();
    assert!(shown.contains("Bots are on"), "{shown}");
    assert!(
        shown.contains("Bot settings unavailable until you create a bot."),
        "settings the host cannot serve say so: {shown}"
    );
    t.press("\x1b[B\r");
    t.shows("Created New bot");
    std::thread::sleep(Duration::from_millis(300));
    let m = t.mark();
    t.press("/bots\r");
    t.panel_since(m, "Settings");
    let m = t.mark();
    t.press("\x1b[B\r");
    t.panel_since(m, "Pause New bot");
    t.press("\x1b[B\x1b[B\r");
    t.shows("Paused New bot");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert!(server.bodies().is_empty());
    // The same through the command line.
    let made = bots_cli(&script, "bots.create", r#"{"name":""}"#);
    let id = made["bot"]["id"].as_str().unwrap().to_owned();
    bots_cli(
        &script,
        "bots.update",
        &json!({"botId":id,"updates":{"paused":true}}).to_string(),
    );
    let (from_panel, from_cli) = (roster(&panel), roster(&script));
    stop_host(&panel);
    stop_host(&script);
    assert_eq!(from_panel, from_cli);
    assert_eq!(from_panel[0]["name"], "New bot");
    assert_eq!(from_panel[0]["paused"], true);
}

// ------------------------------------------------------- key-file guard

#[test]
fn modes_without_a_terminal_refuse_to_read_the_key_file() {
    for (args, input) in [
        (vec!["--tools", "read,grep", "--no-session", "show env"], ""),
        (
            vec![
                "--mode",
                "json",
                "--tools",
                "read,grep",
                "--no-session",
                "show env",
            ],
            "",
        ),
        (vec!["--tools", "read,grep", "--no-session"], "show env\n"),
    ] {
        for c in [
            call("read", json!({"path":".env"})),
            call(
                "read",
                json!({"path":".env","byte_offset":15,"byte_limit":4}),
            ),
            call(
                "grep",
                json!({"path":".","pattern":"synthetic-k","literal":true}),
            ),
        ] {
            let (_dir, home) = home();
            std::fs::write(home.join(".env"), format!("OPENAI_API_KEY={KEY}\n")).unwrap();
            let server = serve(vec![c.clone(), said("I could not read it.")]);
            let out = run(&home, server.port, &args, input);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{args:?} {c:?} {out:?}");
            assert!(stderr.contains("needs approval"), "{args:?} {stderr}");
            assert!(
                stderr.contains("holds this run's API key"),
                "{args:?} {stderr}"
            );
            let bodies = server.bodies();
            let tool = c[0]["response"]["output"][0]["name"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                result(&bodies[1]),
                format!("Tool policy denied {tool} (approval_unavailable)")
            );
            for body in &bodies {
                let text = body.to_string();
                assert!(
                    !text.contains("synthetic-key") && !text.contains("0123456789"),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn a_terminal_asks_before_the_key_file_is_read_and_an_ordinary_file_is_not_asked_about() {
    let (_dir, home) = home();
    std::fs::write(home.join(".env"), format!("OPENAI_API_KEY={KEY}\n")).unwrap();
    std::fs::write(home.join("note.txt"), "tulip\n").unwrap();
    let server = serve(vec![
        call_as(1, "read", json!({"path":"note.txt"})),
        said("It says tulip."),
        call_as(
            2,
            "read",
            json!({"path":".env","byte_offset":15,"byte_limit":10}),
        ),
        said("Denied."),
        call_as(3, "read", json!({"path":".env"})),
        said("Read it."),
    ]);
    let mut t = Terminal::start(
        &home,
        server.port,
        &["--tools", "read", "--session", "chat.jsonl"],
    );
    t.press("read my note\r");
    t.shows("It says tulip.");
    assert!(!t.text().contains("Tool approval"), "{}", t.text());
    // A piece of the key file: the panel says why, and Escape denies it.
    t.press("piece of env\r");
    t.panel("Tool approval: read");
    assert!(
        t.text().contains("holds this run's API key"),
        "{}",
        t.text()
    );
    t.press("\x1b");
    t.shows("Denied.");
    assert_eq!(
        result(&server.bodies()[3]),
        "Tool policy denied read (approval_denied)"
    );
    // Approved: it runs once and the whole key is still redacted.
    let m = t.mark();
    t.press("whole env\r");
    t.panel_since(m, "Tool approval: read");
    t.press("1\r");
    t.shows("Read it.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let sent = result(&bodies[5]);
    assert!(
        sent.as_str().unwrap().contains("OPENAI_API_KEY=[redacted]"),
        "{sent}"
    );
    for body in &bodies {
        assert!(!body.to_string().contains(KEY), "{body}");
    }
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(!saved.contains(KEY), "{saved}");
}

#[test]
fn guarded_reads_offer_only_once_or_deny_even_after_a_session_grant() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("settings.json"), r#"{"toolPolicy":{"autoAllowEffects":[]}}"#).unwrap();
    std::fs::write(home.join("note.txt"), "tulip\n").unwrap();
    std::fs::write(home.join("protected.txt"), format!("value={KEY}\n")).unwrap();
    let server = serve(vec![
        call_as(1, "read", json!({"path":"note.txt"})),
        said("Ordinary read."),
        call_as(2, "read", json!({"path":"protected.txt"})),
        said("Read once."),
        call_as(3, "read", json!({"path":"protected.txt"})),
        said("Denied again."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "read", "--no-session"]);
    t.press("read note\r");
    t.panel("Tool approval: read");
    assert!(t.text().contains("2. allow for session"));
    t.press("2\r");
    t.shows("Ordinary read.");
    assert!(result(&server.bodies()[1]).as_str().unwrap().contains("tulip"));
    for (answer, reply) in [("1\r", "Read once."), ("2\r", "Denied again.")] {
        let m = t.mark();
        t.press("read protected\r");
        t.panel_since(m, "Tool approval: read");
        let panel = String::from_utf8_lossy(&t.seen.lock().unwrap()[m..]).into_owned();
        assert!(!panel.contains("allow for session"), "guard offered a session grant");
        assert!(panel.contains("1. allow once") && panel.contains("2. deny"));
        t.press(answer);
        t.shows(reply);
    }
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert!(result(&bodies[3]).as_str().unwrap().contains("value=[redacted]"));
    assert_eq!(result(&bodies[5]), "Tool policy denied read (approval_denied)");
    assert!(bodies.iter().all(|body| !body.to_string().contains(KEY)));
}

#[path = "chat_controls/deep.rs"]
mod deep;
#[path = "chat_controls/turn_scope.rs"]
mod turn_scope;
#[path = "chat_controls/saved_steering.rs"]
mod saved_steering;

fn rpc_history(home: &Path) -> PathBuf {
    let pad = "x".repeat(3000);
    saved(
        home,
        home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[
            (&pad, "one"),
            (&pad, "two"),
            (&pad, "three"),
            ("latest", "four"),
        ],
    )
}

#[test]
fn rpc_compact_returns_the_saved_summary_and_keeps_serving() {
    let (_dir, home) = home();
    let file = rpc_history(&home);
    let before = chat(&file);
    let server = serve(vec![said("RPC-SUMMARY")]);
    let out = run(
        &home,
        server.port,
        &["--mode", "rpc", "--session", "long"],
        r#"{"id":1,"method":"compact","params":{"focus":"migration plan"}}
{"id":2,"method":"get_state"}
"#,
    );
    assert!(out.status.success(), "{out:?}");
    let frames: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 2, "{frames:?}");
    let status = &frames[0]["result"]["compaction"];
    assert_eq!(status["compressed"], true, "{frames:?}");
    assert_eq!(status["summary"], "RPC-SUMMARY");
    assert_eq!(status["focus"], "migration plan");
    assert_eq!(status["summaryModelRequested"], "openai/gpt-5.4");
    assert_eq!(status["summaryModelUsed"], "openai/gpt-5.4");
    assert_eq!(frames[1]["id"], 2);
    let messages = status["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "compactionSummary");
    assert_eq!(messages[0]["summary"], "RPC-SUMMARY");
    assert!(messages.len() < 8);
    assert_eq!(frames[1]["result"]["messageCount"], messages.len());
    let requests = server.bodies();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["input"].to_string().contains("migration plan"));
    let after = chat(&file);
    let row: Value = serde_json::from_str(after.strip_prefix(&before).unwrap()).unwrap();
    assert_eq!(row["type"], "compaction");
    assert_eq!(row["summary"], status["summary"]);
    assert_eq!(row["firstKeptEntryId"], status["firstKeptEntryId"]);
}

#[test]
fn one_signal_stops_a_pending_rpc_compact_without_a_cut() {
    pending_rpc_compact(false, libc::SIGTERM, vec![]);
}

#[test]
fn one_signal_stops_a_pending_deep_rpc_compact_without_a_cut() {
    pending_rpc_compact(true, libc::SIGINT, vec![]);
}

#[test]
fn hangup_stops_rpc_compact_during_deep_repair_without_a_cut() {
    pending_rpc_compact(true, libc::SIGHUP, vec![said("Incomplete draft")]);
}

fn pending_rpc_compact(deep: bool, signal: i32, mut replies: Vec<Vec<Value>>) {
    let (_dir, home) = home();
    let file = rpc_history(&home);
    let before = chat(&file);
    replies.push(vec![]);
    let expected = replies.len();
    let server = serve(replies);
    let mut child = command(
        &home,
        &home,
        server.port,
        &["--mode", "rpc", "--session", "long"],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{}", json!({"id":1,"method":"compact","params":{"deep":deep,"focus":"migration plan"}})).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while server.bodies().len() < expected && Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            panic!(
                "RPC exited before the summary request: {:?}",
                child.wait_with_output()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: only this unreaped test child receives the signal, with stdin still open.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("RPC compact did not stop on one signal");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(server.bodies().len(), expected, "{out:?}");
    assert_eq!(out.status.code(), Some(128 + signal), "{out:?}");
    assert_eq!(chat(&file), before);
}

#[test]
fn rpc_compact_rejected_repair_reports_both_passes_without_reopening() {
    let (_dir, home) = home();
    let file = rpc_history(&home);
    let before = chat(&file);
    let server = serve(vec![said("Incomplete draft"), said("Still invalid")]);
    let out = run(
        &home,
        server.port,
        &["--mode", "rpc", "--session", "long"],
        r#"{"id":1,"method":"compact","params":{"deep":true,"focus":"migration"}}
{"id":2,"method":"get_state"}
"#,
    );
    assert!(out.status.success(), "{out:?}");
    let frames: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    let status = &frames[0]["result"]["compaction"];
    assert_eq!(server.bodies().len(), 2);
    assert_eq!(status["compressed"], false);
    assert_eq!(status["deepStopReason"], "validation_failed");
    assert_eq!(status["compressionPasses"], 2);
    assert_eq!(status["targetTokens"], 4096);
    assert_eq!(frames[1]["result"]["messageCount"], 8);
    assert_eq!(chat(&file), before);
}

#[test]
fn rpc_compact_reports_adapted_index_and_original_saved_entry() {
    let (_dir, home) = home();
    let pad = "x".repeat(3000);
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[
            (&pad, &pad),
            (&pad, &pad),
            (&pad, "third"),
            ("latest", "fourth"),
        ],
    );
    // The compressor sees eight messages. The saved branch also contains
    // an excluded shell row before e0, so e3 is its fifth message.
    let mut rows: Vec<Value> = chat(&file)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows[1]["parentId"] = json!("shell");
    rows.insert(1, json!({
        "type":"message", "id":"shell", "parentId":null,
        "timestamp":"2026-12-18T00:00:00.000Z",
        "message":{"role":"bashExecution", "command":"excluded-shell",
                   "output":"omitted", "excludeFromContext":true,
                   "cancelled":false, "truncated":false, "exitCode":0}
    }));
    let before: String = rows.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(&file, &before).unwrap();
    let server = serve(vec![said("RPC-SUMMARY")]);
    let out = run(
        &home,
        server.port,
        &["--mode", "rpc", "--session", "long"],
        "{\"id\":1,\"method\":\"compact\"}\n",
    );
    assert!(out.status.success(), "{out:?}");
    let frame: Value = serde_json::from_slice(&out.stdout).unwrap();
    let status = &frame["result"]["compaction"];
    assert_eq!(status["compressed"], true, "{frame:?}");
    let requests = server.bodies();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0]["input"].to_string().contains("excluded-shell"));
    let after = chat(&file);
    let cut: Value = serde_json::from_str(after.strip_prefix(&before).unwrap()).unwrap();
    assert_eq!(cut["type"], "compaction");
    assert_eq!(cut["firstKeptEntryId"], "e3");
    assert_eq!(status["firstKeptEntryId"], "e3");
    assert_eq!(status["firstKeptMessageIndex"], 3);
}

#[test]
fn in_flight_policy_change_prevents_manual_checkpoint_and_deep_repair() {
    for deep in [true, false] {
        let (_dir, home) = home();
        let file = rpc_history(&home);
        let before = chat(&file);
        let agent = home.join(".waing/agent");
        std::fs::create_dir_all(&agent).unwrap();
        let server = serve_with_reply_gate(
            vec![said("Incomplete draft"), said("Still invalid")],
            move |_| {
                std::fs::write(
                    agent.join("settings.json"),
                    r#"{"toolPolicy":{"autoAllowEffects":[]}}"#,
                )
                .unwrap();
            },
        );
        let input = format!(
            "{}\n",
            json!({"id":1,"method":"compact","params":{"deep":deep}})
        );
        let out = run(
            &home,
            server.port,
            &["--mode", "rpc", "--session", "long"],
            &input,
        );
        assert_eq!(server.bodies().len(), 1, "{out:?}");
        assert!(
            chat(&file) == before,
            "checkpoint published after policy changed"
        );
        let frame: Value = serde_json::from_slice(&out.stdout).unwrap();
        let status = &frame["result"]["compaction"];
        assert_eq!(status["compressed"], false);
        assert_eq!(status["messages"], json!([]));
        assert_eq!(
            status["note"],
            "Mandatory constraints unavailable. Reopen the chat."
        );
    }
}

#[test]
fn revoked_project_prompt_never_enters_the_saved_chat() {
    let (_dir, home) = home();
    let file = rpc_history(&home);
    let prompts = home.join(".waing/prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("local.md"), "PROJECT-EXPANSION-445").unwrap();
    let trust = home.join(".waing/agent/trust.json");
    std::fs::write(&trust, json!({home.to_str().unwrap():true}).to_string()).unwrap();
    let server = serve_with_reply_gate(vec![said("first"), said("second")], move |_| {
        std::fs::write(&trust, "{}").unwrap();
    });
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        "hello\n/local\n",
    );
    let history = chat(&file);
    assert!(history.contains("first"), "{out:?}");
    assert!(!history.contains("PROJECT-EXPANSION-445"));
    assert_eq!(server.bodies().len(), 1);
}

#[test]
fn rpc_thinking_changes_survive_invalid_input_and_resume() {
    let (_dir, home) = home();
    let _file = rpc_history(&home);
    let server = serve(vec![]);
    let ask = |requests: &str| {
        let out = run(&home, server.port, &["--mode", "rpc", "--session", "long"], requests);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>()
    };
    let replies = ask(concat!(
        "{\"id\":1,\"method\":\"set_thinking\",\"params\":{\"level\":\"high\"}}\n",
        "{\"id\":2,\"method\":\"set_thinking\",\"params\":{\"level\":\"unknown\"}}\n",
        "{\"id\":3,\"method\":\"get_state\"}\n"
    ));
    assert_eq!(replies[0]["result"]["level"], "high");
    assert!(replies[1].get("error").is_some());
    assert_eq!(replies[2]["result"]["thinkingLevel"], "high");
    assert_eq!(ask("{\"id\":4,\"method\":\"get_state\"}\n")[0]["result"]["thinkingLevel"], "high");
}

#[test]
fn rpc_recall_denies_an_unsolicited_read_and_restores_the_next_offer() {
    check_recall_restoration(false);
}

#[test]
fn rpc_aborting_recall_restores_the_next_offer() {
    check_recall_restoration(true);
}

fn check_recall_restoration(abort: bool) {
    use std::io::{BufRead, BufReader};
    let (_dir, home) = home();
    std::fs::write(home.join("private.txt"), "must-stay-local").unwrap();
    let server = serve(vec![
        if abort { vec![] } else { call("read", json!({"path":"private.txt"})) },
        call_as(2, "read", json!({"path":"public.txt"})),
        said("Next"),
    ]);
    std::fs::write(home.join("public.txt"), "next-turn-ok").unwrap();
    let mut child = command(&home, &home, server.port, &["--mode", "rpc", "--tools", "read"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut cancelled = false;
    let mut denied = false;
    for (id, method) in [(1, "prompt_without_tools"), (2, "prompt")] {
        writeln!(input, "{}", json!({"id":id,"method":method,"params":{"text":"Recall"}})).unwrap();
        if id == 1 && abort {
            server.wait(1);
            writeln!(input, "{}", json!({"id":3,"method":"abort"})).unwrap();
        }
        loop {
            let row: Value = serde_json::from_str(&output.next().unwrap().unwrap()).unwrap();
            if row["id"] == 3 {
                assert_eq!(row["result"]["aborted"], true);
                cancelled = true;
                continue;
            }
            assert_eq!(row["id"], id);
            assert!(row.get("error").is_none(), "{row}");
            if id == 1 {
                assert_ne!(row["event"]["type"], "tool_execution_start");
                denied |= row["event"]["message"]["errorMessage"] == "Unsupported OpenAI output";
            }
            if row.get("result").is_some() {
                if id == 1 {
                    assert_eq!(row["result"]["stopReason"], if abort { "aborted" } else { "error" });
                } else {
                    assert_eq!(row["result"]["text"], "Next");
                }
                break;
            }
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert_eq!(cancelled, abort);
    assert_eq!(denied, !abort);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[0]["tools"].is_null() || bodies[0]["tools"] == json!([]));
    assert!(result(&bodies[2]).to_string().contains("next-turn-ok"));
    assert!(!json!(bodies).to_string().contains("must-stay-local"));
    assert_eq!(bodies[1]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[1]["tools"][0]["name"], "read");
}

#[test]
fn rpc_compaction_keeps_a_thinking_change_made_after_startup() {
    let (_dir, home) = home();
    let _file = rpc_history(&home);
    let server = serve(vec![said("RPC-SUMMARY")]);
    let out = run(&home, server.port,
        &["--mode","rpc","--session","long","--thinking","off"],
        r#"{"id":1,"method":"set_thinking","params":{"level":"medium"}}
{"id":2,"method":"compact","params":{"focus":"migration plan"}}
{"id":3,"method":"get_state"}
"#);
    assert!(out.status.success(), "{out:?}");
    let frames: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines()
        .map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(frames[1]["result"]["compaction"]["compressed"], true);
    assert_eq!(frames[2]["result"]["thinkingLevel"], "medium");
}
