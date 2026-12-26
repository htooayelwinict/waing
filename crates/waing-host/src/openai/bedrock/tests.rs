use super::*;
use crate::openai::anthropic_oauth::tests::{header, tools, user};
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    process::Command,
    time::Duration,
};
use crate::runtime::Model;

const MODEL: &str = "amazon.nova-lite-v1:0";

fn isolated(test: impl FnOnce(bool)) {
    const CHILD: &str = "WPSUB_AWS_TEST";
    if let Ok(mode) = std::env::var(CHILD) {
        test(mode == "online");
        return;
    }
    for mode in ["online", "offline"] {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.arg(std::thread::current().name().unwrap())
            .arg("--exact")
            .env_clear()
            .env(CHILD, mode);
        if mode == "offline" {
            c.env("WAING_OFFLINE", "1");
        }
        assert!(c.status().unwrap().success());
    }
}

#[test]
fn bedrock_endpoint_and_offline() {
    isolated(|online| {
        let new = |m, r| Bedrock::new(m, r, "local-probe");
        assert_eq!(new(MODEL, "").is_ok(), online);
        assert_eq!(Bedrock::loopback(MODEL, 1).is_ok(), online);
        if !online {
            return;
        }
        assert!(
            new(MODEL, "").unwrap().url
                == "https://bedrock-runtime.us-east-1.amazonaws.com/model/amazon.nova-lite-v1%3A0/converse-stream"
        );
        assert!(
            new("arn:aws:bedrock:eu-west-1::foundation-model/example", "")
                .unwrap()
                .url
                == "https://bedrock-runtime.eu-west-1.amazonaws.com/model/arn%3Aaws%3Abedrock%3Aeu-west-1%3A%3Afoundation-model%2Fexample/converse-stream"
        );
        assert!(
            new(MODEL, "cn-north-1")
                .unwrap()
                .url
                .starts_with("https://bedrock-runtime.cn-north-1.amazonaws.com.cn/")
        );
        for bad in [
            "https://example.org",
            "evil@host",
            "a.b",
            "a/b",
            "-west-1",
            "us-east-1:88",
        ] {
            assert!(new(MODEL, bad).is_err());
        }
        for bad in ["", "..", "../other", "model?query", "model#frag", "x\nx"] {
            assert!(new(bad, "").is_err());
        }
        for bad in ["", "dummy-test", "x\r\nInjected: header"] {
            assert!(Bedrock::new(MODEL, "", bad).is_err());
        }
        assert!(Bedrock::loopback(MODEL, 0).is_err());
        assert!(new(MODEL, "").unwrap().with_tools(vec![json!({})]).is_err());
    });
}

fn encode(headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut h = vec![];
    for (name, value) in headers {
        h.push(name.len() as u8);
        h.extend(name.as_bytes());
        h.push(7);
        h.extend((value.len() as u16).to_be_bytes());
        h.extend(value.as_bytes());
    }
    let mut v = ((16 + h.len() + body.len()) as u32).to_be_bytes().to_vec();
    v.extend((h.len() as u32).to_be_bytes());
    v.extend(crc32(&v).to_be_bytes());
    v.extend(h);
    v.extend(body);
    v.extend(crc32(&v).to_be_bytes());
    v
}
fn event(name: &str, body: Value) -> Vec<u8> {
    encode(
        &[
            (":event-type", name),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        body.to_string().as_bytes(),
    )
}
fn answer(text: &str) -> Vec<u8> {
    [
        event("messageStart", json!({"role":"assistant"})),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"text":text}}),
        ),
        event("contentBlockStop", json!({"contentBlockIndex":0})),
        event("messageStop", json!({"stopReason":"end_turn"})),
        event(
            "metadata",
            json!({"usage":{"inputTokens":4,"outputTokens":3,"totalTokens":7}}),
        ),
    ]
    .concat()
}

#[test]
fn bedrock_binary_boundaries() {
    assert_eq!(crc32(b"123456789"), 0xcbf43926);
    let stream = answer("ok");
    for width in [1, 7, 12, stream.len()] {
        let abort = AtomicBool::new(false);
        let mut frames = Frames::default();
        for part in stream.chunks(width) {
            assert!(frames.push(part, &abort));
        }
        let r = frames.finish(MODEL, &abort).unwrap();
        assert!(r.message.text() == "ok");
        let usage = &r.message.fields["usage"];
        assert!(usage["input"] == 4 && usage["output"] == 3);
    }
    let mut bad = vec![];
    for offset in [8, 12, stream.len() - 1] {
        let mut v = stream.clone();
        v[offset] ^= 1;
        bad.push(v);
    }
    for (len, h) in [(15u32, 0u32), (18, 4), (200000, 131073), (u32::MAX, 0)] {
        let mut v = [len.to_be_bytes(), h.to_be_bytes()].concat();
        v.extend(crc32(&v).to_be_bytes());
        bad.push(v);
    }
    for h in [
        vec![
            (":message-type", "exception"),
            (":exception-type", "validationException"),
        ],
        vec![
            (":message-type", "event"),
            (":event-type", "messageStop"),
            (":event-type", "messageStop"),
            (":content-type", "application/json"),
        ],
        vec![
            (":message-type", "event"),
            (":event-type", "messageStop"),
            (":content-type", "text/plain"),
        ],
    ] {
        bad.push(encode(&h, br#"{"stopReason":"end_turn"}"#));
    }
    bad.push(event("messageStop", json!("invalid")));
    for bytes in bad {
        assert!(!Frames::default().push(&bytes, &AtomicBool::new(false)));
    }
    assert!(!Frames::default().push(&stream, &AtomicBool::new(true)));
}

fn exchange(status: u16, bytes: Vec<u8>) -> Response {
    send(status, bytes, false)
}

#[test]
fn bedrock_summary_without_chat_settings() {
    isolated(|online| {
        if online {
            assert_eq!(send(200, answer("done"), true).message.text(), "done");
        }
    });
}

fn send(status: u16, bytes: Vec<u8>, summary: bool) -> Response {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = Bedrock::loopback(MODEL, listener.local_addr().unwrap().port())
        .unwrap()
        .with_tools(tools())
        .unwrap()
        .with_instructions("system text");
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let mut socket = loop {
            if let Ok((s, _)) = listener.accept() {
                break s;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut r = BufReader::new(&socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(r.read_line(&mut head).unwrap() > 0);
        }
        assert!(head.starts_with("POST /model/amazon.nova-lite-v1%3A0/converse-stream HTTP/"));
        assert!(header(&head, "authorization") == Some("Bearer dummy-test"));
        assert!(header(&head, "accept") == Some("application/vnd.amazon.eventstream"));
        assert!(header(&head, "content-type") == Some("application/json"));
        let mut body = vec![0; header(&head, "content-length").unwrap().parse().unwrap()];
        r.read_exact(&mut body).unwrap();
        let b: Value = serde_json::from_slice(&body).unwrap();
        if summary {
            assert_eq!(b["messages"][0]["content"][0]["text"], "summarize");
            assert_eq!(b["inferenceConfig"]["maxTokens"], 73);
            assert!(b.get("toolConfig").is_none());
            assert!(b.get("system").is_none());
        } else {
            assert!(b["inferenceConfig"]["maxTokens"] == 10_000);
            assert!(
                b["messages"][0]["content"][0]["text"] == "hello"
                    && b["system"][0]["text"] == "system text"
                    && b["toolConfig"]["tools"][0]["toolSpec"]["name"] == "read"
                    && b.get("modelId").is_none()
            );
        }
        write!(socket,"HTTP/1.1 {status} Answer\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).unwrap();
        let _ = socket.write_all(&bytes);
    });
    let mut shown = String::new();
    let response = if summary {
        client.summarize(&crate::compaction::Call {
            model: &crate::models::Model::new("amazon-bedrock", MODEL),
            prompt: "summarize",
            system: None,
            max_tokens: 73,
            cancel: &AtomicBool::new(false),
        })
    } else {
        client.respond(&[user()], &AtomicBool::new(false), &mut |s| {
            shown.push_str(s)
        })
    };
    server.join().unwrap();
    assert!(summary || shown == response.message.text());
    assert!(!json!(response.message).to_string().contains("dummy-test"));
    response
}

#[test]
fn bedrock_converse_loopback() {
    isolated(|online| {
        if !online {
            // A client may have been constructed before offline mode took effect.
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            server.set_nonblocking(true).unwrap();
            let client = Bedrock::build(
                MODEL,
                "",
                Some(server.local_addr().unwrap().port()),
                LOCAL,
            )
            .unwrap();
            let r = client.respond(&[user()], &AtomicBool::new(false), &mut |_| panic!());
            assert!(server.accept().is_err() && r.message.fields["stop_reason"] == "error");
            return;
        }
        let r = exchange(200, answer("ok"));
        assert!(r.message.text() == "ok" && r.message.fields["provider"] == "amazon-bedrock");
        let mut short = answer("partial");
        short.pop();
        for (code, bytes) in [
            (200, short),
            (
                200,
                event(
                    "contentBlockDelta",
                    json!({"contentBlockIndex":0,"delta":{"text":"partial"}}),
                ),
            ),
            (200, answer("dummy-test")),
            (200, vec![]),
            (200, [answer("partial"), vec![1]].concat()),
            (429, b"private marker".to_vec()),
            (500, b"private marker".to_vec()),
        ] {
            let r = exchange(code, bytes);
            assert!(r.message.text().is_empty() && r.message.fields["stop_reason"] == "error");
            assert!(!json!(r.message).to_string().contains("private marker"));
            assert_eq!(r.message.fields["retryable"], code == 429);
        }
    });
}

#[test]
fn bedrock_context_limit() {
    isolated(|online| {
        if !online {
            return;
        }
        let model = "us.amazon.nova-micro-v1:0";
        let client = Bedrock::loopback(model, 1).unwrap();
        let history = [user()];
        assert!(client.body(&history).unwrap()["inferenceConfig"]["maxTokens"] == 10_000);
        let constrained = client.with_instructions(&"context ".repeat(120_000));
        assert!(constrained.body(&history).unwrap()["inferenceConfig"]["maxTokens"] == 1);
    });
}

#[test]
fn bedrock_stop_reasons_and_tool_delta() {
    isolated(|online| {
        if !online {
            return;
        }
        let call=[
            event("contentBlockStart",json!({"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"call","name":"read"}}})),
            event("contentBlockDelta",json!({"contentBlockIndex":0,"delta":{"toolUse":{"input":"{"}}})),
            event("contentBlockDelta",json!({"contentBlockIndex":0,"delta":{"toolUse":{"input":"}"}}})),
            event("contentBlockStop",json!({"contentBlockIndex":0})),
            event("messageStop",json!({"stopReason":"tool_use"})),
        ].concat();
        let r = exchange(200, call);
        assert!(r.message.fields["stop_reason"] == "toolUse");
        assert!(r.message.fields["content"][0]["arguments"] == json!({}));
        for (reason, expected) in [
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
            ("max_tokens", "length"),
            ("model_context_window_exceeded", "length"),
            ("completed", "error"),
        ] {
            let reply = [
                event(
                    "contentBlockDelta",
                    json!({"contentBlockIndex":0,"delta":{"text":"ok"}}),
                ),
                event("contentBlockStop", json!({"contentBlockIndex":0})),
                event("messageStop", json!({"stopReason":reason})),
            ]
            .concat();
            let r = exchange(200, reply);
            assert!(
                r.message.fields["stop_reason"] == expected,
                "unexpected Bedrock finish"
            );
        }
    });
}

fn registered(aws: bool) -> crate::registry::Binding {
    registered_with_window(aws, 0)
}

fn registered_with_window(aws: bool, window: u64) -> crate::registry::Binding {
    use crate::registry::{Credentials, Grant, MemoryStore, Models};
    let store = Arc::new(MemoryStore::default());
    let (p, api, m) = if aws {
        (
            "amazon-bedrock",
            "bedrock-converse-stream",
            "global.xai.grok-4.6",
        )
    } else {
        ("openai", "openai-responses", "gpt-6-luna")
    };
    let mut model = crate::models::Model::new(p, m);
    model.context_window = window;
    model.extra.insert("api".into(), json!(api));
    let mut models = Models::with_catalog(vec![model]);
    models.set_credentials(Arc::new(Credentials::new(store.clone())));
    let b = models.bind(p, api, m, "user", "fixture").unwrap();
    store
        .install(b.scope(), Grant::new("synthetic-marker", None).unwrap())
        .unwrap();
    b
}

fn sse_answer(text: &str) -> Vec<u8> {
    let delta = json!({"type":"response.output_text.delta","delta":text});
    let done = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":4,"output_tokens":3,"total_tokens":7}}});
    format!("data: {delta}\n\ndata: {done}\n\n").into_bytes()
}

#[test]
fn registry_transport_loopback_both_protocols() {
    isolated(|online| {
        for aws in [false, true] {
            let b = registered(aws);
            let abort = AtomicBool::new(false);
            if !online {
                assert!(matches!(
                    dispatch_registered(&b, &[user()], &[], 64, &abort),
                    Err(crate::registry::Error::Unsupported)
                ));
                continue;
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let until = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    if let Ok((s, _)) = listener.accept() {
                        break s;
                    }
                    assert!(std::time::Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(5));
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut r = BufReader::new(&stream);
                let mut h = String::new();
                while !h.ends_with("\r\n\r\n") {
                    assert!(r.read_line(&mut h).unwrap() > 0)
                }
                assert_eq!(header(&h, "authorization"), Some("Bearer synthetic-marker"));
                let mut buf = vec![0; header(&h, "content-length").unwrap().parse().unwrap()];
                r.read_exact(&mut buf).unwrap();
                let body: Value = serde_json::from_slice(&buf).unwrap();
                let (mime, bytes) = if aws {
                    assert!(h.starts_with("POST /model/global.xai.grok-4.6/converse-stream "));
                    assert_eq!(body["inferenceConfig"]["maxTokens"], 64);
                    assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
                    ("application/vnd.amazon.eventstream", answer(" marker\n"))
                } else {
                    assert!(h.starts_with("POST /v1/responses "));
                    assert_eq!(body["model"], "gpt-6-luna");
                    assert_eq!(body["max_output_tokens"], 64);
                    assert_eq!(body["store"], false);
                    ("text/event-stream", sse_answer(" marker\n"))
                };
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).unwrap();
                stream.write_all(&bytes).unwrap();
            });
            let response = super::super::registered::dispatch_via(
                &b,
                &[user()],
                &[],
                64,
                &abort,
                |mut request, body, abort, receive| {
                    let origin = if aws {
                        "https://bedrock-runtime.us-east-1.amazonaws.com"
                    } else {
                        "https://api.openai.com"
                    };
                    let path = request.url.strip_prefix(origin).unwrap();
                    request.url = format!("http://{addr}{path}");
                    transport::post(&request, body, abort, receive).0
                },
            );
            server.join().unwrap();
            let r = response.unwrap();
            assert_eq!(r.message.text(), " marker\n");
            assert_eq!(r.message.fields["model"], b.model());
            assert_eq!(r.message.fields["stop_reason"], "stop");
            assert_eq!(r.message.fields["usage"]["total_tokens"], 7);
            assert_eq!(r.events.first(), Some(&"start"));
            assert_eq!(r.events.last(), Some(&"done"));
        }
    });
}

#[test]
fn registry_transport_fails_closed() {
    use crate::registry::Error as E;
    isolated(|online| {
        if !online {
            return;
        }
        for aws in [true, false] {
            let b = registered(aws);
            assert!(matches!(
                dispatch_registered(&b, &[user()], &[], 32, &AtomicBool::new(true)),
                Err(E::Cancelled)
            ));
            for bad in [false, true] {
                let mut bytes = if aws {
                    answer("synthetic-marker")
                } else {
                    sse_answer("synthetic-marker")
                };
                if bad {
                    if aws {
                        bytes[8] ^= 1;
                    } else {
                        bytes.truncate(14);
                    }
                }
                let result = super::super::registered::dispatch_via(
                    &b,
                    &[user()],
                    &[],
                    32,
                    &AtomicBool::new(false),
                    |_, _, _, recv| {
                        for chunk in bytes.chunks(3) {
                            if !recv(chunk) {
                                return Verdict::Stopped;
                            }
                        }
                        Verdict::Answered
                    },
                );
                assert!(matches!(result, Err(E::Transport)));
            }
            let refused = super::super::registered::dispatch_via(
                &b,
                &[user()],
                &[],
                32,
                &AtomicBool::new(false),
                |_, _, _, _| Verdict::Refused {
                    status: 429,
                    retry_after: None,
                },
            );
            assert!(matches!(refused, Err(E::Provider(429))));
        }
        let other = crate::registry::Models::default()
            .bind("together", "openai-completions", "m", "user", "account")
            .unwrap();
        assert!(matches!(
            dispatch_registered(&other, &[user()], &[], 32, &AtomicBool::new(false)),
            Err(E::Unsupported)
        ));
    });
}

#[test]
fn registry_rejects_inconsistent_responses_items() {
    isolated(|online| {
        if !online {
            return;
        }
        let text = |s: &str| json!({"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":s}]});
        let call = |id: &str| json!({"type":"function_call","id":"item","call_id":id,"name":"read","arguments":"{}"});
        for (kind, first, last) in [
            ("response.output_item.done", text("first"), text("last")),
            ("response.output_item.added", call("one"), call("two")),
        ] {
            let early = json!({"type":kind,"output_index":0,"item":first});
            let done = json!({"type":"response.completed","response":{"status":"completed","id":"r","output":[last]}});
            let bytes = format!("data: {early}\n\ndata: {done}\n\n");
            let result = super::super::registered::dispatch_via(
                &registered(false),
                &[user()],
                &tools(),
                64,
                &AtomicBool::new(false),
                |_, _, _, recv| {
                    if recv(bytes.as_bytes()) {
                        Verdict::Answered
                    } else {
                        Verdict::Stopped
                    }
                },
            );
            assert!(
                matches!(result, Err(crate::registry::Error::Transport)),
                "{kind}"
            );
        }
    });
}

#[test]
fn registry_rejects_unclosed_bedrock_blocks() {
    isolated(|online| {
        if !online {
            return;
        }
        for delta in [
            json!({"text":"answer"}),
            json!({"reasoningContent":{"text":"synthetic"}}),
        ] {
            let bytes = [
                event(
                    "contentBlockDelta",
                    json!({"contentBlockIndex":0,"delta":delta}),
                ),
                event("messageStop", json!({"stopReason":"end_turn"})),
            ]
            .concat();
            let result = super::super::registered::dispatch_via(
                &registered(true),
                &[user()],
                &[],
                64,
                &AtomicBool::new(false),
                |_, _, _, recv| {
                    if recv(&bytes) {
                        Verdict::Answered
                    } else {
                        Verdict::Stopped
                    }
                },
            );
            assert!(matches!(result, Err(crate::registry::Error::Transport)));
        }
    });
}

#[test]
fn registry_reserves_requested_output_for_both_routes() {
    isolated(|online| {
        if !online {
            return;
        }
        for aws in [false, true] {
            for remaining in [15, 16] {
                let binding = registered_with_window(aws, 64 + remaining);
                let history: Vec<Message> = serde_json::from_value(json!([
                    {"role":"system","content":"a".repeat(32)},
                    {"role":"user","content":"b".repeat(32)}
                ]))
                .unwrap();
                let mut sent = false;
                let result = super::super::registered::dispatch_via(
                    &binding,
                    &history,
                    &[],
                    64,
                    &AtomicBool::new(false),
                    |_, _, _, _| {
                        sent = true;
                        Verdict::Cancelled
                    },
                );
                assert_eq!(sent, remaining == 16, "aws={aws}, remaining={remaining}");
                if !sent {
                    assert!(matches!(result, Err(crate::registry::Error::Invalid)));
                }
            }
        }
    });
}

fn constrained_request(socket: &std::net::TcpStream) -> Value {
    let mut reader = BufReader::new(socket).take(16 * 1024);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).unwrap() > 0);
    }
    let size: usize = header(&head, "content-length").unwrap().parse().unwrap();
    assert!(size <= 1024 * 1024);
    let mut bytes = vec![0; size];
    reader.into_inner().read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn mandatory_rules_are_system_only_and_scoped_to_one_send() {
    isolated(|online| {
        if !online {
            return;
        }
        for aws in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let client: Box<dyn Model> = if aws {
                Box::new(
                    Bedrock::loopback("global.xai.grok-4.6", port)
                        .unwrap()
                        .with_instructions("base"),
                )
            } else {
                Box::new(
                    OpenAi::loopback("gpt-6-luna", port)
                        .unwrap()
                        .with_instructions("base"),
                )
            };
            let server = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                for expected in ["base\n\nDo not publish", "base", "base\n\nDo not publish", "base"] {
                    let start = std::time::Instant::now();
                    let mut socket = loop {
                        if let Ok((s, _)) = listener.accept() {
                            break s;
                        }
                        assert!(start.elapsed() < Duration::from_secs(5));
                        std::thread::sleep(Duration::from_millis(5));
                    };
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let body = constrained_request(&socket);
                    assert_eq!(
                        body.to_string().matches("Do not publish").count(),
                        usize::from(expected != "base")
                    );
                    let (mime, data) = if aws {
                        assert_eq!(body["system"][0]["text"], expected);
                        assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
                        ("application/vnd.amazon.eventstream", answer("ok"))
                    } else {
                        assert!(matches!(
                            body["input"][0]["role"].as_str(),
                            Some("system" | "developer")
                        ));
                        assert_eq!(body["input"][0]["content"], expected);
                        assert_eq!(body["input"][1]["role"], "user");
                        ("text/event-stream", sse_answer("ok"))
                    };
                    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",data.len()).unwrap();
                    socket.write_all(&data).unwrap();
                }
            });
            let abort = AtomicBool::new(false);
            let response = client.stream_constrained(
                runtime::Call {
                    history: &[user()],
                    abort: &abort,
                    text: &mut |_| {},
                    thinking: None,
                    event: &mut |_| {},
                },
                "Do not publish",
            );
            assert_eq!(response.message.text(), "ok", "aws={aws}");
            assert_eq!(
                client
                    .respond(&[user()], &abort, &mut |_| {})
                    .message
                    .text(),
                "ok"
            );
            for rules in [Some("Do not publish"), None] {
                let (answer, usage) = client.stream_measured(
                    runtime::Call {
                        history: &[user()],
                        abort: &abort,
                        text: &mut |_| {},
                        thinking: None,
                        event: &mut |_| {},
                    },
                    rules,
                );
                assert_eq!(answer.message.text(), "ok");
                let usage = usage.expect("native measurement");
                assert_eq!((usage.prompt, usage.output), (Some(4), Some(3)));
            }
            server.join().unwrap();
        }
    });
}

#[test]
fn native_constraints_cannot_overrun_projected_request_capacity() {
    isolated(|online| {
        if !online {
            return;
        }
        for aws in [false, true] {
            // Unlisted models use 128k. The five-character user message
            // consumes two estimated tokens before reserving the minimum.
            let minimum = if aws { 1 } else { 16 };
            let exact = (128_000 - 2 - minimum) * 4;
            for (length, expected_send) in [(512_000, false), (exact + 1, false), (exact, true)] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                let port = listener.local_addr().unwrap().port();
                let model: Box<dyn Model> = if aws {
                    Box::new(Bedrock::loopback("unlisted.test", port).unwrap())
                } else {
                    Box::new(OpenAi::loopback("unlisted.test", port).unwrap())
                };
                let done = AtomicBool::new(false);
                let (reply, sent) = std::thread::scope(|scope| {
                    let server = scope.spawn(|| {
                        while !done.load(Ordering::SeqCst) {
                            if let Ok((mut socket, _)) = listener.accept() {
                                socket.set_nonblocking(false).unwrap();
                                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                                let body = constrained_request(&socket);
                                let cap = if aws {
                                    &body["inferenceConfig"]["maxTokens"]
                                } else {
                                    &body["max_output_tokens"]
                                };
                                assert_eq!(cap.as_u64(), Some(minimum as u64));
                                write!(socket, "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                                return true;
                            }
                            std::thread::sleep(Duration::from_millis(1))
                        }
                        assert!(listener.accept().is_err(), "late unexpected connection");
                        false
                    });
                    let reply = model.stream_constrained(
                        runtime::Call {
                            history: &[user()],
                            abort: &AtomicBool::new(false),
                            text: &mut |_| {},
                            thinking: None,
                            event: &mut |_| {},
                        },
                        &"x".repeat(length),
                    );
                    done.store(true, Ordering::SeqCst);
                    (reply, server.join().unwrap())
                });
                assert_eq!(sent, expected_send, "aws={aws} length={length}");
                assert_eq!(reply.message.fields["stop_reason"], "error");
                if !sent {
                    assert!(
                        reply.message.fields["error_message"]
                            .as_str()
                            .unwrap()
                            .contains("context window")
                    )
                }
            }
        }
    });
}

#[test]
fn conflicting_instruction_rows_are_never_merged_with_confirmed_rules() {
    for role in ["system", "developer"] {
        let mut row = user();
        row.role = role.into();
        assert!(mandatory_instructions("base", "rule", &[row]).is_none());
    }
}

#[test]
fn runner_binding_round_trips_without_secrets_or_urls() {
    use crate::openai::client::Client;
    isolated(|online| {
        if !online {
            return;
        }
        let client = Bedrock::new(MODEL, "", "local-probe").unwrap()
            .with_generation_params(json!({"max_tokens": 127})).unwrap();
        let expected_url = client.url.clone();
        let client = Client::from(client);
        let lower = Client::from(Bedrock::new(MODEL, "", "local-probe").unwrap()
            .with_generation_params(json!({"max_tokens": 32})).unwrap());
        assert_ne!(client.route(), lower.route());
        assert_ne!(client.identity("session"), lower.identity("session"));
        assert_eq!(client.flag(), "--bedrock");
        assert_eq!(client.route(), format!("rust-bedrock-v1/us-east-1/0/127/{MODEL}"));
        let identity = client.identity("session");
        assert_eq!(identity, json!(["session", "amazon-bedrock", [MODEL, "us-east-1", null, 127]]));
        let rotated = Client::from(Bedrock::new(MODEL, "us-east-1", "rotated").unwrap()
            .with_generation_params(json!({"max_tokens": 127})).unwrap());
        assert_eq!(identity, rotated.identity("session"));
        let other = Client::from(Bedrock::new(MODEL, "eu-west-1", "local-probe").unwrap());
        assert_ne!(identity, other.identity("session"));
        assert_ne!(client.route(), other.route());

        let mut frame = Vec::new();
        client.bootstrap(&mut frame).unwrap();
        assert!(!frame.windows(8).any(|bytes| bytes == b"https://"));
        for flag in ["--anthropic", "--openai"] {
            assert!(Client::receive(flag, frame.as_slice()).is_err());
        }
        for end in 0..frame.len() {
            assert!(Client::receive(client.flag(), &frame[..end]).is_err());
        }
        frame.push(42);
        let mut input = frame.as_slice();
        let received = Client::receive(client.flag(), &mut input).unwrap().unwrap();
        assert_eq!(input, &[42]);
        assert_eq!(received.identity("session"), identity);
        assert_eq!(received.route(), client.route());
        let Client::Bedrock(restored) = received else { panic!("wrong client") };
        assert_eq!(restored.url, expected_url);
        assert!(restored.bearer.as_ref() == "local-probe");
        assert_eq!(restored.body(&[user()]).unwrap()["inferenceConfig"]["maxTokens"], 127);
    });
}

#[test]
fn runner_rejects_untrusted_frames_and_unsupported_configuration() {
    isolated(|online| {
        let encode = |model: &str, region: &str, key: &str, port: u16| {
            let mut bytes = Vec::new();
            for field in ["bedrock-v1", model, region, key] {
                bytes.extend_from_slice(&(field.len() as u16).to_be_bytes());
                bytes.extend_from_slice(field.as_bytes());
            }
            bytes.extend_from_slice(&port.to_be_bytes());
            bytes.extend_from_slice(&0u64.to_be_bytes());
            bytes
        };
        for bad in [
            encode(MODEL, "https://host", "local-probe", 0),
            encode("../model", "us-east-1", "local-probe", 0),
            encode(MODEL, "us-east-1", LOCAL, 0),
            encode(MODEL, "us-east-1", LOCAL, 1234),
            encode(MODEL, "", "local-probe", 1234),
            encode(MODEL, "", LOCAL, 0),
        ] {
            assert!(Bedrock::receive(bad.as_slice()).is_err());
        }
        let frame = encode(MODEL, "", LOCAL, 1234);
        let result = Bedrock::receive(frame.as_slice());
        assert_eq!(result.is_ok(), online);
        if !online {
            assert!(Bedrock::receive(encode(MODEL, "us-east-1", "local-probe", 0).as_slice()).is_err());
            return;
        }
        let local = result.unwrap();
        assert_eq!(local.url, "http://127.0.0.1:1234/model/amazon.nova-lite-v1%3A0/converse-stream");
        let mut bytes = Vec::new();
        local.bootstrap(&mut bytes).unwrap();
        assert!(bytes == frame);
        for configured in [
            local.clone().with_tools(tools()).unwrap(),
            local.clone().with_instructions("constraints"),
            local.clone().with_generation_params(json!({"temperature": 0.5})).unwrap(),
            local.clone().with_generation_params(json!({"max_tokens": 0})).unwrap(),
            local.with_generation_params(json!({"max_tokens": "128"})).unwrap(),
        ] {
            let mut out = Vec::new();
            assert!(configured.bootstrap(&mut out).is_err());
            assert!(out.is_empty());
        }
    });
}
