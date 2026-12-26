//! What the client keeps of an OpenAI answer is what it sends back, as the
//! Python reference does (`responses_stream.py`, `responses_translation.py`).
//! The live run of 2026-12-18 (L1-4, `requests/reopen.{python,rust}.r1.1.json`):
//! Python sent the answer back with the provider's `id: msg_…`,
//! `phase: final_answer` and the call's `id: fc_…`; Rust sent `msg_waing_3`
//! and no call item ID.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use waing_host::contracts::Message;
use waing_host::{
    r#loop::StreamEvent,
    openai::OpenAi,
    runtime::{Call, Model},
};

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}
fn user(text: &str) -> Message {
    message(json!({"role":"user","content":text}))
}
fn read_tool() -> Value {
    json!({"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})
}
fn result_of(call: &Value, text: &str) -> Message {
    message(json!({"role":"toolResult","tool_call_id":call["id"],"tool_name":call["name"],
        "is_error":false,"content":[{"type":"text","text":text}]}))
}
fn blocks(m: &Message) -> &Vec<Value> {
    m.fields["content"].as_array().unwrap()
}

/// A local server that answers each request with the next output list, and
/// keeps every request body.
struct Fake {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
}
fn fake(answers: Vec<Value>) -> Fake {
    fake_frames(
        answers
            .into_iter()
            .map(|output| {
                let mut frames: Vec<Value> = output
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, item)| item_done(index, item))
                    .collect();
                frames.push(completed(Some(output)));
                frames
            })
            .collect(),
    )
}
fn item_done(index: usize, item: &Value) -> Value {
    json!({"type":"response.output_item.done","output_index":index,"item":item})
}
fn completed(output: Option<Value>) -> Value {
    let mut frame =
        json!({"type":"response.completed","response":{"id":"resp","status":"completed"}});
    if let Some(output) = output {
        frame["response"]["output"] = output;
    }
    frame
}
fn fake_frames(answers: Vec<Vec<Value>>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(vec![]));
    let log = bodies.clone();
    std::thread::spawn(move || {
        for frames in answers {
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
            log.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            for frame in frames {
                let _ = write!(socket, "data: {frame}\n\n");
            }
        }
    });
    Fake { port, bodies }
}
fn ask(client: &OpenAi, history: &[Message]) -> Message {
    let response = client.respond(history, &AtomicBool::new(false), &mut |_| {});
    assert_ne!(response.message.fields["stop_reason"], "error", "{:?}", response.message);
    response.message
}
/// The input items of a request, without the instructions and user messages.
fn replayed(body: &Value) -> Vec<Value> {
    let items = body["input"].as_array().unwrap().iter();
    items
        .filter(|i| !matches!(i["role"].as_str(), Some("user" | "developer" | "system")) || i.get("type").is_some())
        .cloned()
        .collect()
}

/// The recorded reopen chat: a tool call, its result, the final answer, and a
/// new question.
#[test]
fn an_answer_and_its_call_go_back_with_the_providers_ids_and_phase() {
    let server = fake(vec![
        json!([{"type":"function_call","id":"fc_fake","call_id":"call_fake","name":"read",
            "arguments":"{\"path\":\"notes.txt\"}","status":"completed"}]),
        json!([{"type":"message","id":"msg_fake","role":"assistant","status":"completed",
            "phase":"final_answer","content":[{"type":"output_text","text":"charlie","annotations":[]}]}]),
        json!([{"type":"message","id":"msg_last","content":[{"type":"output_text","text":"notes.txt"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let mut history = vec![user("read notes.txt")];
    let called = ask(&client, &history);
    // What the chat file keeps, in the reference's forms.
    let call = blocks(&called)[0].clone();
    assert_eq!(call["id"], "call_fake|fc_fake");
    history.push(called);
    history.push(result_of(&call, "alpha\nbravo\ncharlie\n"));
    let answered = ask(&client, &history);
    assert_eq!(
        blocks(&answered)[0]["text_signature"].as_str(),
        Some(r#"{"v":1,"id":"msg_fake","phase":"final_answer"}"#),
        "the exact bytes: v, id, phase, no spaces"
    );
    history.push(answered);
    history.push(user("which file?"));
    ask(&client, &history);

    let bodies = server.bodies.lock().unwrap();
    assert_eq!(
        replayed(&bodies[2]),
        vec![
            json!({"type":"function_call","call_id":"call_fake","name":"read",
                "arguments":"{\"path\":\"notes.txt\"}","id":"fc_fake"}),
            json!({"type":"function_call_output","call_id":"call_fake",
                "output":"alpha\nbravo\ncharlie\n"}),
            json!({"type":"message","role":"assistant","status":"completed","id":"msg_fake",
                "phase":"final_answer",
                "content":[{"type":"output_text","text":"charlie","annotations":[]}]}),
        ]
    );
}

/// A chat without tools takes the other request builder.
#[test]
fn a_plain_answer_goes_back_with_the_providers_id() {
    let server = fake(vec![
        json!([{"type":"message","id":"msg_fake","content":[{"type":"output_text","text":"one"}]}]),
        json!([{"type":"message","id":"msg_last","content":[{"type":"output_text","text":"two"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let mut history = vec![user("first")];
    let answered = ask(&client, &history);
    // No phase from the provider, or one the reference does not know: none kept.
    assert_eq!(
        blocks(&answered)[0]["text_signature"].as_str(),
        Some(r#"{"v":1,"id":"msg_fake"}"#)
    );
    history.push(answered);
    history.push(user("second"));
    ask(&client, &history);
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(
        replayed(&bodies[1]),
        vec![json!({"type":"message","role":"assistant","status":"completed","id":"msg_fake",
            "content":[{"type":"output_text","text":"one","annotations":[]}]})]
    );
}

/// Two answer items are two blocks, each with its own ID, as in the reference.
#[test]
fn each_answer_item_keeps_its_own_id() {
    let server = fake(vec![
        json!([
            {"type":"message","id":"msg_a","phase":"commentary","content":[{"type":"output_text","text":"looking. "}]},
            {"type":"message","id":"msg_b","phase":"other","content":[{"type":"output_text","text":"done"}]},
        ]),
        json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let mut history = vec![user("first")];
    let answered = ask(&client, &history);
    assert_eq!(answered.text(), "looking. done");
    let signatures: Vec<_> = blocks(&answered)
        .iter()
        .map(|b| b["text_signature"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        signatures,
        [r#"{"v":1,"id":"msg_a","phase":"commentary"}"#, r#"{"v":1,"id":"msg_b"}"#]
    );
    history.push(answered);
    history.push(user("second"));
    // An answer without an item ID keeps no signature.
    let last = ask(&client, &history);
    assert!(blocks(&last).iter().all(|b| b.get("text_signature").is_none()));
    let bodies = server.bodies.lock().unwrap();
    let ids: Vec<_> = replayed(&bodies[1]).iter().map(|i| i["id"].clone()).collect();
    assert_eq!(ids, [json!("msg_a"), json!("msg_b")]);
}

fn reply_frames() -> Vec<Value> {
    let item = json!({"type":"message","id":"msg_next",
        "content":[{"type":"output_text","text":"ok"}]});
    vec![item_done(0, &item), completed(Some(json!([item])))]
}

fn replayed_text(id: &str, text: &str, phase: Option<&str>) -> Value {
    let mut item = json!({"type":"message","id":id,"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    item
}

#[test]
fn a_signed_empty_commentary_goes_back_before_the_answer() {
    let server = fake(vec![
        json!([
            {"type":"message","id":"msg_empty","phase":"commentary","content":[]},
            {"type":"message","id":"msg_answer","phase":"final_answer",
                "content":[{"type":"output_text","text":"answer"}]},
        ]),
        json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let first = user("first");
    let answer = ask(&client, std::slice::from_ref(&first));
    let next = ask(&client, &[first, answer.clone(), user("second")]);
    assert_eq!(next.text(), "ok");
    assert_eq!(answer.text(), "answer");
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        (blocks(&answer).as_slice(), replayed(&bodies[1])),
        (
            [
                json!({"type":"text","text":"","text_signature":
                    r#"{"v":1,"id":"msg_empty","phase":"commentary"}"#}),
                json!({"type":"text","text":"answer","text_signature":
                    r#"{"v":1,"id":"msg_answer","phase":"final_answer"}"#}),
            ]
            .as_slice(),
            vec![
                replayed_text("msg_empty", "", Some("commentary")),
                replayed_text("msg_answer", "answer", Some("final_answer")),
            ],
        )
    );
}

#[test]
fn two_idless_answer_items_go_back_as_two_generated_messages() {
    let server = fake(vec![
        json!([
            {"type":"message","content":[{"type":"output_text","text":"a"}]},
            {"type":"message","content":[{"type":"output_text","text":"b"}]},
        ]),
        json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let first = user("first");
    let answer = ask(&client, std::slice::from_ref(&first));
    let next = ask(&client, &[first, answer.clone(), user("second")]);
    assert_eq!(next.text(), "ok");
    assert_eq!(answer.text(), "ab");
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        (blocks(&answer).as_slice(), replayed(&bodies[1])),
        (
            [
                json!({"type":"text","text":"a"}),
                json!({"type":"text","text":"b"})
            ]
            .as_slice(),
            vec![
                replayed_text("msg_waing_1", "a", None),
                replayed_text("msg_waing_1_1", "b", None),
            ],
        )
    );
}

fn reasoning_frames(reasoning: &Value) -> Vec<Value> {
    vec![
        json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"plan"}),
        item_done(0, reasoning),
    ]
}

fn reasoning_signature(item: &Value) -> &'static str {
    if item.get("id").is_some() {
        r#"{"type": "reasoning", "id": "rs_plan", "summary": []}"#
    } else {
        r#"{"type": "reasoning", "summary": []}"#
    }
}

// The terminal output can repeat a reasoning item or omit it. The item frame
// and streamed summary still describe a single block.
fn assert_reasoning_replay(
    reasoning: Value,
    terminal_output: impl FnOnce(&Value, &Value) -> Value,
) {
    let call = json!({"type":"function_call","id":"fc_read","call_id":"call_read","name":"read",
        "arguments":"{\"path\":\"notes.txt\"}","status":"completed"});
    let mut frames = reasoning_frames(&reasoning);
    frames.push(item_done(1, &call));
    frames.push(completed(Some(terminal_output(&reasoning, &call))));
    let server = fake_frames(vec![frames, reply_frames()]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap()
        .with_thinking("low");
    let first = user("read notes.txt");
    let answer = client
        .respond(
            std::slice::from_ref(&first),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .message;
    let stored_call = json!({"type":"toolCall","id":"call_read|fc_read","name":"read",
        "arguments":{"path":"notes.txt"}});
    let mut history = vec![first, answer.clone()];
    if let Some(call) = answer.fields["content"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|block| block["type"] == "toolCall")
    {
        history.push(result_of(call, "alpha"));
    }
    history.push(user("second"));
    let next = ask(&client, &history);
    assert_eq!(next.text(), "ok");

    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["reasoning"]["effort"], "low");
    assert_eq!(bodies[0]["include"], json!(["reasoning.encrypted_content"]));
    let stored = &answer.fields["content"];
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            stored.as_array().map(Vec::len),
            &stored[0]["type"],
            &stored[0]["thinking"],
            stored[0]["thinking_signature"].as_str(),
            &stored[1],
            replayed(&bodies[1]),
        ),
        (
            &json!("toolUse"),
            Some(2),
            &json!("thinking"),
            &json!("plan"),
            Some(reasoning_signature(&reasoning)),
            &stored_call,
            vec![
                reasoning,
                json!({"type":"function_call","id":"fc_read","call_id":"call_read","name":"read",
                    "arguments":"{\"path\":\"notes.txt\"}"}),
                json!({"type":"function_call_output","call_id":"call_read","output":"alpha"}),
            ],
        ),
        "stored response: {answer:?}",
    );
}

#[test]
fn idless_reasoning_survives_its_duplicate_in_the_terminal_output() {
    assert_reasoning_replay(
        json!({"type":"reasoning","summary":[]}),
        |reasoning, call| json!([reasoning, call]),
    );
}

#[test]
fn streamed_summary_survives_empty_summary_in_both_item_copies() {
    assert_reasoning_replay(
        json!({"type":"reasoning","id":"rs_plan","summary":[]}),
        |reasoning, call| json!([reasoning, call]),
    );
}

#[test]
fn reasoning_precedes_the_call_when_only_the_call_is_in_the_terminal_output() {
    assert_reasoning_replay(json!({"type":"reasoning","summary":[]}), |_, call| {
        json!([call])
    });
}

#[test]
fn item_frames_supply_the_answer_when_terminal_output_is_empty() {
    assert_reasoning_without_final_output(Some(json!([])));
}

#[test]
fn item_frames_supply_the_answer_when_terminal_output_is_absent() {
    assert_reasoning_without_final_output(None);
}

fn assert_reasoning_without_final_output(output: Option<Value>) {
    let reasoning = json!({"type":"reasoning","id":"rs_plan","summary":[]});
    let mut frames = reasoning_frames(&reasoning);
    frames.push(completed(output));
    let server = fake_frames(vec![frames, reply_frames()]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_thinking("low");
    let first = user("first");
    let answer = client
        .respond(
            std::slice::from_ref(&first),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .message;
    let next = ask(&client, &[first, answer.clone(), user("second")]);
    assert_eq!(next.text(), "ok");
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            &answer.fields["content"],
            replayed(&bodies[1])
        ),
        (
            &json!("stop"),
            &json!([{"type":"thinking","thinking":"plan",
                "thinking_signature":reasoning_signature(&reasoning)}]),
            vec![reasoning],
        ),
        "stored response: {answer:?}",
    );
}

/// Every request says thinking is off, and the reference then skips a
/// reasoning item (`provider_request.py`, `include_reasoning`): the block is
/// not kept and the call goes back alone, with its item ID. Both frames that
/// carry the item are sent, as the provider sends them.
#[test]
fn with_thinking_off_a_reasoning_item_is_not_kept_as_in_the_reference() {
    for encrypted in [true, false] {
        let mut reasoning = json!({"type":"reasoning","id":"rs_fake",
            "summary":[{"type":"summary_text","text":"plan"}]});
        if encrypted {
            reasoning["encrypted_content"] = json!("enc");
        }
        let server = fake(vec![
            json!([reasoning, {"type":"function_call","id":"fc_fake","call_id":"call_fake","name":"read",
                "arguments":"{\"path\":\"a\"}","status":"completed"}]),
            json!([{"type":"message","id":"msg_fake","content":[{"type":"output_text","text":"ok"}]}]),
        ]);
        let client = OpenAi::loopback("gpt-5.4", server.port)
            .unwrap()
            .with_tools(vec![read_tool()])
            .unwrap();
        let mut history = vec![user("read a")];
        let called = ask(&client, &history);
        let content = blocks(&called).clone();
        assert_eq!(content.len(), 1, "{content:?}");
        assert_eq!(content[0]["id"], "call_fake|fc_fake");
        history.push(called);
        history.push(result_of(&content[0], "alpha"));
        ask(&client, &history);
        let bodies = server.bodies.lock().unwrap();
        // What the request said about thinking, which is why nothing was kept.
        assert_eq!(bodies[0]["reasoning"], json!({"effort":"none"}));
        assert_eq!(bodies[0].get("include"), None);
        let items = replayed(&bodies[1]);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!((&items[0]["type"], &items[0]["id"]), (&json!("function_call"), &json!("fc_fake")));
        assert_eq!(items[1]["call_id"], "call_fake");
    }
}

/// Python responses_translation._responses_function_call_item preserves
/// insertion order at every depth when serializing the next request (WP9-1).
#[test]
fn a_calls_arguments_go_back_in_the_order_the_model_wrote() {
    let written = r#"{"zeta":1,"path":"a","alpha":[2,{"y":1,"b":2}]}"#;
    let server = fake(vec![
        json!([{"type":"function_call","id":"fc_fake","call_id":"call_fake","name":"read",
            "arguments":written,"status":"completed"}]),
        json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap();
    let mut history = vec![user("read a")];
    let called = ask(&client, &history);
    let call = blocks(&called)[0].clone();
    history.push(called);
    history.push(result_of(&call, "alpha"));
    ask(&client, &history);
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let sent = replayed(&bodies[1])[0]["arguments"].as_str().unwrap().to_owned();
    // Equal as JSON already; the text is what this test is about.
    assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), serde_json::from_str::<Value>(written).unwrap());
    assert_eq!(sent, written);
}

/// An answer that was saved without an item ID (a chat from before L1-4, or
/// another provider's answer) goes back in the item form too, under the ID
/// the reference makes up for it (`_responses_text_item`): `msg_waing_` and
/// the message's place in the request (W5B-K19).
#[test]
fn an_answer_without_an_id_goes_back_as_an_item_with_the_made_up_id() {
    let server = fake(vec![
        json!([{"type":"message","content":[{"type":"output_text","text":"two"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let history = vec![
        user("first"),
        message(json!({"role":"assistant","content":"one","stop_reason":"stop"})),
        user("second"),
    ];
    ask(&client, &history);
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(
        replayed(&bodies[0]),
        vec![json!({"type":"message","role":"assistant","status":"completed","id":"msg_waing_1",
            "content":[{"type":"output_text","text":"one","annotations":[]}]})]
    );
}

/// After an answer that failed, the reference does not send the unanswered
/// question again with the next one (A33-R5).
#[test]
fn a_question_whose_answer_failed_is_not_sent_again_in_a_plain_chat() {
    let server = fake(vec![
        json!([{"type":"message","content":[{"type":"output_text","text":"ok"}]}]),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let history = vec![
        user("first"),
        message(json!({"role":"assistant","content":[],"stop_reason":"aborted","error_message":"Cancelled"})),
        user("second"),
    ];
    ask(&client, &history);
    let bodies = server.bodies.lock().unwrap();
    let asked: Vec<&str> = bodies[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["role"] == "user")
        .map(|i| i["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(asked, ["second"]);
}

type ItemEnd = (&'static str, usize, Value);

fn argument_keys(block: &Value) -> (Vec<&str>, Vec<&str>) {
    fn keys(value: &Value) -> Vec<&str> {
        value
            .as_object()
            .into_iter()
            .flat_map(|object| object.keys().map(String::as_str))
            .collect()
    }
    let arguments = &block["arguments"];
    (keys(arguments), keys(&arguments["alpha"]))
}

fn first_reply(client: &OpenAi, first: &Message) -> (Message, Vec<ItemEnd>) {
    first_reply_observing(client, first, |_| {})
}

fn first_reply_observing(
    client: &OpenAi,
    first: &Message,
    mut observe: impl FnMut(&StreamEvent<'_>),
) -> (Message, Vec<ItemEnd>) {
    let mut ends = vec![];
    let response = client.stream(Call {
        history: std::slice::from_ref(first),
        abort: &AtomicBool::new(false),
        text: &mut |_| {},
        thinking: None,
        event: &mut |event| {
            observe(&event);
            if matches!(event.kind, "text_end" | "toolcall_end") {
                let fields = event.fields.unwrap();
                let index = fields["content_index"].as_u64().unwrap() as usize;
                let block = blocks(event.partial.unwrap())[index].clone();
                match event.kind {
                    "toolcall_end" => {
                        assert_eq!(fields["tool_call"], block);
                        assert_eq!(argument_keys(&fields["tool_call"]), argument_keys(&block));
                    }
                    _ => assert_eq!(fields["content"], block["text"]),
                }
                ends.push((event.kind, index, block));
            }
        },
    });
    (response.message, ends)
}

fn follow_up(server: &Fake, client: &OpenAi, first: Message, answer: &Message) -> Vec<Value> {
    let mut history = vec![first, answer.clone()];
    // Supply synthetic results only for confirmed tool use.
    if answer.fields["stop_reason"] == "toolUse" {
        history.extend(
            blocks(answer)
                .iter()
                .filter(|block| block["type"] == "toolCall")
                .map(|call| result_of(call, "fixture result")),
        );
    }
    history.push(user("second"));
    assert_eq!(ask(client, &history).text(), "ok");
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    replayed(&bodies[1])
}

fn text_item(text: &str) -> Value {
    json!({"type":"message","content":[{"type":"output_text","text":text}]})
}

fn text_delta(index: usize, text: &str) -> Value {
    json!({"type":"response.output_text.delta","output_index":index,"delta":text})
}

#[test]
fn a_sparse_unsigned_echo_keeps_the_earlier_streamed_message() {
    let earlier = text_item("earlier");
    let echoed = text_item("echoed");
    let server = fake_frames(vec![
        vec![
            item_done(0, &earlier),
            item_done(1, &echoed),
            completed(Some(json!([echoed]))),
        ],
        reply_frames(),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let first = user("first");
    let (answer, ends) = first_reply(&client, &first);
    let replay = follow_up(&server, &client, first, &answer);
    let earlier = json!({"type":"text","text":"earlier"});
    let echoed = json!({"type":"text","text":"echoed"});
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            &answer.fields["content"],
            ends,
            replay
        ),
        (
            &json!("stop"),
            &json!([earlier, echoed]),
            vec![("text_end", 0, earlier), ("text_end", 1, echoed)],
            vec![
                replayed_text("msg_waing_1", "earlier", None),
                replayed_text("msg_waing_1_1", "echoed", None),
            ],
        )
    );
}

fn function_call(call_id: &str, item_id: &str, arguments: &str) -> Value {
    json!({"type":"function_call","id":item_id,"call_id":call_id,"name":"read",
        "arguments":arguments,"status":"completed"})
}

fn result_item(call_id: &str) -> Value {
    json!({"type":"function_call_output","call_id":call_id,"output":"fixture result"})
}

#[test]
fn signed_terminal_text_reuses_its_delta_only_slot_between_stable_anchors() {
    let mut before = text_item("before");
    before["id"] = json!("msg_before");
    let mut answer = text_item("réponse");
    answer["id"] = json!("msg_signed");
    answer["phase"] = json!("final_answer");
    let mut after = text_item("after");
    after["id"] = json!("msg_after");
    let server = fake_frames(vec![
        vec![
            text_delta(0, "before"),
            item_done(0, &before),
            text_delta(2, "ré"),
            text_delta(2, "ponse"),
            text_delta(4, "after"),
            item_done(4, &after),
            completed(Some(json!([before, answer, after]))),
        ],
        reply_frames(),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let first = user("first");
    let (stored, ends) = first_reply(&client, &first);
    let replay = follow_up(&server, &client, first, &stored);
    let kept = blocks(&stored);
    let signed = json!({"type":"text","text":"réponse","text_signature":
        r#"{"v":1,"id":"msg_signed","phase":"final_answer"}"#});
    let signed_end = ends.iter().find(|(_, _, block)| block["text"] == "réponse");
    assert_eq!(
        (kept.get(1), signed_end, replay),
        (
            Some(&signed),
            Some(&("text_end", 1, signed.clone())),
            vec![
                replayed_text("msg_before", "before", None),
                replayed_text("msg_signed", "réponse", Some("final_answer")),
                replayed_text("msg_after", "after", None),
            ],
        )
    );
    assert_eq!(ends.len(), 3, "{ends:?}");
}

#[test]
fn exact_python_signatures_price_and_replay_the_retained_compaction_tail() {
    use waing_host::{compaction, context};

    let spaced = json!({"type":"reasoning","id":"rs_spaced","summary":[{"text":"plan é🌷"}],
        "metadata":{"z":1e-7,"a":[-0.0,1e16,"\u{7f}"]}});
    let compact = json!({"type":"reasoning","id":"rs_compact","summary":[{"text":"second"}]});
    let mut backfill = compact.clone();
    backfill["summary"] = json!([{"text":"diagnostic echo"}]);
    backfill["encrypted_content"] = json!("封🌷");
    let mut text = text_item("réponse");
    text["id"] = json!("msg_signed");
    text["phase"] = json!("final_answer");
    let server = fake_frames(vec![
        vec![
            item_done(0, &spaced),
            item_done(1, &compact),
            item_done(2, &text),
            completed(Some(json!([spaced, backfill, text]))),
        ],
        reply_frames(),
    ]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_thinking("low");
    let kept = user("retained question");
    let answer = ask(&client, std::slice::from_ref(&kept));
    let signature_bytes: Vec<_> = blocks(&answer)
        .iter()
        .map(|block| {
            block["thinking_signature"]
                .as_str()
                .or(block["text_signature"].as_str())
        })
        .collect();
    let discarded = "x".repeat(800);
    let history = [
        user("system seed"),
        user(&discarded),
        message(json!({"role":"assistant","content":[{"type":"text","text":"old"}]})),
        kept,
        answer.clone(),
        user("after compaction"),
    ];
    let rows: Vec<_> = history
        .iter()
        .enumerate()
        .map(|(i, message)| compaction::Entry {
            id: i.to_string(),
            message: message.clone(),
        })
        .collect();
    let preparation = compaction::prepare(&rows, 100, 3);
    let cut: usize = preparation.first_kept.parse().unwrap();
    let tail = &history[cut..];
    assert_eq!(ask(&client, tail).text(), "ok");
    let actual = &server.bodies.lock().unwrap()[1]["input"];
    let retained =
        json!({"role":"user","content":[{"type":"input_text","text":"retained question"}]});
    let next = json!({"role":"user","content":[{"type":"input_text","text":"after compaction"}]});
    let mut compact_replayed = compact;
    compact_replayed["encrypted_content"] = json!("封🌷");
    let expected = json!([
        retained,
        spaced,
        compact_replayed,
        replayed_text("msg_signed", "réponse", Some("final_answer")),
        next
    ]);
    assert_eq!(
        (
            signature_bytes,
            context::estimate(&answer),
            context::measure("", tail, &[]).total(),
            preparation.first_kept.as_str(),
            compaction::summary_source(&preparation.middle),
            actual
        ),
        (
            vec![
                Some(
                    r#"{"type": "reasoning", "id": "rs_spaced", "summary": [{"text": "plan \u00e9\ud83c\udf37"}], "metadata": {"z": 1e-07, "a": [-0.0, 1e+16, "\u007f"]}}"#
                ),
                Some(
                    r#"{"type":"reasoning","id":"rs_compact","summary":[{"text":"second"}],"encrypted_content":"\u5c01\ud83c\udf37"}"#
                ),
                Some(r#"{"v":1,"id":"msg_signed","phase":"final_answer"}"#),
            ],
            81,
            90,
            "3",
            format!("[USER]: system seed\n\n[USER]: {discarded}\n\n[ASSISTANT]: old"),
            &expected,
        )
    );
}

fn client_with_read(server: &Fake) -> OpenAi {
    OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![read_tool()])
        .unwrap()
}

fn client_with_read_names(server: &Fake) -> OpenAi {
    let mut other_tool = read_tool();
    other_tool["name"] = json!("another_read");
    OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![read_tool(), other_tool])
        .unwrap()
}

#[test]
fn identical_done_echoes_claim_the_first_occurrence_after_the_anchor() {
    let empty = json!({"type":"message","content":[]});
    let mut anchor = text_item("anchor");
    anchor["id"] = json!("msg_anchor");
    let intervening = text_item("unmatched after anchor");
    let marker = function_call("call_marker", "fc_marker", r#"{"path":"marker"}"#);
    let server = fake_frames(vec![
        vec![
            text_delta(0, "left of anchor"),
            item_done(0, &empty),
            text_delta(2, "anchor"),
            item_done(2, &anchor),
            text_delta(3, "unmatched after anchor"),
            item_done(3, &intervening),
            text_delta(4, "first right of anchor"),
            item_done(4, &empty),
            text_delta(6, "second right of anchor"),
            item_done(6, &empty),
            // The intervening projection cannot match the empty echo. The
            // marker belongs in the gap after it and before the first match.
            completed(Some(json!([anchor, marker, empty]))),
        ],
        reply_frames(),
    ]);
    let client = client_with_read(&server);
    let first = user("first");
    let (answer, ends) = first_reply(&client, &first);
    let replay = follow_up(&server, &client, first, &answer);
    let left = json!({"type":"text","text":"left of anchor"});
    let anchor =
        json!({"type":"text","text":"anchor","text_signature":r#"{"v":1,"id":"msg_anchor"}"#});
    let intervening = json!({"type":"text","text":"unmatched after anchor"});
    let right = json!({"type":"text","text":"first right of anchor"});
    let last = json!({"type":"text","text":"second right of anchor"});
    let call = json!({"type":"toolCall","id":"call_marker|fc_marker","name":"read",
        "arguments":{"path":"marker"}});
    // Callback indices address the partial at the time of the event. The
    // streamed texts end before the marker opens its own slot at seal.
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            &answer.fields["content"],
            ends,
            replay
        ),
        (
            &json!("toolUse"),
            &json!([left, anchor, intervening, call, right, last]),
            vec![
                ("text_end", 0, left),
                ("text_end", 1, anchor),
                ("text_end", 2, intervening),
                ("text_end", 3, right),
                ("text_end", 4, last),
                ("toolcall_end", 5, call),
            ],
            vec![
                replayed_text("msg_waing_1", "left of anchor", None),
                replayed_text("msg_anchor", "anchor", None),
                replayed_text("msg_waing_1_2", "unmatched after anchor", None),
                json!({"type":"function_call","id":"fc_marker","call_id":"call_marker",
                    "name":"read","arguments":r#"{"path":"marker"}"#}),
                replayed_text("msg_waing_1_3", "first right of anchor", None),
                replayed_text("msg_waing_1_4", "second right of anchor", None),
                result_item("call_marker"),
            ],
        )
    );
}

#[test]
fn equal_confirmation_keeps_done_argument_order_and_publishes_the_final_call_id() {
    let written = r#"{"zeta":1,"path":"a","alpha":{"y":1,"b":2}}"#;
    let mut done = function_call("call_read", "fc_read", written);
    done.as_object_mut().unwrap().shift_remove("id");
    let terminal = function_call(
        "call_read",
        "fc_read",
        r#"{ "alpha": {"b":2,"y":1}, "path":"a", "zeta":1 }"#,
    );
    let text = text_item("after call");
    let server = fake_frames(vec![
        vec![
            item_done(0, &done),
            item_done(1, &text),
            completed(Some(json!([terminal, text]))),
        ],
        reply_frames(),
    ]);
    let client = client_with_read(&server);
    let first = user("first");
    let (answer, ends) = first_reply(&client, &first);
    let replay = follow_up(&server, &client, first, &answer);
    let call = json!({"type":"toolCall","id":"call_read|fc_read","name":"read",
        "arguments":{"zeta":1,"path":"a","alpha":{"y":1,"b":2}}});
    let text = json!({"type":"text","text":"after call"});
    let stored_keys = blocks(&answer).first().map(argument_keys);
    let ended_keys = ends.first().map(|(_, _, block)| argument_keys(block));
    let expected_keys = (vec!["zeta", "path", "alpha"], vec!["y", "b"]);
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            &answer.fields["content"],
            stored_keys,
            ended_keys,
            &ends,
            replay,
        ),
        (
            &json!("toolUse"),
            &json!([call, text]),
            Some(expected_keys.clone()),
            Some(expected_keys),
            &vec![("toolcall_end", 0, call), ("text_end", 1, text)],
            vec![
                json!({"type":"function_call","id":"fc_read","call_id":"call_read",
                    "name":"read","arguments":written}),
                replayed_text("msg_waing_1", "after call", None),
                result_item("call_read"),
            ],
        )
    );
}

#[test]
fn matching_argument_evidence_accepts_the_call_after_in_progress() {
    let written = r#"{"path":"a"}"#;
    let call = function_call("call_read", "fc_read", written);
    let [arguments_done, scoped_delta] =
        argument_confirmation_frames(&call, written, r#"{"path":"a"#);
    for (name, mut frames) in [
        ("arguments done", arguments_done),
        ("scoped delta", scoped_delta),
    ] {
        frames.push(completed(Some(json!([call]))));
        let server = fake_frames(vec![frames, reply_frames()]);
        let client = client_with_read_names(&server);
        let first = user("first");
        let (answer, ends) = first_reply(&client, &first);
        let replay = follow_up(&server, &client, first, &answer);
        let block = json!({"type":"toolCall","id":"call_read|fc_read","name":"read",
            "arguments":{"path":"a"}});
        assert_eq!(
            (
                &answer.fields["stop_reason"],
                answer.fields.get("error_message"),
                &answer.fields["content"],
                ends,
                replay,
            ),
            (
                &json!("toolUse"),
                None,
                &json!([block]),
                vec![("toolcall_end", 0, block)],
                vec![
                    json!({"type":"function_call","id":"fc_read","call_id":"call_read",
                        "name":"read","arguments":written}),
                    result_item("call_read"),
                ],
            ),
            "{name}"
        );
    }
}

fn argument_confirmation_frames(call: &Value, whole: &str, prefix: &str) -> [Vec<Value>; 2] {
    let mut started = call.clone();
    started["status"] = json!("in_progress");
    started["arguments"] = json!("");
    let added = json!({"type":"response.output_item.added","output_index":0,"item":started});
    [
        vec![
            added.clone(),
            json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":whole}),
            item_done(0, call),
        ],
        vec![
            added,
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":prefix}),
        ],
    ]
}

#[test]
fn contradictory_or_unconfirmed_calls_never_end_or_replay() {
    let call = function_call("call_read", "fc_read", r#"{"path":"a"}"#);
    let complete_call = vec![item_done(0, &call)];
    let start = ("start", None, Some(json!([])));
    let empty_preview =
        json!([{"type":"toolCall","id":"call_read|fc_read","name":"read","arguments":{}}]);
    let call_start = (
        "toolcall_start",
        Some(json!({"content_index":0})),
        Some(empty_preview.clone()),
    );
    let done_only = (empty_preview, vec![start.clone(), call_start.clone()]);
    let argument_preview = json!([
        {"type":"toolCall","id":"call_read|fc_read","name":"read","arguments":{"path":"different"}}
    ]);
    let with_delta = |delta: &str| {
        (
            argument_preview.clone(),
            vec![
                start.clone(),
                call_start.clone(),
                (
                    "toolcall_delta",
                    Some(json!({"content_index":0,"delta":delta})),
                    Some(argument_preview.clone()),
                ),
            ],
        )
    };
    let mut cases = vec![];
    for (field, value) in [
        ("call_id", "call_different"),
        ("id", "fc_different"),
        ("name", "another_read"),
        ("arguments", r#"{"path":"different"}"#),
    ] {
        let mut terminal = call.clone();
        terminal[field] = json!(value);
        cases.push((
            field,
            complete_call.clone(),
            json!([terminal]),
            "Inconsistent OpenAI tool call",
            done_only.clone(),
        ));
    }
    let mut incomplete = call.clone();
    incomplete["status"] = json!("incomplete");
    cases.extend([
        (
            "incomplete streamed call",
            vec![item_done(0, &incomplete)],
            json!([call]),
            "Incomplete OpenAI tool call",
            done_only.clone(),
        ),
        (
            "disjoint identities",
            complete_call.clone(),
            json!([function_call(
                "call_different",
                "fc_different",
                r#"{"path":"a"}"#
            )]),
            "Inconsistent OpenAI tool call",
            done_only.clone(),
        ),
        (
            "omitted call",
            complete_call,
            json!([text_item("answer")]),
            "Inconsistent OpenAI tool call",
            done_only,
        ),
    ]);
    let [arguments_done, scoped_delta] =
        argument_confirmation_frames(&call, r#"{"path":"different"}"#, r#"{"path":"different"#);
    cases.extend([
        (
            "arguments done conflicts with item done",
            arguments_done,
            json!([call]),
            "Inconsistent OpenAI tool call",
            with_delta(r#"{"path":"different"}"#),
        ),
        (
            "terminal arguments do not extend scoped delta",
            scoped_delta,
            json!([call]),
            "Inconsistent OpenAI tool call",
            with_delta(r#"{"path":"different"#),
        ),
        (
            "duplicate item ID",
            vec![],
            json!([
                call,
                function_call("call_different", "fc_read", r#"{"path":"a"}"#)
            ]),
            "Inconsistent OpenAI tool call",
            (json!([]), vec![start.clone()]),
        ),
    ]);
    let mut observed = vec![];
    let mut expected = vec![];
    for (name, mut frames, output, error, (preview, callbacks)) in cases {
        frames.push(completed(Some(output)));
        let server = fake_frames(vec![frames, reply_frames()]);
        let client = client_with_read_names(&server);
        let first = user("first");
        let mut observed_callbacks = vec![];
        let (answer, ends) = first_reply_observing(&client, &first, |event| {
            observed_callbacks.push((
                event.kind,
                event.fields.clone(),
                event
                    .partial
                    .map(|partial| partial.fields["content"].clone()),
            ));
        });
        let replay = follow_up(&server, &client, first, &answer);
        observed.push((
            name,
            answer.fields["stop_reason"].clone(),
            answer.fields.get("error_message").cloned(),
            answer.fields["content"].clone(),
            observed_callbacks,
            ends.into_iter()
                .filter(|(kind, _, _)| *kind == "toolcall_end")
                .collect::<Vec<_>>(),
            replay,
        ));
        expected.push((
            name,
            json!("error"),
            Some(json!(error)),
            preview,
            callbacks,
            vec![],
            vec![],
        ));
    }
    assert_eq!(observed, expected);
}

#[test]
fn terminal_only_calls_keep_terminal_order_and_accept_empty_arguments_without_status() {
    let written = r#"{"zeta":1,"path":"a","alpha":{"y":1,"b":2}}"#;
    let server = fake_frames(vec![
        vec![
            json!({"type":"response.function_call_arguments.delta","delta":r#"{"ignored":"#}),
            completed(Some(json!([
                function_call("call_ordered", "fc_ordered", written),
                {"type":"function_call","call_id":"call_empty","name":"read","arguments":""},
            ]))),
        ],
        reply_frames(),
    ]);
    let client = client_with_read(&server);
    let first = user("first");
    let (answer, ends) = first_reply(&client, &first);
    let replay = follow_up(&server, &client, first, &answer);
    let ordered = json!({"type":"toolCall","id":"call_ordered|fc_ordered","name":"read",
        "arguments":{"zeta":1,"path":"a","alpha":{"y":1,"b":2}}});
    let empty = json!({"type":"toolCall","id":"call_empty","name":"read","arguments":{}});
    let stored_keys: Vec<_> = blocks(&answer).iter().map(argument_keys).collect();
    let ended_keys: Vec<_> = ends
        .iter()
        .map(|(_, _, block)| argument_keys(block))
        .collect();
    let expected_keys = vec![
        (vec!["zeta", "path", "alpha"], vec!["y", "b"]),
        (vec![], vec![]),
    ];
    assert_eq!(
        (
            &answer.fields["stop_reason"],
            &answer.fields["content"],
            stored_keys,
            ended_keys,
            &ends,
            replay,
        ),
        (
            &json!("toolUse"),
            &json!([ordered, empty]),
            expected_keys.clone(),
            expected_keys,
            &vec![("toolcall_end", 0, ordered), ("toolcall_end", 1, empty)],
            vec![
                json!({"type":"function_call","id":"fc_ordered","call_id":"call_ordered",
                    "name":"read","arguments":written}),
                json!({"type":"function_call","call_id":"call_empty","name":"read","arguments":"{}"}),
                result_item("call_ordered"),
                result_item("call_empty"),
            ],
        )
    );
}
