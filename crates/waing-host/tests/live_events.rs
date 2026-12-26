//! A product model tells its stream events while the call runs, as the Python
//! reference does (K2-S5; `waing/ai/types.py:206-291`, `responses_stream.py`). `fixtures/live_events.json` is what the reference's
//! own decoders give for the same frames (`fixtures/live_events_capture.py`).
//!
//! Opaque reasoning items are compared as JSON.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};
use waing_host::contracts::Message;
use waing_host::{
    r#loop::{Response, StreamEvent},
    openai::OpenAi,
    runtime::{Call, Model},
};

fn read_tool() -> Value {
    json!({"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})
}
/// A local server that answers one request with these frames.
fn fake(frames: Vec<Value>) -> u16 {
    serve(move |mut socket| {
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        for frame in frames {
            let _ = write!(socket, "data: {frame}\n\n");
        }
    })
}

fn serve(reply: impl FnOnce(TcpStream) + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let socket = read_request(&listener);
        reply(socket);
    });
    port
}

fn read_request(listener: &TcpListener) -> TcpStream {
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
    socket
}
/// One event as it was told: its kind, its fields, the partial's content.
type Told = (&'static str, Value, Value);
/// One call through the loop's entry, with everything it told.
fn ask(model: &dyn Model, level: Option<&str>) -> (Vec<Told>, String, Response) {
    let history: [Message; 1] =
        [serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap()];
    let (mut told, mut text) = (vec![], String::new());
    let response = model.stream(Call {
        history: &history,
        abort: &AtomicBool::new(false),
        text: &mut |s| text.push_str(s),
        thinking: level,
        event: &mut |e: StreamEvent<'_>| {
            let content = e.partial.map(|m| m.fields["content"].clone());
            told.push((
                e.kind,
                e.fields.unwrap_or(json!({})),
                content.unwrap_or(Value::Null),
            ))
        },
    });
    (told, text, response)
}

#[test]
#[ignore = "exercises the former 120-second wall-clock deadline"]
fn a_healthy_openai_responses_stream_survives_past_120_seconds() {
    const DELTAS: u32 = 31;
    const INTERVAL: Duration = Duration::from_secs(4);
    const TERMINAL_AT: Duration = Duration::from_secs(122);
    const PART: &str = "tick ";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_listener = listener.try_clone().unwrap();
    let expected = PART.repeat(DELTAS as usize);
    let full_text = expected.clone();
    let server = std::thread::spawn(move || -> std::io::Result<Duration> {
        let mut socket = read_request(&server_listener);
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        let start = Instant::now();
        let added = json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"msg_long","role":"assistant"}});
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {added}\n\n"
        )?;
        let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":PART});
        for index in 0..DELTAS {
            std::thread::sleep(
                (start + INTERVAL * index).saturating_duration_since(Instant::now()),
            );
            write!(socket, "data: {delta}\n\n")?;
        }
        std::thread::sleep((start + TERMINAL_AT).saturating_duration_since(Instant::now()));
        let item = json!({"type":"message","id":"msg_long","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":full_text}]});
        let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
        let terminal =
            json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
        write!(socket, "data: {done}\n\ndata: {terminal}\n\n")?;
        Ok(start.elapsed())
    });
    let client = OpenAi::loopback("gpt-5.4", port)
        .unwrap()
        .with_max_retries(0);
    let started = Instant::now();
    let (_, text, response) = ask(&client, None);
    assert_eq!(
        response.message.fields["stop_reason"],
        "stop",
        "after {:?} and {} streamed bytes: {:?}",
        started.elapsed(),
        text.len(),
        response.message.fields
    );
    assert!(server.join().unwrap().unwrap() >= TERMINAL_AT);
    assert_eq!(response.events, ["done"]);
    assert_eq!(text, expected);
    assert_eq!(response.message.text(), expected);
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn ask_with_held_responses_body(
    reply: impl FnOnce(&mut TcpStream, mpsc::Receiver<()>) + Send + 'static,
) -> (Vec<Told>, String, Response) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_listener = listener.try_clone().unwrap();
    let (release, hold) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut socket = read_request(&server_listener);
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        reply(&mut socket, hold);
    });
    let outcome = ask(&OpenAi::loopback("gpt-5.4", port).unwrap(), None);
    let _ = release.send(());
    server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "only one request is sent"
    );
    outcome
}

const RESPONSES_HEADERS: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n";
const CONSUMER_TERMINAL: &str = concat!(
    r#"data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"untrusted"}]}]}}"#,
    "\n\n"
);
const CONSUMER_SUFFIX: &[u8] = b"data: {";

#[test]
fn responses_unframed_terminal_returns_before_the_peer_can_supply_a_later_suffix() {
    let (_, _, response) = ask_with_held_responses_body(|socket, hold| {
        write!(socket, "{RESPONSES_HEADERS}\r\n{CONSUMER_TERMINAL}").unwrap();
        hold.recv_timeout(Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        let _ = socket.write_all(CONSUMER_SUFFIX);
    });
    assert_eq!(response.events, ["done"]);
    assert_eq!(response.message.fields["stop_reason"], "stop");
}

#[test]
fn responses_fixed_length_body_rejects_the_consumers_two_write_suffix() {
    let (_, _, response) = ask_with_held_responses_body(|socket, hold| {
        let length = CONSUMER_TERMINAL.len() + CONSUMER_SUFFIX.len();
        write!(
            socket,
            "{RESPONSES_HEADERS}Content-Length: {length}\r\n\r\n{CONSUMER_TERMINAL}"
        )
        .unwrap();
        socket.write_all(CONSUMER_SUFFIX).unwrap();
        hold.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    assert_eq!(response.events, ["error"]);
    assert_eq!(
        response.message.fields["error_message"],
        "Malformed OpenAI stream suffix"
    );
}

fn responses_delta() -> String {
    let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":"first"});
    format!("data: {delta}\r\n\r\n")
}

fn completed_responses_body() -> String {
    let item = json!({"type":"message","id":"msg_held","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"first"}]});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
    let terminal =
        json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
    format!("{}data: {done}\n\ndata: {terminal}\n\n", responses_delta())
}

#[derive(Clone, Copy)]
enum ResponsesFraming {
    Unframed,
    Chunked,
    Fixed,
}

fn assert_responses_terminal_before_http_close(framing: ResponsesFraming, send_comments: bool) {
    let (returned, result) = mpsc::channel();
    let (events, text, response) = ask_with_held_responses_body(move |socket, hold| {
        let deadline = Instant::now() + Duration::from_secs(5);
        let body = completed_responses_body();
        match framing {
            ResponsesFraming::Unframed => write!(socket, "{RESPONSES_HEADERS}\r\n{body}"),
            ResponsesFraming::Chunked => write!(
                socket,
                "HTTP/1.1 103 Early Hints\r\nContent-Length: 99999\r\n\r\n{RESPONSES_HEADERS}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            ),
            ResponsesFraming::Fixed => write!(
                socket,
                "{RESPONSES_HEADERS}Content-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        }
        .unwrap();
        let comment = ": legal keep-alive\r\n\r\n";
        let comment = match framing {
            ResponsesFraming::Chunked => format!("{:x}\r\n{comment}\r\n", comment.len()),
            _ => comment.to_owned(),
        };
        let before_close = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break false;
            }
            let wait = if send_comments {
                // The peer keeps the body active until the client returns.
                let _ = socket.write_all(comment.as_bytes());
                remaining.min(Duration::from_millis(100))
            } else {
                remaining
            };
            match hold.recv_timeout(wait) {
                Ok(()) => break true,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => break false,
            }
        };
        returned.send(before_close).unwrap();
    });
    assert!(
        result.recv().unwrap(),
        "the complete answer must return before the loopback peer closes the body: {:?}",
        response.message.fields
    );
    assert_eq!(response.events, ["done"], "{:?}", response.message.fields);
    assert_eq!(response.message.fields["stop_reason"], "stop");
    assert_eq!(response.message.fields["content"][0]["text"], "first");
    assert_eq!(text, "first");
    assert_eq!(events.last().map(|event| event.0), Some("text_end"));
    assert_eq!(
        events.iter().filter(|event| event.0 == "text_end").count(),
        1
    );
}

#[test]
fn responses_terminal_settles_while_the_silent_http_body_stays_open() {
    assert_responses_terminal_before_http_close(ResponsesFraming::Unframed, false);
}

#[test]
fn responses_terminal_settles_while_the_open_http_body_sends_comments() {
    assert_responses_terminal_before_http_close(ResponsesFraming::Unframed, true);
}

#[test]
fn responses_terminal_settles_before_a_final_chunk_with_interim_content_length() {
    assert_responses_terminal_before_http_close(ResponsesFraming::Chunked, true);
}

#[test]
fn responses_terminal_settles_when_the_declared_body_length_is_complete() {
    assert_responses_terminal_before_http_close(ResponsesFraming::Fixed, false);
}

#[test]
#[ignore = "exercises the real 60-second idle deadline"]
fn responses_terminal_with_an_outstanding_body_length_times_out_without_settling() {
    let (events, text, response) = ask_with_held_responses_body(|socket, hold| {
        let body = completed_responses_body();
        write!(
            socket,
            "{RESPONSES_HEADERS}Content-Length: {}\r\n\r\n{body}",
            body.len() + 1
        )
        .unwrap();
        hold.recv_timeout(Duration::from_secs(80)).unwrap();
    });
    assert_eq!(text, "first");
    assert_eq!(events.last().map(|event| event.0), Some("text_end"));
    assert_eq!(response.message.fields["content"][0]["text"], "first");
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["error_message"], "timed out");
    assert!(response.message.fields.get("retryable").is_none());
}

#[test]
#[ignore = "exercises the real 60-second idle deadline"]
fn responses_fixed_length_read_timeout_takes_precedence_over_malformed_sse() {
    let response = ask_after_malformed_responses_sse(Some(1), true);
    assert_eq!(response.message.fields["error_message"], "timed out");
    assert!(response.message.fields.get("retryable").is_none());
}

#[test]
#[ignore = "exercises the real 60-second idle deadline"]
fn responses_unframed_read_timeout_retains_the_decoder_rejection() {
    let response = ask_after_malformed_responses_sse(None, true);
    assert_eq!(
        response.message.fields["error_message"],
        "Invalid OpenAI event"
    );
}

#[test]
fn responses_fixed_length_cut_after_malformed_sse_stays_nonretryable() {
    let response = ask_after_malformed_responses_sse(Some(1), false);
    assert!(
        response.message.fields["error_message"]
            .as_str()
            .unwrap()
            .starts_with("peer closed connection without sending complete message body")
    );
    assert_eq!(response.message.fields["retryable"], false);
}

#[test]
fn responses_fixed_length_completion_retains_the_decoder_rejection() {
    let response = ask_after_malformed_responses_sse(Some(0), true);
    assert_eq!(
        response.message.fields["error_message"],
        "Invalid OpenAI event"
    );
}

fn ask_after_malformed_responses_sse(extra_bytes: Option<usize>, held_open: bool) -> Response {
    let (_, text, response) = ask_with_held_responses_body(move |socket, hold| {
        let added = json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"msg_bad_stream","role":"assistant","content":[]}});
        let body = format!("data: {added}\r\n\r\n{}data: {{\r\n\r\n", responses_delta());
        let length = extra_bytes
            .map(|extra| format!("Content-Length: {}\r\n", body.len() + extra))
            .unwrap_or_default();
        write!(socket, "{RESPONSES_HEADERS}{length}\r\n{body}").unwrap();
        if held_open {
            hold.recv_timeout(Duration::from_secs(80)).unwrap();
        }
    });
    assert_eq!(text, "first");
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(response.message.fields["content"][0]["text"], "first");
    response
}

#[test]
#[ignore = "exercises the real 60-second idle deadline"]
fn responses_idle_cr_only_blank_lines_do_not_keep_a_stream_alive() {
    let (events, text, response) = ask_with_held_responses_body(|socket, hold| {
        write!(socket, "{RESPONSES_HEADERS}\r\n{}", responses_delta()).unwrap();
        let limit = Instant::now() + Duration::from_secs(75);
        while Instant::now() < limit
            && hold.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            if socket.write_all(b"\r").is_err() {
                break;
            }
        }
    });
    assert_eq!(text, "first");
    assert_eq!(events.last().map(|event| event.0), Some("text_delta"));
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["content"][0]["text"], "first");
    assert_eq!(
        response.message.fields["error_message"],
        "SSE stream received no data events or keep-alives for 60 seconds"
    );
}

/// A block without the fields that say nothing, and an opaque item as JSON.
fn plain(v: &Value) -> Value {
    match v {
        Value::Array(items) => items.iter().map(plain).collect(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(k, v)| {
                let empty = v.is_null() || *v == "" || *v == false;
                !(empty && (k.ends_with("_signature") || *k == "redacted"))
            })
            .map(|(k, v)| {
                match v
                    .as_str()
                    .filter(|s| k == "thinking_signature" && s.starts_with('{'))
                {
                    Some(item) => (k.clone(), serde_json::from_str(item).unwrap()),
                    None => (k.clone(), plain(v)),
                }
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}
fn comparable(events: Vec<(String, Value, Value)>) -> Vec<(String, Value, Value)> {
    events
        .into_iter()
        .map(|(kind, fields, partial)| (kind, plain(&fields), plain(&partial)))
        .collect()
}

#[test]
fn the_events_of_an_answer_are_told_as_the_reference_tells_them() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    for scenario in fixture.as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let model = scenario["model"].as_str().unwrap();
        let port = fake(scenario["frames"].as_array().unwrap().clone());
        let level = scenario["thinking"].as_str();
        let client = OpenAi::loopback(model, port)
            .unwrap()
            .with_tools(vec![read_tool()])
            .unwrap();
        let (told, text, response) = ask(&client, level);
        let expected: Vec<(String, Value, Value)> = scenario["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let mut fields = e.as_object().unwrap().clone();
                let kind = fields.remove("type").unwrap().as_str().unwrap().to_owned();
                let partial = fields.remove("partial").unwrap_or(Value::Null);
                (kind, Value::Object(fields), partial)
            })
            .collect();
        // The last event is the only one the response lists.
        let (last, live) = expected.split_last().unwrap();
        assert_eq!(response.events, [last.0.as_str()], "{name}");
        let told = told
            .into_iter()
            .map(|(k, f, p)| (k.to_owned(), f, p))
            .collect();
        assert_eq!(comparable(told), comparable(live.to_vec()), "{name}");
        let message = &response.message.fields;
        assert_eq!(
            message["stop_reason"], scenario["message"]["stop_reason"],
            "{name}: {message:?}"
        );
        assert_eq!(
            plain(&message["content"]),
            plain(&scenario["message"]["content"]),
            "{name}"
        );
        // The text callback gets what the text events said.
        let said: String = scenario["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "text_delta")
            .map(|e| e["delta"].as_str().unwrap())
            .collect();
        assert_eq!(text, said, "{name}");
    }
}

#[test]
fn split_credential_never_reaches_either_callback() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    let mut frames = fixture[0]["frames"].as_array().unwrap()[..4].to_vec();
    frames[2]["delta"] = json!("dummy-");
    frames[3]["delta"] = json!("test");
    let client = OpenAi::loopback("gpt-5", fake(frames)).unwrap();
    let (events, text, response) = ask(&client, None);
    assert!(events.iter().any(|e| e.0 == "start"));
    assert!(text.is_empty());
    assert!(!format!("{events:?}").contains("dummy-"));
    assert_eq!(response.events, ["error"]);
}

#[test]
fn respond_keeps_the_event_list_for_nonstreaming_callers() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    let port = fake(fixture[0]["frames"].as_array().unwrap().clone());
    let client = OpenAi::loopback("gpt-5", port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
    let mut text = String::new();
    let response = client.respond(&[input], &AtomicBool::new(false), &mut |s| text.push_str(s));
    assert_eq!(text, "Hello");
    assert_eq!(response.events.first(), Some(&"start"));
    assert_eq!(response.events.last(), Some(&"done"));
    assert!(response.events.contains(&"text_delta"));
}

#[test]
fn cancelling_on_first_partial_stops_the_next_delta() {
    use std::sync::atomic::Ordering;
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    let port = fake(fixture[0]["frames"].as_array().unwrap().clone());
    let client = OpenAi::loopback("gpt-5", port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
    let mut text = String::new();
    let abort = AtomicBool::new(false);
    let response = client.stream(Call {
        history: &[input],
        abort: &abort,
        text: &mut |s| text.push_str(s),
        thinking: None,
        event: &mut |e| {
            if e.kind == "text_delta" {
                abort.store(true, Ordering::SeqCst);
            }
        },
    });
    assert_eq!(text, "Hel");
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["stop_reason"], "aborted");
}

#[test]
fn completed_items_cannot_join_into_a_credential_in_any_partial() {
    for corrected in [false, true] {
        let mut frames = vec![];
        let mut output = vec![];
        for (at, text) in ["dummy-", "test"].into_iter().enumerate() {
            if corrected {
                frames.push(
                    json!({"type":"response.output_text.delta","output_index":at,"delta":"safe"}),
                );
            }
            let item = json!({"type":"message","id":format!("msg_{at}"),"role":"assistant","content":[{"type":"output_text","text":text}]});
            frames.push(json!({"type":"response.output_item.done","output_index":at,"item":item}));
            output.push(item);
        }
        frames.push(
            json!({"type":"response.completed","response":{"status":"completed","output":output}}),
        );
        let client = OpenAi::loopback("gpt-5", fake(frames)).unwrap();
        let (events, text, response) = ask(&client, None);
        assert_eq!(response.events, ["error"]);
        assert_eq!(text, if corrected { "safesafe" } else { "" });
        for (_, _, partial) in events {
            let joined: String = partial
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect();
            assert!(
                !joined.contains("dummy-test"),
                "unsafe partial, correction={corrected}"
            );
        }
    }
}

#[test]
fn http_refusal_has_no_provisional_start() {
    let port = serve(|mut socket| {
        let body = r#"{"error":{"message":"bad request","type":"invalid_request_error"}}"#;
        write!(
            socket,
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let (events, text, response) = ask(&OpenAi::loopback("gpt-5.4", port).unwrap(), None);
    assert!(events.is_empty() && text.is_empty());
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(response.message.fields["retryable"], false);
    assert!(
        response.message.fields["error_message"]
            .as_str()
            .unwrap()
            .contains("bad request")
    );
}

#[test]
fn cancellation_before_headers_has_no_provisional_start() {
    let abort = std::sync::Arc::new(AtomicBool::new(false));
    let cancel = abort.clone();
    let port = serve(move |_| cancel.store(true, std::sync::atomic::Ordering::SeqCst));
    let client = OpenAi::loopback("gpt-5.4", port).unwrap();
    let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
    let mut events = Vec::new();
    let response = client.stream(Call {
        history: &[input],
        abort: &abort,
        text: &mut |_| {},
        thinking: None,
        event: &mut |e| events.push(e.kind),
    });
    assert!(events.is_empty());
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["stop_reason"], "aborted");
}

#[test]
fn start_follows_success_headers_before_the_first_body_byte() {
    use std::sync::mpsc::channel;
    use std::time::Duration;
    let (tx, rx) = channel();
    let (report, result) = channel();
    let port = serve(move |mut socket| {
        let early = rx.try_recv().is_ok();
        write!(socket,"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
        let ready = !early && rx.recv_timeout(Duration::from_secs(5)).is_ok();
        report.send(ready).unwrap();
        let _ = write!(
            socket,
            "data: {}\n\n",
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"OK"}]}]}})
        );
    });
    let client = OpenAi::loopback("gpt-5.4", port).unwrap();
    let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
    let mut starts = 0;
    let response = client.stream(Call {
        history: &[input],
        abort: &AtomicBool::new(false),
        text: &mut |_| {},
        thinking: None,
        event: &mut |e| {
            if e.kind == "start" {
                starts += 1;
                let _ = tx.send(());
            }
        },
    });
    assert!(result.recv_timeout(Duration::from_secs(5)).unwrap());
    assert_eq!(starts, 1);
    assert_eq!(response.events, ["done"]);
}

#[test]
fn created_id_is_visible_after_start_and_survives_an_omitted_final_id() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    let mut frames = fixture[0]["frames"].as_array().unwrap().clone();
    frames.last_mut().unwrap()["response"]
        .as_object_mut()
        .unwrap()
        .remove("id");
    let client = OpenAi::loopback("gpt-5.4", fake(frames))
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
    let mut ids = vec![];
    let response = client.stream(Call {
        history: &[input],
        abort: &AtomicBool::new(false),
        text: &mut |_| {},
        thinking: None,
        event: &mut |e| {
            ids.push(e.partial.and_then(|m| m.fields.get("response_id")).cloned());
        },
    });
    assert!(ids.len() > 1 && ids[0].is_none());
    assert!(
        ids[1..]
            .iter()
            .all(|id| id.as_ref() == Some(&json!("resp_1")))
    );
    assert_eq!(response.message.fields["response_id"], "resp_1");
}

#[test]
fn created_id_cannot_disclose_the_bearer() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/live_events.json")).unwrap();
    let mut frames = fixture[0]["frames"].as_array().unwrap().clone();
    frames[0]["response"]["id"] = json!("resp_dummy-test");
    let client = OpenAi::loopback("gpt-5.4", fake(frames))
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let (events, text, response) = ask(&client, None);
    assert_eq!(events.len(), 1);
    assert!(text.is_empty());
    assert_eq!(response.events, ["error"]);
    assert!(!format!("{:?}", response.message.fields).contains("dummy-test"));
}

fn tool_previews(frames: Vec<Value>) -> (Vec<Value>, Response) {
    let client = OpenAi::loopback("gpt-5.4", fake(frames))
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let (events, text, response) = ask(&client, None);
    assert!(text.is_empty());
    let previews = events
        .into_iter()
        .filter(|(kind, _, _)| kind.starts_with("toolcall_"))
        .map(|(kind, fields, partial)| json!([kind, fields["delta"], partial[0]["arguments"]]))
        .collect();
    (previews, response)
}

#[test]
fn tool_argument_partials_and_raw_deltas_match_python() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/tool_preview.json")).unwrap();
    for case in cases.iter().filter(|c| c["incomplete"] != true) {
        let (previews, response) = tool_previews(case["frames"].as_array().unwrap().clone());
        assert_eq!(previews, *case["events"].as_array().unwrap());
        assert_eq!(response.events, ["done"]);
    }
}

#[test]
fn preview_limit_counts_characters_and_done_restores_the_whole_object() {
    let prefix = format!("{{\"p\":\"{}", "é".repeat(8192 - 6));
    let full = format!("{prefix}xy\"}}");
    for first in [prefix.as_str(), &format!("{prefix}x")] {
        let added = json!({"type":"function_call","name":"read","id":"fc","call_id":"id","arguments":first});
        let mut item = added.clone();
        item["arguments"] = json!(full);
        let (events, response) = tool_previews(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":added}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":if first==prefix{"xy"}else{"y"}}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":full}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
        ]);
        assert_eq!(response.events, ["done"]);
        let lengths: Vec<_> = events
            .iter()
            .map(|e| e[2]["p"].as_str().map(|s| s.chars().count()))
            .collect();
        assert_eq!(lengths, [Some(8186), Some(8186), Some(8188), Some(8188)]);
    }
}

#[test]
fn escaped_credential_in_incomplete_arguments_never_enters_a_partial() {
    let (events, response) = tool_previews(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"read","id":"fc","call_id":"id","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":r#"{"p":"dummy\u002dtest"#}),
    ]);
    assert_eq!(events.len(), 1);
    assert_eq!(
        response.message.fields["error_message"],
        "OpenAI response withheld"
    );
}

#[test]
fn incomplete_end_is_displayed_but_cannot_execute() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/tool_preview.json")).unwrap();
    let case = cases.iter().find(|c| c["incomplete"] == true).unwrap();
    let (previews, response) = tool_previews(case["frames"].as_array().unwrap().clone());
    assert_eq!(response.events, ["error"]);
    assert_eq!(previews, *case["events"].as_array().unwrap());
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(
        response.message.fields["error_message"],
        "Incomplete OpenAI tool call"
    );
    assert_eq!(
        response.message.fields["content"],
        json!([{"type":"toolCall","id":"id|fc","name":"read","arguments":{"path":"unfinished"}}])
    );
}

#[test]
fn a_later_display_guard_failure_prevents_an_earlier_call_end() {
    let call = json!({"type":"function_call","id":"fc_guard","call_id":"call_guard",
        "name":"read","arguments":"{}","status":"completed"});
    let anchored = json!({"type":"message","id":"msg_streamed",
        "content":[{"type":"output_text","text":"dummy-"}]});
    let terminal_only = json!({"type":"message","id":"msg_terminal",
        "content":[{"type":"output_text","text":"test"}]});
    let skipped_reasoning = json!({"type":"reasoning","id":"rs_skipped","summary":[]});
    // Complete the anchor without a text delta so the streamed-text check passes.
    // With thinking off, reasoning occupies terminal index 1 without opening a
    // Live slot. Storage reads "testdummy-", but terminal-only text at index 2
    // follows the anchor at wire index 1 in Live, forming "dummy-test".
    let client = OpenAi::loopback(
        "gpt-5.4",
        fake(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":call}),
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
            json!({"type":"response.output_item.done","output_index":1,"item":anchored}),
            json!({"type":"response.completed","response":{"status":"completed",
            "output":[call, skipped_reasoning, terminal_only, anchored]}}),
        ]),
    )
    .unwrap()
    .with_tools(vec![read_tool()])
    .unwrap();
    let (events, text, response) = ask(&client, None);
    let call = json!({"type":"toolCall","id":"call_guard|fc_guard","name":"read","arguments":{}});
    let preview = json!([
        call,
        {"type":"text","text":""}
    ]);
    // The failed guard publishes neither the signed "dummy-" anchor end
    // nor the terminal-only text, even if a later snapshot is clean.
    assert_eq!(
        events,
        [
            ("start", json!({}), json!([])),
            ("toolcall_start", json!({"content_index":0}), json!([call])),
            ("text_start", json!({"content_index":1}), preview.clone()),
        ]
    );
    assert_eq!(text, "");
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(
        response.message.fields["error_message"],
        "OpenAI response withheld"
    );
    assert_eq!(response.message.fields["content"], preview);
}

#[test]
fn unscoped_text_closes_after_the_call_that_was_already_pending() {
    let call = json!({"type":"function_call","id":"fc_pending","call_id":"call_pending",
        "name":"read","arguments":"{}","status":"completed"});
    let text = json!({"type":"message","id":"msg_after",
        "content":[{"type":"output_text","text":"after"}]});
    let client = OpenAi::loopback("gpt-5.4", fake(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":call}),
        json!({"type":"response.output_text.delta","delta":"after"}),
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed","output":[call,text]}}),
    ])).unwrap().with_tools(vec![read_tool()]).unwrap();
    let (events, said, response) = ask(&client, None);
    let lifecycle: Vec<_> = events
        .iter()
        .filter_map(|(kind, _, _)| {
            matches!(*kind, "text_start" | "text_end" | "toolcall_end").then_some(*kind)
        })
        .collect();
    assert_eq!(response.message.fields["stop_reason"], "toolUse");
    assert_eq!(said, "after");
    assert_eq!(
        lifecycle,
        ["text_start", "toolcall_end", "text_end"],
        "{events:?}"
    );
}

#[test]
fn direct_responses_callbacks_can_abort_on_the_second_start_with_terminal_withheld() {
    for overlapping in [false, true] {
        let first = json!({"type":"function_call","id":"fc_first","call_id":"first",
            "name":"read","arguments":"","status":"in_progress"});
        let mut first_done = first.clone();
        first_done["arguments"] = json!(r#"{"path":"one.txt"}"#);
        first_done["status"] = json!("completed");
        let second = json!({"type":"function_call","id":"fc_second","call_id":"second",
            "name":"read","arguments":"","status":"in_progress"});
        let mut second_done = second.clone();
        second_done["arguments"] = json!(r#"{"path":"two.txt"}"#);
        second_done["status"] = json!("completed");
        let mut frames = [
            json!({"type":"response.output_item.added","output_index":0,"item":first}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,
                "item_id":"fc_first","delta":first_done["arguments"]}),
            json!({"type":"response.output_item.done","output_index":0,"item":first_done}),
            json!({"type":"response.output_item.added","output_index":1,"item":second}),
        ];
        if overlapping {
            frames.swap(2, 3);
        }
        let terminal = json!({"type":"response.completed","response":{"status":"completed",
            "output":[first_done,second_done]}});
        let (sent, waiting) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let port = serve(move |mut socket| {
            let mut bytes = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for frame in frames {
                bytes.push_str(&format!("data: {frame}\n\n"));
            }
            socket.write_all(bytes.as_bytes()).unwrap();
            sent.send(()).unwrap();
            if held.recv_timeout(Duration::from_secs(30)).is_ok() {
                let _ = write!(socket, "data: {terminal}\n\n");
            }
        });
        let (finished, result) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let model = OpenAi::loopback("gpt-5.4", port)
                .unwrap()
                .with_tools(vec![read_tool()])
                .unwrap();
            let abort = AtomicBool::new(false);
            let mut told: Vec<Told> = Vec::new();
            let history: [Message; 1] =
                [serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap()];
            let response = model.stream(Call {
                history: &history,
                abort: &abort,
                text: &mut |_| {},
                thinking: None,
                event: &mut |e| {
                    let fields = e.fields.unwrap_or(json!({}));
                    if e.kind == "toolcall_start" && fields["content_index"] == 1 {
                        abort.store(true, SeqCst);
                    }
                    told.push((e.kind, fields, e.partial.unwrap().fields["content"].clone()));
                },
            });
            finished.send((abort.load(SeqCst), told, response)).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        let (aborted, told, response) = result
            .recv_timeout(Duration::from_secs(8))
            .expect("inline abort must finish before terminal is released");
        drop(release);
        reader.join().unwrap();

        let open = json!({"type":"toolCall","id":"first|fc_first","name":"read","arguments":{}});
        let first = json!({"type":"toolCall","id":"first|fc_first","name":"read",
            "arguments":{"path":"one.txt"}});
        let second =
            json!({"type":"toolCall","id":"second|fc_second","name":"read","arguments":{}});
        let accepted = json!([first, second]);
        assert_eq!(
            told,
            [
                ("start", json!({}), json!([])),
                ("toolcall_start", json!({"content_index":0}), json!([open])),
                (
                    "toolcall_delta",
                    json!({"content_index":0,"delta":r#"{"path":"one.txt"}"#}),
                    json!([first])
                ),
                (
                    "toolcall_start",
                    json!({"content_index":1}),
                    accepted.clone()
                ),
            ]
        );
        assert!(aborted);
        assert_eq!(response.events, ["error"]);
        assert_eq!(response.message.fields["stop_reason"], "aborted");
        assert_eq!(response.message.fields["content"], accepted);
    }
}

#[test]
fn unsafe_done_suffix_cannot_release_a_held_delta() {
    let (events, response) = tool_previews(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"read","id":"fc","call_id":"id","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":r#"{"p":"dummy-"#}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":r#"{"p":"dummy-test"}"#}),
    ]);
    assert_eq!(events.len(), 1);
    assert_eq!(
        response.message.fields["error_message"],
        "OpenAI response withheld"
    );
}

// Same loopback frames and cancellation points as fixtures/status_capture.py.
fn status_port(status: u16, chat: bool, cut: bool) -> u16 {
    serve(move |mut socket| {
        let body = if matches!(status, 204 | 205) {
            ""
        } else if chat {
            concat!(
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
        } else {
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":"msg_1","content":[]}}

data: {"type":"response.output_text.delta","output_index":0,"delta":"ok"}

data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","id":"msg_1","content":[{"type":"output_text","text":"ok"}]}}

data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","id":"msg_1","content":[{"type":"output_text","text":"ok"}]}]}}

"#
        };
        let length = body.len() + usize::from(cut);
        let _ = write!(
            socket,
            "HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
    })
}

#[test]
fn responses_accepts_success_headers_but_requires_a_complete_stream() {
    for status in [200, 201, 202, 203, 206, 299] {
        let client = OpenAi::loopback("gpt-5.4", status_port(status, false, false)).unwrap();
        let (events, text, response) = ask(&client, None);
        assert_eq!(text, "ok", "{status}");
        assert_eq!(
            events.iter().map(|e| e.0).collect::<Vec<_>>(),
            ["start", "text_start", "text_delta", "text_end"]
        );
        assert_eq!(response.events, ["done"]);
    }
    for status in [204, 205, 300, 400, 429] {
        let client = OpenAi::loopback("gpt-5.4", status_port(status, false, false)).unwrap();
        let (events, text, response) = ask(&client, None);
        assert_eq!(
            events.iter().map(|e| e.0).collect::<Vec<_>>(),
            if status < 300 { vec!["start"] } else { vec![] },
            "{status}"
        );
        assert!(text.is_empty());
        assert_eq!(response.events, ["error"]);
    }
    let client = OpenAi::loopback("gpt-5.4", status_port(206, false, true)).unwrap();
    let (events, _, response) = ask(&client, None);
    assert_eq!(events[0].0, "start");
    assert_eq!(response.events, ["error"]);
    assert_eq!(response.message.fields["retryable"], false);
}

#[test]
fn chat_success_status_delivers_the_answer_once() {
    for status in [201, 206, 299] {
        let client = OpenAi::profile_loopback(
            "groq",
            "llama-3.1-8b-instant",
            status_port(status, true, false),
        )
        .unwrap();
        let (_, text, response) = ask(&client, None);
        assert_eq!(text, "ok", "{status}");
        assert_eq!(response.events.last(), Some(&"done"));
    }
}

#[test]
fn cancelling_a_success_stops_at_the_observed_event() {
    for (status, cancel) in [
        (201, "start"),
        (204, "start"),
        (206, "text_delta"),
        (299, "text_delta"),
    ] {
        let client = OpenAi::loopback("gpt-5.4", status_port(status, false, false)).unwrap();
        let input = serde_json::from_value(json!({"role":"user","content":"hi"})).unwrap();
        let abort = AtomicBool::new(false);
        let (mut events, mut text) = (vec![], String::new());
        let response = client.stream(Call {
            history: &[input],
            abort: &abort,
            text: &mut |s| text.push_str(s),
            thinking: None,
            event: &mut |e| {
                events.push(e.kind);
                if e.kind == cancel {
                    abort.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            },
        });
        assert_eq!(events.last(), Some(&cancel), "{status}");
        assert_eq!(text, if cancel == "start" { "" } else { "ok" });
        assert_eq!(response.message.fields["stop_reason"], "aborted");
    }
}
