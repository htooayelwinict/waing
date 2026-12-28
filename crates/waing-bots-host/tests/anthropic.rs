//! Native Anthropic through the Bots runner, offline. Every runner here gets a
//! loopback client, which can reach only 127.0.0.1 and carries only a dummy key.
//! The two probe tests prove that before anything else relies on it.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use waing_bots_host::supervisor::Supervisor;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use waing_host::openai::anthropic::Anthropic;

const MODEL: &str = "claude-opus-5-5";

/// One request as the fake received it.
#[derive(Clone, Debug)]
struct Seen {
    head: String,
    body: Value,
}
type Reply = Box<dyn Fn(usize, &Seen) -> Vec<u8> + Send>;
/// A local Anthropic fake. It records every request and answers each one with
/// the reply for its position.
struct Fake {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    job: Option<std::thread::JoinHandle<()>>,
}
impl Fake {
    fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, stop) = (
            Arc::<Mutex<Vec<Seen>>>::default(),
            Arc::<AtomicBool>::default(),
        );
        let (log, ended) = (seen.clone(), stop.clone());
        let job = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if ended.load(SeqCst) {
                    break;
                }
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let Some(request) = read(&mut socket) else {
                    continue;
                };
                let n = {
                    let mut log = log.lock().unwrap();
                    log.push(request.clone());
                    log.len() - 1
                };
                // The client may already have refused the response.
                let _ = socket.write_all(&reply(n, &request));
            }
        });
        Self {
            port,
            seen,
            stop,
            job: Some(job),
        }
    }
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    fn client(&self) -> Anthropic {
        Anthropic::loopback(MODEL, self.port).unwrap()
    }
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(job) = self.job.take() {
            let _ = job.join();
        }
    }
}
fn read(socket: &mut TcpStream) -> Option<Seen> {
    let (mut head, mut byte) = (vec![], [0]);
    while !head.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let length: usize = head.lines().find_map(|l| {
        let (name, value) = l.split_once(": ")?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.parse().ok())?
    })?;
    let mut body = vec![0; length];
    socket.read_exact(&mut body).ok()?;
    Some(Seen {
        head,
        body: serde_json::from_slice(&body).ok()?,
    })
}
const OK: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
fn stream(events: &[Value]) -> Vec<u8> {
    let mut out = OK.to_owned();
    for e in events {
        out += &format!(
            "event: {}\r\ndata: {e}\r\n\r\n",
            e["type"].as_str().unwrap()
        );
    }
    out.into_bytes()
}
fn text(answer: &str) -> Vec<u8> {
    stream(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":answer}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ])
}
fn status(line: &str) -> Vec<u8> {
    format!("HTTP/1.1 {line}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"error\":{{\"message\":\"private detail dummy-test\"}}}}").into_bytes()
}

fn actor() -> waing_bots_wire::Actor {
    waing_bots_wire::Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    }
}
fn submit(op: &str, revision: u64, text: &str) -> Value {
    json!({"generation":1,"method":"submit","operation_id":op,"turn_id":format!("turn-{op}"),
        "expected_revision":revision,"major":1,"target":actor().bot,"payload":text})
}
/// A private host with one Anthropic runner.
struct Runner {
    _root: tempfile::TempDir,
    host: waing_bots_host::Host,
    supervisor: Supervisor,
    attempt: waing_bots_host::supervisor::Attempt,
    child: std::process::Child,
}
impl Runner {
    fn launch(client: Anthropic) -> Self {
        let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
        let host = waing_bots_host::open(root.path()).unwrap();
        let supervisor = Supervisor::anthropic(&host, client).unwrap();
        let (attempt, child) = supervisor.launch(&runner).unwrap();
        Self {
            _root: root,
            host,
            supervisor,
            attempt,
            child,
        }
    }
    /// Admit one turn and wait for its saved result.
    fn turn(&self, op: &str, revision: u64, text: &str) -> Value {
        self.supervisor
            .admit(&self.attempt, &actor(), &submit(op, revision, text))
            .unwrap();
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let _ = self.supervisor.reconcile(&self.attempt);
            if let Ok(Some(result)) = self.supervisor.settlement(&self.attempt, op) {
                // What the provider said may be in the result. The key never is.
                assert!(!result.contains("dummy-test"), "{result}");
                return serde_json::from_str(&result).unwrap();
            }
            assert!(Instant::now() < end, "{op} did not settle");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn last(trace: &Value) -> &Value {
    trace["transcript"].as_array().unwrap().last().unwrap()
}
fn header<'a>(seen: &'a Seen, name: &str) -> Vec<&'a str> {
    seen.head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(": "))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .collect()
}

// The interception probe. Every other test in this file relies on it.
#[test]
fn probe_runner_requests_reach_only_the_local_fake() {
    let fake = Fake::start(Box::new(|_, _| text("from the fake")));
    let port = fake.port;
    let runner = Runner::launch(fake.client());
    let trace = runner.turn("op1", 0, "hello");
    assert_eq!(trace["result"], "from the fake");
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let seen = &requests[0];
    assert!(seen.head.starts_with("POST /v1/messages HTTP/1.1\r\n"));
    assert_eq!(header(seen, "host"), [format!("127.0.0.1:{port}")]);
    assert_eq!(header(seen, "x-api-key"), ["dummy-test"]);
    assert_eq!(header(seen, "anthropic-version"), ["2023-06-01"]);
    assert!(header(seen, "authorization").is_empty());
    // The session is fenced to this loopback route. A production client, or the
    // fake on another port, cannot take it over.
    let attach =
        |client| Supervisor::anthropic(&runner.host, client)?.attach(&runner.attempt.session);
    assert!(attach(fake.client()).is_ok());
    assert!(attach(Anthropic::loopback(MODEL, port.wrapping_add(1).max(1)).unwrap()).is_err());
    assert!(attach(Anthropic::new(MODEL, "sk-ant-api-fixture").unwrap()).is_err());
}
#[test]
fn probe_runner_fails_closed_without_the_fake() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // The listener is gone, so nothing answers on this port.
    let runner = Runner::launch(Anthropic::loopback(MODEL, port).unwrap());
    let trace = runner.turn("op1", 0, "hello");
    assert_eq!(trace["result"], "");
    assert_eq!(last(&trace)["stop_reason"], "error");
    assert_eq!(
        last(&trace)["error_message"],
        "Anthropic connection failed; nothing was sent"
    );
}

/// RETRY.md through the real runner: a complete 429 or 529 is sent 1 + n times
/// for budget n, and everything else exactly once.
type Case = (&'static str, fn() -> Vec<u8>, bool);
#[test]
fn the_runner_spends_only_the_selected_budget() {
    let cases: [Case; 7] = [
        ("429", || status("429 Too Many Requests"), true),
        ("529", || status("529 Overloaded"), true),
        ("500", || status("500 Internal Server Error"), false),
        ("503", || status("503 Service Unavailable"), false),
        (
            "cut headers",
            || b"HTTP/1.1 429 Too Many Requests\r\n".to_vec(),
            false,
        ),
        ("dropped", Vec::new, false),
        (
            "cut stream",
            || text("partial")[..OK.len() + 120].to_vec(),
            false,
        ),
    ];
    for (label, reply, resent) in cases {
        for budget in 0..3u8 {
            let fake = Fake::start(Box::new(move |_, _| reply()));
            let runner = Runner::launch(fake.client().with_max_retries(budget));
            let trace = runner.turn("op1", 0, "hello");
            let expected = if resent { 1 + usize::from(budget) } else { 1 };
            assert_eq!(fake.requests().len(), expected, "{label} {budget}");
            assert_eq!(last(&trace)["stop_reason"], "error", "{label} {budget}");
            assert_eq!(trace["result"], "", "{label} {budget}");
            // The budget is not part of the session, so changing it keeps the session.
            let again = Supervisor::anthropic(&runner.host, fake.client())
                .unwrap()
                .attach(&runner.attempt.session);
            assert!(again.is_ok(), "{label} {budget}");
        }
    }
}
#[test]
fn an_overloaded_runner_reconnects_once() {
    let fake = Fake::start(Box::new(|n, _| match n {
        0 => status("529 Overloaded"),
        _ => text("back"),
    }));
    let runner = Runner::launch(fake.client());
    let trace = runner.turn("op1", 0, "hello");
    assert_eq!(trace["result"], "back");
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    // The reconnect sends the same request again, nothing else.
    assert_eq!(requests[0].body, requests[1].body);
}
#[test]
fn failed_turns_are_not_resent_and_the_next_turn_reconnects() {
    let overloaded = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded dummy-test"}});
    let mut events = text("partial");
    let cut = events.len() - 60;
    events.truncate(cut);
    for (label, first, error) in [
        ("cut stream", events, "Provider stream truncated"),
        (
            "overloaded event",
            [
                OK.as_bytes().to_vec(),
                format!("event: error\r\ndata: {overloaded}\r\n\r\n").into_bytes(),
            ]
            .concat(),
            "Provider response failed",
        ),
        (
            "server error",
            status("500 Internal Server Error"),
            // The provider's words, without the key it echoed.
            r#"500: {"error":{"message":"private detail [REDACTED]"}}"#,
        ),
        (
            "refused",
            status("401 Unauthorized"),
            r#"401: {"error":{"message":"private detail [REDACTED]"}}"#,
        ),
    ] {
        let fake = Fake::start(Box::new(move |n, _| match n {
            0 => first.clone(),
            _ => text("second"),
        }));
        let runner = Runner::launch(fake.client());
        let one = runner.turn("op1", 0, "hello");
        assert_eq!(last(&one)["error_message"], error, "{label}");
        assert_eq!(last(&one)["content"], json!([]), "{label}");
        assert_eq!(fake.requests().len(), 1, "{label}");
        let two = runner.turn("op2", 1, "again");
        assert_eq!(two["result"], "second", "{label}");
        assert_eq!(fake.requests().len(), 2, "{label}");
    }
}
/// The offline two-turn recall check used for OpenAI, against the Anthropic fake.
#[test]
fn a_second_runner_turn_recalls_the_first() {
    let marker = format!(
        "M-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let secret = marker.clone();
    let fake = Fake::start(Box::new(move |_, seen| {
        let messages = seen.body["messages"].as_array().unwrap();
        if messages.len() == 1 {
            text("Noted.")
        } else if seen.body.to_string().contains(&secret) {
            text(&format!("The code word is {secret}."))
        } else {
            text("I do not know.")
        }
    }));
    let runner = Runner::launch(fake.client().with_max_retries(0));
    let one = runner.turn("op1", 0, &format!("Remember the code word {marker}."));
    assert_eq!(one["result"], "Noted.");
    let second = "What was the code word?";
    assert!(!second.contains(&marker));
    let two = runner.turn("op2", 1, second);
    assert_eq!(two["result"], format!("The code word is {marker}."));
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    let roles: Vec<&str> = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
