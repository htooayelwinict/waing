#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Checkpoint 26.16: the print, JSON and RPC transcripts of the waing
//! program equal the Python reference transcripts for the same fake model,
//! apart from the named differences below.
//!
//! The reference lives in `tests/transcripts/reference`, captured offline by
//! `tests/transcripts/capture_reference.py` from the same `scenarios.json`
//! against a fake OpenAI Responses server on 127.0.0.1. This test replays each
//! scenario against the program and a fake server that sends the same events.
//! Set WAING_BIN to check a packaged binary instead of the one Cargo built.
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    time::{Duration, Instant},
};

/// Not a credential. The loopback client never sends it anywhere.
const KEY: &str = "synthetic-key-for-tests";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts")
}

// ---------------------------------------------------------------- fake model

fn sse_text(text: &str, n: usize) -> Vec<Value> {
    let item = json!({"type":"message","id":format!("msg_{n}"),"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]});
    vec![
        json!({"type":"response.created","response":{"id":format!("resp_{n}"),"status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":format!("msg_{n}"),"role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":format!("msg_{n}"),
            "content_index":0,"delta":text}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":format!("resp_{n}"),"status":"completed",
            "output":[item],"usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}}),
    ]
}
fn sse_calls(calls: &[Value], n: usize) -> Vec<Value> {
    let mut events = vec![
        json!({"type":"response.created","response":{"id":format!("resp_{n}"),"status":"in_progress","output":[]}}),
    ];
    let mut items = vec![];
    for (index, call) in calls.iter().enumerate() {
        let arguments = serde_json::to_string(&call["arguments"]).unwrap();
        let id = call["id"].as_str().unwrap();
        let base = json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":call["name"]});
        let with = |extra: Value| {
            let mut v = base.clone();
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v
        };
        events.push(
            json!({"type":"response.output_item.added","output_index":index,
            "item":with(json!({"arguments":""}))}),
        );
        events.push(
            json!({"type":"response.function_call_arguments.delta","output_index":index,
            "item_id":base["id"],"delta":arguments}),
        );
        events.push(
            json!({"type":"response.function_call_arguments.done","output_index":index,
            "item_id":base["id"],"arguments":arguments}),
        );
        let item = with(json!({"arguments":arguments,"status":"completed"}));
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        items.push(item);
    }
    events.push(
        json!({"type":"response.completed","response":{"id":format!("resp_{n}"),
        "status":"completed","output":items,
        "usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}}),
    );
    events
}

/// Each request gets the next scripted reply. A held request stays open.
struct Fake {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
    _held: Arc<Mutex<Vec<TcpStream>>>,
}
fn serve(replies: Vec<Value>) -> Fake {
    serve_script(replies, None)
}

struct ResponseGate {
    prove_read: bool,
    sent: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

fn serve_script(replies: Vec<Value>, mut gate: Option<ResponseGate>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(vec![]));
    let held = Arc::new(Mutex::new(vec![]));
    let (b, h) = (bodies.clone(), held.clone());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            let (mut head, mut byte) = (vec![], [0]);
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            if socket.read_exact(&mut body).is_err() {
                continue;
            }
            let index = {
                let mut bodies = b.lock().unwrap();
                bodies.push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                bodies.len() - 1
            };
            let reply = replies
                .get(index)
                .cloned()
                .unwrap_or(json!({"text":"unexpected"}));
            if reply["hold"] == true {
                h.lock().unwrap().push(socket);
                continue;
            }
            if let Some(status) = reply["status"].as_u64() {
                let data =
                    json!({"error":{"message":reply["error"],"type":"invalid_request_error"}})
                        .to_string();
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status} Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{data}",
                    data.len()
                );
                continue;
            }
            let events = if let Some(frames) = reply["frames"].as_array() {
                frames.clone()
            } else if let Some(text) = reply["text"].as_str() {
                sse_text(text, index + 1)
            } else {
                sse_calls(reply["calls"].as_array().unwrap(), index + 1)
            };
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
            );
            let hold_after = reply["hold_after"].as_u64().map(|n| n as usize);
            for (index, event) in events.into_iter().enumerate() {
                if hold_after == Some(index)
                    && let Some(gate) = gate.take()
                {
                    if gate.prove_read && send_reader_witness(&mut socket).is_err() {
                        break;
                    }
                    if gate.sent.send(()).is_err()
                        || gate.release.recv_timeout(Duration::from_secs(30)).is_err()
                    {
                        break;
                    }
                }
                if write!(socket, "data: {event}\n\n").is_err() {
                    break;
                }
            }
        }
    });
    Fake {
        port,
        bodies,
        _held: held,
    }
}
// Responses decodes synchronously in the transport receive callback. Write
// beyond the loopback receive window after the held previews, using comments
// so the witness has no effect on the publication plan.
fn send_reader_witness(socket: &mut TcpStream) -> std::io::Result<()> {
    let send_buffer: libc::c_int = 32 * 1024;
    // SAFETY: the socket is open and the option points to a live c_int.
    let result = unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(socket),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&send_buffer as *const libc::c_int).cast(),
            std::mem::size_of_val(&send_buffer) as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    socket.set_nodelay(true)?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut comments = [b' '; 16 * 1024];
    for line in comments.chunks_exact_mut(128) {
        line[0] = b':';
        line[127] = b'\n';
    }
    // 8 MiB exceeds the supported hosts' receive windows and fits the
    // reader's 16 MiB stream limit.
    for _ in 0..512 {
        socket.write_all(&comments)?;
    }
    Ok(())
}

impl Fake {
    fn wait(&self, count: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.bodies.lock().unwrap().len() < count {
            assert!(Instant::now() < end, "expected {count} requests");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn inputs(&self) -> Vec<usize> {
        let bodies = self.bodies.lock().unwrap();
        bodies
            .iter()
            .map(|b| b["input"].as_array().map_or(0, Vec::len))
            .collect()
    }
}

// ------------------------------------------------------------------- program

fn environment(command: &mut Command, home: &Path, port: u16) {
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .env("OPENAI_API_KEY", KEY)
        .env("WAING_CODING_AGENT_DIR", &agent)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string());
}

struct Running {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
    stdout_changed: Arc<Condvar>,
    reader: std::thread::JoinHandle<()>,
    // Drained as it comes, so a full pipe never blocks the program.
    errors: std::thread::JoinHandle<String>,
}
fn start(args: &[String], work: &Path, home: &Path, port: u16) -> Running {
    let mut command = Command::new(bin());
    environment(&mut command, home, port);
    let mut child = command
        .args(args)
        .current_dir(work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = Arc::new(Mutex::new(vec![]));
    let (out, seen) = (child.stdout.take().unwrap(), lines.clone());
    let stdout_changed = Arc::new(Condvar::new());
    let changed = stdout_changed.clone();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { return };
            seen.lock().unwrap().push(line);
            changed.notify_all();
        }
    });
    let mut err = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        text
    });
    Running {
        child,
        lines,
        stdout_changed,
        reader,
        errors,
    }
}
impl Running {
    fn signal(&self, name: &str) {
        let number = match name {
            "INT" => libc::SIGINT,
            "TERM" => libc::SIGTERM,
            other => panic!("signal {other}"),
        };
        // SAFETY: kill only sends a signal to the child this test started.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, number) }, 0);
    }
    fn send(&mut self, frame: &Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{frame}").unwrap();
        stdin.flush().unwrap();
    }
    fn settled(&self, id: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let done = self.lines.lock().unwrap().iter().any(|l| {
                serde_json::from_str::<Value>(l).is_ok_and(|f| {
                    f["id"] == id && (f.get("result").is_some() || f.get("error").is_some())
                })
            });
            if done {
                return;
            }
            assert!(Instant::now() < end, "no reply to {id}: {:?}", self.lines);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Exit code, or the negative signal number, as Python's subprocess reports it.
    fn finish(mut self) -> (i32, Vec<String>, String) {
        drop(self.child.stdin.take());
        self.exit()
    }
    /// As finish, with stdin left open, as a client that waits on the program.
    fn exit(mut self) -> (i32, Vec<String>, String) {
        let end = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > end {
                let _ = self.child.kill();
                panic!("the program did not exit: {:?}", self.lines);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(self.child.stdin.take());
        self.reader.join().unwrap();
        let stderr = self.errors.join().unwrap();
        let code = status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(0));
        let lines = self.lines.lock().unwrap().clone();
        (code, lines, stderr)
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

/// Run one scenario in one mode, as capture_reference.py does.
fn run(scenario: &Value, mode: &str) -> Value {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    for (name, text) in scenario["files"].as_object().into_iter().flatten() {
        std::fs::write(work.join(name), text.as_str().unwrap()).unwrap();
    }
    let args = strings(&scenario["args"]);
    for prior in scenario["before"].as_array().into_iter().flatten() {
        let fake = serve(prior["replies"].as_array().unwrap().clone());
        let mut argv = vec!["--mode".to_owned(), "print".to_owned()];
        argv.extend(args.iter().cloned());
        argv.push(prior["prompt"].as_str().unwrap().to_owned());
        let (code, ..) = start(&argv, &work, &home, fake.port).finish();
        assert_eq!(code, 0);
    }
    let fake = serve(scenario["replies"].as_array().unwrap().clone());
    let mut argv = vec!["--mode".to_owned(), mode.to_owned()];
    argv.extend(args.iter().cloned());
    argv.extend(strings(&scenario["extra"]));
    if mode != "rpc" {
        argv.push(scenario["prompt"].as_str().unwrap().to_owned());
    }
    let mut running = start(&argv, &work, &home, fake.port);
    let mut signalled = false;
    if mode == "rpc" {
        for step in scenario["rpc"].as_array().unwrap() {
            if let Some(id) = step["after_result"].as_str() {
                running.settled(id);
            }
            if let Some(n) = step["after_requests"].as_u64() {
                fake.wait(n as usize);
                std::thread::sleep(Duration::from_millis(300));
            }
            if let Some(name) = step["signal"].as_str() {
                running.signal(name);
                signalled = true;
                break;
            }
            let mut frame = Map::new();
            for key in ["id", "method", "params"] {
                if let Some(v) = step.get(key) {
                    frame.insert(key.into(), v.clone());
                }
            }
            running.send(&Value::Object(frame));
            if step["wait"] == true {
                running.settled(step["id"].as_str().unwrap());
            }
        }
    } else if let Some(signal) = scenario["signal"].get(mode) {
        fake.wait(signal["after_requests"].as_u64().unwrap() as usize);
        std::thread::sleep(Duration::from_millis(300));
        running.signal(signal["name"].as_str().unwrap());
        signalled = true;
    }
    // A signalled program must end by itself, with its input still open.
    let (code, stdout, stderr) = if signalled {
        running.exit()
    } else {
        running.finish()
    };
    let record = json!({"scenario":scenario["name"],"mode":mode,"exit":code,
        "requests":fake.inputs().len(),"inputs":fake.inputs(),"stdout":stdout});
    assert!(
        !record.to_string().contains(KEY) && !stderr.contains(KEY),
        "the dummy key reached public output"
    );
    record
}

// -------------------------------------------------------------- comparison

/// Differences from the Python reference, each with its reason. They are
/// applied to the reference to give the transcript the program must print.
const DIFFERENCES: &[(&str, &str)] = &[
    (
        "D1 approval",
        "Print, JSON and RPC refuse a tool that needs approval: the result is an error \
         `Tool policy denied bash (approval_unavailable)` with reason before_hook_block, \
         and the program exits 1. Python runs it in audit mode and exits 0 (WP2, df1897b8).",
    ),
    (
        "D2 live events",
        "Python queues references to a mutable message. For successful responses compare \
         the decoder snapshot at each yield, preserving the captured RPC delta and end \
         frames. During cancellation get_state counts completed messages. See D6 for signals.",
    ),
    (
        "D3 Python-only events",
        "Python's tool_policy_decision events and tool_execution_update progress events \
         have no native counterpart.",
    ),
    (
        "D4 null and provider fields",
        "Messages carry no timestamp or cost, and omit fields that Python sends as null \
         (textSignature, thoughtSignature, responseModel, diagnostics, errorMessage). A \
         failed or aborted reply has no api, provider, model, usage or responseId. A \
         Responses text signature is compared since L1-4.",
    ),
    // D5 (call IDs without the item ID) is retired: a Responses call is
    // `call_1|fc_call_1` on both sides since L1-4.
    (
        "D6 signals",
        "SIGINT or SIGTERM cancels the running turn, which reports how it ended, and the \
         program exits 128 plus the signal number. Python is killed by the signal and \
         prints nothing more.",
    ),
];

/// Drop the fields of D4, recursively.
fn shape(v: &mut Value) {
    match v {
        Value::Object(fields) => {
            fields.remove("timestamp");
            fields.remove("thoughtSignature");
            if let Some(Value::Object(usage)) = fields.get_mut("usage") {
                usage.remove("cost");
            }
            for key in [
                "textSignature",
                "responseModel",
                "diagnostics",
                "errorMessage",
            ] {
                if fields.get(key) == Some(&Value::Null) {
                    fields.remove(key);
                }
            }
            for key in ["sessionId", "cwd"] {
                if fields.get(key).is_some_and(Value::is_string) {
                    fields.insert(key.into(), json!(format!("<{key}>")));
                }
            }
            fields.values_mut().for_each(shape);
        }
        Value::Array(items) => items.iter_mut().for_each(shape),
        _ => {}
    }
}

fn event_type(frame: &Value) -> &str {
    frame["event"]["type"]
        .as_str()
        .or(frame["type"].as_str())
        .unwrap_or("")
}

/// The second half of D4, for the expected transcript only.
fn failed_replies(frames: &mut [Value]) {
    visit(frames, &|v: &mut Value| {
        if v["role"] == "assistant"
            && matches!(v["stopReason"].as_str(), Some("error" | "aborted"))
            && let Value::Object(fields) = v
        {
            for key in ["api", "provider", "model", "usage", "responseId"] {
                fields.remove(key);
            }
        }
    });
}

/// The Python decoder reuses its partial until the response ends. A burst
/// may finish before agent_loop.py copies the queued start. Use the same
/// decoder at yield time (capture_partials.py) for the synchronous observer.
/// Only the message snapshots change. Keep RPC delta fields and order intact.
fn live_snapshots(scenario: &str, mode: &str, frames: &mut [Value]) {
    if mode == "print" {
        return;
    }
    let captures: BTreeMap<String, Vec<(String, Value)>> =
        serde_json::from_str(include_str!("transcripts/partials.json")).unwrap();
    let Some(events) = captures.get(scenario) else {
        // Failure before headers: the loop supplies the whole failed answer.
        return;
    };
    let mut snapshots = events
        .iter()
        .filter(|(kind, _)| mode == "rpc" || kind == "start");
    for frame in frames {
        let event = if mode == "rpc" {
            let Some(event) = frame.get_mut("event") else {
                continue;
            };
            event
        } else {
            frame
        };
        if event["message"]["role"] != "assistant" {
            continue;
        }
        let kind = match event["type"].as_str() {
            Some("message_start") => "start",
            Some("message_update") => event["assistantMessageEvent"]["type"].as_str().unwrap(),
            _ => continue,
        };
        let (expected_kind, snapshot) = snapshots.next().expect("missing decoder snapshot");
        assert_eq!(kind, expected_kind, "{scenario}.{mode}");
        let mut message = snapshot.clone();
        if kind == "start" {
            assert!(message["responseId"].is_null());
            message.as_object_mut().unwrap().remove("responseId");
        } else {
            event["assistantMessageEvent"]["partial"] = message.clone();
        }
        event["message"] = message;
    }
    assert!(
        snapshots.next().is_none(),
        "unused decoder snapshot for {scenario}.{mode}"
    );
}

/// The transcript the program must print, from the Python reference.
/// `aborted` holds the reference frames of a prompt ended by an abort
/// request, which is what a signal now reports (D6).
fn expected(reference: &Value, aborted: &[Value]) -> (i32, Vec<Value>) {
    let scenario = reference["scenario"].as_str().unwrap();
    let mode = reference["mode"].as_str().unwrap();
    let mut code = reference["exit"].as_i64().unwrap() as i32;
    let mut frames: Vec<Value> = strings(&reference["stdout"])
        .iter()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!(l)))
        .collect();
    // D2 and D3.
    live_snapshots(scenario, mode, &mut frames);
    frames.retain(|f| {
        !matches!(
            event_type(f),
            "tool_policy_decision" | "tool_execution_update"
        )
    });
    frames.iter_mut().for_each(shape);
    if scenario == "refused" {
        // D1. The refusal replaces the result Python got by running echo.
        let refusal =
            json!([{"text":"Tool policy denied bash (approval_unavailable)","type":"text"}]);
        let refuse = |v: &mut Value| {
            if v["role"] == "toolResult" || v["type"] == "tool_execution_end" {
                let target = if v["type"] == "tool_execution_end" {
                    v["reasonCode"] = json!("before_hook_block");
                    &mut v["result"]
                } else {
                    &mut *v
                };
                target["content"] = refusal.clone();
                target["details"] = json!({});
                v["isError"] = json!(true);
            }
        };
        visit(&mut frames, &refuse);
        code = if mode == "print" || mode == "json" || mode == "rpc" {
            1
        } else {
            code
        };
    }
    // An HTTP error is compared as it is: the program says what Python says,
    // `OpenAI API error (400): <the provider's body>` (D7 until c4a2a0ed).
    let signalled = matches!(scenario, "cancel" | "terminate") && mode != "rpc"
        || scenario == "terminate" && mode == "rpc";
    if signalled {
        // D6. The turn reports that it was aborted, then the program exits
        // with 128 plus the signal number. Python was killed by the signal.
        code = 128 - code;
        let reply = aborted
            .iter()
            .find(|f| {
                f["event"]["type"] == "message_end" && f["event"]["message"]["role"] == "assistant"
            })
            .map(|f| f["event"]["message"].clone())
            .unwrap();
        match mode {
            "print" => frames = vec![json!("")],
            "json" => {
                frames.truncate(1);
                for kind in ["message_start", "message_end"] {
                    frames.push(json!({"type":kind,"message":reply}));
                }
                frames.push(
                    json!({"type":"result","stopReason":"aborted","text":"","message":reply}),
                );
            }
            // D2: the events Python streamed before it was killed are
            // replaced by the whole aborted turn.
            _ => frames = aborted.to_vec(),
        }
    }
    failed_replies(&mut frames);
    (code, frames)
}

fn visit(frames: &mut [Value], f: &dyn Fn(&mut Value)) {
    fn walk(v: &mut Value, f: &dyn Fn(&mut Value)) {
        f(v);
        match v {
            Value::Object(fields) => fields.values_mut().for_each(|v| walk(v, f)),
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, f)),
            _ => {}
        }
    }
    frames.iter_mut().for_each(|v| walk(v, f));
}

/// Frames of each request, in order. Frames of different requests are
/// compared separately, since their interleaving depends on timing.
fn by_request(frames: &[Value]) -> BTreeMap<String, Vec<Value>> {
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for f in frames {
        groups
            .entry(f["id"].to_string())
            .or_default()
            .push(f.clone());
    }
    groups
}

/// Each turn has exactly one terminal record, and it is the turn's last frame.
fn one_terminal_record(frames: &[Value]) -> Result<(), String> {
    for (id, group) in by_request(frames) {
        let terminal: Vec<_> = group
            .iter()
            .enumerate()
            .filter(|(_, f)| f.get("result").is_some() || f.get("error").is_some())
            .map(|(i, _)| i)
            .collect();
        if terminal.len() > 1 || terminal.first().is_some_and(|&i| i + 1 != group.len()) {
            return Err(format!("request {id}: terminal records at {terminal:?}"));
        }
    }
    Ok(())
}

fn compare(reference: &Value, actual: &Value, aborted: &[Value]) -> Result<(), String> {
    let name = format!("{}.{}", reference["scenario"], reference["mode"]);
    let (code, mut want) = expected(reference, aborted);
    let mut got: Vec<Value> = strings(&actual["stdout"])
        .iter()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!(l)))
        .collect();
    got.iter_mut().for_each(shape);
    let mut problems = vec![];
    if actual["exit"] != json!(code) {
        problems.push(format!("exit {} but expected {code}", actual["exit"]));
    }
    for key in ["requests", "inputs"] {
        if actual[key] != reference[key] {
            problems.push(format!(
                "{key} {} but expected {}",
                actual[key], reference[key]
            ));
        }
    }
    // Python appends on message_end (Agent._process_event). The abort
    // acknowledgement may precede or follow the assistant's final frame.
    // Compare the count at the actual query boundary before grouping by id.
    if reference["scenario"] == "cancel" && reference["mode"] == "rpc" {
        let mut ended = 0;
        for frame in &got {
            if frame["id"] == "p1" && event_type(frame) == "message_end" {
                ended += 1;
            }
            if frame["id"] == "busy" {
                if !(1..=2).contains(&ended) {
                    return Err(format!("cancel query after {ended} completed messages"));
                }
                let state = want.iter_mut().find(|f| f["id"] == "busy").unwrap();
                assert_eq!(state["result"]["messageCount"], 2);
                state["result"]["messageCount"] = json!(ended);
                break;
            }
        }
    }
    let rpc = reference["mode"] == "rpc";
    let (want, got) = if rpc {
        (by_request(&want), by_request(&got))
    } else {
        (
            BTreeMap::from([(String::new(), want)]),
            BTreeMap::from([(String::new(), got)]),
        )
    };
    if want != got {
        for id in want.keys().chain(got.keys()) {
            let (w, g) = (want.get(id), got.get(id));
            if w != g {
                let w = w.cloned().unwrap_or_default();
                let g = g.cloned().unwrap_or_default();
                let first = (0..w.len().max(g.len()))
                    .find(|&i| w.get(i) != g.get(i))
                    .unwrap_or(0);
                problems.push(format!(
                    "request {id}: frame {first} differs\n  expected {}\n  actual   {}",
                    w.get(first).map_or("nothing".into(), Value::to_string),
                    g.get(first).map_or("nothing".into(), Value::to_string),
                ));
                break;
            }
        }
    }
    if rpc
        && let Err(e) = one_terminal_record(
            &strings(&actual["stdout"])
                .iter()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect::<Vec<_>>(),
        )
    {
        problems.push(e);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{name}: {}", problems.join("\n  ")))
    }
}

fn scenarios() -> Vec<Value> {
    let text = std::fs::read_to_string(fixtures().join("scenarios.json")).unwrap();
    serde_json::from_str::<Value>(&text)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn reference(name: &str, mode: &str) -> Value {
    let path = fixtures().join(format!("reference/{name}.{mode}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Every scenario in every mode. Prints the exit code table it checked.
#[test]
fn transcripts_match_the_python_reference() {
    // The prompt of the cancel scenario, ended by an abort request.
    let aborted: Vec<Value> = strings(&reference("cancel", "rpc")["stdout"])
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|f| f["id"] == "p1")
        .map(|mut f| {
            shape(&mut f);
            f
        })
        .collect();
    let mut failures = vec![];
    let mut table = String::from("scenario      mode   python  native\n");
    for scenario in scenarios() {
        for mode in strings(&scenario["modes"]) {
            let name = scenario["name"].as_str().unwrap();
            let want = reference(name, &mode);
            let got = run(&scenario, &mode);
            table.push_str(&format!(
                "{name:<13} {mode:<6} {:>6}  {:>6}\n",
                want["exit"], got["exit"]
            ));
            if let Err(e) = compare(&want, &got, &aborted) {
                failures.push(e);
            }
        }
    }
    println!("{table}");
    for (name, why) in DIFFERENCES {
        println!("{name}: {why}");
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn fake_model_matches_the_recorded_event_protocol() {
    let calls = sse_calls(&[json!({"id":"c","name":"n","arguments":{}})], 1);
    let kinds: Vec<_> = calls.iter().map(|event| event["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, [
        "response.created",
        "response.output_item.added",
        "response.function_call_arguments.delta",
        "response.function_call_arguments.done",
        "response.output_item.done",
        "response.completed",
    ]);
    assert_eq!(calls[5]["response"]["usage"], json!({
        "input_tokens": 10, "output_tokens": 3, "total_tokens": 13
    }));
    assert_eq!(sse_text("x", 1).len(), 5);
    assert_eq!(
        sse_calls(&[json!({"id":"c","name":"n","arguments":{}})], 1).len(),
        6
    );
}

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/macos_process.rs"]
#[allow(dead_code)]
mod macos_process;

struct ToolProbe<'a> {
    marker: &'a str,
    #[cfg(target_os = "macos")]
    launch: macos_process::Launch,
}

impl<'a> ToolProbe<'a> {
    fn new(_work: &Path, marker: &'a str) -> Self {
        Self {
            marker,
            #[cfg(target_os = "macos")]
            launch: macos_process::Launch::new(_work, marker),
        }
    }

    fn sleeper(&self, seconds: u32) -> Value {
        #[cfg(not(target_os = "macos"))]
        {
            sleeper(seconds, self.marker)
        }
        #[cfg(target_os = "macos")]
        {
            let command = self.launch.script(&format!(
                "sleep {seconds}; echo {} >> effects.txt", self.marker
            ));
            let text = format!("/tool bash {}", json!({"command":command}));
            json!({"id":"t","method":"prompt","params":{"text":text}})
        }
    }

    fn running(&mut self) -> bool {
        #[cfg(target_os = "macos")]
        { self.launch.running() }
        #[cfg(not(target_os = "macos"))]
        { running_with(self.marker) }
    }
}

#[cfg(not(target_os = "macos"))]
/// A process this test started that is still running, other than the program.
fn running_with(marker: &str) -> bool {
    Command::new("/bin/ps")
        .args(["-axo", "command"])
        .output()
        // A prompt given as an argument names the marker too. Only the
        // tool's own processes count.
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.contains(marker) && !l.contains("/tool "))
        })
        .unwrap_or(false)
}

fn local_rpc(home: &Path, work: &Path) -> Running {
    let args: Vec<String> = ["--mode", "rpc", "--offline", "--tools", "bash", "--approve"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    start(&args, work, home, 9)
}

#[cfg(not(target_os = "macos"))]
fn sleeper(seconds: u32, marker: &str) -> Value {
    let command = format!("sleep {seconds}; echo {marker} >> effects.txt");
    let text = format!("/tool bash {}", json!({"command":command}));
    json!({"id":"t","method":"prompt","params":{"text":text}})
}

fn wait_for(mut what: impl FnMut() -> bool, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if what() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    what()
}

fn two_read_calls() -> Vec<Value> {
    sse_calls(
        &[
            json!({"id":"first","name":"read","arguments":{"path":"one.txt"}}),
            json!({"id":"second","name":"read","arguments":{"path":"two.txt"}}),
        ],
        1,
    )
}

fn start_responses_rpc(port: u16) -> (tempfile::TempDir, Running) {
    start_responses_with_settings(port, json!({"retry":{"enabled":false}}))
}

fn start_responses_with_settings(port: u16, settings: Value) -> (tempfile::TempDir, Running) {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().canonicalize().unwrap();
    let home = work.join("home");
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    std::fs::write(work.join("one.txt"), "one").unwrap();
    std::fs::write(work.join("two.txt"), "two").unwrap();
    std::fs::write(work.join("three.txt"), "three").unwrap();
    let args = [
        "--mode",
        "rpc",
        "--provider",
        "openai",
        "--model",
        "gpt-5.4",
        "--tools",
        "read",
        "--approve",
    ]
    .map(str::to_owned);
    let mut rpc = start(&args, &work, &home, port);
    rpc.send(&json!({"id":"p1","method":"prompt","params":{"text":"Read two files."}}));
    (root, rpc)
}

#[test]
fn rpc_tool_activity_counts_host_attempts_independently_of_provider_proposals() {
    for enabled in [false, true] {
        let frames = two_read_calls();
        let terminal = frames.len() - 1;
        let (provider, waiting, release) = gated_responses(frames, terminal, true);
        let (_root, mut rpc) = start_responses_with_settings(
            provider.port,
            json!({"retry":{"enabled":false},"rpc":{"toolActivity":enabled}}),
        );
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        wait_update(&rpc, "toolcall_delta", 0);
        abort_while_gated(&mut rpc, release);
        rpc.send(&json!({"id":"snapshot","method":"get_state"}));
        rpc.settled("snapshot");
        let frames = finish_rpc(rpc);
        let state = &frames.iter().find(|f| f["id"]=="snapshot").unwrap()["result"];
        assert_eq!(state["busy"], false);
        if enabled {
            assert_eq!(state["toolActivity"], json!({
                "dispatchAttempts":0,"activeExecutions":0,"unspentLocalCalls":0
            }));
        } else {
            assert!(state.get("toolActivity").is_none());
        }
        assert_eq!(provider.bodies.lock().unwrap().len(), 1);
    }
}

#[test]
fn rpc_abort_after_first_chunk_interrupts_only_that_read() {
    let read = |id: &str, n| sse_calls(
        &[json!({"id":id,"name":"read","arguments":{"path":"one.txt"}})], n,
    );
    let provider = serve_script(
        vec![json!({"frames":read("cut",1)}), json!({"frames":read("fresh",2)}), json!({"text":"one"})],
        None,
    );
    let (_root, mut rpc) = start_responses_with_settings(
        provider.port,
        json!({"retry":{"enabled":false},"rpc":{"toolActivity":true,"readProgress":true,"readAbortWindowMs":2000}}),
    );
    wait_rpc(&rpc, "first text chunk", |f| {
        f["id"] == "p1" && f["event"]["toolCallId"] == "cut|fc_cut"
            && f["event"]["partialResult"]["details"]["phase"] == "first_text_chunk"
            && f["event"]["partialResult"]["details"]["abortWindowMs"] == 2000
    });
    rpc.send(&json!({"id":"interrupt","method":"abort"}));
    rpc.settled("interrupt");
    rpc.settled("p1");
    rpc.send(&json!({"id":"cut-state","method":"get_state"}));
    rpc.settled("cut-state");
    recover_rpc(&mut rpc);
    rpc.send(&json!({"id":"fresh-state","method":"get_state"}));
    rpc.settled("fresh-state");
    let frames = finish_rpc(rpc);
    for (id, count) in [("cut-state", 1), ("fresh-state", 2)] {
        let state = &frames.iter().find(|f| f["id"]==id).unwrap()["result"];
        assert_eq!(state["busy"], false);
        assert_eq!(state["toolActivity"], json!({
            "dispatchAttempts":count,"activeExecutions":0,"unspentLocalCalls":0
        }));
    }
    assert!(frames.iter().any(|f| f["id"] == "interrupt" && f["result"]["aborted"] == true));
    assert!(frames.iter().any(|f| f["id"] == "p1" && f["result"]["stopReason"] == "aborted"));
    assert!(frames.iter().any(|f| f["id"] == "p2" && f["result"]["stopReason"] == "stop"));
    let ends: Vec<_> = frames.iter().filter(|f| event_type(f) == "tool_execution_end")
        .map(|f| &f["event"]).collect();
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0]["toolCallId"], "cut|fc_cut");
    assert_eq!(ends[0]["reasonCode"], "aborted");
    assert_eq!(ends[0]["isError"], true);
    assert_eq!(ends[1]["toolCallId"], "fresh|fc_fresh");
    assert_eq!(ends[1]["isError"], false);
    assert_eq!(ends[1]["result"]["content"][0]["text"], "one");
    assert_eq!(provider.bodies.lock().unwrap().len(), 3);
}

#[test]
fn rpc_text_progress_is_opt_in_and_bound_to_each_call() {
    for enabled in [false, true] {
        let provider = serve_script(
            vec![json!({"frames":two_read_calls()}), json!({"text":"Done."})],
            None,
        );
        let (_root, rpc) = start_responses_with_settings(
            provider.port,
            json!({"retry":{"enabled":false},"rpc":{"readProgress":enabled}}),
        );
        rpc.settled("p1");
        let frames = finish_rpc(rpc);
        let mut ids = Vec::new();
        let mut authorized = Vec::new();
        let mut counts = Vec::new();
        for frame in frames.iter().filter(|f| event_type(f) == "tool_execution_update") {
            assert_eq!(frame["id"], "p1");
            let event = &frame["event"];
            assert_eq!(event["toolName"], "read");
            let id = event["toolCallId"].as_str().unwrap();
            if event["partialResult"]["details"]["phase"] == "read_authorized" {
                let active = event["partialResult"]["details"]["activeReads"].as_u64().unwrap();
                assert!((1..=2).contains(&active));
                counts.push(active);
                assert_eq!(event["partialResult"], json!({
                    "content": [], "details": {"phase":"read_authorized","activeReads":active}
                }));
                authorized.push(id);
                continue;
            }
            assert!(authorized.contains(&id));
            assert_eq!(event["partialResult"], json!({
                "content": [], "details": {"phase":"first_text_chunk","bytesRead":3}
            }));
            ids.push(event["toolCallId"].as_str().unwrap());
        }
        ids.sort_unstable();
        authorized.sort_unstable();
        assert_eq!(ids, authorized);
        if enabled {
            assert_eq!(ids, ["first|fc_first", "second|fc_second"]);
            assert!(counts.contains(&1));
        } else {
            assert!(ids.is_empty());
        }
        let bodies = provider.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let ends: Vec<_> = frames.iter().filter(|f| event_type(f) == "tool_execution_end")
            .map(|f| &f["event"]).collect();
        assert_eq!(ends.len(), 2);
        let outputs: Vec<_> = bodies[1]["input"].as_array().unwrap().iter()
            .filter(|item| item["type"] == "function_call_output").collect();
        assert_eq!(outputs.len(), 2);
        for (i, (id, text)) in [("first", "one"), ("second", "two")].iter().copied().enumerate() {
            let end = ends.iter().find(|e| e["toolCallId"] == format!("{id}|fc_{id}")).unwrap();
            assert_eq!(end["isError"], false);
            assert_eq!(end["result"]["content"][0]["text"], text);
            assert_eq!(outputs[i]["call_id"], id);
            assert_eq!(outputs[i]["output"], text);
        }
        assert!(!bodies[1].to_string().contains("first_text_chunk"));
        assert!(!bodies[1].to_string().contains("read_authorized"));
    }
}

fn rpc_frames(lines: &[String]) -> Vec<Value> {
    lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

type Update<'a> = (&'a str, usize, Value);

fn assistant_end(frame: &Value) -> bool {
    frame["id"] == "p1"
        && event_type(frame) == "message_end"
        && frame["event"]["message"]["role"] == "assistant"
}

fn first_updates(frames: &[Value]) -> Vec<Update<'_>> {
    frames
        .iter()
        .filter(|frame| frame["id"] == "p1")
        .take_while(|frame| !assistant_end(frame))
        .filter_map(|frame| {
            let event = &frame["event"]["assistantMessageEvent"];
            let kind = event["type"].as_str()?;
            assert_eq!(event["partial"], frame["event"]["message"]);
            assert_eq!(event["partial"]["responseId"], "resp_1");
            Some((
                kind,
                event["contentIndex"].as_u64().unwrap() as usize,
                event["partial"]["content"].clone(),
            ))
        })
        .collect()
}

fn tool_block(id: &str, path: Option<&str>) -> Value {
    json!({"type":"toolCall","id":format!("{id}|fc_{id}"),"name":"read",
        "arguments":path.map_or_else(|| json!({}), |path| json!({"path":path}))})
}

fn first_call_previews() -> Vec<Update<'static>> {
    vec![
        ("toolcall_start", 0, json!([tool_block("first", None)])),
        (
            "toolcall_delta",
            0,
            json!([tool_block("first", Some("one.txt"))]),
        ),
    ]
}

fn second_call_previews() -> Vec<Update<'static>> {
    let first = tool_block("first", Some("one.txt"));
    vec![
        (
            "toolcall_start",
            1,
            json!([first, tool_block("second", None)]),
        ),
        (
            "toolcall_delta",
            1,
            json!([first, tool_block("second", Some("two.txt"))]),
        ),
    ]
}

fn text_previews(calls: &Value, text: &str) -> Vec<Update<'static>> {
    let index = calls.as_array().unwrap().len();
    [("text_start", ""), ("text_delta", text)]
        .into_iter()
        .map(|(kind, text)| {
            let mut content = calls.clone();
            content
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"text","text":text}));
            (kind, index, content)
        })
        .collect()
}

fn mixed_text_end(mut content: Value, index: usize) -> Update<'static> {
    content[index]["textSignature"] = json!(r#"{"v":1,"id":"msg_mixed"}"#);
    ("text_end", index, content)
}

fn gated_responses(
    frames: Vec<Value>,
    cut: usize,
    prove_read: bool,
) -> (Fake, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (sent, waiting) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let provider = serve_script(
        vec![
            json!({"frames":frames,"hold_after":cut}),
            json!({"text":"Done."}),
        ],
        Some(ResponseGate {
            prove_read,
            sent,
            release: held,
        }),
    );
    (provider, waiting, release)
}

fn wait_rpc(rpc: &Running, description: &str, mut seen: impl FnMut(&Value) -> bool) {
    let (lines, timeout) = rpc
        .stdout_changed
        .wait_timeout_while(rpc.lines.lock().unwrap(), Duration::from_secs(8), |lines| {
            !lines
                .iter()
                .any(|line| seen(&serde_json::from_str(line).unwrap()))
        })
        .unwrap();
    assert!(!timeout.timed_out(), "waiting for {description}: {lines:?}");
}

fn wait_update(rpc: &Running, kind: &str, index: usize) {
    wait_rpc(rpc, kind, |frame| {
        let event = &frame["event"]["assistantMessageEvent"];
        frame["id"] == "p1" && event["type"] == kind && event["contentIndex"] == index
    });
}

fn finish_rpc(rpc: Running) -> Vec<Value> {
    let (code, lines, stderr) = rpc.finish();
    assert_eq!(code, 0, "{stderr}");
    rpc_frames(&lines)
}

fn add_mixed_text(frames: &mut Vec<Value>) {
    let mut terminal = frames.pop().unwrap();
    terminal["response"]["output"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"message","id":"msg_mixed","role":"assistant",
            "content":[{"type":"output_text","text":"Reading."}]}));
    frames.extend([
        json!({"type":"response.output_text.delta","delta":"Reading."}),
        terminal,
    ]);
}

#[test]
fn responses_rpc_uses_wire_item_done_to_distinguish_serial_and_overlapping_calls() {
    for overlapping in [false, true] {
        let mut frames = two_read_calls();
        if overlapping {
            let first_done = frames.remove(4);
            frames.insert(7, first_done);
        }
        let terminal = frames.len() - 1;
        let (provider, waiting, release) = gated_responses(frames, terminal, !overlapping);
        let (_root, rpc) = start_responses_rpc(provider.port);
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        wait_update(&rpc, "toolcall_delta", usize::from(overlapping));
        release.send(()).unwrap();
        rpc.settled("p1");
        let frames = finish_rpc(rpc);

        let mut expected = first_call_previews();
        let second_previews = second_call_previews();
        let both = second_previews.last().unwrap().2.clone();
        if overlapping {
            expected.extend(second_previews);
            expected.push(("toolcall_end", 0, both.clone()));
        } else {
            expected.push(("toolcall_end", 0, expected.last().unwrap().2.clone()));
            expected.extend(second_previews);
        }
        expected.push(("toolcall_end", 1, both));
        assert_eq!(first_updates(&frames), expected);
        assert_eq!(provider.bodies.lock().unwrap().len(), 2);
    }
}

fn abort_while_gated(rpc: &mut Running, release: mpsc::Sender<()>) {
    rpc.send(&json!({"id":"abort","method":"abort"}));
    wait_rpc(rpc, "accepted abort", |frame| {
        frame["id"] == "abort" && frame["result"]["aborted"] == true
    });
    wait_rpc(rpc, "prompt settled with provider still gated", |frame| {
        frame["id"] == "p1" && frame.get("result").is_some()
    });
    drop(release);
}

fn recover_rpc(rpc: &mut Running) {
    rpc.send(&json!({"id":"p2","method":"prompt","params":{"text":"Try another question."}}));
    rpc.settled("p2");
}

fn assert_no_tool_replay(provider: &Fake) {
    let bodies = provider.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let retry = bodies[1]["input"].as_array().unwrap();
    assert!(retry.iter().any(|item| item["role"] == "user"));
    assert!(retry.iter().all(|item| {
        !matches!(
            item["type"].as_str(),
            Some("function_call" | "function_call_output")
        )
    }));
}

fn assert_interrupted_rpc(
    root: &Path,
    frames: &[Value],
    expected: &[Update<'_>],
    reason: &str,
    message: &str,
) {
    assert_eq!(first_updates(frames), expected);
    let accepted = &expected.last().unwrap().2;
    assert!(
        !frames
            .iter()
            .filter(|f| f["id"] == "p1")
            .any(|f| { event_type(f).starts_with("tool_execution_") })
    );
    let assistant = &frames.iter().find(|f| assistant_end(f)).unwrap()["event"]["message"];
    assert_eq!(assistant["content"], *accepted);
    assert_eq!(assistant["stopReason"], reason);
    assert_eq!(assistant["errorMessage"], message);
    let settled = frames
        .iter()
        .find(|f| f["id"] == "p1" && f.get("result").is_some())
        .unwrap();
    assert_eq!(settled["result"]["stopReason"], reason);

    let records = session_records(&root.join("home"));
    assert!(
        !records
            .iter()
            .any(|row| row["message"]["role"] == "toolResult")
    );
    let saved: Vec<_> = records
        .iter()
        .map(|row| &row["message"])
        .filter(|m| m["role"] == "assistant" && m["stopReason"] == reason)
        .collect();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0]["content"], *accepted);
    assert_eq!(saved[0]["errorMessage"], assistant["errorMessage"]);
}

#[test]
fn responses_rpc_external_abort_finishes_while_crossing_terminal_is_withheld() {
    let frames = two_read_calls();
    let terminal = frames.len() - 1;
    let (provider, waiting, release) = gated_responses(frames, terminal, true);
    let (root, mut rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_update(&rpc, "toolcall_delta", 0);
    abort_while_gated(&mut rpc, release);
    recover_rpc(&mut rpc);
    let frames = finish_rpc(rpc);
    assert_interrupted_rpc(
        root.path(),
        &frames,
        &first_call_previews(),
        "aborted",
        "Operation aborted",
    );
    assert_no_tool_replay(&provider);
}

#[test]
fn responses_rpc_crossing_failure_preserves_only_the_accepted_preview() {
    for (failure, diagnostic) in [
        ("failed", "OpenAI response failed"),
        (
            "truncated",
            "Responses stream ended before a terminal response event",
        ),
        ("guard", "OpenAI response withheld"),
    ] {
        let mut frames = two_read_calls();
        let mut terminal = frames.pop().unwrap();
        match failure {
            "failed" => frames.push(json!({"type":"response.failed"})),
            "guard" => {
                terminal["response"]["id"] = json!("dummy-test");
                frames.push(terminal);
            }
            _ => (),
        }
        let provider = serve(vec![json!({"frames":frames}), json!({"text":"Recovered."})]);
        let (root, mut rpc) = start_responses_rpc(provider.port);
        rpc.settled("p1");
        recover_rpc(&mut rpc);
        let frames = finish_rpc(rpc);
        assert_interrupted_rpc(
            root.path(),
            &frames,
            &first_call_previews(),
            "error",
            diagnostic,
        );
        assert_no_tool_replay(&provider);
    }
}

#[test]
fn responses_rpc_mixed_text_stays_live_and_closes_after_the_pending_call() {
    let mut frames = two_read_calls();
    frames.truncate(5);
    let call = frames.pop().unwrap();
    let item = json!({"type":"message","id":"msg_mixed","role":"assistant",
        "content":[{"type":"output_text","text":"Reading."}]});
    frames.extend([
        json!({"type":"response.output_text.delta","delta":"Reading."}),
        call.clone(),
        json!({"type":"response.completed","response":{"status":"completed","output":[call["item"],item]}}),
    ]);
    let terminal = frames.len() - 1;
    let (provider, waiting, release) = gated_responses(frames, terminal, false);
    let (_root, rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_update(&rpc, "text_delta", 1);
    release.send(()).unwrap();
    rpc.settled("p1");
    let frames = finish_rpc(rpc);

    let mut expected = first_call_previews();
    expected.extend(text_previews(&expected.last().unwrap().2, "Reading."));
    let content = expected.last().unwrap().2.clone();
    expected.extend([
        ("toolcall_end", 0, content.clone()),
        mixed_text_end(content, 1),
    ]);
    assert_eq!(first_updates(&frames), expected);
}

#[test]
fn responses_rpc_mixed_crossing_releases_previews_before_live_text() {
    let mut frames = two_read_calls();
    add_mixed_text(&mut frames);
    let terminal = frames.len() - 1;
    let (provider, waiting, release) = gated_responses(frames, terminal, false);
    let (_root, rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_update(&rpc, "text_delta", 2);
    release.send(()).unwrap();
    rpc.settled("p1");
    let frames = finish_rpc(rpc);

    let mut expected = first_call_previews();
    expected.extend(second_call_previews());
    expected.extend(text_previews(&expected.last().unwrap().2, "Reading."));
    let content = expected.last().unwrap().2.clone();
    expected.extend([
        ("toolcall_end", 0, content.clone()),
        ("toolcall_end", 1, content.clone()),
        mixed_text_end(content, 2),
    ]);
    assert_eq!(first_updates(&frames), expected);
    assert_eq!(provider.bodies.lock().unwrap().len(), 2);
}

fn assert_rejected_mixed_crossing(frames: Vec<Value>) {
    let provider = serve(vec![json!({"frames":frames}), json!({"text":"Recovered."})]);
    let (root, mut rpc) = start_responses_rpc(provider.port);
    rpc.settled("p1");
    recover_rpc(&mut rpc);
    let frames = finish_rpc(rpc);
    assert_interrupted_rpc(
        root.path(),
        &frames,
        &first_call_previews(),
        "error",
        "OpenAI response withheld",
    );
    assert_no_tool_replay(&provider);
}

#[test]
fn responses_rpc_invalid_first_mixed_update_keeps_safe_previews_private() {
    let mut frames = two_read_calls();
    add_mixed_text(&mut frames);
    let mixed = frames.len() - 2;
    // Opening this text slot succeeds. Its first delta fails.
    frames[mixed]["delta"] = json!("dummy-test");
    assert_rejected_mixed_crossing(frames);
}

#[test]
fn responses_rpc_invalid_staged_arguments_prevent_any_mixed_release() {
    let mut frames = two_read_calls();
    add_mixed_text(&mut frames);
    // A safe staged start and delta precede a guarded arguments-done.
    frames[7]["arguments"] = json!(r#"{"path":"dummy-test"}"#);
    assert_rejected_mixed_crossing(frames);
}

#[test]
fn responses_rpc_abort_on_each_side_of_the_mixed_transition() {
    for mixed_visible in [false, true] {
        let mut frames = two_read_calls();
        add_mixed_text(&mut frames);
        let cut = frames.len() - if mixed_visible { 1 } else { 2 };
        let (provider, waiting, release) = gated_responses(frames, cut, !mixed_visible);
        let (root, mut rpc) = start_responses_rpc(provider.port);
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut expected = first_call_previews();
        if mixed_visible {
            wait_update(&rpc, "text_delta", 2);
            expected.extend(second_call_previews());
            expected.extend(text_previews(&expected.last().unwrap().2, "Reading."));
        } else {
            wait_update(&rpc, "toolcall_delta", 0);
        }
        abort_while_gated(&mut rpc, release);
        recover_rpc(&mut rpc);
        let frames = finish_rpc(rpc);

        assert_interrupted_rpc(
            root.path(),
            &frames,
            &expected,
            "aborted",
            "Operation aborted",
        );
        assert_no_tool_replay(&provider);
    }
}

fn three_overlapping_read_calls() -> Vec<Value> {
    let serial = sse_calls(
        &[
            json!({"id":"first","name":"read","arguments":{"path":"one.txt"}}),
            json!({"id":"second","name":"read","arguments":{"path":"two.txt"}}),
            json!({"id":"third","name":"read","arguments":{"path":"three.txt"}}),
        ],
        1,
    );
    let delta = |fragment| {
        json!({"type":"response.function_call_arguments.delta","output_index":1,
            "item_id":"fc_second","delta":fragment})
    };
    let mut frames = serial[..4].to_vec();
    frames.extend([
        serial[5].clone(), // B opens while A is still running.
        delta(r#"{"path":"t"#),
        serial[4].clone(),  // A has actual item-done.
        delta("w"),         // B remains live until C crosses A.
        serial[9].clone(),  // C crosses A.
        delta("o"),         // B is already visible, but this delta is staged.
        serial[10].clone(), // C delta between B's last two deltas.
        delta(r#".txt"}"#),
    ]);
    frames.extend([7, 8, 11, 12, 13].map(|i| serial[i].clone()));
    add_mixed_text(&mut frames);
    frames
}

#[test]
fn responses_rpc_late_overlap_deltas_follow_the_crossing_cut() {
    let first = tool_block("first", Some("one.txt"));
    let mut expected = first_call_previews();
    expected.extend([
        (
            "toolcall_start",
            1,
            json!([first, tool_block("second", None)]),
        ),
        (
            "toolcall_delta",
            1,
            json!([first, tool_block("second", Some("t"))]),
        ),
        (
            "toolcall_delta",
            1,
            json!([first, tool_block("second", Some("tw"))]),
        ),
    ]);
    let frames = three_overlapping_read_calls();
    let mixed = frames.len() - 2;
    let (provider, waiting, release) = gated_responses(frames.clone(), mixed, true);
    let (root, mut rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_rpc(&rpc, "second call delta after first item-done", |frame| {
        let event = &frame["event"]["assistantMessageEvent"];
        frame["id"] == "p1"
            && event["type"] == "toolcall_delta"
            && event["contentIndex"] == 1
            && event["delta"] == "w"
    });
    abort_while_gated(&mut rpc, release);
    recover_rpc(&mut rpc);
    assert_interrupted_rpc(
        root.path(),
        &finish_rpc(rpc),
        &expected,
        "aborted",
        "Operation aborted",
    );
    assert_no_tool_replay(&provider);

    let (provider, waiting, release) = gated_responses(frames, mixed + 1, false);
    let (_root, rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_update(&rpc, "text_delta", 3);
    release.send(()).unwrap();
    rpc.settled("p1");

    let third_open = tool_block("third", None);
    let third = tool_block("third", Some("three.txt"));
    expected.extend([
        (
            "toolcall_start",
            2,
            json!([first, tool_block("second", Some("tw")), third_open]),
        ),
        (
            "toolcall_delta",
            1,
            json!([first, tool_block("second", Some("two")), third_open]),
        ),
        (
            "toolcall_delta",
            2,
            json!([first, tool_block("second", Some("two")), third]),
        ),
        (
            "toolcall_delta",
            1,
            json!([first, tool_block("second", Some("two.txt")), third]),
        ),
    ]);
    expected.extend(text_previews(&expected.last().unwrap().2, "Reading."));
    let content = expected.last().unwrap().2.clone();
    expected.extend([
        ("toolcall_end", 0, content.clone()),
        ("toolcall_end", 1, content.clone()),
        ("toolcall_end", 2, content.clone()),
        mixed_text_end(content, 3),
    ]);
    assert_eq!(first_updates(&finish_rpc(rpc)), expected);
    assert_eq!(provider.bodies.lock().unwrap().len(), 2);
}

#[test]
fn responses_rpc_late_h3_failure_withholds_every_terminal_end() {
    let mut frames = two_read_calls();
    let mut terminal = frames.pop().unwrap();
    let anchor = json!({"type":"message","id":"msg_anchor",
        "content":[{"type":"output_text","text":"dummy-"}]});
    frames.push(json!({"type":"response.output_item.done","output_index":2,"item":anchor}));
    // Storage order reads "testdummy-". The terminal-only text is appended
    // after the anchored slot in the displayed partial, forming "dummy-test".
    terminal["response"]["output"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"type":"reasoning","id":"rs_skipped","summary":[]}),
            json!({"type":"message","id":"msg_terminal",
            "content":[{"type":"output_text","text":"test"}]}),
            anchor,
        ]);
    frames.push(terminal);
    let terminal = frames.len() - 1;
    let (provider, waiting, release) = gated_responses(frames, terminal, false);
    let (root, mut rpc) = start_responses_rpc(provider.port);
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_update(&rpc, "text_start", 2);
    release.send(()).unwrap();
    rpc.settled("p1");
    recover_rpc(&mut rpc);

    let mut expected = first_call_previews();
    expected.extend(second_call_previews());
    let mut content = expected.last().unwrap().2.clone();
    content
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"text","text":""}));
    expected.push(("text_start", 2, content));
    assert_interrupted_rpc(
        root.path(),
        &finish_rpc(rpc),
        &expected,
        "error",
        "OpenAI response withheld",
    );
    assert_no_tool_replay(&provider);
}

/// SIGTERM during a tool stops it once: the child ends, its effect never
/// happens, the turn's final frame says it was aborted, and the program exits
/// 143. The saved chat is whole.
#[test]
fn terminate_stops_the_running_tool_once_and_reports_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let marker = format!("wp11c-term-{}", std::process::id());
    let mut probe = ToolProbe::new(&work, &marker);
    let mut running = local_rpc(&home, &work);
    running.send(&probe.sleeper(3));
    assert!(wait_for(|| probe.running(), Duration::from_secs(10)));
    running.signal("TERM");
    let (code, lines, _) = running.exit();
    let frames: Vec<Value> = lines
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let last = frames.last().cloned().unwrap_or_default();
    assert_eq!(
        (
            code,
            last["id"].clone(),
            last["result"]["stopReason"].clone()
        ),
        (143, json!("t"), json!("aborted")),
        "{lines:#?}"
    );
    one_terminal_record(&frames).unwrap();
    assert!(
        wait_for(|| !probe.running(), Duration::from_secs(5)),
        "the tool's child is still running"
    );
    // Past the end of the sleep, an orphaned command would have written.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        !work.join("effects.txt").exists(),
        "the stopped command ran on"
    );
    whole_sessions(&home);
}

/// In JSON mode a signal during a tool ends the turn, and the result says it
/// was aborted, as an RPC abort does, not that the model asked for a tool.
#[test]
fn a_signal_during_a_tool_reports_aborted_in_json() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let marker = format!("wp11c-json-{}", std::process::id());
    let mut probe = ToolProbe::new(&work, &marker);
    let prompt = probe.sleeper(3)["params"]["text"].clone();
    let args: Vec<String> = [
        "--mode",
        "json",
        "--offline",
        "--tools",
        "bash",
        "--approve",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([prompt.as_str().unwrap().to_owned()])
    .collect();
    let running = start(&args, &work, &home, 9);
    assert!(wait_for(|| probe.running(), Duration::from_secs(10)));
    running.signal("TERM");
    let (code, lines, _) = running.exit();
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(
        (code, last["type"].clone(), last["stopReason"].clone()),
        (143, json!("result"), json!("aborted")),
        "{lines:#?}"
    );
    assert!(wait_for(|| !probe.running(), Duration::from_secs(5)));
}

/// A client that goes away mid-tool, closing both pipes, leaves no running
/// child and a whole saved chat. Its turn runs to its end, as in Python,
/// because closing stdin is also how a script submits its last request.
#[test]
fn a_client_that_disconnects_leaves_no_child_and_a_whole_session() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let marker = format!("wp11c-gone-{}", std::process::id());
    let mut probe = ToolProbe::new(&work, &marker);
    let mut running = local_rpc(&home, &work);
    running.send(&probe.sleeper(2));
    assert!(wait_for(|| probe.running(), Duration::from_secs(10)));
    drop(running.child.stdin.take());
    drop(running.child.stdout.take());
    let pid = running.child.id();
    let exited = wait_for(
        || matches!(running.child.try_wait(), Ok(Some(_))),
        Duration::from_secs(30),
    );
    if !exited {
        let _ = running.child.kill();
    }
    assert!(exited, "the program {pid} kept running");
    assert!(!probe.running(), "a child is still running");
    let effects = std::fs::read_to_string(work.join("effects.txt")).unwrap_or_default();
    assert_eq!(effects.matches(&marker).count(), 1, "{effects}");
    whole_sessions(&home);
}

/// Every saved chat line is complete JSON.
fn whole_sessions(home: &Path) {
    session_records(home);
}

fn session_records(home: &Path) -> Vec<Value> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                found.push(path);
            }
        }
    }
    let mut found = vec![];
    walk(home, &mut found);
    let mut records = vec![];
    for path in found {
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.is_empty() || text.ends_with('\n'),
            "{path:?} ends mid-line"
        );
        for line in text.lines() {
            records.push(
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|e| panic!("{path:?}: {e}: {line}")),
            );
        }
    }
    records
}

#[test]
fn transcript_comparison_preserves_live_starts_deltas_and_terminal_frames() {
    for mode in ["json", "rpc"] {
        let capture = reference("direct", mode);
        let (_, frames) = expected(&capture, &[]);
        let events: Vec<_> = frames
            .iter()
            .map(|frame| {
                if mode == "rpc" {
                    &frame["event"]
                } else {
                    frame
                }
            })
            .filter(|event| event["message"]["role"] == "assistant")
            .collect();
        let start = &events[0]["message"];
        assert_eq!(events[0]["type"], "message_start");
        assert_eq!(start["content"], json!([]));
        assert_eq!(start["usage"]["totalTokens"], 0);
        assert!(start["responseId"].is_null());
        let updates: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "message_update")
            .collect();
        if mode == "rpc" {
            assert_eq!(updates.len(), 3);
            assert_eq!(updates[0]["message"]["content"][0]["text"], "");
            assert_eq!(updates[1]["assistantMessageEvent"]["delta"], "Hello there.");
            for update in updates {
                assert_eq!(update["message"]["responseId"], "resp_1");
                assert_eq!(
                    update["assistantMessageEvent"]["partial"],
                    update["message"]
                );
            }
        } else {
            assert!(updates.is_empty());
        }
        let end = &events.iter().find(|e| e["type"] == "message_end").unwrap()["message"];
        assert_eq!(end["content"][0]["text"], "Hello there.");
        assert_eq!(end["usage"]["totalTokens"], 13);
    }
}
