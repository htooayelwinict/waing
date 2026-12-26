//! What every OpenAI Responses request carries besides the conversation, as the
//! Python reference sends it (`transport_families/responses.py`). The live run of
//! 2026-12-18 recorded `max_output_tokens` 128000 and `reasoning.effort` "none"
//! from Python on gpt-6-luna, and neither from Rust (L1-1, L1-2).
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use waing_host::contracts::Message;
use waing_host::openai::OpenAi;

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}
fn user(text: &str) -> Message {
    message(json!({"role":"user","content":text}))
}
/// A turn after a tool result, which takes the other request builder.
fn after_a_tool() -> Vec<Message> {
    vec![
        user("read it"),
        message(json!({"role":"assistant","stop_reason":"toolUse","content":[
            {"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"notes.txt"}}]})),
        message(json!({"role":"toolResult","tool_call_id":"call_1","tool_name":"read",
            "is_error":false,"content":[{"type":"text","text":"alpha"}]})),
    ]
}

/// One request to a local server: its head and its body.
fn sent(client: impl FnOnce(u16) -> OpenAi, history: &[Message]) -> (String, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new((String::new(), Value::Null)));
    let log = seen.clone();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "expected request never arrived");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let (mut head, mut byte) = (vec![], [0]);
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let length: usize = head
            .to_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut body = vec![0; length];
        socket.read_exact(&mut body).unwrap();
        *log.lock().unwrap() = (head, serde_json::from_slice(&body).unwrap());
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        for frame in [
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
                {"type":"message","content":[{"type":"output_text","text":"ok"}]}]}}),
        ] {
            let _ = write!(socket, "data: {frame}\n\n");
        }
    });
    let response = client(port).respond(history, &AtomicBool::new(false), &mut |_| {});
    let received = server.join();
    assert_eq!(response.message.text(), "ok", "{:?}", response.message.fields.get("error_message"));
    received.unwrap();
    let seen = seen.lock().unwrap();
    (seen.0.clone(), seen.1.clone())
}
fn header<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect()
}

/// L1-2 and L1-1, both request builders: the first request of a turn and the
/// one after a tool result.
#[test]
fn a_listed_model_is_asked_for_its_output_limit_and_told_that_thinking_is_off() {
    for history in [vec![user("hello")], after_a_tool()] {
        // o4-mini reasons and its catalog entry has no level names at all.
        let limits = [("gpt-6-luna", 128_000), ("gpt-5.4", 128_000), ("o4-mini", 100_000)];
        for (model, limit) in limits {
            let (_, body) = sent(|port| OpenAi::loopback(model, port).unwrap(), &history);
            assert_eq!(body["max_output_tokens"], limit, "{model}");
            assert_eq!(body["reasoning"], json!({"effort":"none"}), "{model}");
            // Nothing of a thinking request, and no cache key without a chat ID.
            assert_eq!(body.get("include"), None, "{model}");
            assert_eq!(body.get("prompt_cache_key"), None, "{model}");
            assert_eq!(body["store"], false);
        }
    }
}

#[test]
fn a_model_that_does_not_reason_or_has_no_word_for_off_gets_no_reasoning_field() {
    for (model, limit) in [
        // Does not reason.
        ("gpt-4o", Some(16_384)),
        // Reasons, but its catalog entry says there is no "off" to send.
        ("gpt-5", Some(128_000)),
        // Not in the catalog: the reference gives such a model 8,192 of output
        // in a window of 128,000, and no reasoning.
        ("gpt-unlisted-9", Some(8_192)),
    ] {
        let (_, body) = sent(|port| OpenAi::loopback(model, port).unwrap(), &[user("hello")]);
        assert_eq!(body.get("reasoning"), None, "{model}");
        assert_eq!(body.get("max_output_tokens").and_then(Value::as_u64), limit, "{model}");
    }
}

/// gpt-4o: 16,384 of output in a window of 128,000. 440,000 characters are
/// estimated at 110,000 tokens, which leaves 128,000 - 110,000 - 4,096.
#[test]
fn a_nearly_full_context_lowers_the_limit_but_never_under_sixteen() {
    let (_, body) =
        sent(|port| OpenAi::loopback("gpt-4o", port).unwrap(), &[user(&"x".repeat(440_000))]);
    assert_eq!(body["max_output_tokens"], 13_904);
    // The instructions count too: 8,000 characters are 2,000 tokens.
    let (_, body) = sent(
        |port| OpenAi::loopback("gpt-4o", port).unwrap().with_instructions(&"s".repeat(8_000)),
        &[user(&"x".repeat(440_000))],
    );
    assert_eq!(body["max_output_tokens"], 11_904);
    // The safety reserve exhausts the estimate, but 16 tokens still fit.
    let (_, body) =
        sent(|port| OpenAi::loopback("gpt-4o", port).unwrap(), &[user(&"x".repeat(500_000))]);
    assert_eq!(body["max_output_tokens"], 16);
}

#[test]
fn an_oversized_projection_never_sends_even_the_minimum_output() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let client = OpenAi::loopback("gpt-4o", listener.local_addr().unwrap().port()).unwrap();
    let response = client.respond(
        &[user(&"x".repeat(520_000))], &AtomicBool::new(false), &mut |_| {},
    );
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(response.message.fields["error_message"], "Request exceeds the context window");
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
}

/// The chat's ID is the cache key and the affinity headers, the same on every
/// request of the chat and different for another chat.
#[test]
fn a_chat_id_is_the_cache_key_and_the_affinity_headers() {
    let id = "0198c0de-7a11-7c3e-9b1a-5e55104c4a7e";
    let client = |port| OpenAi::loopback("gpt-6-luna", port).unwrap().with_session(id).unwrap();
    for history in [vec![user("hello")], after_a_tool()] {
        let (head, body) = sent(client, &history);
        assert_eq!(body["prompt_cache_key"], id);
        assert_eq!(header(&head, "x-client-request-id"), [id]);
        assert_eq!(header(&head, "session_id"), [id]);
    }
    let other = "another-chat";
    let (head, body) = sent(
        |port| OpenAi::loopback("gpt-6-luna", port).unwrap().with_session(other).unwrap(),
        &[user("hello")],
    );
    assert_eq!(body["prompt_cache_key"], other);
    assert_eq!(header(&head, "session_id"), [other]);
    // Without one, neither is sent.
    let (head, body) = sent(|port| OpenAi::loopback("gpt-6-luna", port).unwrap(), &[user("hello")]);
    assert_eq!(body.get("prompt_cache_key"), None);
    assert!(header(&head, "x-client-request-id").is_empty() && header(&head, "session_id").is_empty());
}

#[test]
fn a_long_chat_id_is_cut_for_the_key_only_and_a_broken_one_is_refused() {
    let long = "a".repeat(100);
    let (head, body) = sent(
        |port| OpenAi::loopback("gpt-6-luna", port).unwrap().with_session(&long).unwrap(),
        &[user("hello")],
    );
    assert_eq!(body["prompt_cache_key"], "a".repeat(64));
    assert_eq!(header(&head, "session_id"), [long.as_str()]);
    assert_eq!(header(&head, "x-client-request-id"), [long.as_str()]);
    // A replay profile stands for another provider and takes no chat ID.
    let profile = OpenAi::profile_loopback("anthropic", "claude-haiku-4-5", 9).unwrap();
    assert!(profile.with_session("chat").is_err());
    let client = || OpenAi::loopback("gpt-6-luna", 9).unwrap();
    for id in ["", "a b", "a\r\nX-Injected: 1", "a\nb", "caf\u{e9}", &"a".repeat(129)] {
        assert!(client().with_session(id).is_err(), "{id:?}");
    }
}

/// The tool definitions and the system text count on the path after a tool
/// result too. gpt-4o: 128,000 - 4,096 leaves 123,904 for the request.
#[test]
fn the_limit_counts_the_tools_and_the_instructions_on_both_paths() {
    let tools = vec![json!({"name":"read","description":"d".repeat(40_000),"parameters":{"type":"object","properties":{}}})];
    let cost = (serde_json::to_string(&json!(tools)).unwrap().len() as u64).div_ceil(4);
    let instructions = "s".repeat(8_000);
    // 440,000 characters of prompt are 110,000 tokens; the instructions 2,000.
    let first = [user(&"x".repeat(440_000))];
    let client = |port| {
        OpenAi::loopback("gpt-4o", port)
            .unwrap()
            .with_tools(tools.clone())
            .unwrap()
            .with_instructions(&instructions)
    };
    let (_, body) = sent(client, &first);
    assert_eq!(body["max_output_tokens"], 123_904 - 110_000 - 2_000 - cost);
    assert!(cost > 10_000, "the tools matter in this case: {cost}");
    // After a tool result the other builder writes the body.
    let mut later = after_a_tool();
    later[0] = user(&"x".repeat(440_000));
    let (_, plain) = sent(|port| OpenAi::loopback("gpt-4o", port).unwrap(), &later);
    let (_, full) = sent(client, &later);
    let without = plain["max_output_tokens"].as_u64().unwrap();
    assert!(without < 16_384, "clamped: {without}");
    assert_eq!(full["max_output_tokens"], without - 2_000 - cost);
}

/// A summary is asked for without a limit and without the chat's ID, as the
/// reference does; the word for thinking off still goes.
#[test]
fn the_summary_client_sends_no_limit_and_no_chat_id() {
    let (head, body) = sent(
        |port| {
            OpenAi::loopback("gpt-6-luna", port)
                .unwrap()
                .with_session("chat-1")
                .unwrap()
                .without_output_limit()
        },
        &[user(&"x".repeat(400_000))],
    );
    assert_eq!(body.get("max_output_tokens"), None);
    assert_eq!(body.get("prompt_cache_key"), None);
    assert!(header(&head, "session_id").is_empty());
    assert_eq!(body["reasoning"], json!({"effort":"none"}));
}

#[test]
fn luna_reserves_room_for_dense_numeric_input_before_sending() {
    // The native caller keeps 4,096 tokens free after the output allowance.
    for (fields, requested, expected) in [
        (132_750, 128_000, 2404),
        (132_750, 4096, 2404),
        (131_904, 4096, 4096),
    ] {
        let history = [user(&"1,".repeat(fields))];
        let (_, body) = sent(
            |port| {
                OpenAi::loopback("gpt-6-luna", port)
                    .unwrap()
                    .with_generation_params(json!({"max_tokens": requested}))
                    .unwrap()
            },
            &history,
        );
        assert_eq!(body["max_output_tokens"], expected);
    }
}

#[test]
fn luna_preserves_output_margin_for_many_short_text_rows() {
    let history = [user(&"pad\n".repeat(132_750))];
    let (_, body) = sent(
        |port| {
            OpenAi::loopback("gpt-6-luna", port)
                .unwrap()
                .with_generation_params(json!({"max_tokens": 32_768}))
                .unwrap()
        },
        &history,
    );
    assert_eq!(body["max_output_tokens"], 2404);
}
