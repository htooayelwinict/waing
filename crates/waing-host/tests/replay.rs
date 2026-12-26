//! Loopback profile transport: bootstrap identity, decoding failures and tools.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
};
use waing_host::contracts::Message;
use waing_host::openai::OpenAi;

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text})).unwrap()
}
/// Serve one response and return the request path and body.
fn serve(reply: Vec<u8>) -> (u16, std::thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let job = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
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
        socket.write_all(&reply).unwrap();
        let path = head.split(' ').nth(1).unwrap().to_owned();
        (path, serde_json::from_slice(&body).unwrap())
    });
    (port, job)
}
fn ok(frames: &[Value]) -> Vec<u8> {
    let mut out =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
    for f in frames {
        out.extend(format!("data: {f}\n\n").bytes());
    }
    out
}
fn respond(client: &OpenAi) -> (Message, String) {
    let mut seen = String::new();
    let r = client.respond(&[user("hello")], &AtomicBool::new(false), &mut |t| {
        seen.push_str(t)
    });
    (r.message, seen)
}

#[test]
fn bootstrap_preserves_profile_identity() {
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", 8123).unwrap();
    let mut bytes = vec![];
    client.bootstrap(&mut bytes).unwrap();
    let received = OpenAi::receive(&bytes[..]).unwrap();
    assert_eq!(received.route(), client.route());
    assert_eq!(received.binding(), client.binding());
    let plain = OpenAi::loopback("llama-3.1-8b-instant", 8123).unwrap();
    assert_ne!(client.route(), plain.route());
    // The received client must still speak the profile protocol.
    let (port, job) = serve(ok(&[
        json!({"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}),
    ]));
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port).unwrap();
    let mut bytes = vec![];
    client.bootstrap(&mut bytes).unwrap();
    let (message, seen) = respond(&OpenAi::receive(&bytes[..]).unwrap());
    assert_eq!((message.text().as_str(), seen.as_str()), ("hi", "hi"));
    assert_eq!(job.join().unwrap().0, "/v1/chat/completions");
}
#[test]
fn replay_preserves_native_usage_through_bootstrap() {
    use waing_host::runtime::{Call, Model};
    for (usages, prompt, output) in [
        (vec![], None, None),
        (vec![json!({"prompt_tokens":0})], Some(0), None),
        (vec![json!({"completion_tokens":9})], None, Some(9)),
        (
            vec![json!({"prompt_tokens":17}), json!({"prompt_tokens":0})],
            Some(17),
            None,
        ),
    ] {
        let mut frames =
            vec![json!({"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]})];
        for usage in usages {
            frames.push(json!({"choices":[],"usage":usage}));
        }
        let (port, job) = serve(ok(&frames));
        let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port).unwrap();
        let mut bootstrap = vec![];
        client.bootstrap(&mut bootstrap).unwrap();
        let received = OpenAi::receive(&bootstrap[..]).unwrap();
        let mut seen = String::new();
        let (answer, measured) = received.stream_measured(
            Call {
                history: &[user("hello")],
                abort: &AtomicBool::new(false),
                text: &mut |s| seen.push_str(s),
                thinking: None,
                event: &mut |_| {},
            },
            None,
        );
        job.join().unwrap();
        assert_eq!(seen, "hi");
        assert_eq!(answer.message.text(), "hi");
        assert_eq!(answer.events.last(), Some(&"done"));
        let usage = measured.expect("profile replay lost native counters");
        assert_eq!((usage.prompt, usage.output), (prompt, output));
    }
}

#[test]
fn profile_never_becomes_a_live_client() {
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", 8123).unwrap();
    let mut bytes = vec![];
    client.bootstrap(&mut bytes).unwrap();
    bytes[..2].fill(0);
    assert!(OpenAi::receive(&bytes[..]).is_err());
    assert!(OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", 0).is_err());
    assert!(OpenAi::profile_loopback("unknown", "model", 8123).is_err());
    for model in ["", "../x", "a//b", "a b", "a?b", "a\nb"] {
        assert!(
            OpenAi::profile_loopback("groq", model, 8123).is_err(),
            "{model:?}"
        );
    }
}
#[test]
fn decoder_failure_is_reported_not_published() {
    let (port, job) = serve(ok(&[json!({"error":{"message":"dummy-test"}})]));
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port).unwrap();
    let (message, seen) = respond(&client);
    job.join().unwrap();
    assert_eq!(message.fields["stop_reason"], "error");
    assert_eq!(message.fields["error_message"], "Provider response failed");
    assert_eq!(seen, "");
}
#[test]
fn http_and_transport_failures_are_distinct() {
    let (port, job) =
        serve(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\ndummy-test".to_vec());
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port).unwrap();
    let (message, _) = respond(&client);
    job.join().unwrap();
    // The provider echoed the key the client sent. Its words leave without it.
    assert_eq!(message.fields["error_message"], "401: [REDACTED]");
    // Nothing listens any more: the reference's words for a refused connection.
    let (message, _) = respond(&client);
    let said = message.fields["error_message"].as_str().unwrap();
    assert!(
        said.starts_with("[Errno ") && said.ends_with("] Connection refused"),
        "{said}"
    );
}
#[test]
fn local_tools_are_declared_and_calls_decoded() {
    let (port, job) = serve(ok(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":"tool_calls"}]}),
    ]));
    let client = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", port)
        .unwrap()
        .local_schema(vec![
            json!({"name":"read","description":"Read","parameters":{"type":"object"}}),
        ])
        .unwrap();
    let (message, _) = respond(&client);
    assert_eq!(message.fields["stop_reason"], "toolUse");
    assert_eq!(
        message.fields["content"][0]["arguments"],
        json!({"path":"a"})
    );
    let body = job.join().unwrap().1;
    assert_eq!(body["tools"][0]["function"]["name"], "read");
}
