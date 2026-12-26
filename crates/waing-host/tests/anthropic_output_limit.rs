//! The output an Anthropic request asks for, and its system text, as the Python
//! reference sends them (`provider_request._requested_max_tokens`,
//! `context_estimate.clamp_max_tokens_to_context`). The live run of 2026-12-18
//! recorded 128,000 and a system block from Python, 4,096 and none from Rust.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use waing_host::{contracts::Message, models::Model};
use waing_host::openai::{
    anthropic::Anthropic,
    providers::{
        Protocol,
        prepare::{Target, prepare_for},
    },
};

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text})).unwrap()
}
fn system(text: &str) -> Message {
    serde_json::from_value(json!({"role":"system","content":text})).unwrap()
}
fn target(model: &str) -> Target {
    Target::new(Protocol::Anthropic, "anthropic", model)
}
fn custom(max_tokens: u64, context_window: u64) -> Target {
    let mut model = Model::new("anthropic", "claude-custom");
    (model.max_tokens, model.context_window) = (max_tokens, context_window);
    Target::from_model(Protocol::Anthropic, &model)
}

#[test]
fn a_request_asks_for_the_models_own_output_limit() {
    for (model, limit) in [
        ("claude-haiku-5-5", 128_000),
        ("claude-haiku-4-5", 64_000),
        // Not in the catalog: the reference gives such a model 8,192.
        ("claude-unlisted-9", 8_192),
    ] {
        let body = prepare_for(&target(model), &[user("hello")], &[]).unwrap();
        assert_eq!(body["max_tokens"], limit, "{model}");
    }
}

#[test]
fn a_nearly_full_context_leaves_less_output() {
    // 20,000 characters are 5,000 tokens by the reference's estimate.
    let long = user(&"x".repeat(20_000));
    let t = custom(8_000, 12_000);
    // 12,000 - 5,000 - 4,096 safety = 2,904.
    assert_eq!(t.output_limit(std::slice::from_ref(&long), &[]), 2_904);
    // The system text and the tools count too.
    let with_system = [system(&"s".repeat(4_000)), long.clone()];
    assert_eq!(t.output_limit(&with_system, &[]), 1_904);
    let tools = [json!({"name":"read","description":"d","parameters":{}})];
    let cost = (serde_json::to_string(&json!(tools)).unwrap().len() as u64).div_ceil(4);
    assert_eq!(t.output_limit(std::slice::from_ref(&long), &tools), 2_904 - cost);
    // Never less than one token, and room to spare changes nothing.
    assert_eq!(custom(8_000, 6_000).output_limit(std::slice::from_ref(&long), &[]), 1);
    assert_eq!(custom(8_000, 200_000).output_limit(std::slice::from_ref(&long), &[]), 8_000);
    // An unknown window cannot be clamped against, and the fallback limit of
    // an unlisted model is sent as it is.
    assert_eq!(custom(8_000, 0).output_limit(std::slice::from_ref(&long), &[]), 8_000);
    assert_eq!(custom(0, 6_000).output_limit(std::slice::from_ref(&long), &[]), 4_096);
    // What the provider counted for the last answer stands for everything up
    // to it, the system text included; only what came after is estimated.
    let answered: Vec<Message> = serde_json::from_value(json!([
        {"role":"system","content":"s".repeat(4_000)},
        {"role":"user","content":"x".repeat(20_000)},
        {"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"stop",
         "usage":{"input":6_000,"cache_read":500,"cache_write":0,"output":9}},
        {"role":"user","content":"abcd"},
    ]))
    .unwrap();
    // 12,000 - (6,500 + 1) - 4,096.
    assert_eq!(t.output_limit(&answered, &[]), 1_403);
    let body = prepare_for(&t, std::slice::from_ref(&long), &[]).unwrap();
    assert_eq!(body["max_tokens"], 2_904);
}

/// One request to a local server; its body.
fn sent(client: impl FnOnce(u16) -> Anthropic, history: &[Message]) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Value::Null));
    let log = seen.clone();
    let server = std::thread::spawn(move || {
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
        let mut body = vec![0; length];
        socket.read_exact(&mut body).unwrap();
        *log.lock().unwrap() = serde_json::from_slice(&body).unwrap();
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        for frame in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ] {
            let _ = write!(socket, "data: {frame}\n\n");
        }
    });
    let response = client(port).respond(history, &AtomicBool::new(false), &mut |_| {});
    server.join().unwrap();
    assert_eq!(response.message.text(), "ok");
    seen.lock().unwrap().take()
}

/// The first request of the recorded Python run (`read-print`), without its
/// tools: the same prompt, a system block, the model's limit.
#[test]
fn the_client_sends_its_instructions_and_the_models_limit() {
    let prompt = "Use the read tool to read notes.txt, then reply with only its third line.";
    let cached = json!({"type":"ephemeral"});
    let body = sent(
        |port| {
            Anthropic::loopback("claude-haiku-5-5", port)
                .unwrap()
                .with_instructions("You are an expert coding assistant operating inside Waing.")
        },
        &[user(prompt)],
    );
    assert_eq!(
        body,
        json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 128_000,
            "stream": true,
            "system": [{"type":"text","text":"You are an expert coding assistant operating inside Waing.","cache_control":cached}],
            "messages": [{"role":"user","content":[{"type":"text","text":prompt,"cache_control":cached}]}],
        })
    );
}

#[test]
fn a_history_with_its_own_system_text_keeps_it_and_none_is_sent_without_instructions() {
    let body = sent(
        |port| Anthropic::loopback("claude-haiku-5-5", port).unwrap().with_instructions("mine"),
        &[system("theirs"), user("hello")],
    );
    assert_eq!(body["system"][0]["text"], "theirs");
    assert_eq!(body["system"].as_array().unwrap().len(), 1);
    let body = sent(|port| Anthropic::loopback("claude-haiku-5-5", port).unwrap(), &[user("hello")]);
    assert_eq!(body.get("system"), None);
}

/// claude-haiku-4-5: 64,000 of output in a window of 200,000. This history
/// is estimated at 186,000 tokens, which leaves 200,000 - 186,000 - 4,096.
#[test]
fn the_client_asks_for_no_more_than_the_context_leaves() {
    use waing_host::runtime::Model as _;
    let long = [user(&"x".repeat(744_000))];
    let haiku = |port| Anthropic::loopback("claude-haiku-4-5", port).unwrap();
    assert_eq!(sent(haiku, &long)["max_tokens"], 9_904);
    // A lowered limit above the room left does not raise the request.
    let body = sent(
        |port| {
            let client = haiku(port);
            assert!(client.limit_output(50_000));
            client
        },
        &long,
    );
    assert_eq!(body["max_tokens"], 9_904);
    let body = sent(
        |port| {
            let client = haiku(port);
            assert!(client.limit_output(2_000));
            client
        },
        &long,
    );
    assert_eq!(body["max_tokens"], 2_000);
}

#[test]
fn a_lowered_limit_and_a_full_context_both_hold() {
    use waing_host::runtime::Model as _;
    let body = sent(
        |port| {
            let client = Anthropic::loopback("claude-haiku-5-5", port).unwrap();
            assert!(!client.limit_output(128_000), "already the limit");
            assert!(client.limit_output(2_000));
            client
        },
        &[user("hello")],
    );
    assert_eq!(body["max_tokens"], 2_000);
}
