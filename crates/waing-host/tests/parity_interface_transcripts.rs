//! Event payloads were captured from waing.coding_agent.rpc.RpcServer. Provider
//! metadata and null optionals are owned by the message producer and omitted here.
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    automation::{self, Cancellation, NativeSession, Reply, Session, SessionState, Turn},
    contracts::{
        Config, Handle, Message, OperationState, Owner, SessionId, SessionKey, SessionSpec,
    },
    r#loop::{Response, ToolResult},
    runtime::{Driver, LocalModel, Model, Tools},
};

struct Echo;
impl Tools for Echo {
    fn authorize(&self, c: &Value) -> Result<(), String> {
        (c["name"] == "echo")
            .then_some(())
            .ok_or("Tool disabled".into())
    }
    fn execute(&self, c: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Success {
            text: c["arguments"]["text"].as_str().unwrap_or_default().into(),
            terminate: false,
        }
    }
}

/// Answer "done" after a number of retryable provider failures.
struct Flaky(AtomicUsize);
impl Model for Flaky {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let failed = self.0.load(SeqCst) > 0;
        if failed {
            self.0.fetch_sub(1, SeqCst);
        }
        let fields = if failed {
            json!({"content":[],"stop_reason":"error","error_message":"503 service unavailable"})
        } else {
            json!({"content":[{"type":"text","text":"done"}],"stop_reason":"stop"})
        };
        Response {
            message: Message {
                role: "assistant".into(),
                fields: fields.as_object().unwrap().clone(),
            },
            events: vec!["start", if failed { "error" } else { "done" }],
        }
    }
}

fn state() -> SessionState {
    SessionState {
        session_id: "demo".into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "echo".into(),
        thinking: "off".into(),
        count: 0,
    }
}

fn open() -> (Owner, Handle, u64) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("demo").unwrap(),
            generation: 1,
        }))
        .unwrap();
    (owner, handle, epoch)
}

fn prompt(model: &dyn Model, text: &str) -> Vec<Value> {
    rpc_prompt(model, text, false)
}

fn rpc_prompt(model: &dyn Model, text: &str, live: bool) -> Vec<Value> {
    let (_owner, handle, epoch) = open();
    let mut driver = Driver::new(model, &Echo);
    driver.max_retries = 3;
    driver.retry_delay_ms = 1;
    let app = if live {
        NativeSession::observed(state(), &handle, |request, started, observer| {
            driver.run_observed(&handle, epoch, request, None, started, observer)
        })
    } else {
        NativeSession::notifying(state(), &handle, |request, started| {
            driver.run_notifying(&handle, epoch, request, None, started)
        })
    }
    .with_retries(driver.max_retries, driver.retry_delay_ms);
    let input = json!({"id":1,"method":"prompt","params":{"text":text}}).to_string();
    let mut out = vec![];
    automation::run_rpc(&app, input.as_bytes(), &mut out).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn an_inbox_capable_session_receives_none_for_ordinary_and_rpc_turns() {
    let (_owner, handle, epoch) = open();
    let calls = Mutex::new(Vec::new());
    let model = Flaky(AtomicUsize::new(0));
    let driver = Driver::new(&model, &Echo);
    let app =
        NativeSession::observed_with_inbox(state(), &handle, |request, started, observe, inbox| {
            assert!(inbox.is_none());
            calls.lock().unwrap().push(request.operation.clone());
            driver.run_observed(&handle, epoch, request, None, started, observe)
        });
    let ordinary = Session::turn(
        &app,
        Turn::Prompt {
            text: "ordinary".into(),
            images: vec![],
            rpc: false,
        },
        &Cancellation::default(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(ordinary.last().unwrap()["role"], "assistant");

    let input = b"{\"id\":1,\"method\":\"prompt\",\"params\":{\"text\":\"rpc\"}}\n";
    let mut out = vec![];
    automation::run_rpc(&app, &input[..], &mut out).unwrap();
    let frames: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        frames
            .iter()
            .any(|frame| frame["id"] == 1 && frame["result"].is_object())
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0], calls[1]);
    for operation in calls.iter().cloned() {
        assert!(matches!(
            handle.lookup(operation).unwrap(),
            OperationState::Terminal { .. }
        ));
    }
}

fn events<'a>(frames: &'a [Value], kind: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .map(|f| &f["event"])
        .filter(|e| e["type"] == kind)
        .collect()
}

fn user(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"text","text":text}]})
}
fn answer(text: &str) -> Value {
    json!({"role":"assistant","stopReason":"stop","content":[{"type":"text","text":text}]})
}

#[test]
fn user_content_is_text_blocks() {
    let frames = prompt(&LocalModel, "hi");
    for kind in ["message_start", "message_end"] {
        assert_eq!(events(&frames, kind)[0]["message"], user("hi"));
    }
}

#[test]
fn turn_and_agent_boundaries_carry_their_messages() {
    let frames = prompt(&LocalModel, "hi");
    assert_eq!(
        events(&frames, "turn_end"),
        [&json!({"type":"turn_end","message":answer("hi"),"toolResults":[]})]
    );
    assert_eq!(
        events(&frames, "agent_end"),
        [&json!({"type":"agent_end","messages":[user("hi"),answer("hi")]})]
    );
}

#[test]
fn the_settled_event_precedes_the_result() {
    let frames = prompt(&LocalModel, "hi");
    let n = frames.len();
    assert_eq!(
        frames[n - 2],
        json!({"id":1,"event":{"type":"agent_settled"}})
    );
    assert_eq!(
        frames[n - 1],
        json!({"id":1,"result":{"stopReason":"stop","text":"hi"}})
    );
}

#[test]
fn tool_events_identify_the_call_and_its_result() {
    let text = r#"/tool echo {"text":"body"}"#;
    let frames = prompt(&LocalModel, text);
    let args = json!({"text":"body"});
    assert_eq!(
        events(&frames, "tool_execution_start"),
        [
            &json!({"type":"tool_execution_start","toolCallId":"local_1","toolName":"echo","args":args})
        ]
    );
    let content = json!([{"type":"text","text":"body"}]);
    assert_eq!(
        events(&frames, "tool_execution_end"),
        [
            &json!({"type":"tool_execution_end","toolCallId":"local_1","toolName":"echo",
            "args":args,"isError":false,"reasonCode":null,"result":{"content":content,
            "details":null,"terminate":null,"addedToolNames":null}})
        ]
    );
    let turns = events(&frames, "turn_end");
    assert_eq!(turns[0]["message"]["stopReason"], "toolUse");
    assert_eq!(
        turns[0]["toolResults"],
        json!([{"role":"toolResult","toolCallId":"local_1","toolName":"echo","isError":false,"content":content,
            "details":null,"addedToolNames":null}])
    );
    assert_eq!(turns[1]["toolResults"], json!([]));
    assert_eq!(
        events(&frames, "agent_end")[0]["messages"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn a_denied_tool_reports_its_error() {
    let frames = prompt(&LocalModel, r#"/tool other {"text":"body"}"#);
    let end = events(&frames, "tool_execution_end")[0];
    assert_eq!(end["isError"], true);
    assert_eq!(end["result"]["content"][0]["text"], "Tool disabled");
}

#[test]
fn a_successful_retry_reports_its_attempt() {
    let frames = prompt(&Flaky(AtomicUsize::new(1)), "hi");
    assert_eq!(
        events(&frames, "auto_retry_start"),
        [
            &json!({"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":1,
            "errorMessage":"503 service unavailable"})
        ]
    );
    assert_eq!(
        events(&frames, "auto_retry_end"),
        [&json!({"type":"auto_retry_end","success":true,"attempt":1,"finalError":null})]
    );
    // Each attempt owns only the messages it produced.
    let ends = events(&frames, "agent_end");
    assert_eq!(ends[0]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(ends[1]["messages"], json!([answer("done")]));
    assert_eq!(frames.last().unwrap()["result"]["text"], "done");
}

// A returned start has no provisional snapshot. Both RPC paths present
// the final answer, including the failure indicated by the terminal event.
#[test]
fn a_returned_error_has_the_same_stop_reason_at_both_rpc_boundaries() {
    struct Failed;
    impl Model for Failed {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            Response {
                message: serde_json::from_value(json!({
                    "role":"assistant","content":[],"stop_reason":"stop"
                })).unwrap(),
                events: vec!["start", "error"],
            }
        }
    }
    for live in [false, true] {
        let frames = rpc_prompt(&Failed, "hi", live);
        let start = &events(&frames, "message_start")[1]["message"];
        let end = &events(&frames, "message_end")[1]["message"];
        assert_eq!(end["stopReason"], "error");
        assert_eq!(start, end, "live={live}");
    }
}

// session_turns.py:639-644 preserves None at the end, unlike retry start.
#[test]
fn live_and_replayed_retry_ends_distinguish_missing_and_empty_errors() {
    struct Failure(AtomicBool, Option<Value>);
    impl Model for Failure {
        fn respond(&self, history: &[Message], abort: &AtomicBool, emit: &mut dyn FnMut(&str)) -> Response {
            let mut response = Flaky(AtomicUsize::new(1)).respond(history, abort, emit);
            if self.0.swap(true, SeqCst) {
                response.message.fields.shift_remove("error_message");
                if let Some(error) = &self.1 {
                    response.message.fields.insert("error_message".into(), error.clone());
                }
            }
            response
        }
    }
    for error in [None, Some(Value::Null), Some(json!(""))] {
        for live in [false, true] {
            let frames = rpc_prompt(&Failure(AtomicBool::new(false), error.clone()), "hi", live);
            assert_eq!(
                events(&frames, "auto_retry_end"),
                [&json!({"type":"auto_retry_end","success":false,"attempt":1,"finalError":error})],
                "live={live}, error={error:?}"
            );
        }
    }
}

#[test]
fn exhausted_retries_report_the_final_error() {
    let frames = prompt(&Flaky(AtomicUsize::new(9)), "hi");
    let delays: Vec<_> = events(&frames, "auto_retry_start")
        .iter()
        .map(|e| (e["attempt"].clone(), e["delayMs"].clone()))
        .collect();
    assert_eq!(
        delays,
        [
            (json!(1), json!(1)),
            (json!(2), json!(2)),
            (json!(3), json!(4))
        ]
    );
    assert_eq!(
        events(&frames, "auto_retry_end"),
        [&json!({"type":"auto_retry_end","success":false,"attempt":3,
            "finalError":"503 service unavailable"})]
    );
    assert_eq!(frames.last().unwrap()["result"]["stopReason"], "error");
}

/// A session whose turn returns a fixed assistant after the client's abort.
struct Late(Value, Mutex<Vec<String>>);
impl Session for Late {
    fn bind(&self, _: &str, _: bool) {}
    fn dispose(&self) {}
    fn state(&self) -> Reply<SessionState> {
        Ok(state())
    }
    fn history(&self) -> Vec<Value> {
        vec![]
    }
    fn turn(&self, _: Turn, cancel: &Cancellation, _: &mut dyn FnMut(Value)) -> Reply<Vec<Value>> {
        assert!(cancel.wait(std::time::Duration::from_secs(5)));
        self.1.lock().unwrap().push("cancelled".into());
        Ok(vec![self.0.clone()])
    }
    fn set_model(&self, _: &str, _: &str) -> Reply<bool> {
        Ok(false)
    }
    fn set_thinking(&self, _: &str) -> Reply<String> {
        Ok("off".into())
    }
    fn compact(&self, _: Option<&str>, _: bool) -> Reply<Value> {
        Ok(Value::Null)
    }
}

fn aborted_after(assistant: Value) -> Value {
    let app = Late(assistant, Mutex::default());
    let input = b"{\"id\":1,\"method\":\"continue\"}\n{\"id\":2,\"method\":\"abort\"}\n";
    let mut out = vec![];
    automation::run_rpc(&app, &input[..], &mut out).unwrap();
    assert_eq!(*app.1.lock().unwrap(), ["cancelled"]);
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["id"] == 1)
        .unwrap()["result"]["stopReason"]
        .clone()
}

#[test]
fn an_abort_after_completion_keeps_the_completed_reason() {
    for reason in ["stop", "length", "error"] {
        let content = json!([{"type":"text","text":"done"}]);
        let message = json!({"role":"assistant","stop_reason":reason,"content":content});
        assert_eq!(aborted_after(message), reason);
    }
}

#[test]
fn an_abort_before_any_answer_is_reported() {
    let message = json!({"role":"assistant","stop_reason":"stop","content":[]});
    assert_eq!(aborted_after(message), "aborted");
}

#[test]
fn an_abort_between_tool_steps_is_reported() {
    // The reference exposes "toolUse" here. The native contract in
    // interface_abort.rs reports the interruption, so clients need not infer it.
    for message in [
        json!({"role":"assistant","stop_reason":"toolUse","content":[]}),
        json!({"role":"assistant","content":[]}),
    ] {
        assert_eq!(aborted_after(message), "aborted");
    }
}

#[test]
fn a_cancelled_retry_is_explained() {
    // Abort only once the first failure is certain to be in backoff.
    struct Once(Flaky, Arc<AtomicBool>);
    impl Model for Once {
        fn respond(&self, h: &[Message], a: &AtomicBool, e: &mut dyn FnMut(&str)) -> Response {
            let r = self.0.respond(h, a, e);
            self.1.store(true, SeqCst);
            r
        }
    }
    let failed = Arc::new(AtomicBool::new(false));
    let model = Once(Flaky(AtomicUsize::new(9)), failed.clone());
    let (_owner, handle, epoch) = open();
    let mut driver = Driver::new(&model, &Echo);
    driver.max_retries = 3;
    driver.retry_delay_ms = 60_000;
    let app = NativeSession::notifying(state(), &handle, |request, started| {
        driver.run_notifying(&handle, epoch, request, None, started)
    });
    struct Input(Arc<AtomicBool>, usize);
    impl std::io::Read for Input {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.1 += 1;
            let line: &[u8] = match self.1 {
                1 => b"{\"id\":1,\"method\":\"prompt\",\"params\":{\"text\":\"hi\"}}\n",
                2 => {
                    while !self.0.load(SeqCst) {
                        std::thread::yield_now();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    b"{\"id\":2,\"method\":\"abort\"}\n"
                }
                _ => b"",
            };
            b[..line.len()].copy_from_slice(line);
            Ok(line.len())
        }
    }
    let begun = std::time::Instant::now();
    let mut out = vec![];
    let input = std::io::BufReader::new(Input(failed, 0));
    automation::run_rpc(&app, input, &mut out).unwrap();
    assert!(begun.elapsed().as_secs() < 10, "backoff ignored the abort");
    let frames: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        events(&frames, "auto_retry_end"),
        [
            &json!({"type":"auto_retry_end","success":false,"attempt":1,"finalError":"Retry cancelled"})
        ]
    );
    assert_eq!(
        events(&frames, "auto_retry_start"),
        [&json!({"type":"auto_retry_start","attempt":1,"errorMessage":"503 service unavailable"})]
    );
    let result = frames
        .iter()
        .find(|f| f["id"] == 1 && f.get("result").is_some());
    assert_eq!(result.unwrap()["result"]["stopReason"], "aborted");
}
