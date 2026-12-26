//! OpenAI turns run on the shared `runtime::Driver` (K1 slice 1): one loop,
//! one set of hooks. Checked at a local server that records each request body.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};
use waing_host::{openai::OpenAi, *};

/// Answers requests with scripted streams and keeps the bodies.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    job: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new() -> Self {
        Self::scripted(vec![said("done")])
    }
    fn scripted(replies: Vec<Vec<Value>>) -> Self {
        Self::serve(replies, true)
    }
    fn finite(replies: Vec<Vec<Value>>) -> Self {
        Self::serve(replies, false)
    }
    fn serve(mut replies: Vec<Vec<Value>>, repeat_last: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = Arc::<Mutex<Vec<String>>>::default();
        let stop = Arc::<AtomicBool>::default();
        let (seen, ended) = (bodies.clone(), stop.clone());
        let job = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if ended.load(SeqCst) {
                    break;
                }
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let (mut head, mut byte) = (vec![], [0]);
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                seen.lock().unwrap().push(String::from_utf8(body).unwrap());
                if !repeat_last && replies.is_empty() {
                    socket
                        .write_all(b"HTTP/1.1 400 Script exhausted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    continue;
                }
                let events = if repeat_last && replies.len() == 1 {
                    replies[0].clone()
                } else {
                    replies.remove(0)
                };
                let stream: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                    stream.len()
                );
                socket.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            port,
            bodies,
            stop,
            job: Some(job),
        }
    }
    fn bodies(mut self) -> Vec<String> {
        self.stop.store(true, SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        self.job.take().unwrap().join().unwrap();
        self.bodies.lock().unwrap().clone()
    }
}
fn done(output: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output}})
}
fn said(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":text}),
        done(json!([{"type":"message","content":[{"type":"output_text","text":text}]}])),
    ]
}
fn session() -> Session {
    Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .local_session(SessionSpec::Create(SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    }))
    .unwrap()
}
fn prompt(id: &str, images: Vec<String>) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images,
        },
    }
}
fn result(s: &Session, id: &str) -> String {
    match s
        .automation_handle()
        .lookup(OperationId::new(id).unwrap())
        .unwrap()
    {
        OperationState::Terminal { result, .. } => result,
        state => panic!("{state:?}"),
    }
}
/// A scripted model for the turn that leaves a compaction summary in the chat.
struct Scripted;
impl runtime::Model for Scripted {
    fn respond(
        &self,
        _: &[Message],
        _: &AtomicBool,
        _: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        r#loop::Response {
            message: serde_json::from_value(json!({"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"stop"})).unwrap(),
            events: vec!["start", "text_delta", "done"],
        }
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("No tools registered".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> r#loop::ToolResult {
        unreachable!()
    }
}

fn branch_oracle() -> Value {
    serde_json::from_str(include_str!("fixtures/branch_composition.json")).unwrap()
}

/// Isolate the existing branch-to-provider path while SDK navigation is pending.
#[test]
fn branch_summary_sends_python_system_and_output_limit() {
    use waing_host::compaction::{Entry, Mode, Summaries};

    let server = Server::scripted(vec![said("The detour verified the expected result.")]);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_max_retries(0);
    let active = models::Model {
        context_window: 128_000,
        max_tokens: 8_192,
        ..models::Model::new("openai", client.binding().0)
    };
    let rows: Vec<_> = [
        ("assistant", "First discarded answer."),
        ("user", "Try a detour."),
        ("assistant", "Second discarded answer."),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (role, text))| Entry {
        id: i.to_string(),
        message: serde_json::from_value(json!({
            "role": role,
            "content": [{"type": "text", "text": text}],
        }))
        .unwrap(),
    })
    .collect();
    Summaries {
        active: &active,
        auxiliary: None,
        date: "2026-12-19",
        now: 0,
    }
    .generate(&client, &rows, Mode::Branch, &AtomicBool::default())
    .unwrap();

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let wire: Value = serde_json::from_str(&bodies[0]).unwrap();
    let want = &branch_oracle()["summary_requests"][0];
    assert_eq!(wire["model"], client.binding().0);
    assert_eq!(
        (
            wire["input"][0]["content"].as_str(),
            &wire["max_output_tokens"]
        ),
        (want["system"].as_str(), &want["limit"]),
        "branch summary must send separate system text and the Python output limit"
    );
}

/// A chat compacted earlier continues on OpenAI: the summary reaches the model
/// as reference text, as Python's `convert_to_llm` sends it.
#[test]
fn a_compacted_chat_continues_on_openai() {
    let s = session();
    let mut driver = runtime::Driver::new(&Scripted, &NoTools);
    driver.history = vec![
        serde_json::from_value(json!({"role":"compactionSummary","summary":"old facts","timestamp":1}))
            .unwrap(),
    ];
    s.run(&driver, prompt("first", vec![])).unwrap();

    let server = Server::new();
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    s.execute_openai(&client, prompt("second", vec![])).unwrap();
    let text = result(&s, "second");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1, "result: {text}");
    assert!(bodies[0].contains("old facts"), "{}", bodies[0]);
    assert!(
        bodies[0].contains("CONTEXT COMPACTION"),
        "{}",
        bodies[0]
    );
    assert!(text.contains("done"), "{text}");
}

/// A model whose answer fails.
struct Failing;
impl runtime::Model for Failing {
    fn respond(
        &self,
        _: &[Message],
        _: &AtomicBool,
        _: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        r#loop::Response {
            message: serde_json::from_value(json!({"role":"assistant","content":[],"stop_reason":"error","error_message":"boom","retryable":false})).unwrap(),
            events: vec!["start", "error"],
        }
    }
}

/// A33. A failed answer does not cost a compacted chat its summary. The request
/// after a tool result is built by the history adapter, which leaves out a failed
/// answer and the question it left unanswered; the summary before that question
/// is not a question and stays.
#[test]
fn a_failed_answer_does_not_drop_the_summary() {
    let s = session();
    let mut driver = runtime::Driver::new(&Failing, &NoTools);
    driver.history = vec![
        serde_json::from_value(json!({"role":"compactionSummary","summary":"old facts","timestamp":1}))
            .unwrap(),
    ];
    s.run(&driver, prompt("failed", vec![])).unwrap();
    assert!(result(&s, "failed").contains("boom"));

    let call = vec![done(json!([
        {"type":"function_call","call_id":"call_1","name":"bash","arguments":"{\"command\":\"printf hi\"}","status":"completed"}
    ]))];
    let server = Server::scripted(vec![call, said("done")]);
    let bash = json!({"name":"bash","description":"Run a command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}});
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![bash])
        .unwrap();
    s.execute_openai(&client, prompt("next", vec![])).unwrap();
    let text = result(&s, "next");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "result: {text}");
    for (i, body) in bodies.iter().enumerate() {
        assert!(body.contains("old facts"), "request {i}: {body}");
        assert!(body.contains("CONTEXT COMPACTION"), "request {i}: {body}");
    }
    assert!(bodies[1].contains("No tools registered"), "{}", bodies[1]);
    assert!(text.contains("done"), "{text}");
}

/// Images in a prompt still reach OpenAI after the move onto the shared driver.
#[test]
fn images_still_reach_openai() {
    let s = session();
    let server = Server::new();
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    s.execute_openai(
        &client,
        prompt("image", vec!["data:image/png;base64,iVBORw0KGgo=".into()]),
    )
    .unwrap();
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let body: Value = serde_json::from_str(&bodies[0]).unwrap();
    let parts = &body["input"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(parts[1]["type"], "input_image", "{body}");
    assert_eq!(parts[1]["image_url"], "data:image/png;base64,iVBORw0KGgo=");
    assert!(!bodies[0].contains("Image reading is disabled"));
}

/// A client that offers tools still runs its turn here, and a requested call
/// is answered "No tools registered": this entry point has no tool boundary.
#[test]
fn an_offered_tool_is_refused_and_the_turn_continues() {
    let s = session();
    let call = vec![done(json!([
        {"type":"function_call","call_id":"call_1","name":"bash","arguments":"{\"command\":\"printf hi\"}","status":"completed"}
    ]))];
    let server = Server::scripted(vec![call, said("done")]);
    let bash = json!({"name":"bash","description":"Run a command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}});
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_tools(vec![bash])
        .unwrap();
    s.execute_openai(&client, prompt("tools", vec![])).unwrap();
    let text = result(&s, "tools");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "result: {text}");
    assert!(bodies[1].contains("No tools registered"), "{}", bodies[1]);
    assert!(text.contains("done"), "{text}");
}

const H4_SEED: &str = "Run the earlier confirmed read.";
const H4_INTERRUPTED: &str = "Start the separate preview turn.";
const H4_RESUMED: &str = "Continue after reopening the chat.";
const H4_RESULT: &str = "Confirmed contents from the earlier read.";
const H4_PREVIEW_TEXT: &str = "Here is the full accepted text.";
const H4_PREVIEW_THOUGHT: &str = "Review the preview only.";

#[derive(Clone, Copy)]
enum PreviewCut {
    Early,
    Late,
    Failed,
    ValidArguments,
}

struct ObservedOpenAi {
    client: OpenAi,
    inputs: Mutex<Vec<Vec<Message>>>,
}

impl ObservedOpenAi {
    fn new(server: &Server) -> Self {
        let read = json!({
            "name":"read","description":"Read a fixture",
            "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}
        });
        Self {
            client: OpenAi::loopback("gpt-5.4", server.port)
                .unwrap()
                .with_thinking("medium")
                .with_tools(vec![read])
                .unwrap(),
            inputs: Mutex::default(),
        }
    }
}

impl runtime::Model for ObservedOpenAi {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        self.inputs.lock().unwrap().push(history.to_vec());
        self.client.respond(history, abort, emit)
    }

    fn stream(&self, call: runtime::Call<'_>) -> r#loop::Response {
        self.inputs.lock().unwrap().push(call.history.to_vec());
        runtime::Model::stream(&self.client, call)
    }
}

#[derive(Default)]
struct RecordedReads {
    authorized: Mutex<Vec<Value>>,
    executed: Mutex<Vec<Value>>,
}

impl runtime::Tools for RecordedReads {
    fn authorize(&self, call: &Value) -> Result<(), String> {
        self.authorized.lock().unwrap().push(call.clone());
        Ok(())
    }

    fn execute(&self, call: &Value, _: &AtomicBool) -> r#loop::ToolResult {
        self.executed.lock().unwrap().push(call.clone());
        r#loop::ToolResult::Success {
            text: H4_RESULT.into(),
            terminate: false,
        }
    }
}

fn h4_config() -> Config {
    Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    }
}

fn h4_prompt(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}

fn h4_lookup(session: &Session, id: &str) -> OperationState {
    session
        .automation_handle()
        .lookup(OperationId::new(id).unwrap())
        .unwrap()
}

fn h4_trace(state: &OperationState) -> Value {
    let OperationState::Terminal { result, .. } = state else {
        panic!("expected a settled operation, got {state:?}");
    };
    serde_json::from_str(result).unwrap()
}

fn h4_inputs(server: Server) -> Vec<Value> {
    server
        .bodies()
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap()["input"].clone())
        .collect()
}

fn h4_text_item(id: &str, phase: &str, text: &str) -> Value {
    json!({
        "type":"message","role":"assistant","status":"completed","id":id,"phase":phase,
        "content":[{"type":"output_text","text":text,"annotations":[]}]
    })
}

fn h4_reasoning_item(id: &str, summary: &str) -> Value {
    json!({
        "type":"reasoning","id":id,"summary":[{"type":"summary_text","text":summary}],
        "encrypted_content":format!("opaque-{id}")
    })
}

fn h4_item_done(index: usize, item: &Value) -> Value {
    json!({"type":"response.output_item.done","output_index":index,"item":item})
}

fn h4_user_input(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"input_text","text":text}]})
}

fn h4_call_block(id: &str, arguments: &Value) -> Value {
    json!({"type":"toolCall","id":id,"name":"read","arguments":arguments})
}

fn assert_rpc_staged_arguments_diagnostic(later: Option<Value>) {
    let args = r#"{"path":"one.txt"}"#;
    let first = json!({"type":"function_call","id":"fc_first","call_id":"first",
        "name":"read","arguments":""});
    let mut first_done = first.clone();
    first_done["arguments"] = json!(args);
    first_done["status"] = json!("completed");
    let mut frames = vec![
        json!({"type":"response.output_item.added","output_index":0,"item":first}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":args}),
        h4_item_done(0, &first_done),
        json!({"type":"response.output_item.added","output_index":1,"item":{
            "type":"function_call","id":"fc_second","call_id":"second","name":"read","arguments":""
        }}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":\""}),
        // The raw argument string is safe. The decoded path trips the loopback guard.
        json!({"type":"response.function_call_arguments.done","output_index":1,
            "item_id":"fc_second","arguments":r#"{"path":"dummy\u002dtest"}"#}),
    ];
    frames.extend(later);
    let server = Server::finite(vec![frames, said("Recovered.")]);
    let client = ObservedOpenAi::new(&server).client.with_rpc_publication();
    let tools = RecordedReads::default();
    let mut driver = runtime::Driver::new(&client, &tools);
    driver.limit = Some(2);
    let session = session();
    let previews = Mutex::new(Vec::new());
    session
        .run_observed(
            &driver,
            h4_prompt("rejected", H4_INTERRUPTED),
            &mut |_| {},
            &|event| {
                if let Some(update) = &event.update
                    && update["type"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("toolcall_"))
                {
                    let content = &event.message.as_ref().unwrap().fields["content"];
                    previews
                        .lock()
                        .unwrap()
                        .push(json!([update["type"], content]));
                }
            },
        )
        .unwrap();
    let settlement = h4_trace(&h4_lookup(&session, "rejected"));
    let accepted = json!([h4_call_block("first|fc_first", &json!({"path":"one.txt"}))]);
    assert_eq!(
        previews.into_inner().unwrap(),
        [
            json!([
                "toolcall_start",
                [h4_call_block("first|fc_first", &json!({}))]
            ]),
            json!(["toolcall_delta", accepted]),
        ]
    );
    let transcript = settlement["transcript"].as_array().unwrap();
    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[0], json!({"role":"user","content":H4_INTERRUPTED}));
    assert_eq!(transcript[1]["content"], accepted);
    assert_eq!(transcript[1]["stop_reason"], "error");

    session
        .run(&driver, h4_prompt("recovered", H4_RESUMED))
        .unwrap();
    assert_eq!(
        h4_trace(&h4_lookup(&session, "recovered"))["result"],
        "Recovered."
    );
    assert_eq!(
        h4_inputs(server),
        [
            json!([h4_user_input(H4_INTERRUPTED)]),
            json!([h4_user_input(H4_RESUMED)]),
        ],
        "the recovery request must omit the unanswered prompt and both unconfirmed calls and their results"
    );
    assert!(tools.authorized.into_inner().unwrap().is_empty());
    assert!(tools.executed.into_inner().unwrap().is_empty());
    assert_eq!(transcript[1]["error_message"], "OpenAI response withheld");
}

#[test]
fn rpc_staged_arguments_diagnostic_precedes_provider_failure() {
    assert_rpc_staged_arguments_diagnostic(Some(json!({"type":"response.failed"})));
}

#[test]
fn rpc_staged_arguments_diagnostic_precedes_eof() {
    assert_rpc_staged_arguments_diagnostic(None);
}

fn h4_retained_history(cut: PreviewCut) {
    let seed_text = h4_text_item("msg_h4_seed", "commentary", "Reading the earlier file.");
    let seed_thought = h4_reasoning_item("rs_h4_seed", "Read the earlier file.");
    let seed_args = r#"{"path":"earlier.txt"}"#;
    let seed_call = json!({
        "type":"function_call","id":"fc_h4_seed","call_id":"call_h4_seed",
        "name":"read","arguments":seed_args,"status":"completed"
    });
    let seed_answer = h4_text_item("msg_h4_seed_end", "final_answer", "Earlier read complete.");
    let seed_server = Server::finite(vec![
        vec![
            h4_item_done(0, &seed_text),
            h4_item_done(1, &seed_thought),
            h4_item_done(2, &seed_call),
            done(json!([seed_text, seed_thought, seed_call])),
        ],
        vec![done(json!([seed_answer]))],
    ]);
    let directory = tempfile::tempdir().unwrap();
    let key = SessionKey {
        id: SessionId::new("h4-history").unwrap(),
        generation: 1,
    };
    let sdk = Sdk::persistent(directory.path(), h4_config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let seed_model = ObservedOpenAi::new(&seed_server);
    let seed_tools = RecordedReads::default();
    // Allow one excess iteration so it reaches the exhausted fixture and the
    // exact count assertion. The driver still bounds a broken turn loop.
    let mut driver = runtime::Driver::new(&seed_model, &seed_tools);
    driver.limit = Some(3);
    session.run(&driver, h4_prompt("h4-seed", H4_SEED)).unwrap();
    let seed = h4_lookup(&session, "h4-seed");

    let text_item = h4_text_item("msg_h4_preview", "commentary", H4_PREVIEW_TEXT);
    let reason_item = h4_reasoning_item("rs_h4_preview", H4_PREVIEW_THOUGHT);
    let mut frames = vec![
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_h4_preview"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":H4_PREVIEW_TEXT}),
        h4_item_done(0, &text_item),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"reasoning","id":"rs_h4_preview"}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":1,"delta":H4_PREVIEW_THOUGHT}),
        h4_item_done(1, &reason_item),
    ];
    let fixture: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/tool_preview.json")).unwrap();
    let malformed = fixture
        .iter()
        .find(|case| case["incomplete"] == true)
        .unwrap();
    let failed = json!({"type":"response.failed","response":{"status":"failed","error":{"message":"Fixture failure"}}});
    let (call_id, preview_events) = if matches!(cut, PreviewCut::ValidArguments) {
        let raw = r#"{"path":"valid-preview.txt"}"#;
        frames.extend([
            json!({"type":"response.output_item.added","output_index":2,"item":{
                "type":"function_call","id":"fc_h4_valid","call_id":"call_h4_valid","name":"read","arguments":""
            }}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":raw}),
        ]);
        (
            "call_h4_valid|fc_h4_valid",
            json!([
                ["toolcall_start", null, {}],
                ["toolcall_delta", raw, {"path":"valid-preview.txt"}],
            ]),
        )
    } else {
        let mut wire = malformed["frames"].as_array().unwrap().clone();
        for frame in &mut wire {
            if let Some(index) = frame.get_mut("output_index") {
                *index = json!(2);
            }
        }
        if matches!(cut, PreviewCut::Failed) {
            // The arguments-done frame releases the original guarded delta.
            // Fail before the item and response completion frames.
            wire.truncate(3);
            wire.push(failed);
        } else {
            let output = wire.last_mut().unwrap()["response"]["output"]
                .as_array_mut()
                .unwrap();
            output.splice(..0, [text_item, reason_item.clone()]);
        }
        frames.extend(wire);
        let mut events = malformed["events"].as_array().unwrap().clone();
        if !matches!(cut, PreviewCut::Late) {
            events.truncate(2);
        }
        ("id|fc", json!(events))
    };
    let events = preview_events.as_array().unwrap();
    let last = events.last().unwrap();
    let preview = h4_call_block(call_id, &last[2]);
    let cancel_at = (!matches!(cut, PreviewCut::Failed)).then(|| last[0].as_str().unwrap());
    let interrupted_server = Server::finite(vec![frames]);
    let interrupted_model = ObservedOpenAi::new(&interrupted_server);
    let interrupted_tools = RecordedReads::default();
    let request = h4_prompt("h4-interrupted", H4_INTERRUPTED);
    let operation = request.operation.clone();
    let observed = Mutex::new(Vec::new());
    let visible = Mutex::new(String::new());
    let mut driver = runtime::Driver::new(&interrupted_model, &interrupted_tools);
    driver.limit = Some(2);
    let on_text = |text: &str| visible.lock().unwrap().push_str(text);
    driver.on_text = Some(&on_text);
    session
        .run_observed(&driver, request, &mut |_| {}, &|event| {
            let terminal = matches!(event.kind, "message_end" | "turn_end" | "agent_end");
            if event.update.is_some() || terminal {
                assert_eq!(
                    session
                        .automation_handle()
                        .lookup(operation.clone())
                        .unwrap(),
                    OperationState::Running,
                    "{} must reach the observer before durable settlement",
                    event.kind
                );
            }
            if let Some(update) = &event.update {
                let content = &event.message.as_ref().unwrap().fields["content"];
                observed
                    .lock()
                    .unwrap()
                    .push(json!([event.kind, update, content]));
                if cancel_at.is_some_and(|kind| update["type"] == kind) && content[2] == preview {
                    session
                        .automation_handle()
                        .cancel(operation.clone())
                        .unwrap();
                }
            }
            if terminal {
                observed
                    .lock()
                    .unwrap()
                    .push(json!([event.kind, event.message, event.messages]));
            }
        })
        .unwrap();
    let interrupted = h4_lookup(&session, "h4-interrupted");
    let settlement = h4_trace(&interrupted);
    observed.lock().unwrap().push(json!([
        "settled",
        settlement["transcript"][1],
        settlement["result"]
    ]));
    drop(session);
    drop(sdk);

    let sdk = Sdk::persistent(directory.path(), h4_config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let reopened_seed = h4_lookup(&session, "h4-seed");
    let reopened_interrupted = h4_lookup(&session, "h4-interrupted");
    let resumed_server = Server::finite(vec![said("Answer after reopening.")]);
    let resumed_model = ObservedOpenAi::new(&resumed_server);
    let resumed_tools = RecordedReads::default();
    let mut driver = runtime::Driver::new(&resumed_model, &resumed_tools);
    driver.limit = Some(2);
    assert!(driver.history.is_empty());
    session
        .run(&driver, h4_prompt("h4-resumed", H4_RESUMED))
        .unwrap();
    let resumed_trace = h4_trace(&h4_lookup(&session, "h4-resumed"));

    let seed_requests = h4_inputs(seed_server);
    let interrupted_requests = h4_inputs(interrupted_server);
    let resumed_requests = h4_inputs(resumed_server);
    let resumed_history = resumed_model.inputs.into_inner().unwrap();
    assert_eq!(
        [
            (seed_model.inputs.lock().unwrap().len(), seed_requests.len()),
            (
                interrupted_model.inputs.lock().unwrap().len(),
                interrupted_requests.len()
            ),
            (resumed_history.len(), resumed_requests.len()),
        ],
        [(2, 2), (1, 1), (1, 1)],
        "model invocations and HTTP requests for seed, interruption and resume"
    );
    for tools in [interrupted_tools, resumed_tools] {
        assert_eq!(
            (
                tools.authorized.into_inner().unwrap().len(),
                tools.executed.into_inner().unwrap().len(),
            ),
            (0, 0),
            "all authorizations and executions outside the positive seed"
        );
    }
    let seed_block = h4_call_block("call_h4_seed|fc_h4_seed", &json!({"path":"earlier.txt"}));
    assert_eq!(
        seed_tools.authorized.into_inner().unwrap(),
        [seed_block.clone()]
    );
    assert_eq!(
        seed_tools.executed.into_inner().unwrap(),
        [seed_block.clone()]
    );
    let seed_exchange = [
        h4_user_input(H4_SEED),
        seed_text,
        seed_thought,
        json!({"type":"function_call","id":"fc_h4_seed","call_id":"call_h4_seed","name":"read","arguments":seed_args}),
        json!({"type":"function_call_output","call_id":"call_h4_seed","output":H4_RESULT}),
    ];
    assert_eq!(
        seed_requests,
        [json!([h4_user_input(H4_SEED)]), json!(seed_exchange)]
    );
    let valid_history = [seed_exchange.as_slice(), &[seed_answer]].concat();
    assert_eq!(
        interrupted_requests,
        [json!(
            [valid_history.as_slice(), &[h4_user_input(H4_INTERRUPTED)]].concat()
        )]
    );
    assert_eq!(
        resumed_requests,
        [json!(
            [valid_history.as_slice(), &[h4_user_input(H4_RESUMED)]].concat()
        )]
    );
    assert_eq!(resumed_trace["cancelled"], false);
    assert_eq!(resumed_trace["result"], "Answer after reopening.");
    assert_eq!(resumed_trace["transcript"][1]["stop_reason"], "stop");

    assert_eq!(reopened_seed, seed);
    assert_eq!(reopened_interrupted, interrupted);
    let seed_trace = h4_trace(&reopened_seed);
    let seed_messages = seed_trace["transcript"].as_array().unwrap();
    assert_eq!(seed_messages.len(), 4);
    assert_eq!(seed_messages[1]["content"][2], seed_block);
    assert_eq!(
        seed_messages[2],
        json!({"role":"toolResult","tool_call_id":"call_h4_seed|fc_h4_seed","tool_name":"read",
            "content":[{"type":"text","text":H4_RESULT}],"is_error":false})
    );
    assert_eq!(seed_messages[3]["stop_reason"], "stop");
    let trace = h4_trace(&reopened_interrupted);
    let transcript = trace["transcript"].as_array().unwrap();
    assert_eq!(transcript.len(), 2);
    let question = json!({"role":"user","content":H4_INTERRUPTED});
    assert_eq!(transcript[0], question);
    let settled = &transcript[1];
    assert_eq!(settled["role"], "assistant");
    assert_eq!(trace["cancelled"], cancel_at.is_some());
    let (status, diagnostic) = if cancel_at.is_some() {
        ("aborted", "Operation aborted")
    } else {
        ("error", "OpenAI response failed")
    };
    assert_eq!(settled["stop_reason"], status);
    assert_eq!(settled["error_message"], diagnostic);
    assert!(
        trace["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(Value::is_null)
    );
    assert_eq!(
        json!(resumed_history[0]),
        json!(
            [
                seed_messages.as_slice(),
                transcript.as_slice(),
                &[json!({"role":"user","content":H4_RESUMED})]
            ]
            .concat()
        )
    );

    let observed = observed.into_inner().unwrap();
    let thinking_end = observed
        .iter()
        .find(|event| event[0] == "message_update" && event[1]["type"] == "thinking_end")
        .expect("missing reasoning completion");
    let signature = thinking_end[2][1]["thinking_signature"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(signature).unwrap(),
        reason_item
    );
    let signed_text = json!({
        "type":"text","text":H4_PREVIEW_TEXT,
        "text_signature":r#"{"v":1,"id":"msg_h4_preview","phase":"commentary"}"#
    });
    let thinking =
        json!({"type":"thinking","thinking":H4_PREVIEW_THOUGHT,"thinking_signature":signature});
    assert_eq!(visible.into_inner().unwrap(), H4_PREVIEW_TEXT);
    let mut expected_events = vec![
        json!(["message_end", question, []]),
        json!(["message_update", {"type":"text_start","content_index":0},
            [{"type":"text","text":""}]]),
        json!(["message_update", {"type":"text_delta","content_index":0,"delta":H4_PREVIEW_TEXT},
            [{"type":"text","text":H4_PREVIEW_TEXT}]]),
        json!(["message_update", {"type":"text_end","content_index":0,"content":H4_PREVIEW_TEXT},
            [signed_text]]),
        json!(["message_update", {"type":"thinking_start","content_index":1},
            [signed_text, {"type":"thinking","thinking":""}]]),
        json!(["message_update", {"type":"thinking_delta","content_index":1,"delta":H4_PREVIEW_THOUGHT},
            [signed_text, {"type":"thinking","thinking":H4_PREVIEW_THOUGHT}]]),
        json!(["message_update", {"type":"thinking_end","content_index":1,"content":H4_PREVIEW_THOUGHT},
            [signed_text, thinking]]),
    ];
    expected_events.extend(events.iter().map(|event| {
        let block = h4_call_block(call_id, &event[2]);
        let mut update = json!({"type":event[0],"content_index":2});
        match event[0].as_str().unwrap() {
            "toolcall_delta" => update["delta"] = event[1].clone(),
            "toolcall_end" => update["tool_call"] = block.clone(),
            "toolcall_start" => (),
            kind => panic!("unexpected fixture event {kind}"),
        }
        json!(["message_update", update, [signed_text, thinking, block]])
    }));
    let mut expected = settled.clone();
    expected["content"] = json!([signed_text, thinking, preview]);
    expected_events.extend([
        json!(["message_end", expected, []]),
        json!(["turn_end", expected, []]),
        json!(["agent_end", null, [question, expected]]),
        json!(["settled", expected, H4_PREVIEW_TEXT]),
    ]);
    assert_eq!(
        observed, expected_events,
        "the preview updates must precede the terminal observers and durable settlement with the full accepted content"
    );
}

#[test]
fn h4_early_cancellation_retains_the_malformed_preview() {
    h4_retained_history(PreviewCut::Early);
}

#[test]
fn h4_late_cancellation_retains_the_malformed_preview() {
    h4_retained_history(PreviewCut::Late);
}

#[test]
fn h4_explicit_failure_retains_the_malformed_preview() {
    h4_retained_history(PreviewCut::Failed);
}

#[test]
fn h4_cancellation_retains_a_valid_arguments_preview() {
    h4_retained_history(PreviewCut::ValidArguments);
}

// Capture the real adapter return from the same invocation that lends the
// driver its live partials.
struct ObservedMalformedCompletion {
    model: ObservedOpenAi,
    returned: Mutex<Vec<Value>>,
}

impl runtime::Model for ObservedMalformedCompletion {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        self.model.respond(history, abort, emit)
    }

    fn stream(&self, call: runtime::Call<'_>) -> r#loop::Response {
        let response = self.model.stream(call);
        self.returned
            .lock()
            .unwrap()
            .push(json!([response.events, response.message]));
        response
    }
}

#[test]
fn h4_malformed_nominal_completion_retains_the_accepted_preview() {
    let seed_text = h4_text_item("msg_h4_seed", "commentary", "Reading the earlier file.");
    let seed_thought = h4_reasoning_item("rs_h4_seed", "Read the earlier file.");
    let seed_args = r#"{"path":"earlier.txt"}"#;
    let seed_call = json!({
        "type":"function_call","id":"fc_h4_seed","call_id":"call_h4_seed",
        "name":"read","arguments":seed_args,"status":"completed"
    });
    let seed_answer = h4_text_item("msg_h4_seed_end", "final_answer", "Earlier read complete.");
    let seed_server = Server::finite(vec![
        vec![
            h4_item_done(0, &seed_text),
            h4_item_done(1, &seed_thought),
            h4_item_done(2, &seed_call),
            done(json!([seed_text, seed_thought, seed_call])),
        ],
        vec![done(json!([seed_answer]))],
    ]);
    let directory = tempfile::tempdir().unwrap();
    let key = SessionKey {
        id: SessionId::new("h4-malformed-completion").unwrap(),
        generation: 1,
    };
    let sdk = Sdk::persistent(directory.path(), h4_config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let seed_model = ObservedOpenAi::new(&seed_server);
    let seed_tools = RecordedReads::default();
    let mut driver = runtime::Driver::new(&seed_model, &seed_tools);
    driver.limit = Some(3);
    session.run(&driver, h4_prompt("h4-seed", H4_SEED)).unwrap();
    let seed = h4_lookup(&session, "h4-seed");

    let text_item = h4_text_item("msg_h4_preview", "commentary", H4_PREVIEW_TEXT);
    let reason_item = h4_reasoning_item("rs_h4_preview", H4_PREVIEW_THOUGHT);
    let mut frames = vec![
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_h4_preview"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":H4_PREVIEW_TEXT}),
        h4_item_done(0, &text_item),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"reasoning","id":"rs_h4_preview"}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":1,"delta":H4_PREVIEW_THOUGHT}),
        h4_item_done(1, &reason_item),
    ];
    let fixture: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/tool_preview.json")).unwrap();
    let malformed = fixture
        .iter()
        .find(|case| case["incomplete"] == true)
        .unwrap();
    let mut wire = malformed["frames"].as_array().unwrap().clone();
    for frame in &mut wire {
        if let Some(index) = frame.get_mut("output_index") {
            *index = json!(2);
        }
    }
    let terminal = wire.last_mut().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["status"], "completed");
    terminal["response"]["output"]
        .as_array_mut()
        .unwrap()
        .splice(..0, [text_item, reason_item.clone()]);
    frames.extend(wire);

    let failed_server = Server::finite(vec![frames]);
    let failed_model = ObservedMalformedCompletion {
        model: ObservedOpenAi::new(&failed_server),
        returned: Mutex::default(),
    };
    let failed_tools = RecordedReads::default();
    let observed = Mutex::new(Vec::new());
    let visible = Mutex::new(String::new());
    let mut driver = runtime::Driver::new(&failed_model, &failed_tools);
    driver.limit = Some(2);
    let on_text = |text: &str| visible.lock().unwrap().push_str(text);
    driver.on_text = Some(&on_text);
    let request = h4_prompt("h4-malformed", H4_INTERRUPTED);
    let operation = request.operation.clone();
    session
        .run_observed(&driver, request, &mut |_| {}, &|event| {
            let row = if let Some(update) = &event.update {
                let partial = event.message.as_ref().unwrap();
                json!([event.kind, update, partial.role, partial.fields["content"]])
            } else if matches!(event.kind, "message_end" | "turn_end" | "agent_end") {
                json!([event.kind, event.message, event.messages])
            } else {
                return;
            };
            assert_eq!(
                session
                    .automation_handle()
                    .lookup(operation.clone())
                    .unwrap(),
                OperationState::Running,
                "{} must reach the observer before settlement",
                event.kind
            );
            observed.lock().unwrap().push(row);
        })
        .unwrap();
    let failed = h4_lookup(&session, "h4-malformed");
    let settlement = h4_trace(&failed);
    drop(session);
    drop(sdk);

    let sdk = Sdk::persistent(directory.path(), h4_config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let reopened_seed = h4_lookup(&session, "h4-seed");
    let reopened_failed = h4_lookup(&session, "h4-malformed");
    let reopened = h4_trace(&reopened_failed);
    let resumed_server = Server::finite(vec![said("Answer after reopening.")]);
    let resumed_model = ObservedOpenAi::new(&resumed_server);
    let resumed_tools = RecordedReads::default();
    let mut driver = runtime::Driver::new(&resumed_model, &resumed_tools);
    driver.limit = Some(2);
    assert!(driver.history.is_empty());
    session
        .run(&driver, h4_prompt("h4-resumed", H4_RESUMED))
        .unwrap();
    let resumed = h4_trace(&h4_lookup(&session, "h4-resumed"));

    let seed_requests = h4_inputs(seed_server);
    let failed_requests = h4_inputs(failed_server);
    let resumed_requests = h4_inputs(resumed_server);
    let resumed_history = resumed_model.inputs.into_inner().unwrap();
    assert_eq!(
        [
            (seed_model.inputs.lock().unwrap().len(), seed_requests.len()),
            (
                failed_model.model.inputs.lock().unwrap().len(),
                failed_requests.len()
            ),
            (resumed_history.len(), resumed_requests.len()),
        ],
        [(2, 2), (1, 1), (1, 1)],
        "model invocations and HTTP requests for seed, failure and resume"
    );
    let seed_block = h4_call_block("call_h4_seed|fc_h4_seed", &json!({"path":"earlier.txt"}));
    assert_eq!(
        seed_tools.authorized.into_inner().unwrap(),
        [seed_block.clone()]
    );
    assert_eq!(seed_tools.executed.into_inner().unwrap(), [seed_block]);
    for tools in [failed_tools, resumed_tools] {
        assert!(tools.authorized.into_inner().unwrap().is_empty());
        assert!(tools.executed.into_inner().unwrap().is_empty());
    }
    let seed_exchange = [
        h4_user_input(H4_SEED),
        seed_text,
        seed_thought,
        json!({"type":"function_call","id":"fc_h4_seed","call_id":"call_h4_seed","name":"read","arguments":seed_args}),
        json!({"type":"function_call_output","call_id":"call_h4_seed","output":H4_RESULT}),
    ];
    assert_eq!(
        seed_requests,
        [json!([h4_user_input(H4_SEED)]), json!(seed_exchange)]
    );
    let valid_history = [seed_exchange.as_slice(), &[seed_answer]].concat();
    assert_eq!(
        failed_requests,
        [json!(
            [valid_history.as_slice(), &[h4_user_input(H4_INTERRUPTED)]].concat()
        )]
    );
    assert_eq!(
        resumed_requests,
        [json!(
            [valid_history.as_slice(), &[h4_user_input(H4_RESUMED)]].concat()
        )]
    );
    assert_eq!(reopened_seed, seed);
    assert_eq!(reopened_failed, failed);
    assert_eq!(settlement["cancelled"], false);
    assert!(
        settlement["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(Value::is_null)
    );
    assert_eq!(resumed["cancelled"], false);
    assert_eq!(resumed["result"], "Answer after reopening.");
    assert_eq!(resumed["transcript"][1]["role"], "assistant");
    assert_eq!(resumed["transcript"][1]["stop_reason"], "stop");
    assert_eq!(visible.into_inner().unwrap(), H4_PREVIEW_TEXT);

    let observed = observed.into_inner().unwrap();
    let thought_end = observed
        .iter()
        .find(|event| event[0] == "message_update" && event[1]["type"] == "thinking_end")
        .expect("missing reasoning completion");
    let signature = thought_end[3][1]["thinking_signature"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(signature).unwrap(),
        reason_item
    );
    let signed_text = json!({
        "type":"text","text":H4_PREVIEW_TEXT,
        "text_signature":r#"{"v":1,"id":"msg_h4_preview","phase":"commentary"}"#
    });
    let thinking =
        json!({"type":"thinking","thinking":H4_PREVIEW_THOUGHT,"thinking_signature":signature});
    let question = json!({"role":"user","content":H4_INTERRUPTED});
    let mut expected_events = vec![
        json!(["message_end", question, []]),
        json!(["message_update", {"type":"text_start","content_index":0}, "assistant",
            [{"type":"text","text":""}]]),
        json!(["message_update", {"type":"text_delta","content_index":0,"delta":H4_PREVIEW_TEXT},
            "assistant", [{"type":"text","text":H4_PREVIEW_TEXT}]]),
        json!(["message_update", {"type":"text_end","content_index":0,"content":H4_PREVIEW_TEXT},
            "assistant", [signed_text]]),
        json!(["message_update", {"type":"thinking_start","content_index":1},
            "assistant", [signed_text, {"type":"thinking","thinking":""}]]),
        json!(["message_update", {"type":"thinking_delta","content_index":1,"delta":H4_PREVIEW_THOUGHT},
            "assistant", [signed_text, {"type":"thinking","thinking":H4_PREVIEW_THOUGHT}]]),
        json!(["message_update", {"type":"thinking_end","content_index":1,"content":H4_PREVIEW_THOUGHT},
            "assistant", [signed_text, thinking]]),
    ];
    for event in malformed["events"].as_array().unwrap() {
        let call = h4_call_block("id|fc", &event[2]);
        let mut update = json!({"type":event[0],"content_index":2});
        match event[0].as_str().unwrap() {
            "toolcall_delta" => update["delta"] = event[1].clone(),
            "toolcall_end" => update["tool_call"] = call.clone(),
            "toolcall_start" => (),
            kind => panic!("unexpected fixture event {kind}"),
        }
        expected_events.push(json!([
            "message_update",
            update,
            "assistant",
            [signed_text, thinking, call]
        ]));
    }
    let preview = h4_call_block("id|fc", &json!({"path":"unfinished"}));
    let expected_failure = json!({
        "role":"assistant","content":[signed_text, thinking, preview],"stop_reason":"error",
        "error_message":"Incomplete OpenAI tool call"
    });
    expected_events.extend([
        json!(["message_end", expected_failure, []]),
        json!(["turn_end", expected_failure, []]),
        json!(["agent_end", null, [question, expected_failure]]),
    ]);
    let expected_transcript = [question, expected_failure.clone()];
    let seed_trace = h4_trace(&reopened_seed);
    let expected_restored_history = [
        seed_trace["transcript"].as_array().unwrap().as_slice(),
        expected_transcript.as_slice(),
        &[json!({"role":"user","content":H4_RESUMED})],
    ]
    .concat();
    assert_eq!(
        (
            observed,
            &settlement["transcript"],
            &settlement["result"],
            &reopened["transcript"],
            &reopened["result"],
            json!(&resumed_history[0]),
        ),
        (
            expected_events,
            &json!(expected_transcript),
            &json!(H4_PREVIEW_TEXT),
            &json!(expected_transcript),
            &json!(H4_PREVIEW_TEXT),
            json!(expected_restored_history),
        ),
        "the uncancelled failure must settle and reopen with the last accepted live preview"
    );
    assert_eq!(
        failed_model.returned.into_inner().unwrap(),
        [json!([["error"], expected_failure])],
        "the direct OpenAI adapter returns the last accepted preview with its original error"
    );
}
