//! Cancellation during release of a validated Responses RPC tool suffix.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::Duration,
};
use waing_host::{openai::OpenAi, *};

fn serve(listener: TcpListener, replies: [Vec<Value>; 2]) -> Vec<Value> {
    replies
        .into_iter()
        .map(|frames| {
            let (mut socket, _) = listener.accept().unwrap();
            let timeout = Some(Duration::from_secs(5));
            socket.set_read_timeout(timeout).unwrap();
            socket.set_write_timeout(timeout).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "POST /v1/responses HTTP/1.1\r\n");
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let stream: String = frames.iter().map(|frame| format!("data: {frame}\n\n")).collect();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len()
            )
            .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()["input"].clone()
        })
        .collect()
}

fn tool_frames(index: usize, call_id: &str, item_id: &str, arguments: &str) -> [Value; 3] {
    let item =
        json!({"type":"function_call","call_id":call_id,"id":item_id,"name":"read","arguments":""});
    let mut done = item.clone();
    done["arguments"] = json!(arguments);
    done["status"] = json!("completed");
    [
        json!({"type":"response.output_item.added","output_index":index,"item":item}),
        json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":arguments}),
        json!({"type":"response.output_item.done","output_index":index,"item":done}),
    ]
}

fn completed(output: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output}})
}

struct ObservedOpenAi {
    client: OpenAi,
    history: Mutex<Vec<Vec<Message>>>,
    tool_events: Mutex<Vec<&'static str>>,
}

impl runtime::Model for ObservedOpenAi {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        text: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        self.client.respond(history, abort, text)
    }

    fn stream(&self, call: runtime::Call<'_>) -> r#loop::Response {
        let runtime::Call {
            history,
            abort,
            text,
            thinking,
            event,
        } = call;
        self.history.lock().unwrap().push(history.to_vec());
        self.client.stream(runtime::Call {
            history,
            abort,
            text: &mut |fragment| text(fragment),
            thinking,
            event: &mut |update| {
                if update.kind.starts_with("toolcall_") {
                    self.tool_events.lock().unwrap().push(update.kind);
                }
                event(update);
            },
        })
    }
}

#[derive(Default)]
struct RecordedReads {
    authorized: AtomicUsize,
    executed: AtomicUsize,
}

impl runtime::Tools for RecordedReads {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        self.authorized.fetch_add(1, SeqCst);
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> r#loop::ToolResult {
        self.executed.fetch_add(1, SeqCst);
        r#loop::ToolResult::Success {
            text: "fixture read".into(),
            terminate: true,
        }
    }
}

fn prompt(operation: OperationId, text: &str) -> TurnRequest {
    TurnRequest {
        operation,
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}

fn trace(state: &OperationState) -> Value {
    let OperationState::Terminal { result, .. } = state else {
        panic!("expected a settled operation, got {state:?}");
    };
    serde_json::from_str(result).unwrap()
}

#[test]
fn rpc_responses_abort_inside_released_second_tool_start() {
    const FIRST: &str = "Read both fixtures.";
    const RECOVERY: &str = "Continue with a new question.";
    const FIRST_ARGS: &str = r#"{"path":"one.txt"}"#;
    const SECOND_ARGS: &str = r#"{"path":"two.txt"}"#;

    let first = tool_frames(0, "first", "fc_first", FIRST_ARGS);
    let second = tool_frames(1, "second", "fc_second", SECOND_ARGS);
    let terminal = completed(json!([first[2]["item"], second[2]["item"]]));
    let tools_response = [first, second]
        .into_iter()
        .flatten()
        .chain([terminal])
        .collect();
    let recovery_response = vec![
        json!({"type":"response.output_text.delta","delta":"Recovered."}),
        completed(
            json!([{"type":"message","content":[{"type":"output_text","text":"Recovered."}]}]),
        ),
    ];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || serve(listener, [tools_response, recovery_response]));

    let model = ObservedOpenAi {
        client: OpenAi::loopback("gpt-5.4", port)
            .unwrap()
            .with_max_retries(0)
            .with_rpc_publication()
            .with_tools(vec![json!({"name":"read","description":"Read a fixture",
                "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})])
            .unwrap(),
        history: Mutex::default(),
        tool_events: Mutex::default(),
    };
    let tools = RecordedReads::default();
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.limit = Some(2);
    let directory = tempfile::tempdir().unwrap();
    let config = || Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("rpc-abort").unwrap(),
        generation: 1,
    };
    let sdk = Sdk::persistent(directory.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let handle = session.automation_handle();
    let operation = OperationId::new("interrupted").unwrap();
    let updates = Mutex::new(Vec::new());
    session
        .run_observed(
            &driver,
            prompt(operation.clone(), FIRST),
            &mut |_| {},
            &|event| {
                if let Some(update) = &event.update {
                    let content = &event.message.as_ref().unwrap().fields["content"];
                    updates.lock().unwrap().push(json!([update, content]));
                    if update["type"] == "toolcall_start" && update["content_index"] == 1 {
                        handle.cancel(operation.clone()).unwrap();
                    }
                }
            },
        )
        .unwrap();

    let first_empty = json!({"type":"toolCall","id":"first|fc_first","name":"read","arguments":{}});
    let first_full = json!({"type":"toolCall","id":"first|fc_first","name":"read","arguments":{"path":"one.txt"}});
    let second_empty =
        json!({"type":"toolCall","id":"second|fc_second","name":"read","arguments":{}});
    let accepted = json!([first_full, second_empty]);
    let updates = updates.into_inner().unwrap();
    assert_eq!(
        updates,
        [
            json!([{"type":"toolcall_start","content_index":0},[first_empty]]),
            json!([{"type":"toolcall_delta","content_index":0,"delta":FIRST_ARGS},[first_full]]),
            json!([{"type":"toolcall_end","content_index":0,"tool_call":first_full},[first_full]]),
            json!([{"type":"toolcall_start","content_index":1},accepted]),
        ],
        "the accepted RPC updates must stop at the released second start"
    );
    assert_eq!(
        *model.tool_events.lock().unwrap(),
        [
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "toolcall_start"
        ],
        "the provider must publish no tool update after cancellation"
    );
    let settled = handle.lookup(operation.clone()).unwrap();
    let settled_trace = trace(&settled);
    let transcript = settled_trace["transcript"].as_array().unwrap();
    let first_user = json!({"role":"user","content":FIRST});
    assert_eq!(settled_trace["cancelled"], true);
    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[0], first_user);
    assert_eq!(transcript[1]["content"], accepted);
    assert_eq!(transcript[1]["stop_reason"], "aborted");
    assert_eq!(transcript[1]["error_message"], "Operation aborted");
    drop(session);
    drop(sdk);

    let sdk = Sdk::persistent(directory.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let handle = session.automation_handle();
    assert_eq!(handle.lookup(operation).unwrap(), settled);
    let recover = OperationId::new("recovered").unwrap();
    session
        .run(&driver, prompt(recover.clone(), RECOVERY))
        .unwrap();
    assert_eq!(
        trace(&handle.lookup(recover).unwrap())["result"],
        "Recovered."
    );
    assert_eq!(tools.authorized.load(SeqCst), 0);
    assert_eq!(tools.executed.load(SeqCst), 0);

    // The reopened history contains the accepted preview; the real request sent
    // to Responses excludes the unanswered turn and any unconfirmed tool work.
    let recovery_user = json!({"role":"user","content":RECOVERY});
    assert_eq!(
        json!(model.history.into_inner().unwrap()),
        json!([[first_user], [first_user, transcript[1], recovery_user]])
    );
    let input = |text| json!([{"role":"user","content":[{"type":"input_text","text":text}]}]);
    assert_eq!(server.join().unwrap(), [input(FIRST), input(RECOVERY)]);
}
