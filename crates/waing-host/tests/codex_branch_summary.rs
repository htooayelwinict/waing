//! Drive the SDK branch summary through the existing synthetic Codex adapter.
#![cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]

use serde_json::{Value, json};
use std::{
    ffi::{c_int, c_short},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use waing_host::compaction::{BranchPlan, BranchPlanError, Failure};
use waing_host::{
    BranchPreparationError, BranchSummaryOptions, Config, Message, Sdk, SessionId, SessionKey,
    SessionSpec, models::Model, openai::Codex, runtime::Model as _, sessions,
};

const MODEL: &str = "gpt-5.4";
const CHAT: &str = "synthetic-chat";
const CHAT_INSTRUCTIONS: &str = "Instructions for the ordinary chat.";
const SUMMARY: &str = "The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\nCheckpoint.";
const LIMIT: usize = 16 * 1024;
const POLLIN: c_short = 1;
const SSE: &str = concat!(
    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
    "\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Checkpoint.\"}]}]}}\n\n",
);

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[cfg(target_os = "linux")]
type Nfds = std::ffi::c_ulong;
#[cfg(target_os = "macos")]
type Nfds = std::ffi::c_uint;

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: Nfds, timeout_ms: c_int) -> c_int;
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Codex fixture deadline",
        ));
    }
    Ok(left)
}

fn accept(listener: &TcpListener, deadline: Instant) -> io::Result<TcpStream> {
    let mut fd = PollFd {
        fd: listener.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    };
    loop {
        let timeout = remaining(deadline)?.as_nanos().div_ceil(1_000_000) as c_int;
        // SAFETY: the listener outlives its one writable pollfd record.
        let ready = unsafe { poll(&mut fd, 1, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        } else if ready > 0 {
            remaining(deadline)?;
            return listener.accept().map(|(socket, _)| socket);
        }
    }
}

struct DeadlineSocket(TcpStream, Instant);

impl Read for DeadlineSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(remaining(self.1)?))?;
        self.0.read(buffer)
    }
}

impl Write for DeadlineSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(remaining(self.1)?))?;
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

struct Request {
    body: Value,
    session_header: Option<String>,
    client_header: Option<String>,
}

fn request(socket: &mut DeadlineSocket) -> Request {
    let mut reader = BufReader::new(socket.take(LIMIT as u64));
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "POST /backend-api/codex/responses HTTP/1.1\r\n");
    let mut length = None;
    let mut session_header = None;
    let mut client_header = None;
    loop {
        line.clear();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "incomplete Codex headers"
        );
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
            "session-id" => session_header = Some(value.trim().to_owned()),
            "x-client-request-id" => client_header = Some(value.trim().to_owned()),
            _ => (),
        }
    }
    let mut body = vec![0; length.filter(|n| *n <= LIMIT).unwrap()];
    reader.read_exact(&mut body).unwrap();
    Request {
        body: serde_json::from_slice(&body).unwrap(),
        session_header,
        client_header,
    }
}

#[derive(Clone, Copy)]
enum Exchange {
    Answer,
    Cancel,
    NoRequest,
}

struct Fixture {
    listener: TcpListener,
    client: Codex,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
}

impl Fixture {
    fn new() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = Codex::loopback(MODEL, listener.local_addr().unwrap().port())
            .expect("WP9 must enable the existing synthetic Codex loopback in its isolated process")
            .with_instructions(CHAT_INSTRUCTIONS)
            .with_session(CHAT)
            .unwrap()
            .with_tools(vec![json!({"name":"read","parameters":{"type":"object"}})])
            .unwrap();
        Self {
            listener,
            client,
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + Duration::from_secs(10),
        }
    }

    fn run<T: Send + 'static>(
        &self,
        mode: Exchange,
        call: impl FnOnce(Codex, &AtomicBool) -> T + Send + 'static,
    ) -> (T, Option<Request>) {
        let (send, recv) = mpsc::sync_channel(1);
        let client = self.client.clone();
        let cancel = self.cancel.clone();
        let worker = thread::spawn(move || {
            let result = call(client, &cancel);
            let _ = send.send(result);
        });
        let received = match mode {
            Exchange::NoRequest => None,
            Exchange::Answer | Exchange::Cancel => {
                let socket = accept(&self.listener, self.deadline).unwrap();
                socket.set_nonblocking(false).unwrap();
                let mut socket = DeadlineSocket(socket, self.deadline);
                let received = request(&mut socket);
                if matches!(mode, Exchange::Cancel) {
                    self.cancel.store(true, SeqCst);
                } else {
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SSE}", SSE.len()).unwrap();
                }
                Some(received)
            }
        };
        let value = recv
            .recv_timeout(remaining(self.deadline).unwrap())
            .unwrap();
        worker.join().unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        (value, received)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // On timeout or unwind, send cancellation and let owned sockets close.
        self.cancel.store(true, SeqCst);
    }
}

fn prepare(
    client: Codex,
    model: Model,
    cancel: &AtomicBool,
) -> Result<String, BranchPreparationError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let row = |id: &str, parent: Option<&str>, role: &str, text: &str| {
        json!({"type":"message","id":id,"parentId":parent,"message":{
            "role":role,"timestamp":1,"content":[{"type":"text","text":text}],
        }})
    };
    let rows = [
        json!({"type":"session","version":3,"id":"codex-fixture","cwd":"."}),
        row("base", None, "user", "Base question."),
        row("sibling", Some("base"), "assistant", "Sibling answer."),
        row("source", Some("base"), "assistant", "Departing answer."),
    ];
    let before: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(&path, &before).unwrap();
    let snapshot = sessions::Session::read(&path).unwrap();
    let owner = Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let session = owner
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("codex-fixture").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let prepared = session.prepare_branch_summary(
        &snapshot,
        "sibling",
        (&model, &client),
        BranchSummaryOptions {
            custom_instructions: Some("Keep the result."),
            replace_instructions: true,
        },
        cancel,
    );
    assert_eq!(fs::read(&path).unwrap(), before.as_bytes());
    assert_eq!(snapshot.leaf.as_deref(), Some("source"));
    prepared.map(|plan| {
        let BranchPlan::Move(plan) = plan else {
            panic!("expected sibling candidate")
        };
        assert_eq!(plan.parent, Some("sibling"));
        plan.append.unwrap()["summary"].as_str().unwrap().to_owned()
    })
}

fn active() -> Model {
    Model {
        context_window: 128_000,
        ..Model::new("openai-codex", MODEL)
    }
}

#[test]
#[ignore = "requires WP9's isolated synthetic Codex loopback opt-in"]
fn codex_branch_summary_matches_python_wire_and_keeps_chat_settings() {
    let fixture = Fixture::new();
    let (result, request) = fixture.run(Exchange::Answer, |client, cancel| {
        prepare(client, active(), cancel)
    });
    assert_eq!(result.unwrap(), SUMMARY);
    let (response, ordinary) = fixture.run(Exchange::Answer, |client, cancel| {
        let user: Message =
            serde_json::from_value(json!({"role":"user","content":"Ordinary prompt."})).unwrap();
        client.respond(&[user], cancel, &mut |_| {})
    });
    assert_eq!(response.message.text(), "Checkpoint.");
    let ordinary = ordinary.unwrap();
    assert_eq!(ordinary.body["instructions"], CHAT_INSTRUCTIONS);
    assert_eq!(ordinary.body["tools"][0]["name"], "read");
    assert_eq!(ordinary.body["prompt_cache_key"], CHAT);
    assert_eq!(ordinary.session_header.as_deref(), Some(CHAT));
    assert_eq!(ordinary.client_header.as_deref(), Some(CHAT));

    let request = request.unwrap();
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/branch_composition.json")).unwrap();
    assert_eq!(
        request.body,
        json!({
            "model":MODEL,"store":false,"stream":true,
            "instructions":oracle["summary_requests"][0]["system"],
            "input":[{"role":"user","content":[{"type":"input_text",
                "text":"<conversation>\n[Assistant]: Departing answer.\n</conversation>\n\nKeep the result."}]}],
            "text":{"verbosity":"low"},"include":["reasoning.encrypted_content"],
            "tool_choice":"auto","parallel_tool_calls":true,
        })
    );
    assert_eq!(request.session_header, None);
    assert_eq!(request.client_header, None);
}

#[test]
#[ignore = "requires WP9's isolated synthetic Codex loopback opt-in"]
fn codex_branch_summary_refuses_wrong_active_model_before_sending() {
    let fixture = Fixture::new();
    for model in [
        Model::new("openai-codex", "other-model"),
        Model::new("openai", MODEL),
    ] {
        let (result, _) = fixture.run(Exchange::NoRequest, move |client, cancel| {
            prepare(client, model, cancel)
        });
        assert_eq!(
            result,
            Err(BranchPreparationError::Plan(BranchPlanError::Summary(
                Failure::Unavailable(
                    "Branch summary model does not match the bound Codex model".into()
                )
            )))
        );
    }
}

#[test]
#[ignore = "requires WP9's isolated synthetic Codex loopback opt-in"]
fn codex_branch_summary_cancelled_before_or_during_exchange_has_no_candidate() {
    let expected = Err(BranchPreparationError::Plan(BranchPlanError::Summary(
        Failure::Cancelled,
    )));
    let before = Fixture::new();
    before.cancel.store(true, SeqCst);
    let (result, _) = before.run(Exchange::NoRequest, |client, cancel| {
        prepare(client, active(), cancel)
    });
    assert_eq!(result, expected);

    let during = Fixture::new();
    let (result, request) = during.run(Exchange::Cancel, |client, cancel| {
        prepare(client, active(), cancel)
    });
    assert!(request.is_some());
    assert_eq!(result, expected);
}

#[test]
#[ignore = "requires WP9's isolated synthetic Codex loopback opt-in"]
fn codex_ordinary_summary_is_tool_free() {
    let fixture = Fixture::new();
    let (response, request) = fixture.run(Exchange::Answer, |client, cancel| {
        client.summarize(&waing_host::compaction::Call {
            system: None,
            prompt: "summarize",
            max_tokens: 73,
            model: &active(),
            cancel,
        })
    });
    assert_eq!(response.message.text(), "Checkpoint.");
    let request = request.unwrap();
    assert!(request.body.get("tools").is_none());
    assert_ne!(request.body["instructions"], CHAT_INSTRUCTIONS);
    assert_eq!(request.session_header, None);
    assert_eq!(request.client_header, None);
}
