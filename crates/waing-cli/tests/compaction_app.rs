//! Automatic compaction through the installed command, against a local
//! stand-in for the provider. A model the catalog does not know compacts
//! against Python's 32,000-token window (`waing/app.py:65`), so a saved chat
//! of about 40,000 tokens is over the trigger when it is opened.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// One provider wire format the program speaks.
#[derive(Clone, Copy)]
enum Wire {
    Responses,
    Anthropic,
}
impl Wire {
    fn provider(self) -> &'static str {
        match self {
            Wire::Responses => "openai-loopback",
            Wire::Anthropic => "anthropic-loopback",
        }
    }
    /// A finished text answer.
    fn said(self, text: &str) -> Vec<Value> {
        match self {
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
}

/// The stand-in provider. `answer` sees each request body and chooses the
/// frames to send back.
struct Server {
    port: u16,
    answered: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    job: std::thread::JoinHandle<Vec<String>>,
}
impl Server {
    /// Stop listening and return the request bodies in the order they came.
    fn bodies(self) -> Vec<String> {
        self.stop.store(true, Ordering::SeqCst);
        self.job.join().unwrap()
    }
    /// Wait until `count` requests have been answered in full.
    fn wait(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.answered.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < deadline, "the provider was not asked");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
fn serve(answer: impl Fn(&str) -> Vec<Value> + Send + 'static) -> Server {
    serve_replies(move |body| Reply::Said(answer(body)))
}
/// What the stand-in sends back: an answer as events, or a refusal with its
/// status line and JSON body.
enum Reply {
    Said(Vec<Value>),
    Refused(&'static str, String),
}
fn serve_replies(answer: impl Fn(&str) -> Reply + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (answered, stop) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (count, stopped) = (answered.clone(), stop.clone());
    let job = std::thread::spawn(move || {
        let mut bodies = vec![];
        loop {
            let mut socket = match listener.accept() {
                Ok((socket, _)) => socket,
                Err(_) if stopped.load(Ordering::SeqCst) => return bodies,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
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
            match answer(&body) {
                Reply::Said(frames) => {
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                    for f in frames {
                        write!(socket, "data: {f}\n\n").unwrap();
                    }
                }
                Reply::Refused(status, text) => write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
                .unwrap(),
            }
            drop(socket);
            bodies.push(body);
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    Server {
        port,
        answered,
        stop,
        job,
    }
}
/// A request that asks for a summary, not for an answer.
fn asks_for_summary(body: &str) -> bool {
    body.contains("summarization agent")
}
fn command(home: &Path, port: u16, wire: Wire, prompt: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
    command
        .args([
            "--provider",
            wire.provider(),
            "--model",
            "window-unknown-1",
            "--approve",
            "--session",
            "chat.jsonl",
            prompt,
        ])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null());
    command
}
/// Run to the end. A program that hangs is killed, so it fails its test and
/// not the whole run.
fn run(home: &Path, port: u16, wire: Wire, prompt: &str) -> Output {
    finish(command(home, port, wire, prompt))
}
fn finish(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Both pipes are read while waiting, so a full pipe cannot stall the program.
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
            // Not reaped yet, so the handle still names this program.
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
/// A saved chat of 40 questions and answers of 2,000 characters each.
fn long_chat(home: &Path) -> PathBuf {
    chat_of(home, 80)
}
/// A saved chat of `messages` questions and answers in turn.
fn chat_of(home: &Path, messages: usize) -> PathBuf {
    let file = home.join("chat.jsonl");
    let mut rows = vec![json!({"type":"session","version":3,"id":"long","cwd":home,
        "timestamp":"2026-12-18T00:00:00.000Z"})];
    for n in 0..messages {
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
    std::fs::write(&file, text).unwrap();
    file
}
/// The rows of a chat, without the one row that opening it may add: a chat
/// that holds no thinking level gets the level it was opened with, once
/// (L1-5, `agent_session_services.py:616-621`). Nothing else is left out.
fn saved(file: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(file).unwrap();
    let rows = text.lines().skip(1).map(|l| serde_json::from_str::<Value>(l).unwrap());
    let (levels, rows): (Vec<Value>, Vec<Value>) =
        rows.partition(|row| row["type"] == "thinking_level_change");
    assert!(levels.len() <= 1, "one thinking level at most: {levels:?}");
    assert!(levels.iter().all(|row| row["thinkingLevel"] == "off"), "{levels:?}");
    assert!(rows.iter().all(|row| row["type"] != "model_change"), "{text}");
    rows
}
fn journals(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".native-"))
        .collect()
}
/// The rows this turn added: the prompt, the compaction row where it ran,
/// then the answer.
fn assert_compacted_turn(file: &Path) {
    let rows = saved(file);
    let added = &rows[80..];
    let kinds: Vec<_> = added.iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "compaction", "message"], "{added:?}");
    let (prompt, cut, answer) = (&added[0], &added[1], &added[2]);
    assert_eq!(prompt["message"]["role"], "user");
    assert_eq!(answer["message"]["role"], "assistant");
    assert_eq!(cut["parentId"], prompt["id"]);
    assert_eq!(answer["parentId"], cut["id"]);
    assert!(
        cut["summary"]
            .as_str()
            .unwrap()
            .contains("checkpoint alpha")
    );
    // The kept tail starts at a row of the old chat, well after its start.
    let kept = cut["firstKeptEntryId"].as_str().unwrap();
    let index: usize = kept.strip_prefix('e').unwrap().parse().unwrap();
    assert!((40..80).contains(&index), "{kept}");
    assert!(cut["tokensBefore"].as_u64().unwrap() > 27_200);
}
/// What the next start sends: the summary and the kept tail, never the start
/// of the old chat, and no second summary request.
fn assert_continues_from_the_summary(home: &Path, wire: Wire) {
    let server = serve(move |_| wire.said("continued"));
    let out = run(home, server.port, wire, "and then?");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "continued");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("interrupted"),
        "{out:?}"
    );
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1, "one request, and no summary request");
    let body = &bodies[0];
    assert!(!asks_for_summary(body));
    assert!(body.contains("CONTEXT COMPACTION"), "{body}");
    assert!(body.contains("checkpoint alpha"));
    assert!(!body.contains("old question 0 "));
    assert!(body.contains("old answer 39 "));
    assert_eq!(body.matches("next question").count(), 1);
    assert_eq!(body.matches("first answer").count(), 1);
    assert!(body.contains("and then?"));
}
#[test]
fn automatic_checkpoint_respects_the_chat_output_limit() {
    check_summary_limit(Some("2048"));
    check_summary_limit(None);
}

fn check_summary_limit(limit: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    long_chat(&home);
    let server = serve(|body| {
        Wire::Responses.said(if asks_for_summary(body) {
            "## Goal\ncheckpoint alpha"
        } else {
            "first answer"
        })
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("HOME", &home)
        .env("PATH", "")
        .env("OPENAI_API_KEY", "placeholder-not-a-key")
        .env("WAING_TEST_LOOPBACK_PORT", server.port.to_string())
        .current_dir(&home)
        .stdin(Stdio::null())
        .args(["--provider", "openai", "--model", "window-unknown-1",
            "--approve", "--session", "chat.jsonl"]);
    if let Some(value) = limit {
        cmd.args(["--max-tokens", value]);
    }
    cmd.arg("next question");
    let out = finish(cmd);
    assert!(out.status.success(), "{out:?}");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(asks_for_summary(&bodies[0]));
    let summary: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert!(summary["tools"].is_null() || summary["tools"] == json!([]));
    assert!(summary["instructions"].is_null() || summary["instructions"] == "");
    if limit.is_some() {
        let chat: Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(chat["max_output_tokens"], 2048);
        assert_eq!(summary["max_output_tokens"], 2048);
    } else {
        assert!(summary.get("max_output_tokens").is_none());
    }
}

fn a_long_chat_compacts_before_the_model_is_asked(wire: Wire) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let file = long_chat(&home);
    let server = serve(move |body| {
        if asks_for_summary(body) {
            wire.said("## Goal\ncheckpoint alpha")
        } else {
            wire.said("first answer")
        }
    });
    let out = run(&home, server.port, wire, "next question");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "first answer");

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "a summary request, then the chat request");
    // The summary was asked for first, with the old chat as its material.
    assert!(asks_for_summary(&bodies[0]));
    assert!(bodies[0].contains("old question 0 "));
    // The model then saw the summary, the kept tail and the prompt.
    assert!(!asks_for_summary(&bodies[1]));
    assert!(bodies[1].contains("CONTEXT COMPACTION"), "{}", bodies[1]);
    assert!(bodies[1].contains("checkpoint alpha"));
    assert!(!bodies[1].contains("old question 0 "));
    assert!(bodies[1].contains("old answer 39 "));
    assert!(bodies[1].contains("next question"));
    assert!(bodies[1].len() < bodies[0].len() / 2);

    assert_compacted_turn(&file);
    assert!(journals(&home).is_empty());
    assert_continues_from_the_summary(&home, wire);
}

#[test]
fn a_long_chat_compacts_before_the_model_is_asked_on_openai() {
    a_long_chat_compacts_before_the_model_is_asked(Wire::Responses);
}
#[test]
fn a_long_chat_compacts_before_the_model_is_asked_on_anthropic() {
    a_long_chat_compacts_before_the_model_is_asked(Wire::Anthropic);
}

/// A turn that settled in its journal while the chat could not be written:
/// its folder allows no new file, so each save of the running turn fails and
/// the program ends with an error. The next start writes the rest of the turn
/// from the journal, with the compaction row where it ran, and continues from
/// the summary.
#[test]
fn a_turn_that_could_not_be_saved_is_saved_from_its_journal_with_its_compaction() {
    use std::os::unix::fs::PermissionsExt;
    let wire = Wire::Responses;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let file = long_chat(&home);
    let folder = home.clone();
    let server = serve(move |body| {
        if asks_for_summary(body) {
            // From here on nothing can be put in the chat's folder. The prompt
            // is already saved: it ended before the provider was asked.
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
            return wire.said("## Goal\ncheckpoint alpha");
        }
        wire.said("first answer")
    });
    let out = run(&home, server.port, wire, "next question");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(server.bodies().len(), 2);
    let kinds: Vec<_> = saved(&file)[80..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message"], "only the prompt was saved");
    assert_eq!(journals(&home).len(), 1);

    assert_continues_from_the_summary(&home, wire);
    assert_compacted_turn_then_one_more(&file);
    assert!(journals(&home).is_empty());
}
/// After recovery and one more turn: the recovered turn's three rows, then
/// the new prompt and answer, with no interrupted-turn marker.
fn assert_compacted_turn_then_one_more(file: &Path) {
    let rows = saved(file);
    let kinds: Vec<_> = rows[80..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(
        kinds,
        ["message", "compaction", "message", "message", "message"],
        "{:?}",
        &rows[80..]
    );
    assert_eq!(rows[81]["parentId"], rows[80]["id"]);
    assert_eq!(rows[82]["parentId"], rows[81]["id"]);
    assert!(
        rows[81]["summary"]
            .as_str()
            .unwrap()
            .contains("checkpoint alpha")
    );
    let kept = rows[81]["firstKeptEntryId"].as_str().unwrap();
    let index: usize = kept.strip_prefix('e').unwrap().parse().unwrap();
    assert!((40..80).contains(&index), "{kept}");
}

/// Gate 25.04, end to end: the provider refuses a request as too long for
/// its window, the program compacts the chat and asks again, and the answer
/// arrives (`compaction_coordinator.py` overflow recovery; `waing/ai/
/// overflow.py`). The chat is under the trigger, so nothing compacts before
/// the refusal. The refusal is the provider's own text over HTTP.
fn a_refused_long_request_compacts_and_is_asked_again(wire: Wire) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    // About 20,000 tokens, under the trigger of 27,200.
    let file = chat_of(&home, 40);
    let refusal = match wire {
        Wire::Responses => (
            "400 Bad Request",
            json!({"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.",
                "type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}),
        ),
        Wire::Anthropic => (
            "400 Bad Request",
            json!({"type":"error","error":{"type":"invalid_request_error",
                "message":"prompt is too long: 213462 tokens > 200000 maximum"}}),
        ),
    };
    let refused = AtomicBool::new(false);
    let server = serve_replies(move |body| {
        if asks_for_summary(body) {
            Reply::Said(wire.said("## Goal\ncheckpoint alpha"))
        } else if !refused.swap(true, Ordering::SeqCst) {
            Reply::Refused(refusal.0, refusal.1.to_string())
        } else {
            Reply::Said(wire.said("first answer"))
        }
    });
    let out = run(&home, server.port, wire, "next question");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "first answer");

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3, "the refused request, a summary request, the request again");
    // The whole chat was sent and refused; no summary came first.
    assert!(!asks_for_summary(&bodies[0]));
    assert!(bodies[0].contains("old question 0 ") && bodies[0].contains("next question"));
    assert!(asks_for_summary(&bodies[1]));
    assert!(bodies[1].contains("old question 0 "));
    // Asked again with the summary, the kept tail and the same question once.
    assert!(!asks_for_summary(&bodies[2]));
    assert!(bodies[2].contains("CONTEXT COMPACTION"), "{}", bodies[2]);
    assert!(bodies[2].contains("checkpoint alpha"));
    assert!(!bodies[2].contains("old question 0 "));
    assert!(bodies[2].contains("old answer 19 "));
    assert_eq!(bodies[2].matches("next question").count(), 1);
    assert!(bodies[2].len() < bodies[0].len());
    // The refusal is not part of what the model is sent.
    assert!(!bodies[2].contains("context_length_exceeded") && !bodies[2].contains("prompt is too long"));

    // The saved chat: the question, the refused answer, the compaction, the
    // answer. The file only grows, so the refusal stays in it as a row, on a
    // side branch: the compaction follows the question, as in Python
    // (`compaction_adapter.py:281-290`).
    let rows = saved(&file);
    let added = &rows[40..];
    let kinds: Vec<_> = added.iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "message", "compaction", "message"], "{added:?}");
    let (prompt, failed, cut, answer) = (&added[0], &added[1], &added[2], &added[3]);
    assert_eq!(prompt["message"]["role"], "user");
    assert_eq!(failed["message"]["stopReason"], "error", "{failed}");
    let said = failed["message"]["errorMessage"].as_str().unwrap();
    assert!(said.contains("context_length_exceeded") || said.contains("prompt is too long"), "{said}");
    assert!(cut["summary"].as_str().unwrap().contains("checkpoint alpha"));
    let kept = cut["firstKeptEntryId"].as_str().unwrap();
    assert!(rows[..40].iter().any(|r| r["id"] == kept), "{kept}");
    assert_eq!(answer["message"]["role"], "assistant");
    assert_eq!(answer["message"]["stopReason"], "stop", "{answer}");
    assert_eq!(answer["parentId"], cut["id"]);
    assert_eq!(failed["parentId"], prompt["id"]);
    assert_eq!(cut["parentId"], prompt["id"], "not the refused answer");
    assert!(journals(&home).is_empty());

    // The next start continues from the summary with one request that holds
    // the question, its answer and the new question once each. Under the
    // refused answer the question would be left out with it.
    let server = serve(move |_| wire.said("continued"));
    let out = run(&home, server.port, wire, "and then?");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "continued");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("checkpoint alpha") && !bodies[0].contains("old question 0 "));
    assert_eq!(bodies[0].matches("first answer").count(), 1);
    assert_eq!(bodies[0].matches("next question").count(), 1);
    assert_eq!(bodies[0].matches("and then?").count(), 1);
    assert!(bodies[0].contains("old answer 19 "));
    // The refusal in the file is not sent to the model.
    assert!(!bodies[0].contains("context_length_exceeded") && !bodies[0].contains("prompt is too long"));
}
#[test]
fn a_refused_long_request_compacts_and_is_asked_again_on_openai() {
    a_refused_long_request_compacts_and_is_asked_again(Wire::Responses);
}
#[test]
fn a_refused_long_request_compacts_and_is_asked_again_on_anthropic() {
    a_refused_long_request_compacts_and_is_asked_again(Wire::Anthropic);
}

/// A question, an answer that failed, and the answer that came when the same
/// request was asked again, then a restart. The saved chat keeps the failed
/// answer on a side branch, and the next start sends the question, its
/// answer and the new question once each. Under the failed answer the
/// question would be left out with it (K1-OV-4; Python has that fault).
fn assert_answered_after_a_failure(
    home: &Path,
    file: &Path,
    old: usize,
    said: &dyn Fn(&str) -> Vec<Value>,
    ask: &dyn Fn(u16, &str) -> Output,
) {
    let rows = saved(file);
    let added = &rows[old..];
    let kinds: Vec<_> = added.iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "message", "message"], "{added:?}");
    let (prompt, failed, answer) = (&added[0], &added[1], &added[2]);
    assert_eq!(prompt["message"]["role"], "user");
    assert_eq!(failed["message"]["stopReason"], "error", "{failed}");
    assert_eq!(answer["message"]["stopReason"], "stop", "{answer}");
    assert_eq!(failed["parentId"], prompt["id"]);
    assert_eq!(answer["parentId"], prompt["id"], "not the failed answer");
    assert!(journals(home).is_empty());

    let frames = said("continued");
    let server = serve(move |_| frames.clone());
    let out = ask(server.port, "and then?");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "continued");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    for text in ["next question", "first answer", "and then?", "old question 0 ", "old answer 1 "] {
        assert_eq!(bodies[0].matches(text).count(), 1, "{text}: {}", bodies[0]);
    }
    let rows = saved(file);
    assert_eq!(rows[old + 3]["parentId"], rows[old + 2]["id"]);
}

/// The output-limit half of gate 25.04 with a restart: the provider refuses
/// the request because the output it asks for does not fit, names the room
/// left, and the same request is answered with the lower limit
/// (`app.py:908-930`). Only the Anthropic client can lower its limit, so
/// this is the `anthropic` provider itself, pointed at the stand-in.
#[test]
fn a_refusal_that_names_the_room_left_is_answered_and_the_next_start_sends_the_question() {
    let wire = Wire::Anthropic;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let file = chat_of(&home, 4);
    let ask = |port: u16, prompt: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
        command
            .args(["--provider", "anthropic", "--model", "claude-haiku-5-5", "--approve"])
            .args(["--session", "chat.jsonl", prompt])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "")
            .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
            .env("ANTHROPIC_API_KEY", "stand-in-key")
            .current_dir(&home)
            .stdin(Stdio::null());
        finish(command)
    };
    let cap = json!({"type":"error","error":{"type":"invalid_request_error",
        "message":"max_tokens: 128000 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000"}});
    let refused = AtomicBool::new(false);
    let server = serve_replies(move |_| {
        if !refused.swap(true, Ordering::SeqCst) {
            Reply::Refused("400 Bad Request", cap.to_string())
        } else {
            Reply::Said(wire.said("first answer"))
        }
    });
    let out = ask(server.port, "next question");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "first answer");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the refused request and the same request again");
    let limit = |body: &str| serde_json::from_str::<Value>(body).unwrap()["max_tokens"].clone();
    assert_eq!(limit(&bodies[0]), 128_000);
    assert_eq!(limit(&bodies[1]), 2_000);
    assert_eq!(bodies[1].matches("next question").count(), 1);
    assert_answered_after_a_failure(&home, &file, 4, &|text| wire.said(text), &ask);
}

/// A request that failed in passing (the provider said too many requests,
/// the one refusal the client lets the run ask again) is asked again after
/// the wait and answered; then a restart.
fn a_request_that_failed_in_passing_keeps_its_question_at_the_next_start(wire: Wire) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let file = chat_of(&home, 4);
    let busy = match wire {
        Wire::Responses => json!({"error":{"message":"Rate limit reached. Please try again later.",
            "type":"rate_limit_error","code":"rate_limit_exceeded"}}),
        Wire::Anthropic => json!({"type":"error","error":{"type":"rate_limit_error",
            "message":"This request would exceed your rate limit."}}),
    };
    let refused = AtomicBool::new(false);
    let server = serve_replies(move |_| {
        if !refused.swap(true, Ordering::SeqCst) {
            Reply::Refused("429 Too Many Requests", busy.to_string())
        } else {
            Reply::Said(wire.said("first answer"))
        }
    });
    let out = run(&home, server.port, wire, "next question");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "first answer");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the failed request and the same request again");
    assert_eq!(bodies[1].matches("next question").count(), 1);
    assert_answered_after_a_failure(&home, &file, 4, &|text| wire.said(text), &|port, prompt| {
        run(&home, port, wire, prompt)
    });
}
#[test]
fn a_request_that_failed_in_passing_keeps_its_question_at_the_next_start_on_openai() {
    a_request_that_failed_in_passing_keeps_its_question_at_the_next_start(Wire::Responses);
}
#[test]
fn a_request_that_failed_in_passing_keeps_its_question_at_the_next_start_on_anthropic() {
    a_request_that_failed_in_passing_keeps_its_question_at_the_next_start(Wire::Anthropic);
}

/// Review round 1, finding 3 (K1-OV-7). Two programs' turns are interleaved
/// on one chat and one of them ended on a failed answer. The next request
/// leaves that failed exchange out and no other: the answered question is
/// sent with its answer, whether or not the other program's answer came.
#[test]
fn a_failed_interleaved_turn_does_not_take_an_answered_question_from_the_next_request() {
    use waing_host::contracts::{Message, sessions::Session};
    for wire in [Wire::Anthropic, Wire::Responses] {
        for retried in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let home = d.path();
            let path = chat_of(home, 2);
            let exchange = |q: &str, a: &str| -> Vec<Message> {
                serde_json::from_value(json!([
                    {"role":"user","content":q,"timestamp":1},
                    {"role":"assistant","content":[],"stop_reason":"error","timestamp":2},
                    {"role":"assistant","content":[{"type":"text","text":a}],"stop_reason":"stop","timestamp":3}
                ])).unwrap()
            };
            let mut a = Session::open(&path).unwrap();
            let mut b = Session::open(&path).unwrap();
            let ours = exchange("question-alpha", "answer-alpha");
            let theirs = exchange("question-beta", "answer-beta");
            a.append_turn("a", &ours[..2], &[]).unwrap();
            b.append_turn("b", &theirs[..2], &[]).unwrap();
            a.append_turn("a", &ours, &[]).unwrap();
            if retried {
                b.append_turn("b", &theirs, &[]).unwrap();
            }
            let server = serve(move |_| wire.said("continued"));
            let out = run(home, server.port, wire, "continue-here");
            assert!(out.status.success(), "{out:?}");
            let bodies = server.bodies();
            assert_eq!(bodies.len(), 1);
            for text in ["question-alpha", "answer-alpha", "continue-here"] {
                assert_eq!(bodies[0].matches(text).count(), 1, "{text} {}", wire.provider());
            }
            for text in ["question-beta", "answer-beta"] {
                assert_eq!(bodies[0].matches(text).count(), usize::from(retried), "{text} {}", wire.provider());
            }
        }
    }
}
