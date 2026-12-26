//! Whether a failed request is sent again is decided by words in its error
//! text, as in the Python reference (`session_turns.py` `_is_retryable_error`,
//! `session_types.py` `_RETRYABLE_ERROR_MARKERS`). So a client says nothing
//! about it, and words a failed transfer as the reference does (the text of the
//! httpx exception, `lazy_stream.py` `_push_error`; a stream without its last
//! event, `responses_stream.py:479`, `chat_stream.py:160`).
//!
//! A cut transfer or a complete 400, 401 or 403 says
//! `retryable: false`, whatever its text holds.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
};
use waing_host::contracts::Message;
use waing_host::openai::OpenAi;

/// A local server that answers one request with these bytes and closes.
fn fake(answer: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (mut head, mut byte) = (vec![], [0]);
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let length: usize = String::from_utf8(head)
            .unwrap()
            .to_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        socket.read_exact(&mut vec![0; length]).unwrap();
        let _ = socket.write_all(answer.as_bytes());
    });
    port
}
fn refusal(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
/// An event stream in chunks. `ended`: the body ends as its framing says.
fn stream(frames: &[Value], ended: bool) -> String {
    let mut out = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_owned();
    for frame in frames {
        let record = format!("data: {frame}\n\n");
        out.push_str(&format!("{:x}\r\n{record}\r\n", record.len()));
    }
    if ended {
        out.push_str("0\r\n\r\n");
    }
    out
}
type Fields = serde_json::Map<String, Value>;
const CLIENTS: [&str; 2] = ["openai", "profile"];
/// The failed answer of one client to one question: its fields.
fn asked(client: &str, port: u16) -> Fields {
    let history: [Message; 1] =
        [serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap()];
    let abort = AtomicBool::new(false);
    match client {
        "openai" => {
            let client = OpenAi::loopback("gpt-5", port).unwrap();
            client.respond(&history, &abort, &mut |_| {}).message.fields
        }
        _ => {
            let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port).unwrap();
            client.respond(&history, &abort, &mut |_| {}).message.fields
        }
    }
}
/// Each client against a server of its own.
fn each(answer: impl Fn() -> String, check: impl Fn(&str, &Fields)) {
    for client in CLIENTS {
        check(client, &asked(client, fake(answer())));
    }
}
fn text(fields: &Fields) -> &str {
    fields["error_message"].as_str().unwrap()
}

#[test]
fn a_refusal_that_may_pass_says_nothing_about_a_retry() {
    for status in [429, 500, 502, 503, 529] {
        each(
            || refusal(status, r#"{"error":{"type":"overloaded_error","message":"busy"}}"#),
            |name, fields| {
                assert!(!fields.contains_key("retryable"), "{name} {status}: {fields:?}");
                assert!(text(fields).contains(&status.to_string()), "{name}: {fields:?}");
            },
        );
    }
}

#[test]
fn a_refusal_that_cannot_change_is_never_sent_again() {
    for status in [400, 401, 403] {
        // Words of the retry list in the body change nothing.
        each(
            || refusal(status, r#"{"error":{"message":"overloaded, rate limit, timeout"}}"#),
            |name, fields| assert_eq!(fields.get("retryable"), Some(&json!(false)), "{name} {status}"),
        );
    }
    each(
        || refusal(404, r#"{"error":{"message":"no such model"}}"#),
        |name, fields| assert!(!fields.contains_key("retryable"), "{name}: {fields:?}"),
    );
}

#[test]
fn a_refused_connection_is_worded_as_the_reference_words_it() {
    // Nothing listens here any more.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for name in CLIENTS {
        let fields = asked(name, port);
        let said = text(&fields);
        assert!(said.starts_with("[Errno ") && said.ends_with("] Connection refused"), "{name}: {said}");
        assert!(!fields.contains_key("retryable"), "{name}: {fields:?}");
    }
}

#[test]
fn a_stream_cut_in_its_body_is_worded_as_the_reference_words_it() {
    each(
        || stream(&[json!({"type":"ping"})], false),
        |name, fields| {
            assert_eq!(
                text(fields),
                "peer closed connection without sending complete message body (incomplete chunked read)",
                "{name}"
            );
            assert_eq!(fields.get("retryable"), Some(&json!(false)), "{name}");
        },
    );
}

#[test]
fn a_stream_without_its_last_event_is_worded_as_the_reference_words_it() {
    each(
        || stream(&[json!({"type":"ping"})], true),
        |name, fields| {
            let expected = match name {
                "openai" => "Responses stream ended before a terminal response event",
                _ => "Stream ended without finish_reason",
            };
            assert_eq!(text(fields), expected, "{name}");
            assert!(!fields.contains_key("retryable"), "{name}: {fields:?}");
        },
    );
}

#[test]
fn a_server_that_closes_without_an_answer_is_worded_as_the_reference_words_it() {
    each(String::new, |name, fields| {
        assert_eq!(text(fields), "Server disconnected without sending a response.", "{name}");
        assert_eq!(fields.get("retryable"), Some(&json!(false)), "{name}");
    });
}
