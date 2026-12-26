//! The live OpenAI request carries the session's tools and Waing instructions,
//! and a requested call comes back as a tool call. Local server only.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
};
use waing_host::{Message, openai::OpenAi};

/// Answer one request with these SSE frames and return the request body.
fn exchange(
    setup: impl FnOnce(OpenAi) -> OpenAi,
    history: &[Message],
    frames: Vec<Value>,
) -> (Value, Message) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (mut head, mut byte) = (vec![], [0]);
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap().to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut body = vec![0; length];
        socket.read_exact(&mut body).unwrap();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for f in frames {
            write!(socket, "data: {f}\n\n").unwrap();
        }
        serde_json::from_slice::<Value>(&body).unwrap()
    });
    let client = setup(OpenAi::loopback("gpt-5.4", port).unwrap());
    let response = client.respond(history, &AtomicBool::new(false), &mut |_| {});
    (server.join().unwrap(), response.message)
}

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text})).unwrap()
}
fn done(output: Value) -> Value {
    json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":output}})
}
fn said(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":text}),
        done(json!([{"type":"message","content":[{"type":"output_text","text":text}]}])),
    ]
}
fn read_tool() -> Value {
    json!({"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})
}
fn bash_tool() -> Value {
    json!({"name":"bash","description":"Run a command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}})
}
/// The loopback client's fixed credential.
const BEARER: &str = "dummy-test";
fn tools(list: Vec<Value>) -> impl FnOnce(OpenAi) -> OpenAi {
    move |c| c.with_tools(list).unwrap()
}

#[test]
fn the_request_carries_tools_and_instructions() {
    let setup = |c: OpenAi| {
        c.with_tools(vec![read_tool(), bash_tool()])
            .unwrap()
            .with_instructions("You are Waing.")
    };
    let (body, reply) = exchange(setup, &[user("hello")], said("hi"));
    assert_eq!(reply.text(), "hi");
    assert_eq!(
        body["tools"],
        json!([
            {"type":"function","name":"read","description":"Read a file","parameters":read_tool()["parameters"],"strict":false},
            {"type":"function","name":"bash","description":"Run a command","parameters":bash_tool()["parameters"],"strict":false},
        ])
    );
    let input = body["input"].as_array().unwrap();
    assert!(
        matches!(input[0]["role"].as_str(), Some("system" | "developer")),
        "{body}"
    );
    assert_eq!(input[0]["content"], "You are Waing.");
    assert_eq!(input[1]["role"], "user");
    assert_eq!(input.len(), 2);
    assert_eq!(
        (&body["stream"], &body["store"]),
        (&json!(true), &json!(false))
    );
    assert!(!body.to_string().contains(BEARER));
}

#[test]
fn a_session_without_tools_sends_none() {
    let setup = |c: OpenAi| c.with_instructions("You are Waing.");
    let (body, _) = exchange(setup, &[user("hello")], said("hi"));
    assert!(body.get("tools").is_none(), "{body}");
    assert_eq!(body["input"][0]["content"], "You are Waing.");
    let (body, _) = exchange(tools(vec![]), &[user("hello")], said("hi"));
    assert!(body.get("tools").is_none(), "{body}");
    assert_eq!(body["input"].as_array().unwrap().len(), 1, "{body}");
}

#[test]
fn invalid_or_repeated_definitions_are_refused() {
    let c = OpenAi::loopback("gpt-5.4", 1).unwrap();
    assert!(c.clone().with_tools(vec![json!({"name":"read"})]).is_err());
    assert!(c.with_tools(vec![read_tool(), read_tool()]).is_err());
}

#[test]
fn a_requested_call_becomes_a_tool_call() {
    let frames = vec![
        json!({"type":"response.output_text.delta","delta":"Running."}),
        json!({"type":"response.function_call_arguments.delta","delta":"{\"command\":"}),
        done(json!([
            {"type":"message","content":[{"type":"output_text","text":"Running."}]},
            {"type":"function_call","id":"fc_1","call_id":"call_1","name":"bash","arguments":"{\"command\":\"printf hi\"}","status":"completed"}
        ])),
    ];
    let (_, reply) = exchange(tools(vec![bash_tool()]), &[user("run it")], frames);
    let m = json!(reply);
    assert_eq!(m["stop_reason"], "toolUse", "{m}");
    assert_eq!(
        m["content"],
        json!([
            {"type":"text","text":"Running."},
            // The reference's form: the call ID, then the item ID (L1-4).
            {"type":"toolCall","id":"call_1|fc_1","name":"bash","arguments":{"command":"printf hi"}}
        ])
    );
}

#[test]
fn a_call_without_text_is_an_answer() {
    let frames = vec![done(json!([
        {"type":"function_call","call_id":"call_2","name":"read","arguments":"{\"path\":\"a\"}"}
    ]))];
    let (_, reply) = exchange(tools(vec![read_tool()]), &[user("read a")], frames);
    let m = json!(reply);
    assert_eq!(m["stop_reason"], "toolUse", "{m}");
    assert_eq!(m["content"][0]["id"], "call_2");
}

#[test]
fn unsafe_calls_are_never_dispatched() {
    let call = |arguments: &str, status: &str| {
        vec![done(json!([
            {"type":"function_call","call_id":"call_1","name":"read","arguments":arguments,"status":status}
        ]))]
    };
    let credential = format!("{{\"path\":\"{BEARER}\"}}");
    let escaped: String = BEARER
        .chars()
        .map(|c| format!("\\u{:04x}", c as u32))
        .collect();
    let escaped = format!("{{\"path\":\"{escaped}\"}}");
    for (offered, frames) in [
        // No tools were offered.
        (vec![], call("{\"path\":\"a\"}", "completed")),
        // Partial, not an object, unfinished, or carrying the credential.
        (vec![read_tool()], call("{\"path\":", "completed")),
        (vec![read_tool()], call("[1]", "completed")),
        (vec![read_tool()], call("{\"path\":\"a\"}", "incomplete")),
        (vec![read_tool()], call(&credential, "completed")),
        // The credential written with JSON escapes.
        (vec![read_tool()], call(&escaped, "completed")),
    ] {
        let (_, reply) = exchange(tools(offered), &[user("x")], frames.clone());
        let m = json!(reply);
        assert_eq!(m["stop_reason"], "error", "{frames:?} {m}");
        assert_eq!(m["content"], json!([]), "{m}");
    }
    // Two calls with one ID.
    let twice = vec![done(json!([
        {"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"},
        {"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"}
    ]))];
    let (_, reply) = exchange(tools(vec![read_tool()]), &[user("x")], twice);
    assert_eq!(json!(reply)["stop_reason"], "error");
}

#[test]
fn a_tool_result_goes_back_with_tools_and_instructions() {
    let setup = |c: OpenAi| {
        c.with_tools(vec![bash_tool()])
            .unwrap()
            .with_instructions("You are Waing.")
    };
    let history: Vec<Message> = serde_json::from_value(json!([
        {"role":"user","content":"run it"},
        {"role":"assistant","stop_reason":"toolUse","provider":"openai","api":"openai-responses","model":"gpt-5.4",
         "content":[{"type":"toolCall","id":"call_1|fc_1","name":"bash","arguments":{"command":"printf hi"}}]},
        {"role":"toolResult","tool_call_id":"call_1|fc_1","tool_name":"bash","content":[{"type":"text","text":"hi"}],"is_error":false}
    ]))
    .unwrap();
    let (body, reply) = exchange(setup, &history, said("It printed hi."));
    assert_eq!(reply.text(), "It printed hi.");
    assert_eq!(body["input"][0]["content"], "You are Waing.", "{body}");
    assert_eq!(body["tools"][0]["name"], "bash");
    let input = body["input"].as_array().unwrap();
    let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
    assert_eq!(
        (&call["call_id"], &call["id"], &call["name"]),
        (&json!("call_1"), &json!("fc_1"), &json!("bash"))
    );
    let result = input
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(
        (&result["call_id"], &result["output"]),
        (&json!("call_1"), &json!("hi"))
    );
}

#[test]
fn only_settled_calls_reach_execution() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    use waing_core::{
        OperationId, Turn, TurnRequest,
        r#loop::{Callbacks, Response, SessionState, ToolResult, run_turn},
    };
    struct Counted {
        response: Mutex<Option<Response>>,
        auth: AtomicUsize,
        executed: AtomicUsize,
    }
    impl Callbacks for Counted {
        fn respond(&self, _: &[Message]) -> Response {
            self.response
                .lock()
                .unwrap()
                .take()
                .expect("no extra model attempt")
        }
        fn authorize(&self, call: &Value) -> Result<(), String> {
            assert_eq!(call["name"], "count");
            self.auth.fetch_add(1, SeqCst);
            Ok(())
        }
        fn execute(&self, call: &Value, _: &AtomicBool) -> ToolResult {
            assert_eq!(call["arguments"], json!({}));
            self.executed.fetch_add(1, SeqCst);
            ToolResult::Success {
                text: "counted".into(),
                terminate: true,
            }
        }
    }
    for (case, count) in [
        ("cut", 0),
        ("suffix", 0),
        ("cancel", 0),
        ("length", 0),
        ("approved", 1),
        ("observer_detached", 1),
    ] {
        let call = json!({"type":"function_call","id":"item","name":"count","call_id":"op","arguments":"{}"});
        let item = json!({"type":"response.output_item.done","output_index":0,"item":call});
        let mut terminal = done(json!([call]));
        if case == "length" {
            terminal["type"] = json!("response.incomplete");
            terminal["response"]["status"] = json!("incomplete");
            terminal["response"]["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let mut wire = format!("data: {item}\n\n");
        if case != "cut" {
            wire.push_str(&format!("data: {terminal}\n\n"));
        }
        if case == "suffix" {
            wire.push_str("data: {bad\n\n");
        }
        let abort = AtomicBool::new(false);
        let mut decoder = waing_ai::stream::Decoder::new(waing_ai::Protocol::Responses);
        for chunk in wire.as_bytes().chunks(7) {
            if decoder.push(chunk, &abort, &mut |_| {}).is_err() {
                break;
            }
        }
        abort.store(case == "cancel", SeqCst);
        let mut response = decoder.finish("openai", "fixture", &abort, None);
        if count == 0 {
            assert_eq!(response.message.fields["content"], json!([]), "{case}");
            assert_eq!(
                response.message.fields["stop_reason"],
                if case == "cancel" { "aborted" } else { "error" },
                "{case}"
            );
        } else {
            assert_eq!(response.message.fields["stop_reason"], "toolUse");
        }
        if case == "observer_detached" {
            assert_eq!(response.events.pop(), Some("done"));
        }
        let cb = Counted {
            response: Mutex::new(Some(response)),
            auth: AtomicUsize::new(0),
            executed: AtomicUsize::new(0),
        };
        let mut state = SessionState::new(&cb);
        let request = TurnRequest {
            operation: OperationId::new("probe").unwrap(),
            turn: Turn::Prompt {
                text: "test".into(),
                images: vec![],
            },
        };
        let _ = run_turn(&mut state, request).unwrap();
        assert_eq!(
            (cb.auth.load(SeqCst), cb.executed.load(SeqCst)),
            (count, count),
            "{case}"
        );
    }
}
