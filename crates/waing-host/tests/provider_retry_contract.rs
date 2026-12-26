//! Counts requests at a local server. A failed request is sent again when its
//! error text holds a word of the reference's retry list (`session_types.py`
//! `_RETRYABLE_ERROR_MARKERS`, the engine's `RETRY`), and never after a
//! complete 400, 401 or 403 or a cut transfer.
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use waing_host::{openai::OpenAi, *};

/// Answers every request with the same bytes, then closes the connection.
struct Server {
    port: u16,
    seen: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    job: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new(reply: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, stop) = (Arc::<AtomicUsize>::default(), Arc::<AtomicBool>::default());
        let (count, ended, reply) = (seen.clone(), stop.clone(), reply.to_owned());
        let job = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if ended.load(SeqCst) {
                    break;
                }
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let (mut head, mut byte) = (vec![], [0]);
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap();
                socket
                    .read_exact(&mut vec![0; length.parse().unwrap()])
                    .unwrap();
                count.fetch_add(1, SeqCst);
                socket.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            port,
            seen,
            stop,
            job: Some(job),
        }
    }
    fn requests(mut self) -> usize {
        self.stop.store(true, SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        self.job.take().unwrap().join().unwrap();
        self.seen.load(SeqCst)
    }
}
fn session() -> Session {
    Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .local_session(SessionSpec::Create(SessionKey {
        id: SessionId::new("fixture").unwrap(),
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
fn saved(s: &Session) -> String {
    match s
        .automation_handle()
        .lookup(OperationId::new("one").unwrap())
        .unwrap()
    {
        OperationState::Terminal { result, .. } => result,
        state => panic!("{state:?}"),
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &serde_json::Value, _: &AtomicBool) -> r#loop::ToolResult {
        unreachable!()
    }
}
const ROUTES: [&str; 2] = ["openai", "profile"];
fn client(route: &str, port: u16) -> OpenAi {
    match route {
        "profile" => OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port),
        _ => OpenAi::loopback("gpt-5.4", port),
    }
    .unwrap()
}
/// The built-in turn and the public driver must agree.
/// `error` lists what the saved result must say.
fn check(reply: &str, expected: impl Fn(usize) -> usize, error: &[&str]) {
    check_routes(&ROUTES, reply, expected, error);
}
fn check_routes(routes: &[&str], reply: &str, expected: impl Fn(usize) -> usize, error: &[&str]) {
    for &route in routes {
        for budget in 0..3 {
            let server = Server::new(reply);
            let s = session();
            let client = client(route, server.port).with_max_retries(budget as u8);
            s.execute_openai(&client, prompt()).unwrap();
            let text = saved(&s);
            for part in error {
                assert!(text.contains(part), "{route} {budget}: {text}");
            }
            assert_eq!(server.requests(), expected(budget), "{route} {budget}");

            let server = Server::new(reply);
            let s = session();
            let client = self::client(route, server.port);
            let mut driver = runtime::Driver::new(&client, &NoTools);
            (driver.max_retries, driver.retry_delay_ms) = (budget, 0);
            s.run(&driver, prompt()).unwrap();
            assert_eq!(
                server.requests(),
                expected(budget),
                "{route} driver {budget}"
            );
        }
    }
}
fn status(code: &str) -> String {
    format!("HTTP/1.1 {code}\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprivate")
}

fn said(code: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn a_refusal_whose_text_holds_a_retry_word_uses_the_budget() {
    // The status number is part of the text, and 429, 500, 502, 503 and 504
    // are words of the list.
    for code in [
        "429 Too Many Requests",
        "500 Internal Server Error",
        "502 Bad Gateway",
        "503 Service Unavailable",
        "504 Gateway Timeout",
    ] {
        check(&status(code), |n| 1 + n, &[&code[..3], ": private"]);
    }
    // 529 is no word of the list; what Anthropic says with it is.
    check(
        &said("529 Overloaded", r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#),
        |n| 1 + n,
        &["529", "overloaded_error"],
    );
    // A refusal may have no body.
    check(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        |n| 1 + n,
        &["429 status code (no body)"],
    );
}
#[test]
fn a_refusal_without_a_retry_word_is_sent_once() {
    for code in ["404 Not Found", "520 Unknown", "529 Overloaded"] {
        check(&status(code), |_| 1, &[&code[..3], ": private"]);
    }
}
/// The one deliberate difference from the reference: these cannot change by
/// asking again, so no word in them asks again.
#[test]
fn a_refusal_that_cannot_change_is_sent_once_whatever_it_says() {
    for code in ["400 Bad Request", "401 Unauthorized", "403 Forbidden"] {
        check(
            &said(code, "overloaded, rate limit, 429, timeout"),
            |_| 1,
            &[&code[..3], "overloaded, rate limit"],
        );
    }
}
/// A refusal that did not arrive whole settles nothing and is worded as the
/// reference words the broken transfer; those words ask for no resend (A22).
#[test]
fn a_refusal_cut_off_partway_is_sent_once() {
    const NOTHING: &str = "Server disconnected without sending a response.";
    for (reply, text) in [
        ("", NOTHING),
        ("HTTP/1.1 429 Too Many Requests\r\n", NOTHING),
        ("HTTP/1.1 429 Too Many Requests\r\nContent-Length: 7\r\n", NOTHING),
        (
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 7\r\n\r\n",
            "complete message body (received 0 bytes, expected 7)",
        ),
        // The status is complete, but the body it promised is not.
        (
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 9\r\n\r\npri",
            "complete message body (received 3 bytes, expected 9)",
        ),
        (
            "HTTP/1.1 529 Overloaded\r\nTransfer-Encoding: chunked\r\n\r\n9\r\npri",
            "complete message body (incomplete chunked read)",
        ),
    ] {
        check(reply, |_| 1, &[text]);
    }
}
/// An accepted answer that fails is judged by its words like any other, as in
/// the reference: a stream that ends without its last event, or an error event
/// that names a temporary fault, is asked for again.
#[test]
fn an_accepted_request_that_fails_follows_its_words() {
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    check(ok, |n| 1 + n, &["tream ended"]);
    // An explicit error object is withheld by both decoders.
    check(&format!("{ok}data: {{\"error\":{{\"message\":\"429 rate limit, timeout\"}}}}\n\n"), |_| 1, &["error_message"]);
    // Chat ignores a partial frame and a frame without choices. It then
    // lacks finish_reason (sse_common.py:79, chat_stream.py:158,456).
    for body in [
        "data: {",
        "data: {\"type\":\"error\",\"message\":\"429 rate limit, timeout\"}\n\n",
    ] {
        let reply = format!("{ok}{body}");
        check_routes(&["openai"], &reply, |_| 1, &["error_message"]);
        check_routes(&["profile"], &reply, |n| 1 + n, &["Stream ended without finish_reason"]);
    }
}
/// The reference words an empty answer as a provider error, and asks again.
#[test]
fn a_finished_but_empty_answer_is_requested_again_within_the_budget() {
    let events = [
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
        r#"{"type":"message_stop"}"#,
    ]
    .map(|e| format!("data: {e}\n\n"))
    .concat();
    let server = Server::new(&format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}"
    ));
    let client = OpenAi::profile_loopback("anthropic", "claude-haiku-4-5", server.port).unwrap();
    let s = session();
    s.execute_openai(&client.with_max_retries(2), prompt())
        .unwrap();
    assert!(saved(&s).contains("Provider returned error: empty turn"));
    assert_eq!(server.requests(), 3);
}
#[test]
fn early_hints_and_trailers_do_not_change_the_outcome() {
    let event = r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"fine"}]}]}}"#;
    let event = format!("data: {event}\n\n");
    let answer = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X-Sum\r\nConnection: close\r\n\r\n{:x}\r\n{event}\r\n0\r\nX-Sum: 1\r\n\r\n",
        event.len()
    );
    let hints = "HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\n";
    for reply in [answer.clone(), format!("{hints}{answer}")] {
        let server = Server::new(&reply);
        let s = session();
        s.execute_openai(&client("openai", server.port), prompt())
            .unwrap();
        let text = saved(&s);
        assert!(text.contains(r#""result":"fine""#), "{text}");
        assert_eq!(server.requests(), 1);
    }
    // Only the final answer's own headers count.
    check(
        &format!("{hints}HTTP/1.1 429 Too Many Requests\r\n"),
        |_| 1,
        &["Server disconnected without sending a response."],
    );
}
#[test]
fn a_cancelled_request_is_never_sent() {
    for route in ROUTES {
        let server = Server::new(&status("429 Too Many Requests"));
        let client = client(route, server.port);
        let response = client.respond(&[], &AtomicBool::new(true), &mut |_| {});
        assert_eq!(response.message.fields["stop_reason"], "aborted");
        assert!(!response.message.fields.contains_key("retryable"));
        assert_eq!(server.requests(), 0);
    }
}
#[test]
fn the_budget_travels_to_the_runner_without_changing_the_session() {
    let usual = OpenAi::loopback("gpt-5.4", 8123).unwrap();
    for budget in [0, 1, 7] {
        let client = usual.clone().with_max_retries(budget);
        let mut frame = vec![];
        client.bootstrap(&mut frame).unwrap();
        let received = OpenAi::receive(&frame[..]).unwrap();
        assert_eq!(received.max_retries(), budget);
        assert_eq!(client.route(), usual.route());
        assert_eq!(client.binding(), usual.binding());
        assert!(OpenAi::receive(&frame[..frame.len() - 1]).is_err());
    }
    assert_eq!(usual.max_retries(), 1);
}

#[test]
fn a_cut_body_byte_count_is_not_a_retry_status() {
    for (status, received, stated) in [
        (429, 3, 500),
        (429, 429, 600),
        (200, 502, 1024),
        (503, 5, 15040),
    ] {
        let reply = format!(
            "HTTP/1.1 {status} Reply\r\nContent-Length: {stated}\r\n\r\n{}",
            "x".repeat(received)
        );
        let text = format!("received {received} bytes, expected {stated}");
        check(&reply, |_| 1, &[&text]);
    }
}

#[test]
fn a_complete_failure_with_timeout_words_uses_the_budget() {
    check(&said("408 Request Timeout", "timed out"), |n| 1 + n, &["timed out"]);
}

#[path = "retry_contract/openai_tool_cut.rs"]
mod openai_tool_cut;
