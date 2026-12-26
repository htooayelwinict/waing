//! The session's thinking level in the provider request, as the Python
//! reference sends it. `fixtures/thinking_levels.json` is written by
//! `fixtures/thinking_levels_capture.py` from the unmodified Python functions,
//! for every OpenAI and Anthropic model of the bundled catalog and every level.
use serde_json::{Map, Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use waing_host::{contracts::Message, runtime::Model as _};
use waing_host::openai::{
    OpenAi,
    anthropic::Anthropic,
    providers::{Protocol, prepare::Target},
};

fn reference() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/thinking_levels.json")).unwrap()
}
fn target(row: &Value) -> Target {
    let (provider, model) = (row["provider"].as_str().unwrap(), row["model"].as_str().unwrap());
    let protocol = match provider {
        "openai" => Protocol::Responses,
        _ => Protocol::Anthropic,
    };
    Target::new(protocol, provider, model)
}
fn levels(row: &Value) -> impl Iterator<Item = (&String, &Value)> {
    row["levels"].as_object().unwrap().iter()
}
fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}
fn user(text: &str) -> Message {
    message(json!({"role":"user","content":text}))
}

#[test]
fn every_catalog_model_takes_the_levels_the_reference_gives_it() {
    let rows = reference();
    assert_eq!(rows.len(), 66, "the catalog changed: run the capture script again");
    for row in &rows {
        let t = target(row);
        assert_eq!(json!(t.thinking_levels()), row["supported"], "{}", row["model"]);
        for (level, expected) in levels(row) {
            assert_eq!(
                t.clamp_thinking(level),
                expected["clamped"].as_str().unwrap(),
                "{} at {level}",
                row["model"]
            );
        }
    }
}

#[test]
fn a_responses_request_names_the_level_as_the_reference_does() {
    for row in reference().iter().filter(|r| r["provider"] == "openai") {
        let t = target(row);
        for (level, expected) in levels(row) {
            assert_eq!(
                Value::Object(t.responses_reasoning(level)),
                expected["fields"],
                "{} at {level}",
                row["model"]
            );
        }
    }
}

#[test]
fn an_anthropic_request_thinks_as_the_reference_does() {
    for row in reference().iter().filter(|r| r["provider"] == "anthropic") {
        let t = target(row);
        for (level, expected) in levels(row) {
            for (max_tokens, expected) in expected["by_max_tokens"].as_object().unwrap() {
                let got = t.anthropic_thinking(level, max_tokens.parse().unwrap());
                let got = match got {
                    Ok((fields, beta)) => json!({
                        "fields": fields,
                        "beta": if beta { json!(["interleaved-thinking-2025-05-14"]) } else { json!([]) },
                    }),
                    Err(error) => json!({"error": error}),
                };
                assert_eq!(&got, expected, "{} at {level} with {max_tokens}", row["model"]);
            }
        }
    }
}

// ------------------------------------------------- through the two clients

/// One request to a local server: its head and body. `frames` is the answer.
fn exchange<R>(frames: Vec<Value>, ask: impl FnOnce(u16) -> R) -> (String, Value, R) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new((String::new(), Value::Null)));
    let log = seen.clone();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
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
        for frame in frames {
            let _ = write!(socket, "data: {frame}\n\n");
        }
    });
    let answer = ask(port);
    server.join().unwrap();
    let seen = seen.lock().unwrap();
    (seen.0.clone(), seen.1.clone(), answer)
}
/// Each item as it finishes, then the whole answer, as the provider sends them.
fn openai_answer(output: Value) -> Vec<Value> {
    let items = output.as_array().unwrap().iter().enumerate();
    let mut frames: Vec<Value> = items
        .map(|(index, item)| json!({"type":"response.output_item.done","output_index":index,"item":item}))
        .collect();
    frames.push(json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":output}}));
    frames
}
fn plain_openai() -> Vec<Value> {
    openai_answer(json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]))
}
fn anthropic_answer() -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]
}
fn fields(body: &Value, names: &[&str]) -> Map<String, Value> {
    let present = names.iter().filter_map(|n| Some(((*n).to_owned(), body.get(*n)?.clone())));
    present.collect()
}
fn expected_of(model: &str, level: &str) -> Value {
    let rows = reference();
    let row = rows.iter().find(|r| r["model"] == model).unwrap();
    row["levels"][level].clone()
}
fn after_a_tool() -> Vec<Message> {
    vec![
        user("read it"),
        message(json!({"role":"assistant","stop_reason":"toolUse","content":[
            {"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"notes.txt"}}]})),
        message(json!({"role":"toolResult","tool_call_id":"call_1","tool_name":"read",
            "is_error":false,"content":[{"type":"text","text":"alpha"}]})),
    ]
}

/// Both OpenAI request builders, at a level and at off.
#[test]
fn an_openai_client_sends_its_level_from_both_request_builders() {
    for history in [vec![user("hello")], after_a_tool()] {
        for (model, level) in [("gpt-5.4", "high"), ("gpt-5.4", "off"), ("gpt-5", "low"), ("gpt-4o", "high")] {
            let (_, body, answer) = exchange(plain_openai(), |port| {
                let client = OpenAi::loopback(model, port).unwrap().with_thinking(level);
                client.respond(&history, &AtomicBool::new(false), &mut |_| {})
            });
            assert_eq!(answer.message.text(), "ok");
            assert_eq!(
                Value::Object(fields(&body, &["reasoning", "include"])),
                expected_of(model, level)["fields"],
                "{model} at {level}"
            );
        }
    }
    // The value the reference sends for gpt-5.4 at high, spelt out once.
    assert_eq!(
        expected_of("gpt-5.4", "high")["fields"],
        json!({"reasoning":{"effort":"high","summary":"auto"},"include":["reasoning.encrypted_content"]})
    );
}

/// With thinking on, the reference keeps a reasoning item whole, as a thinking
/// block whose signature is the item, and sends it back before the call it
/// came with. With thinking off it keeps nothing (`openai_reply_replay.rs`).
#[test]
fn with_thinking_on_a_reasoning_item_is_kept_and_sent_back() {
    let reasoning = json!({"type":"reasoning","id":"rs_fake","encrypted_content":"enc",
        "summary":[{"type":"summary_text","text":"plan"},{"type":"summary_text","text":"more"}]});
    let call = json!({"type":"function_call","id":"fc_fake","call_id":"call_fake","name":"read",
        "arguments":"{\"path\":\"a\"}","status":"completed"});
    let tool = json!({"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}});
    let client = |port| {
        OpenAi::loopback("gpt-5.4", port).unwrap().with_tools(vec![tool.clone()]).unwrap().with_thinking("medium")
    };
    let mut history = vec![user("read a")];
    // As it finishes the item has no encrypted content yet; the final frame
    // has it, and the reference fills it in.
    let mut frames = openai_answer(json!([reasoning, call]));
    frames[0]["item"].as_object_mut().unwrap().remove("encrypted_content");
    let (_, _, called) = exchange(frames, |port| {
        client(port).respond(&history, &AtomicBool::new(false), &mut |_| {})
    });
    let content = called.message.fields["content"].as_array().unwrap().clone();
    assert_eq!(content.len(), 2, "{content:?}");
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "plan\n\nmore");
    let kept: Value = serde_json::from_str(content[0]["thinking_signature"].as_str().unwrap()).unwrap();
    assert_eq!(kept, reasoning);
    assert_eq!(content[1]["id"], "call_fake|fc_fake");
    history.push(called.message);
    history.push(message(json!({"role":"toolResult","tool_call_id":"call_fake|fc_fake","tool_name":"read",
        "is_error":false,"content":[{"type":"text","text":"alpha"}]})));
    let (_, body, _) = exchange(plain_openai(), |port| {
        client(port).respond(&history, &AtomicBool::new(false), &mut |_| {})
    });
    let items = body["input"].as_array().unwrap();
    let at = items.iter().position(|i| i["type"] == "reasoning").expect("the reasoning item goes back");
    assert_eq!(items[at], reasoning);
    assert_eq!((&items[at + 1]["type"], &items[at + 1]["id"]), (&json!("function_call"), &json!("fc_fake")));
}

fn beta(head: &str) -> Vec<&str> {
    head.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
        .map(|(_, value)| value.trim())
        .collect()
}

/// A model with a thinking budget, one that thinks adaptively, and off.
#[test]
fn an_anthropic_client_sends_its_level_in_the_body_and_the_beta_header() {
    for (model, level) in [
        ("claude-haiku-4-5", "medium"),
        ("claude-haiku-4-5", "off"),
        ("claude-opus-5", "minimal"),
        ("claude-opus-5", "off"),
    ] {
        let (head, body, answer) = exchange(anthropic_answer(), |port| {
            let client = Anthropic::loopback(model, port).unwrap().with_thinking(level);
            client.respond(&[user("hello")], &AtomicBool::new(false), &mut |_| {})
        });
        assert_eq!(answer.message.text(), "ok", "{model} at {level}");
        let max_tokens = body["max_tokens"].as_u64().unwrap().to_string();
        let expected = &expected_of(model, level)["by_max_tokens"][&max_tokens];
        assert!(expected.is_object(), "{model}: the fixture has no entry for {max_tokens}");
        assert_eq!(
            Value::Object(fields(&body, &["thinking", "output_config"])),
            expected["fields"],
            "{model} at {level}"
        );
        assert_eq!(json!(beta(&head)), expected["beta"], "{model} at {level}");
    }
    // Spelt out once: a budget of 8,192 for medium, and the beta header with it.
    assert_eq!(
        expected_of("claude-haiku-4-5", "medium")["by_max_tokens"]["64000"],
        json!({"fields":{"thinking":{"type":"enabled","budget_tokens":8192,"display":"summarized"}},
            "beta":["interleaved-thinking-2025-05-14"]})
    );
}

/// A budget needs room: under 2,048 tokens of output the reference refuses to
/// build the request, and nothing is sent.
#[test]
fn an_anthropic_budget_without_room_is_refused_before_anything_is_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let client = Anthropic::loopback("claude-haiku-4-5", port).unwrap().with_thinking("high");
    assert!(client.limit_output(2_000));
    let answer = client.respond(&[user("hello")], &AtomicBool::new(false), &mut |_| {});
    assert_eq!(answer.message.fields["stop_reason"], "error", "{:?}", answer.message);
    let text = answer.message.fields["error_message"].as_str().unwrap_or_default();
    assert!(text.contains("Anthropic manual thinking requires max_tokens >= 2048"), "{text}");
    assert!(listener.accept().is_err(), "a request was sent");
}

/// What comes back when Anthropic thinks: the thinking block is kept with its
/// signature, only the answer's text is shown, and the block goes back with
/// the next request.
#[test]
fn an_anthropic_thinking_block_is_kept_signed_and_sent_back() {
    let frames = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ];
    let client = |port| Anthropic::loopback("claude-haiku-4-5", port).unwrap().with_thinking("low");
    let mut history = vec![user("hello")];
    let mut shown = String::new();
    let (_, _, answer) = exchange(frames, |port| {
        client(port).respond(&history, &AtomicBool::new(false), &mut |text| shown.push_str(text))
    });
    assert_eq!(shown, "ok");
    let content = answer.message.fields["content"].as_array().unwrap().clone();
    assert_eq!(
        (&content[0]["type"], &content[0]["thinking"], &content[0]["thinking_signature"]),
        (&json!("thinking"), &json!("plan"), &json!("sig")),
        "{content:?}"
    );
    history.push(answer.message);
    history.push(user("again"));
    let (_, body, _) = exchange(anthropic_answer(), |port| {
        client(port).respond(&history, &AtomicBool::new(false), &mut |_| {})
    });
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({"type":"thinking","thinking":"plan","signature":"sig"})
    );
}

/// An answer of reasoning alone is an answer in the reference: whole it ends
/// the turn, cut at the output limit it says so. With thinking off the same
/// frames are an empty answer, as before.
#[test]
fn an_answer_of_reasoning_alone_is_kept_whole_or_cut() {
    let reasoning = json!({"type":"reasoning","id":"rs_fake","encrypted_content":"enc",
        "summary":[{"type":"summary_text","text":"plan"}]});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":reasoning});
    let whole = json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[reasoning]}});
    let cut = json!({"type":"response.incomplete","response":{"id":"resp","status":"incomplete",
        "incomplete_details":{"reason":"max_output_tokens"},"output":[reasoning]}});
    for (last, stop) in [(whole.clone(), "stop"), (cut, "length")] {
        let (_, _, answer) = exchange(vec![done.clone(), last], |port| {
            let client = OpenAi::loopback("gpt-5.4", port).unwrap().with_thinking("high");
            client.respond(&[user("think")], &AtomicBool::new(false), &mut |_| {})
        });
        let fields = &answer.message.fields;
        assert_eq!(fields["stop_reason"], stop, "{fields:?}");
        let content = fields["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "{content:?}");
        assert_eq!((&content[0]["type"], &content[0]["thinking"]), (&json!("thinking"), &json!("plan")));
        let kept: Value = serde_json::from_str(content[0]["thinking_signature"].as_str().unwrap()).unwrap();
        assert_eq!(kept, reasoning);
    }
    let (_, _, answer) = exchange(vec![done, whole], |port| {
        let client = OpenAi::loopback("gpt-5.4", port).unwrap();
        client.respond(&[user("think")], &AtomicBool::new(false), &mut |_| {})
    });
    assert_eq!(answer.message.fields["stop_reason"], "error");
    let error = answer.message.fields["error_message"].as_str().unwrap_or_default();
    assert!(error.contains("empty response"), "{error}");
}

/// The reference makes a thinking block from the item's own frame. An item
/// that is only listed in the final frame has none there, and none here.
#[test]
fn a_reasoning_item_that_never_finished_on_its_own_is_not_kept() {
    let output = json!([
        {"type":"reasoning","id":"rs_fake","encrypted_content":"enc","summary":[]},
        {"type":"message","id":"msg_fake","content":[{"type":"output_text","text":"ok"}]},
    ]);
    let last = json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":output}});
    let (_, _, answer) = exchange(vec![last], |port| {
        let client = OpenAi::loopback("gpt-5.4", port).unwrap().with_thinking("high");
        client.respond(&[user("think")], &AtomicBool::new(false), &mut |_| {})
    });
    let content = answer.message.fields["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "{content:?}");
    assert_eq!(content[0]["type"], "text");
}
