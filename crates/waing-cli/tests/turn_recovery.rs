//! A turn is saved to its chat as it goes, as the released app saves it
//! (`session_store.py:921-940`, at each `message_end`). These tests kill the
//! installed command in the middle of a turn, against a local stand-in for the
//! provider, and then open the chat again: what was said is in the file, the
//! person is told once, and nothing is sent or run a second time.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// One provider wire format the program speaks.
#[derive(Clone, Copy, Debug)]
enum Wire {
    Chat,
    Responses,
    Anthropic,
}
const WIRES: [Wire; 3] = [Wire::Chat, Wire::Responses, Wire::Anthropic];
impl Wire {
    fn provider(self) -> [&'static str; 2] {
        match self {
            Wire::Chat => ["groq-loopback", "llama-3.1-8b-instant"],
            Wire::Responses => ["openai-loopback", "gpt-5.4"],
            Wire::Anthropic => ["anthropic-loopback", "window-unknown-1"],
        }
    }
    /// A finished text answer.
    fn said(self, text: &str) -> Vec<Value> {
        match self {
            Wire::Chat => vec![json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})],
            Wire::Responses => vec![
                json!({"type":"response.output_text.delta","delta":text}),
                json!({"type":"response.completed","response":{"id":"r","status":"completed",
                    "output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
            ],
            Wire::Anthropic => vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ],
        }
    }
    /// A call that reads `note.txt`.
    fn reads(self) -> Vec<Value> {
        let arguments = r#"{"path":"note.txt"}"#;
        match self {
            Wire::Chat => vec![json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1",
                "function":{"name":"read","arguments":arguments}}]},"finish_reason":"tool_calls"}]})],
            Wire::Responses => {
                let call = json!({"type":"function_call","id":"fc_1","call_id":"call_1",
                    "name":"read","arguments":arguments,"status":"completed"});
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":
                        {"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":arguments}),
                    json!({"type":"response.output_item.done","output_index":0,"item":call}),
                    json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[call]}}),
                ]
            }
            Wire::Anthropic => vec![
                json!({"type":"content_block_start","index":0,"content_block":
                    {"type":"tool_use","id":"toolu_1","name":"read","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":
                    {"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                json!({"type":"message_stop"}),
            ],
        }
    }
}

/// The stand-in provider. `answer` sees each request body and its number,
/// counted from zero, and chooses the frames to send back. With no frames the
/// request is held, unanswered, for as long as the server lives.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}
impl Server {
    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
    /// Wait until `count` requests have arrived.
    fn asked(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.bodies.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline, "the provider was not asked");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
fn serve(answer: impl Fn(usize, &str) -> Option<Vec<Value>> + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (bodies, stop) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicBool::new(false)));
    let (seen, stopped) = (bodies.clone(), stop.clone());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        loop {
            let socket = match listener.accept() {
                Ok((socket, _)) => socket,
                Err(_) if stopped.load(Ordering::SeqCst) => return,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            let (seen, stopped, answer) = (seen.clone(), stopped.clone(), answer.clone());
            // One thread for each request, so a held one does not stop the next.
            std::thread::spawn(move || one(socket, &seen, &stopped, &*answer));
        }
    });
    Server { port, bodies, stop }
}
fn one(
    mut socket: TcpStream,
    seen: &Mutex<Vec<String>>,
    stopped: &AtomicBool,
    answer: &(dyn Fn(usize, &str) -> Option<Vec<Value>> + Send + Sync),
) {
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap().to_lowercase();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
        .unwrap();
    let mut body = vec![0; length];
    socket.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    let number = {
        let mut seen = seen.lock().unwrap();
        seen.push(body.clone());
        seen.len() - 1
    };
    let Some(frames) = answer(number, &body) else {
        while !stopped.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        return;
    };
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
        .unwrap();
    for f in frames {
        write!(socket, "data: {f}\n\n").unwrap();
    }
}

fn command(home: &Path, port: u16, wire: Wire, prompt: &str) -> Command {
    let [provider, model] = wire.provider();
    let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
    command
        .args(["--provider", provider, "--model", model, "--approve"])
        .args(["--tools", "read", "--session", "chat.jsonl", prompt])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null());
    command
}
/// Start the program with nothing to read its output.
fn start(home: &Path, port: u16, wire: Wire, prompt: &str) -> Child {
    command(home, port, wire, prompt)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}
fn kill(mut child: Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}
/// Run to the end. A program that hangs is killed, so it fails its test and
/// not the whole run.
fn run(home: &Path, port: u16, wire: Wire, prompt: &str) -> Output {
    let mut child = command(home, port, wire, prompt)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = vec![];
            pipe.read_to_end(&mut bytes).ok();
            bytes
        })
    };
    let stdout = drain(Box::new(child.stdout.take().unwrap()));
    let stderr = drain(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}
fn rows(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("chat.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
/// The roles of the saved messages, in file order.
fn roles(home: &Path) -> Vec<String> {
    let messages = rows(home).into_iter().filter(|r| r["type"] == "message");
    messages
        .map(|r| r["message"]["role"].as_str().unwrap().to_owned())
        .collect()
}
fn markers(home: &Path) -> Vec<Value> {
    let custom = rows(home).into_iter();
    custom
        .filter(|r| r["customType"] == "native_interrupted_turn")
        .collect()
}
fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    home
}

/// Acceptance 1. The prompt is in the chat before the provider is asked, so a
/// kill while the provider holds the first request does not lose it. The next
/// opening says once that a turn was interrupted, writes one marker that holds
/// no prompt, and sends one request, with the earlier prompt in its history:
/// two user messages in a row.
#[test]
fn a_kill_while_the_provider_holds_the_first_request_keeps_the_prompt() {
    for wire in WIRES {
        let home = home();
        let held = serve(|_, _| None);
        let child = start(home.path(), held.port, wire, "the first question");
        held.asked(1);
        assert_eq!(roles(home.path()), ["user"], "{wire:?}");
        assert!(rows(home.path()).iter().any(|r| r["message"]["content"]
            .to_string()
            .contains("the first question")));
        kill(child);
        assert!(markers(home.path()).is_empty(), "{wire:?}");

        let next = serve(move |_, _| Some(wire.said("fine")));
        let out = run(home.path(), next.port, wire, "the second question");
        assert!(out.status.success(), "{wire:?} {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.matches("was interrupted").count(), 1, "{wire:?} {stderr}");
        let bodies = next.bodies();
        assert_eq!(bodies.len(), 1, "{wire:?}: one request");
        let first = bodies[0].find("the first question");
        let second = bodies[0].find("the second question");
        assert!(first.is_some() && first < second, "{wire:?} {}", bodies[0]);
        assert_eq!(held.bodies().len(), 1, "{wire:?}: nothing was sent again");

        let markers = markers(home.path());
        assert_eq!(markers.len(), 1, "{wire:?}");
        let marker = &markers[0];
        assert_eq!(marker["nativeOperation"], marker["data"]["operation"]);
        assert_eq!(marker["data"]["reason"], "interrupted", "{marker}");
        assert!(!marker.to_string().contains("the first question"), "{marker}");
        assert_eq!(roles(home.path()), ["user", "user", "assistant"], "{wire:?}");
    }
}

/// Stop the program while the provider holds the request that follows a
/// finished tool call.
fn die_after_tool(home: &Path, wire: Wire) {
    let server = serve(move |n, _| (n == 0).then(|| wire.reads()));
    let child = start(home, server.port, wire, "read the note");
    server.asked(2);
    assert!(server.bodies()[1].contains("tulip"), "{wire:?}");
    kill(child);
}

/// Acceptance 1d. A turn cut off while its tool ran leaves a call with no
/// result in the chat. The next request answers that call with
/// `No result provided` (`message_translation.py:213`) on every wire format,
/// so the provider accepts the history. The program is killed one step later,
/// while the provider holds the next request, and the saved result is then
/// taken out of the file: the read tool is too quick to be killed inside.
#[test]
fn a_call_left_without_a_result_is_answered_when_the_chat_opens_again() {
    for wire in WIRES {
        let home = home();
        die_after_tool(home.path(), wire);
        assert_eq!(roles(home.path()), ["user", "assistant", "toolResult"], "{wire:?}");
        let file = home.path().join("chat.jsonl");
        let text = std::fs::read_to_string(&file).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        assert!(lines.pop().unwrap().contains("toolResult"));
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();

        let next = serve(move |_, _| Some(wire.said("fine")));
        let out = run(home.path(), next.port, wire, "what happened");
        assert!(out.status.success(), "{wire:?} {out:?}");
        let bodies = next.bodies();
        assert_eq!(bodies.len(), 1, "{wire:?}: one request");
        let body = &bodies[0];
        assert!(body.contains("No result provided"), "{wire:?} {body}");
        assert!(body.contains("read the note") && body.contains("what happened"), "{wire:?} {body}");
        assert!(!body.contains("tulip"), "{wire:?}: the tool did not run again");
        assert_eq!(markers(home.path()).len(), 1, "{wire:?}");
    }
}

/// A saved chat of 40 questions and answers of 2,000 characters each: over
/// the compaction trigger of a model the catalog does not know.
fn long_chat(home: &Path) {
    let mut rows = vec![json!({"type":"session","version":3,"id":"long","cwd":home,
        "timestamp":"2026-12-18T00:00:00.000Z"})];
    for n in 0..80usize {
        let parent = n.checked_sub(1).map(|p| format!("e{p}"));
        let (role, label) = if n % 2 == 0 {
            ("user", "question")
        } else {
            ("assistant", "answer")
        };
        let text = format!("old {label} {} {}", n / 2, "word ".repeat(400));
        rows.push(
            json!({"type":"message","id":format!("e{n}"),"parentId":parent,
            "timestamp":"2026-12-18T00:00:00.000Z",
            "message":{"role":role,"content":[{"type":"text","text":text}],"stopReason":"stop"}}),
        );
    }
    let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(home.join("chat.jsonl"), text).unwrap();
}
/// A request that asks for a summary, not for an answer.
fn asks_for_summary(body: &str) -> bool {
    body.contains("summarization agent")
}

/// Acceptance 1c. A compaction is in the chat when it has run, so a turn cut
/// off after it does not compact a second time at the next opening.
#[test]
fn a_compaction_survives_a_kill_and_is_not_made_again() {
    let wire = Wire::Anthropic;
    let home = home();
    long_chat(home.path());
    let first = serve(move |_, body| asks_for_summary(body).then(|| wire.said("the summary")));
    let child = start(home.path(), first.port, wire, "the question after");
    // The summary was answered. The request for the answer is held.
    first.asked(2);
    kill(child);
    let compactions = |home: &Path| rows(home).iter().filter(|r| r["type"] == "compaction").count();
    assert_eq!(compactions(home.path()), 1);

    let next = serve(move |_, _| Some(wire.said("fine")));
    let out = run(home.path(), next.port, wire, "and again");
    assert!(out.status.success(), "{out:?}");
    let bodies = next.bodies();
    assert_eq!(bodies.len(), 1, "one request, for the answer");
    assert!(!asks_for_summary(&bodies[0]), "{}", bodies[0]);
    assert!(bodies[0].contains("the summary") && bodies[0].contains("the question after"));
    assert_eq!(compactions(home.path()), 1);
}

/// Two programs on one chat at once. Each saves its turn as it goes, and
/// each row follows the last row in the file, whoever wrote it, as two
/// released apps on one chat do (`session_store.py:647-653`, `:226-238`). So
/// the chat is one chain: a third opening sends both turns, each once, in
/// the order their rows were written.
#[test]
fn two_programs_on_one_chat_both_stay_in_its_history() {
    let wire = Wire::Chat;
    let home = home();
    let release = Arc::new(AtomicBool::new(false));
    let open = release.clone();
    let slow = serve(move |_, _| {
        while !open.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(wire.said("the slow answer"))
    });
    let first = command(home.path(), slow.port, wire, "the slow question")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    slow.asked(1);
    let quick = serve(move |_, _| Some(wire.said("the quick answer")));
    let out = run(home.path(), quick.port, wire, "the quick question");
    assert!(out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("interrupted"), "{out:?}");
    release.store(true, Ordering::SeqCst);
    assert!(first.wait_with_output().unwrap().status.success());

    let said = [
        "the slow question",
        "the quick question",
        "the quick answer",
        "the slow answer",
    ];
    let rows = rows(home.path());
    let text = |r: &Value| r["message"]["content"].to_string();
    let messages: Vec<&Value> = rows.iter().filter(|r| r["type"] == "message").collect();
    assert_eq!(messages.len(), 4, "{messages:?}");
    for (row, said) in messages.iter().zip(said) {
        assert!(text(row).contains(said), "{said}: {row}");
    }
    // One chain: every row after the header follows the row before it.
    for pair in rows[1..].windows(2) {
        assert_eq!(pair[1]["parentId"], pair[0]["id"], "{}", pair[1]);
    }
    assert!(markers(home.path()).is_empty());

    let third = serve(move |_, _| Some(wire.said("fine")));
    let out = run(home.path(), third.port, wire, "and now");
    assert!(out.status.success(), "{out:?}");
    let bodies = third.bodies();
    assert_eq!(bodies.len(), 1);
    let mut from = 0;
    for said in said {
        assert_eq!(bodies[0].matches(said).count(), 1, "{said}: {}", bodies[0]);
        let at = bodies[0].find(said).unwrap();
        assert!(at >= from, "{said} is out of order: {}", bodies[0]);
        from = at;
    }
}
