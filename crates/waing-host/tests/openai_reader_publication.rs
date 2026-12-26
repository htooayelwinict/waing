//! First-review regressions for Responses text settlement.
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};
use waing_host::contracts::Message;
use waing_host::{
    openai::{
        OpenAi,
        providers::{Protocol, prepare::prepare},
    },
    runtime::{Call, Model},
};

const MODEL: &str = "gpt-5.4";

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn user(prompt: &str) -> Message {
    message(json!({"role":"user","content":prompt}))
}

fn input(prompt: &str) -> Value {
    json!({"role":"user","content":[{"type":"input_text","text":prompt}]})
}

fn item(stage: &str, index: usize, value: &Value) -> Value {
    json!({"type":format!("response.output_item.{stage}"),"output_index":index,"item":value})
}

fn completed(output: &[Value]) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output}})
}

fn answer(parts: &[Value]) -> Value {
    json!({"type":"message","id":"msg_answer","content":parts})
}

fn text(value: &str) -> Value {
    json!({"type":"text","text":value})
}

fn signed_text(value: &str, signature: &str) -> Value {
    json!({"type":"text","text":value,"text_signature":signature})
}

fn replay_text(id: &str, value: &str, phase: Option<&str>) -> Value {
    let mut item = json!({"type":"message","role":"assistant","status":"completed","id":id,
        "content":[{"type":"output_text","text":value,"annotations":[]}]});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    item
}

fn observation(frames: Vec<Value>, with_call: bool) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        let mut wire = String::new();
        for frame in frames {
            writeln!(wire, "data: {frame}\n").unwrap();
        }
        write!(socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{wire}",
            wire.len()
        ).unwrap();
    });
    let mut client = OpenAi::loopback(MODEL, port).unwrap().with_max_retries(0);
    if with_call {
        client = client
            .with_tools(vec![json!({"name":"read","description":"Read a file",
                "parameters":{"type":"object","properties":{}}})])
            .unwrap();
    }
    let first = user("first");
    let mut live = Vec::new();
    let mut sink = Vec::new();
    let response = client.stream(Call {
        history: std::slice::from_ref(&first),
        abort: &AtomicBool::new(false),
        text: &mut |fragment| sink.push(fragment.to_owned()),
        thinking: None,
        event: &mut |event| {
            live.push(json!([
                event.kind,
                event.fields,
                event.partial.unwrap().fields["content"]
            ]));
        },
    });
    server.join().unwrap();

    // Reopen the returned message through its serialized form. This is the
    // same offline Responses input builder used by the next real request.
    let reopened =
        serde_json::from_slice::<Message>(&serde_json::to_vec(&response.message).unwrap()).unwrap();
    let mut history = vec![first, reopened];
    if with_call && response.message.fields["stop_reason"] == "toolUse" {
        history.push(message(
            json!({"role":"toolResult","tool_call_id":"call_pending|fc_pending",
            "tool_name":"read","is_error":false,"content":[text("file")]}),
        ));
    }
    history.push(user("next"));
    let replay = prepare(Protocol::Responses, MODEL, &history, &[]).unwrap();
    json!({
        "live":live,
        "sink":sink,
        "events":response.events,
        "stop":response.message.fields["stop_reason"],
        "error":response.message.fields.get("error_message"),
        "stored":response.message.fields["content"],
        "replay":replay["input"],
    })
}

fn deferred_answer(first: Value, repeat: Value, terminal: Value, block: Value, replay: Value) {
    let call = json!({"type":"function_call","id":"fc_pending","call_id":"call_pending",
        "name":"read","arguments":"{}","status":"completed"});
    let call_block =
        json!({"type":"toolCall","id":"call_pending|fc_pending","name":"read","arguments":{}});
    let actual = observation(
        vec![
            item("added", 0, &call),
            item("done", 1, &first),
            repeat,
            item("done", 0, &call),
            completed(&[call, terminal]),
        ],
        true,
    );
    assert_eq!(
        actual,
        json!({
            "live":[
                ["start",null,[]],
                ["toolcall_start",{"content_index":0},[call_block]],
                ["text_start",{"content_index":1},[call_block,text("")]],
                ["toolcall_end",{"content_index":0,"tool_call":call_block},[call_block,text("")]],
                ["text_end",{"content_index":1,"content":"answer"},[call_block,block]]
            ],
            "sink":[],
            "events":["done"],
            "stop":"toolUse",
            "error":null,
            "stored":[call_block,block],
            "replay":[
                input("first"),
                {"type":"function_call","call_id":"call_pending","id":"fc_pending","name":"read","arguments":"{}"},
                replay,
                {"type":"function_call_output","call_id":"call_pending","output":"file"},
                input("next")
            ]
        })
    );
}

fn output_text(value: &str) -> Value {
    json!({"type":"output_text","text":value})
}

fn refusal(value: &str) -> Value {
    json!({"type":"refusal","refusal":value})
}

#[test]
fn deferred_text_uses_nonassistant_role_from_repeated_done() {
    let first = answer(&[output_text("answer")]);
    let mut later = first.clone();
    later["role"] = json!("user");
    deferred_answer(
        first.clone(),
        item("done", 1, &later),
        first,
        text("answer"),
        replay_text("msg_waing_1", "answer", None),
    );
}

#[test]
fn deferred_text_uses_phase_from_repeated_added() {
    let first = answer(&[output_text("answer")]);
    deferred_answer(
        first.clone(),
        item(
            "added",
            1,
            &json!({"type":"message","phase":"final_answer"}),
        ),
        first,
        signed_text(
            "answer",
            r#"{"v":1,"id":"msg_answer","phase":"final_answer"}"#,
        ),
        replay_text("msg_answer", "answer", Some("final_answer")),
    );
}

#[test]
fn deferred_text_uses_phase_from_terminal() {
    let first = answer(&[output_text("answer")]);
    let mut terminal = first.clone();
    terminal["phase"] = json!("commentary");
    deferred_answer(
        first,
        item("added", 1, &json!({"type":"message"})),
        terminal,
        signed_text(
            "answer",
            r#"{"v":1,"id":"msg_answer","phase":"commentary"}"#,
        ),
        replay_text("msg_answer", "answer", Some("commentary")),
    );
}

#[test]
fn deferred_text_keeps_known_signature_through_sparse_repeats() {
    let terminal = answer(&[output_text("answer")]);
    let mut first = terminal.clone();
    first["phase"] = json!("final_answer");
    deferred_answer(
        first,
        item("done", 1, &terminal),
        terminal.clone(),
        signed_text(
            "answer",
            r#"{"v":1,"id":"msg_answer","phase":"final_answer"}"#,
        ),
        replay_text("msg_answer", "answer", Some("final_answer")),
    );
}

#[test]
fn published_text_keeps_its_signature_when_terminal_adds_phase() {
    let first = answer(&[output_text("answer")]);
    let mut terminal = first.clone();
    terminal["phase"] = json!("final_answer");
    let actual = observation(vec![item("done", 0, &first), completed(&[terminal])], false);
    let block = signed_text("answer", r#"{"v":1,"id":"msg_answer"}"#);
    assert_eq!(
        actual,
        json!({
            "live":[
                ["start",null,[]],
                ["text_start",{"content_index":0},[text("")]],
                ["text_end",{"content_index":0,"content":"answer"},[block]]
            ],
            "sink":[],
            "events":["done"],
            "stop":"stop",
            "error":null,
            "stored":[block],
            "replay":[input("first"),replay_text("msg_answer","answer",None),input("next")]
        })
    );
}

fn assert_unscoped_mismatch(delta_kind: &str, terminal_part: Value) {
    let actual = observation(
        vec![
            json!({"type":delta_kind,"delta":"answer"}),
            completed(&[answer(&[terminal_part])]),
        ],
        false,
    );
    assert_eq!(
        actual,
        json!({
            "live":[
                ["start",null,[]],
                ["text_start",{"content_index":0},[text("")]],
                ["text_delta",{"content_index":0,"delta":"answer"},[text("answer")]]
            ],
            "sink":["answer"],
            "events":["error"],
            "stop":"error",
            "error":"Inconsistent OpenAI text",
            "stored":[text("answer")],
            "replay":[input("next")]
        })
    );
}

#[test]
fn unscoped_output_text_rejects_equal_terminal_refusal() {
    assert_unscoped_mismatch("response.output_text.delta", refusal("answer"));
}

#[test]
fn unscoped_refusal_rejects_equal_terminal_output_text() {
    assert_unscoped_mismatch("response.refusal.delta", output_text("answer"));
}

#[test]
fn unscoped_matching_text_and_refusal_close_the_existing_slot() {
    let actual = observation(
        vec![
            json!({"type":"response.output_text.delta","delta":"an"}),
            json!({"type":"response.output_text.delta","delta":"s"}),
            json!({"type":"response.refusal.delta","delta":"wer"}),
            completed(&[answer(&[output_text("ans"), refusal("wer")])]),
        ],
        false,
    );
    let block = signed_text("answer", r#"{"v":1,"id":"msg_answer"}"#);
    assert_eq!(
        actual,
        json!({
            "live":[
                ["start",null,[]],
                ["text_start",{"content_index":0},[text("")]],
                ["text_delta",{"content_index":0,"delta":"an"},[text("an")]],
                ["text_delta",{"content_index":0,"delta":"s"},[text("ans")]],
                ["text_delta",{"content_index":0,"delta":"wer"},[text("answer")]],
                ["text_end",{"content_index":0,"content":"answer"},[block]]
            ],
            "sink":["an","s","wer"],
            "events":["done"],
            "stop":"stop",
            "error":null,
            "stored":[block],
            "replay":[input("first"),replay_text("msg_answer","answer",None),input("next")]
        })
    );
}
