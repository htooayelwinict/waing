//! Offline only. Every exchange goes to a local fake through the loopback client,
//! which can reach nothing but 127.0.0.1 and carries only the fixed dummy key.
use super::*;
use crate::openai::client::Client;
use std::net::TcpListener;

/// A production-shaped key. Only constructors and frames see it; nothing sends it.
const KEY: &str = "Fixture-Key-0123456789";
/// The only key a loopback client sends.
const DUMMY: &str = "dummy-test";

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text})).unwrap()
}
fn client(listener: &TcpListener) -> Anthropic {
    let port = listener.local_addr().unwrap().port();
    Anthropic::loopback("claude-opus-5-5", port).unwrap()
}
fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}
/// A missing request must fail the test, not hang it.
fn accept(listener: &TcpListener) -> std::net::TcpStream {
    use std::time::{Duration, Instant};
    listener.set_nonblocking(true).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return socket;
            }
            Err(_) => assert!(Instant::now() < end, "no request arrived"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// Read one request, then answer with the given writes.
fn answer(listener: &TcpListener, replies: &[&[u8]]) -> (String, Value) {
    serve(accept(listener), replies)
}
fn serve(mut socket: std::net::TcpStream, replies: &[&[u8]]) -> (String, Value) {
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|l| {
            l.to_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .unwrap();
    let mut body = vec![0; length];
    socket.read_exact(&mut body).unwrap();
    for reply in replies {
        // The client may already have refused the response.
        let _ = socket.write_all(reply);
    }
    (head, serde_json::from_slice(&body).unwrap())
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
fn text_turn(parts: &[&str]) -> Vec<Value> {
    let mut out = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"ping"}),
    ];
    for p in parts {
        out.push(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":p}}),
        );
    }
    out.extend([
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    out
}
// The interception probe. Every other exchange in this file relies on it.
#[test]
fn probe_loopback_reaches_only_the_local_fake() {
    let listener = listen();
    let port = listener.local_addr().unwrap().port();
    let client = client(&listener);
    assert_eq!(client.url(), format!("http://127.0.0.1:{port}/v1/messages"));
    assert_eq!(
        client.route(),
        format!("rust-anthropic-v1/{port}/claude-opus-5-5")
    );
    let server = std::thread::spawn(move || {
        let (head, _) = answer(&listener, &[&stream(&text_turn(&["fake"]))]);
        head
    });
    let (message, _) = ask(&client);
    let head = server.join().unwrap();
    assert!(head.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{head}");
    assert!(
        head.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")),
        "{head}"
    );
    assert!(
        head.contains(&format!("\r\nx-api-key: {DUMMY}\r\n")),
        "{head}"
    );
    assert_eq!(message.text(), "fake");
}
#[test]
fn probe_a_stopped_fake_fails_closed() {
    // Nothing listens on this port any more.
    let client = client(&listen());
    let (message, seen) = ask(&client);
    assert_eq!(seen, "");
    assert_eq!(message.fields["stop_reason"], "error");
    assert_eq!(message.fields["retryable"], false);
    assert_eq!(
        message.fields["error_message"],
        "Anthropic connection failed; nothing was sent"
    );
}
#[test]
fn probe_the_dummy_key_can_never_reach_the_official_endpoint() {
    assert_eq!(
        Anthropic::new("claude-opus-5-5", DUMMY).err(),
        Some(Error::Invalid)
    );
    assert!(Anthropic::loopback("claude-opus-5-5", 0).is_err());
    let frame = |client: &Anthropic| {
        let mut out = vec![];
        client.bootstrap(&mut out).unwrap();
        out
    };
    let local = Anthropic::loopback("claude-opus-5-5", 8123).unwrap();
    let back = Anthropic::receive(&frame(&local)[..]).unwrap();
    assert_eq!((back.url(), back.route()), (local.url(), local.route()));
    // Swap the port or the key so the frame names the other kind of client.
    let live = Anthropic::new("claude-opus-5-5", KEY).unwrap();
    let mut forged = frame(&local);
    let at = forged.len() - 3;
    forged[at..at + 2].copy_from_slice(&[0, 0]);
    assert!(Anthropic::receive(&forged[..]).is_err());
    let mut forged = frame(&live);
    let at = forged.len() - 3;
    forged[at..at + 2].copy_from_slice(&8123u16.to_be_bytes());
    assert!(Anthropic::receive(&forged[..]).is_err());
}
fn ask(client: &Anthropic) -> (Message, String) {
    let mut seen = String::new();
    let r = client.respond(&[user("hello")], &AtomicBool::new(false), &mut |t| {
        seen.push_str(t)
    });
    (r.message, seen)
}

#[test]
fn streams_a_turn_with_native_headers() {
    let listener = listen();
    let client = client(&listener);
    let server = std::thread::spawn(move || {
        let reply = stream(&text_turn(&["hi ", "🌷"]));
        // Three-byte writes split records, UTF-8 and line endings.
        answer(&listener, &reply.chunks(3).collect::<Vec<_>>())
    });
    let (message, seen) = ask(&client);
    let (head, body) = server.join().unwrap();
    let lines: Vec<&str> = head.lines().collect();
    assert_eq!(lines[0], "POST /v1/messages HTTP/1.1");
    let header = |name: &str| -> Vec<&str> {
        lines[1..]
            .iter()
            .filter_map(|l| l.split_once(": "))
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
            .collect()
    };
    assert_eq!(header("x-api-key"), [DUMMY]);
    assert_eq!(header("anthropic-version"), ["2023-06-01"]);
    assert_eq!(header("content-type"), ["application/json"]);
    assert!(header("authorization").is_empty());
    let text = json!({"type":"text","text":"hello","cache_control":{"type":"ephemeral"}});
    assert_eq!(
        body,
        json!({"model":"claude-opus-5-5","stream":true,"max_tokens":128000,
            "messages":[{"role":"user","content":[text]}]})
    );
    assert_eq!((message.text().as_str(), seen.as_str()), ("hi 🌷", "hi 🌷"));
    assert_eq!(message.fields["stop_reason"], "stop");
    assert_eq!(message.fields["provider"], "anthropic");
    assert_eq!(message.fields["usage"]["input"], 7);
    assert_eq!(message.fields["usage"]["output"], 3);
}

// Outcomes and resends. The engine owns the only retry budget, so these run whole
// turns and count every request that arrives. Each failure carries a typed verdict.
fn session() -> crate::Session {
    let sdk = crate::Sdk::local(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    sdk.local_session(SessionSpec::Create(SessionKey {
        id: SessionId::new("turn").unwrap(),
        generation: 1,
    }))
    .unwrap()
}
fn prompt() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("one").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    }
}
fn trace(session: &crate::Session) -> Value {
    let state = session.automation_handle().lookup(prompt().operation);
    let OperationState::Terminal { result, .. } = state.unwrap() else {
        panic!("turn did not settle")
    };
    // What the provider said may be in the record. The key never is.
    assert!(!result.contains(DUMMY));
    serde_json::from_str(&result).unwrap()
}
/// The public driver with this retry budget, or execute_anthropic with the client's own.
fn turn(client: &Anthropic, driver_budget: Option<u8>) -> Value {
    let session = session();
    match driver_budget {
        None => session.execute_anthropic(client, prompt()),
        Some(retries) => {
            let mut driver = runtime::Driver::new(client, &NoTools);
            driver.max_retries = retries.into();
            driver.retry_delay_ms = 0;
            session.run(&driver, prompt())
        }
    }
    .unwrap();
    let all = trace(&session);
    all["transcript"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone()
}
/// Serve the replies in order, repeating the last, until the work ends. Returns the
/// number of requests received.
fn served<T>(replies: Vec<Vec<u8>>, work: impl FnOnce(&Anthropic) -> T) -> (T, usize) {
    let listener = listen();
    let client = client(&listener);
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let server = std::thread::spawn(move || {
        let mut count = 0;
        loop {
            let finished = done.load(Ordering::SeqCst);
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                        .unwrap();
                    serve(socket, &[&replies[count.min(replies.len() - 1)]]);
                    count += 1;
                }
                // Checked before accept, so a late request is still counted.
                Err(_) if finished => return count,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
    });
    let out = work(&client);
    stop.store(true, Ordering::SeqCst);
    (out, server.join().unwrap())
}
fn exchange(reply: Vec<u8>) -> Value {
    let (message, requests) = served(vec![reply], |c| turn(c, None));
    assert_eq!(requests, 1);
    message
}
fn refusal(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nLocation: /elsewhere\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {{\"type\":\"error\",\"error\":{{\"message\":\"private detail {DUMMY}\"}}}}\n\n")
        .into_bytes()
}
#[test]
fn completes_a_session_turn() {
    let message = exchange(stream(&text_turn(&["done"])));
    assert_eq!(message["content"][0]["text"], "done");
    assert_eq!(message["stop_reason"], "stop");
}
/// What the provider says in `refusal`, as it leaves: the key it echoed is masked.
const SAID: &str = r#"data: {"type":"error","error":{"message":"private detail [REDACTED]"}}"#;
#[test]
fn refused_requests_say_what_the_provider_said_without_the_key() {
    for status in [
        "302 Found",
        "400 Bad Request",
        "401 Unauthorized",
        "413 Too Large",
    ] {
        let message = exchange(refusal(status));
        assert_eq!(message["stop_reason"], "error");
        let code = &status[..3];
        assert_eq!(message["error_message"], format!("{code}: {SAID}"));
    }
}
#[test]
fn refused_bodies_never_reach_observers() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let listener = listen();
    let client = client(&listener).on_text(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let mut reply = stream(&text_turn(&["private detail"]));
    reply.splice(9..15, *b"403 No");
    let server = std::thread::spawn(move || answer(&listener, &[&reply]));
    let (message, seen) = ask(&client);
    server.join().unwrap();
    assert_eq!((seen.as_str(), calls.load(Ordering::SeqCst)), ("", 0));
    // The refusal is reported as an error. It is never delivered as an answer.
    let text = message.fields["error_message"].as_str().unwrap();
    assert!(text.starts_with("403: ") && text.contains("private detail"), "{text}");
}
/// Complete answers that Anthropic gives before doing any work.
fn definite_refusals() -> Vec<Vec<u8>> {
    vec![
        refusal("429 Too Many Requests"),
        refusal("529 Overloaded"),
        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n".to_vec(),
    ]
}
fn uncertain_outcomes() -> Vec<Vec<u8>> {
    let full = text_turn(&["partial"]);
    // The engine would resend this decoder error on its wording alone.
    let mut lost = full.clone();
    lost.insert(5, json!({"type":"content_block_stop","index":4}));
    let mut out: Vec<Vec<u8>> = [
        "500 Internal Server Error",
        "502 Bad Gateway",
        "503 Service Unavailable",
        "504 Gateway Timeout",
        "520 Unknown",
    ]
    .map(refusal)
    .to_vec();
    out.extend([
        // Nothing back, then answers cut short at each stage.
        vec![],
        b"HTTP/1.1 429 Too Many Requests\r\n".to_vec(),
        b"HTTP/1.1 529 Overloaded\r\nRetry-Aft".to_vec(),
        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 9\r\n\r\n".to_vec(),
        // A complete status whose promised body is cut off (A22).
        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 9\r\n\r\npri".to_vec(),
        b"HTTP/1.1 529 Overloaded\r\nTransfer-Encoding: chunked\r\n\r\n9\r\npri".to_vec(),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\ndata: {".to_vec(),
        stream(&full[..4]),
        // Accepted, then failed, empty or damaged.
        stream(&[
            json!({"type":"error","error":{"type":"overloaded_error","message":"overloaded 529 private detail"}}),
        ]),
        stream(&[
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ]),
        stream(&lost),
    ]);
    out
}
#[test]
fn one_call_sends_one_request() {
    for reply in [definite_refusals(), uncertain_outcomes()].concat() {
        let (message, requests) = served(vec![reply.clone()], |c| ask(c).0);
        let label = String::from_utf8_lossy(&reply);
        assert_eq!(requests, 1, "{label}");
        assert_eq!(message.fields["stop_reason"], "error", "{label}");
        let refused = definite_refusals().contains(&reply);
        assert_eq!(message.fields["retryable"], refused, "{label}");
    }
}
#[test]
fn only_definite_refusals_spend_the_engine_budget() {
    for (replies, resent) in [(definite_refusals(), true), (uncertain_outcomes(), false)] {
        for reply in replies {
            let runs = [0, 1, 2].into_iter().flat_map(|n| [(n, true), (n, false)]);
            for (retries, public) in runs {
                let (message, requests) = served(vec![reply.clone()], |c| {
                    let c = c.clone().with_max_retries(retries);
                    turn(&c, public.then_some(retries))
                });
                let label = format!("{retries} {public} {}", String::from_utf8_lossy(&reply));
                let expected = if resent { 1 + usize::from(retries) } else { 1 };
                assert_eq!(requests, expected, "{label}");
                assert_eq!(message["stop_reason"], "error", "{label}");
                assert_eq!(message["content"], json!([]), "{label}");
            }
        }
    }
}
#[test]
fn a_refused_turn_recovers_within_the_budget() {
    // The default budget is one retry.
    for reply in definite_refusals() {
        let replies = vec![reply, stream(&text_turn(&["done"]))];
        let (message, requests) = served(replies, |c| turn(c, None));
        assert_eq!(message["content"][0]["text"], "done");
        assert_eq!(requests, 2);
    }
}
#[test]
fn error_text_is_masked_where_the_message_leaves() {
    // A key that is a word of the fixed text shows the mask at the exit itself:
    // without it this text would read "403 status code (no body)".
    let reply = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec();
    let (message, requests) = served(vec![reply], |client| {
        let mut client = client.clone();
        client.key = "status".into();
        ask(&client).0
    });
    assert_eq!(message.fields["error_message"], "403 [REDACTED] code (no body)");
    assert_eq!(requests, 1);
}
#[test]
fn failures_say_what_is_known() {
    for (reply, expected) in [
        (refusal("429 Too Many Requests"), format!("429: {SAID}")),
        (refusal("500 Error"), format!("500: {SAID}")),
        (vec![], "Anthropic transfer interrupted; outcome unknown".into()),
    ] {
        let (message, _) = served(vec![reply], |c| ask(c).0);
        assert_eq!(message.fields["error_message"], expected);
    }
}
#[test]
fn cancelling_the_retry_wait_sends_nothing_more() {
    let reply = definite_refusals().remove(0);
    let ((session, waited), requests) = served(vec![reply], |client| {
        let session = session();
        let (tell, waiting) = std::sync::mpsc::channel();
        let tell = std::sync::Mutex::new(tell);
        let observe = move |e: &r#loop::LoopEvent| {
            if e.kind == "auto_retry_start" {
                let _ = tell.lock().unwrap().send(());
            }
        };
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            let handle = session.automation_handle();
            scope.spawn(move || {
                if waiting
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok()
                {
                    handle.cancel(prompt().operation).unwrap();
                }
            });
            let mut driver = runtime::Driver::new(client, &NoTools);
            driver.max_retries = 2;
            driver.retry_delay_ms = 8000;
            driver.on_event = Some(&observe);
            session.run(&driver, prompt()).unwrap();
        });
        let waited = start.elapsed();
        (session, waited)
    });
    assert_eq!(requests, 1);
    assert!(waited < std::time::Duration::from_secs(4), "{waited:?}");
    assert_eq!(trace(&session)["cancelled"], true);
}
#[test]
fn cancelled_turns_never_connect() {
    let (response, requests) = served(vec![stream(&text_turn(&["late"]))], |c| {
        c.respond(&[user("hello")], &AtomicBool::new(true), &mut |_| panic!())
    });
    assert_eq!(response.message.fields["stop_reason"], "aborted");
    assert_eq!(requests, 0);
}
#[test]
fn cancellation_stops_a_silent_stream() {
    use std::time::{Duration, Instant};
    let listener = listen();
    let client = client(&listener);
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut socket = accept(&listener);
        let mut buf = [0; 4096];
        let _ = socket.read(&mut buf).unwrap();
        socket
            .write_all(&stream(&text_turn(&["first"])[..4]))
            .unwrap();
        // Hold the stream open. Only cancellation can end this request early.
        let _ = finished.recv_timeout(Duration::from_secs(30));
    });
    let flag = AtomicBool::new(false);
    let abort = &flag;
    let (shown, first) = std::sync::mpsc::channel();
    let (response, elapsed) = std::thread::scope(|scope| {
        let cancel = scope.spawn(move || {
            first.recv_timeout(Duration::from_secs(5)).unwrap();
            // Long after the last byte, so no data callback can notice the flag.
            std::thread::sleep(Duration::from_millis(500));
            abort.store(true, Ordering::SeqCst);
            Instant::now()
        });
        let r = client.respond(&[user("hello")], abort, &mut |t| {
            let _ = shown.send(t.to_owned());
        });
        let returned = Instant::now();
        (r, returned - cancel.join().unwrap())
    });
    let _ = finish.send(());
    server.join().unwrap();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(response.message.fields["stop_reason"], "aborted");
    assert_eq!(response.message.fields["content"], json!([]));
}
#[test]
fn cancellation_stops_inside_one_network_chunk() {
    let listener = listen();
    let client = client(&listener);
    let server =
        std::thread::spawn(move || answer(&listener, &[&stream(&text_turn(&["one", "two"]))]));
    let abort = AtomicBool::new(false);
    let mut seen = vec![];
    let r = client.respond(&[user("hello")], &abort, &mut |t| {
        seen.push(t.to_owned());
        abort.store(true, Ordering::SeqCst);
    });
    server.join().unwrap();
    assert_eq!(seen, ["one"]);
    assert_eq!(r.message.fields["stop_reason"], "aborted");
}

#[test]
fn echoed_key_is_withheld_at_every_split() {
    for split in [1, 5, DUMMY.len() - 1, DUMMY.len()] {
        let listener = listen();
        let shared = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = shared.clone();
        let client = client(&listener).on_text(move |t| sink.lock().unwrap().push_str(t));
        let reply = stream(&text_turn(&[
            "safe ",
            &DUMMY[..split],
            &DUMMY[split..],
            " after",
        ]));
        let server = std::thread::spawn(move || answer(&listener, &[&reply]));
        let (message, seen) = ask(&client);
        server.join().unwrap();
        assert_eq!(seen, "safe ", "{split}");
        assert_eq!(*shared.lock().unwrap(), "safe ", "{split}");
        assert_eq!(
            message.fields["error_message"],
            "Anthropic response withheld"
        );
        assert_eq!(message.fields["content"], json!([]));
    }
}
#[test]
fn text_resembling_the_key_is_delivered() {
    let listener = listen();
    let client = client(&listener);
    let reply = stream(&text_turn(&["雪 dummy", "-other dum", "my-tes"]));
    let server = std::thread::spawn(move || answer(&listener, &[&reply]));
    let (message, seen) = ask(&client);
    server.join().unwrap();
    assert_eq!(seen, "雪 dummy-other dummy-tes");
    assert_eq!(message.text(), seen);
}
#[test]
fn key_outside_visible_text_is_withheld() {
    let mut events = text_turn(&["ok"]);
    events.splice(
        1..1,
        [
            json!({"type":"content_block_start","index":9,"content_block":{"type":"thinking","thinking":DUMMY}}),
            json!({"type":"content_block_stop","index":9}),
        ],
    );
    let message = exchange(stream(&events));
    assert_eq!(message["error_message"], "Anthropic response withheld");
}
#[test]
fn interleaved_blocks_cannot_rebuild_the_key() {
    let (front, back) = DUMMY.split_at(6);
    let start = |index, text| json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":text}});
    let reply = stream(&[
        start(0, ""),
        start(1, back),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":front}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]);
    let (message, _) = served(vec![reply], |c| ask(c).0);
    assert_eq!(message.text(), "");
    assert_eq!(
        message.fields["error_message"],
        "Anthropic text arrived out of order"
    );
}
#[test]
fn a_panicking_observer_fails_the_turn() {
    // Shown at once, and held back until the turn is checked.
    for text in ["hi", "dummy"] {
        let reply = stream(&text_turn(&[text]));
        let (message, _) = served(vec![reply], |c| {
            ask(&c.clone().on_text(|_| panic!("expected by this test"))).0
        });
        assert_eq!(message.fields["content"], json!([]));
        assert_eq!(
            message.fields["error_message"],
            "Anthropic text observer failed"
        );
    }
}
#[test]
fn oversized_streams_stop() {
    let listener = listen();
    let client = client(&listener);
    let server = std::thread::spawn(move || {
        let line = vec![b'x'; 1 << 20];
        let mut replies = vec![OK.as_bytes()];
        replies.extend(std::iter::repeat_n(line.as_slice(), 20));
        answer(&listener, &replies);
    });
    let (message, _) = ask(&client);
    server.join().unwrap();
    assert_eq!(message.fields["error_message"], "Response too large");
}
fn tool_turn() -> Vec<u8> {
    stream(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"message_stop"}),
    ])
}
#[test]
fn undeclared_tool_calls_are_refused() {
    let message = exchange(tool_turn());
    assert_eq!(message["stop_reason"], "error");
    assert_eq!(message["content"], json!([]));
    assert_eq!(
        message["error_message"],
        "Anthropic returned an undeclared tool call"
    );
}
#[test]
fn declared_tools_are_sent_and_decoded() {
    let listener = listen();
    let client = client(&listener).with_tools(vec![
        json!({"name":"read","description":"Read","parameters":{"type":"object"}}),
    ]);
    let server = std::thread::spawn(move || answer(&listener, &[&tool_turn()]).1);
    let (message, _) = ask(&client);
    assert_eq!(server.join().unwrap()["tools"][0]["name"], "read");
    assert_eq!(message.fields["stop_reason"], "toolUse");
    assert_eq!(
        message.fields["content"][0]["arguments"],
        json!({"path":"a"})
    );
}

#[test]
fn untrusted_certificate_stops_before_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let quiet = std::process::Stdio::null;
    let made = std::process::Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .args(["-subj", "/CN=localhost", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .stderr(quiet())
        .status()
        .unwrap();
    assert!(made.success());
    let port = listen().local_addr().unwrap().port();
    let mut server = std::process::Command::new("openssl")
        .args(["s_server", "-quiet", "-accept", &port.to_string(), "-cert"])
        .arg(&cert)
        .arg("-key")
        .arg(&key)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(quiet())
        .spawn()
        .unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(std::time::Instant::now() < end, "TLS server did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // A client that trusts this certificate is heard, so silence below means refusal.
    let mut control = std::process::Command::new("openssl")
        .args(["s_client", "-connect", &format!("localhost:{port}")])
        .arg("-CAfile")
        .arg(&cert)
        .arg("-verify_return_error")
        .stdin(std::process::Stdio::piped())
        .stdout(quiet())
        .stderr(quiet())
        .spawn()
        .unwrap();
    control
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"control\n")
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(control.stdin.take());
    control.wait().unwrap();
    let mut client = Anthropic::new("claude-opus-5-5", KEY).unwrap();
    client.endpoint = Some(format!("https://localhost:{port}/v1/messages"));
    let (message, _) = ask(&client);
    assert!(server.try_wait().unwrap().is_none(), "TLS server died");
    server.kill().unwrap();
    // s_server prints every decrypted byte it receives.
    let received = server.wait_with_output().unwrap().stdout;
    assert_eq!(String::from_utf8_lossy(&received), "control\n");
    assert_eq!(
        message.fields["error_message"],
        "Anthropic connection failed; nothing was sent"
    );
}
#[test]
fn production_client_has_only_the_official_endpoint() {
    let client = Anthropic::new("claude-opus-5-5", KEY).unwrap();
    assert_eq!(client.url(), "https://api.anthropic.com/v1/messages");
    assert_eq!(client.route(), "rust-anthropic-v1/0/claude-opus-5-5");
    assert!(!client.route().contains(KEY));
}
#[test]
fn invalid_models_and_keys_are_refused() {
    for model in ["", "a b", "../x", "a/b", "a\r\nx", "@anthropic/claude"] {
        assert!(Anthropic::new(model, KEY).is_err(), "{model:?}");
    }
    for key in ["", "a b", "a\r\nX-Other: 1", "kéy"] {
        assert!(Anthropic::new("claude-opus-5-5", key).is_err(), "{key:?}");
    }
    // A subscription token is not an API key.
    let oauth = Anthropic::new("claude-opus-5-5", "sk-ant-oat01-fixture");
    assert_eq!(oauth.err(), Some(Error::Unsupported));
}
#[test]
fn credentials_come_from_the_anthropic_entry_only() {
    let home = tempfile::tempdir().unwrap();
    let store = crate::credentials::Store::new(home.path());
    let key = |model, runtime, env| {
        Anthropic::from_credentials(model, home.path(), runtime, env).map(|c| c.key.to_string())
    };
    assert_eq!(key("claude-opus-5-5", None, None), Err(Error::Unavailable));
    store.set_key("openai", "other-provider").unwrap();
    assert_eq!(key("claude-opus-5-5", None, None), Err(Error::Unavailable));
    assert_eq!(
        key("claude-opus-5-5", None, Some("from-env")).unwrap(),
        "from-env"
    );
    store.set_key("anthropic", "from-store").unwrap();
    assert_eq!(
        key("anthropic/claude-opus-5-5", None, Some("from-env")).unwrap(),
        "from-store"
    );
    assert_eq!(
        key("claude-opus-5-5", Some("explicit"), None).unwrap(),
        "explicit"
    );
    assert_eq!(
        key("openai/claude-opus-5-5", None, None),
        Err(Error::Invalid)
    );
}
#[test]
fn stored_oauth_login_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let store = crate::credentials::Store::new(home.path());
    store.set_key("anthropic", "placeholder").unwrap();
    // Rewrite the stored record the way a subscription login saves it.
    let file = home.path().join(".waing/agent/auth.json");
    let mut data: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    data["anthropic"] = json!({"type":"oauth","access":"fixture","refresh":"fixture","expires":9_999_999_999_999u64});
    std::fs::write(&file, data.to_string()).unwrap();
    let found = Anthropic::from_credentials("claude-opus-5-5", home.path(), None, None);
    assert_eq!(found.err(), Some(Error::Unsupported));
}
#[test]
fn bootstrap_frames_never_cross_client_types() {
    let budget = |frame: &[u8]| Anthropic::receive(frame).unwrap().max_retries;
    for n in [0, 1, 2, 255] {
        let mut frame = vec![];
        let client = Anthropic::new("claude-opus-5-5", KEY).unwrap();
        client.with_max_retries(n).bootstrap(&mut frame).unwrap();
        assert_eq!((frame.last(), budget(&frame)), (Some(&n), n));
        frame.pop();
        assert!(Anthropic::receive(&frame[..]).is_err());
    }
    let live = Client::from(Anthropic::new("claude-opus-5-5", KEY).unwrap());
    let mut frame = vec![];
    live.bootstrap(&mut frame).unwrap();
    let back = Client::receive("--anthropic", &frame[..]).unwrap().unwrap();
    assert_eq!((back.route(), back.flag()), (live.route(), "--anthropic"));
    assert!(Client::receive("--openai", &frame[..]).is_err());
    assert!(Client::receive("--other", &frame[..]).unwrap().is_none());
    for other in [
        OpenAi::new("gpt-5.4", "dummy-test").unwrap(),
        OpenAi::loopback("gpt-5.4", 8123).unwrap(),
        OpenAi::profile_loopback("anthropic", "claude-opus-5-5", 8123).unwrap(),
    ] {
        let other = Client::from(other);
        let mut frame = vec![];
        other.bootstrap(&mut frame).unwrap();
        assert!(Client::receive("--anthropic", &frame[..]).is_err());
        let back = Client::receive("--openai", &frame[..]).unwrap().unwrap();
        assert_eq!(back.route(), other.route());
        assert_ne!(other.identity("s"), live.identity("s"));
    }
    let local = Client::from(Anthropic::loopback("claude-opus-5-5", 8123).unwrap());
    assert_eq!(
        local.identity("s"),
        json!(["s", "anthropic", ["claude-opus-5-5", 8123]])
    );
    assert_eq!(
        live.identity("s"),
        json!(["s", "anthropic", ["claude-opus-5-5", null]])
    );
    // Sessions created before this type existed must still open.
    let old = OpenAi::new("gpt-5.4", "dummy-test").unwrap();
    assert_eq!(
        Client::from(old).identity("s"),
        json!(["s", "openai", ["gpt-5.4", null]])
    );
}

// Parity with the Python reference. fixtures/capture.py records, offline, the body
// the reference sends for each history and what it makes of each server answer.
fn parity_cases() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/parity.json")).unwrap()
}
fn wire(attempt: &Value) -> Vec<u8> {
    if let Some(events) = attempt["events"].as_array() {
        return stream(events);
    }
    if attempt["dropped"] == true {
        return vec![];
    }
    let status = attempt["status"].as_u64().unwrap();
    let body = attempt["body"].as_str().unwrap();
    format!("HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}").into_bytes()
}
fn parity_client(case: &Value, port: u16) -> Anthropic {
    let client = Anthropic::loopback(case["model"].as_str().unwrap(), port).unwrap();
    match case["tools"].as_array().unwrap().as_slice() {
        [] => client,
        tools => client.with_tools(tools.to_vec()),
    }
}
/// Where native intentionally differs from the reference (RETRY.md): it resends
/// only a complete 429 or 529, never shows a refusal body, and a failed turn keeps
/// no partial content.
fn native_resends(attempt: &Value) -> bool {
    matches!(attempt["status"].as_u64(), Some(429 | 529))
}
#[test]
fn requests_and_answers_match_the_python_reference() {
    let mut failed = vec![];
    for case in parity_cases() {
        let name = case["name"].as_str().unwrap();
        let history: Vec<Message> = serde_json::from_value(case["messages"].clone()).unwrap();
        for (n, attempt) in case["attempts"].as_array().unwrap().iter().enumerate() {
            let listener = listen();
            let client = parity_client(&case, listener.local_addr().unwrap().port());
            let reply = wire(attempt);
            let limit = Target::new(PROTOCOL, "anthropic", &client.model)
                .output_limit(&history, &client.tools);
            let server = std::thread::spawn(move || answer(&listener, &[&reply]).1);
            let mut shown = String::new();
            let response = client.respond(&history, &AtomicBool::new(false), &mut |t| {
                shown.push_str(t)
            });
            let mut body = server.join().unwrap();
            let (text, got) = (response.message.text(), response.message.fields);
            let want = &attempt["reference"];
            let mut check = |what: &str, got: &Value, want: &Value| {
                if got != want {
                    failed.push(format!("{name}[{n}] {what}\n   got {got}\n  want {want}"));
                }
            };
            // Anthropic requires a limit. The fixture leaves generation options
            // out, so only that it is the one the target computes.
            assert_eq!(
                body.as_object_mut().unwrap().remove("max_tokens"),
                Some(json!(limit))
            );
            check("request", &body, &case["request"]);
            check("stop_reason", &got["stop_reason"], &want["stop_reason"]);
            if want["stop_reason"] == "error" {
                check("content", &got["content"], &json!([]));
                check(
                    "retryable",
                    &got["retryable"],
                    &json!(native_resends(attempt)),
                );
                // The reference also resends 500 and broken streams. Native does not.
                if want["retried"] != native_resends(attempt) {
                    assert!(
                        matches!(name, "truncated" | "overloaded-mid-stream" | "server-error"),
                        "{name}: unexpected retry difference"
                    );
                }
                continue;
            }
            check("content", &got["content"], &want["content"]);
            let mut usage = got["usage"].clone();
            usage.as_object_mut().unwrap().retain(|_, v| v != 0);
            check("usage", &usage, &want["usage"]);
            check("shown", &json!(shown), &json!(text));
        }
    }
    assert!(
        failed.is_empty(),
        "{} differ\n{}",
        failed.len(),
        failed.join("\n")
    );
}
/// The refused attempt and its reconnect, as one engine turn with the default budget.
#[test]
fn a_reconnect_after_a_refusal_matches_the_reference() {
    for case in parity_cases() {
        let attempts = case["attempts"].as_array().unwrap();
        if attempts.len() < 2 {
            continue;
        }
        let replies = attempts.iter().map(wire).collect();
        let (message, requests) = served(replies, |c| turn(c, None));
        let name = &case["name"];
        assert_eq!(requests, attempts.len(), "{name}");
        let want = &attempts.last().unwrap()["reference"];
        assert_eq!(message["content"], want["content"], "{name}");
        assert_eq!(message["stop_reason"], want["stop_reason"], "{name}");
    }
}

/// The offline two-turn recall check: the second prompt lacks the marker, so the
/// answer can contain it only if the first turn reached the second request.
#[test]
fn a_second_turn_recalls_the_first() {
    let marker = format!(
        "M-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let listener = listen();
    let client = client(&listener).with_max_retries(0);
    let secret = marker.clone();
    let server = std::thread::spawn(move || {
        let mut bodies = vec![];
        for _ in 0..2 {
            let mut socket = accept(&listener);
            let (_, body) = serve_with(&mut socket, |body| {
                let answer = if body.to_string().contains(&secret) && bodies_len(body) > 1 {
                    format!("The code word is {secret}.")
                } else if bodies_len(body) == 1 {
                    "Noted.".into()
                } else {
                    "I do not know.".into()
                };
                stream(&text_turn(&[&answer]))
            });
            bodies.push(body);
        }
        bodies
    });
    let session = session();
    let ask = |op: &str, text: &str| {
        let request = TurnRequest {
            operation: OperationId::new(op).unwrap(),
            turn: Turn::Prompt {
                text: text.into(),
                images: vec![],
            },
        };
        session.execute_anthropic(&client, request).unwrap();
        let OperationState::Terminal { result, .. } = session
            .automation_handle()
            .lookup(OperationId::new(op).unwrap())
            .unwrap()
        else {
            panic!("{op} did not settle")
        };
        serde_json::from_str::<Value>(&result).unwrap()["result"].clone()
    };
    let second = "What was the code word?";
    assert_eq!(
        ask("one", &format!("Remember the code word {marker}.")),
        "Noted."
    );
    assert!(!second.contains(&marker));
    let answer = ask("two", second);
    let bodies = server.join().unwrap();
    assert_eq!(answer, format!("The code word is {marker}."));
    assert_eq!(bodies.len(), 2);
    let roles: Vec<&str> = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(bodies[1]["messages"][1]["content"][0]["text"], "Noted.");
}
fn bodies_len(body: &Value) -> usize {
    body["messages"].as_array().map_or(0, Vec::len)
}
/// Read one request, then answer with what the reply function makes of its body.
fn serve_with(
    socket: &mut std::net::TcpStream,
    reply: impl FnOnce(&Value) -> Vec<u8>,
) -> (String, Value) {
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|l| {
            l.to_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .unwrap();
    let mut body = vec![0; length];
    socket.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let _ = socket.write_all(&reply(&body));
    (head, body)
}

/// A local driver that runs one declared tool: the definition goes out, the call
/// comes back, and the next request carries its result.
#[test]
fn a_declared_tool_runs_and_its_result_is_sent() {
    struct Read;
    impl runtime::Tools for Read {
        fn authorize(&self, call: &Value) -> Result<(), String> {
            (call["name"] == "read")
                .then_some(())
                .ok_or_else(|| "unknown tool".into())
        }
        fn execute(&self, call: &Value, _: &AtomicBool) -> ToolResult {
            assert_eq!(call["arguments"], json!({"path":"a"}));
            ToolResult::Success {
                text: "buy milk".into(),
                terminate: false,
            }
        }
    }
    let listener = listen();
    let client = client(&listener).with_tools(vec![
        json!({"name":"read","description":"Read","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}),
    ]);
    let server = std::thread::spawn(move || {
        let first = answer(&listener, &[&tool_turn()]).1;
        let second = answer(&listener, &[&stream(&text_turn(&["You need milk."]))]).1;
        (first, second)
    });
    let session = session();
    let mut driver = runtime::Driver::new(&client, &Read);
    driver.max_retries = 0;
    session.run(&driver, prompt()).unwrap();
    let (first, second) = server.join().unwrap();
    let all = trace(&session);
    assert_eq!(all["result"], "You need milk.");
    assert_eq!(first["tools"][0]["name"], "read");
    assert_eq!(second["tools"][0]["name"], "read");
    let messages = second["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "t1");
    let result = &messages[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "t1");
    assert!(result.to_string().contains("buy milk"), "{result}");
}

/// Long answers keep streaming. Only a stream that stops sending is cut off.
fn paced(stall: c_long, events: Vec<Value>, pause: std::time::Duration) -> (Message, usize) {
    let listener = listen();
    let mut client = client(&listener);
    client.stall = Some(stall);
    // Only the stall limit is shorter than this stream.
    client.total = Some(30);
    let server = std::thread::spawn(move || {
        let mut socket = accept(&listener);
        serve_with(&mut socket, |_| OK.as_bytes().to_vec());
        let mut sent = 0;
        for e in events {
            let record = format!(
                "event: {}\r\ndata: {e}\r\n\r\n",
                e["type"].as_str().unwrap()
            );
            if socket.write_all(record.as_bytes()).is_err() {
                break;
            }
            sent += 1;
            std::thread::sleep(pause);
        }
        sent
    });
    let (message, _) = ask(&client);
    (message, server.join().unwrap())
}
#[test]
fn a_healthy_stream_longer_than_the_limit_completes() {
    let pieces = ["one ", "two ", "three ", "four ", "five ", "six"];
    let start = std::time::Instant::now();
    let events = text_turn(&pieces);
    let count = events.len();
    let (message, sent) = paced(1, events, std::time::Duration::from_millis(300));
    assert_eq!(sent, count);
    assert!(start.elapsed() > std::time::Duration::from_secs(2));
    assert_eq!(
        message.fields["stop_reason"], "stop",
        "{:?}",
        message.fields
    );
    assert_eq!(message.text(), pieces.concat());
}
#[test]
fn a_stalled_stream_stops_as_unknown() {
    use std::time::{Duration, Instant};
    let listener = listen();
    let mut client = client(&listener);
    client.stall = Some(1);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut socket = accept(&listener);
        serve_with(&mut socket, |_| stream(&text_turn(&["first"])[..4]));
        // Silent until the client gives up, or the test does.
        let _ = held.recv_timeout(Duration::from_secs(30));
    });
    let start = Instant::now();
    let (message, seen) = ask(&client);
    let waited = start.elapsed();
    let _ = release.send(());
    server.join().unwrap();
    // curl judges speed over its last few seconds, so a stall ends a little late.
    assert!(waited < Duration::from_secs(15), "{waited:?}");
    assert_eq!(seen, "first");
    assert_eq!(
        message.fields["error_message"],
        "Anthropic transfer interrupted; outcome unknown"
    );
    assert_eq!(message.fields["retryable"], false);
    assert_eq!(message.fields["content"], json!([]));
}
#[test]
fn a_stream_that_never_finishes_stops_at_the_total_limit() {
    use std::time::{Duration, Instant};
    let listener = listen();
    let mut client = client(&listener);
    client.total = Some(2);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut socket = accept(&listener);
        serve_with(&mut socket, |_| stream(&text_turn(&["first"])[..2]));
        // Pings keep the connection busy, but the answer never ends. The fake
        // gives up after 15 s, so a missing limit fails instead of hanging.
        for _ in 0..75 {
            if held.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
            let ping = b"event: ping\r\ndata: {\"type\":\"ping\"}\r\n\r\n";
            if socket.write_all(ping).is_err() {
                break;
            }
        }
    });
    let start = Instant::now();
    let (message, _) = ask(&client);
    let waited = start.elapsed();
    let _ = release.send(());
    server.join().unwrap();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    assert_eq!(
        message.fields["error_message"],
        "Anthropic transfer interrupted; outcome unknown"
    );
    assert_eq!(message.fields["retryable"], false);
}
