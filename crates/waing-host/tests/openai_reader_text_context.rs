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
    openai::OpenAi,
    runtime::{Call, Model},
};

fn item_event(stage: &str, index: usize, item: Value) -> Value {
    json!({"type": format!("response.output_item.{stage}"), "output_index": index, "item": item})
}

fn terminal_answer() -> Value {
    json!({"type": "message", "id": "msg_answer", "role": "assistant", "phase": "final_answer",
        "content": [{"type": "output_text", "text": "answer"}]})
}

fn completed(output: Vec<Value>) -> Value {
    json!({"type": "response.completed", "response": {"status": "completed", "output": output}})
}

fn answer_delta() -> Value {
    json!({"type": "response.output_text.delta", "output_index": 2, "delta": "answer"})
}

fn repeated_add(role: &str, phase: &str) -> Vec<Value> {
    vec![
        item_event(
            "added",
            2,
            json!({"type": "message", "role": role, "phase": phase}),
        ),
        item_event("added", 2, json!({"type": "message"})),
        answer_delta(),
        completed(vec![terminal_answer()]),
    ]
}

fn signed_answer() -> Value {
    json!({"type": "text", "text": "answer",
        "text_signature": r#"{"v":1,"id":"msg_answer","phase":"final_answer"}"#})
}

fn respond(frames: Vec<Value>) -> (Message, Vec<(usize, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let _server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = BufReader::new(&mut socket);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(request.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        request.read_exact(&mut vec![0; length]).unwrap();
        let mut wire = String::new();
        for frame in frames {
            writeln!(wire, "data: {frame}\n").unwrap();
        }
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{wire}",
            wire.len()
        )
        .unwrap();
    });
    let client = OpenAi::loopback("gpt-5.4", port)
        .unwrap()
        .with_max_retries(0);
    let first: Message =
        serde_json::from_value(json!({"role": "user", "content": "first"})).unwrap();
    let mut ends = Vec::new();
    let response = client.stream(Call {
        history: &[first],
        abort: &AtomicBool::new(false),
        text: &mut |_| {},
        thinking: None,
        event: &mut |event| {
            if event.kind == "text_end" {
                let index = event.fields.unwrap()["content_index"].as_u64().unwrap() as usize;
                ends.push((
                    index,
                    event.partial.unwrap().fields["content"][index].clone(),
                ));
            }
        },
    });
    (response.message, ends)
}

#[test]
fn repeat_without_context_cannot_confirm_incompatible_terminal_text() {
    let mut observed = Vec::new();
    for (role, phase) in [("assistant", "commentary"), ("user", "final_answer")] {
        let (message, ends) = respond(repeated_add(role, phase));
        observed.push(json!([
            role,
            phase,
            message.fields["stop_reason"],
            message.fields.get("error_message"),
            message.fields["content"],
            ends
        ]));
    }
    assert_eq!(
        observed,
        [
            json!([
                "assistant",
                "commentary",
                "error",
                "Inconsistent OpenAI text",
                [{"type": "text", "text": "answer"}],
                []
            ]),
            json!([
                "user",
                "final_answer",
                "error",
                "Inconsistent OpenAI text",
                [{"type": "text", "text": "answer"}],
                []
            ]),
        ]
    );
}

#[test]
fn repeat_without_context_can_confirm_compatible_terminal_text() {
    let (message, ends) = respond(repeated_add("assistant", "final_answer"));
    let answer = signed_answer();
    assert_eq!(message.fields["stop_reason"], "stop");
    assert_eq!(message.fields["content"], json!([answer]));
    assert_eq!(ends, [(0, answer)]);
}

#[test]
fn stable_done_anchors_preserve_signatures_and_live_indices() {
    let answer = terminal_answer();
    let anchor = json!({"type": "message", "id": "msg_anchor", "role": "assistant",
        "content": [{"type": "output_text", "text": "anchor"}]});
    let (message, ends) = respond(vec![
        item_event("added", 2, json!({"type": "message"})),
        answer_delta(),
        item_event("done", 2, answer.clone()),
        item_event("done", 4, anchor.clone()),
        completed(vec![answer, anchor]),
    ]);
    let answer = signed_answer();
    let anchor = json!({"type": "text", "text": "anchor",
        "text_signature": r#"{"v":1,"id":"msg_anchor"}"#});
    assert_eq!(message.fields["stop_reason"], "stop");
    assert_eq!(message.fields["content"], json!([answer, anchor]));
    assert_eq!(ends, [(0, answer), (1, anchor)]);
}
