use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::*},
};
use waing_host::{contracts::*, r#loop::*};

fn request(turn: Turn) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("fixture").unwrap(),
        turn,
    }
}
fn prompt() -> TurnRequest {
    request(Turn::Prompt {
        text: "hello".into(),
        images: vec![],
    })
}
fn message(role: &str, content: Value) -> Message {
    serde_json::from_value(json!({"role":role,"content":content})).unwrap()
}
fn reply(stop: &str, n: usize) -> Message {
    let content = if n == 0 {
        json!([{"type":"text","text":"done"}])
    } else {
        Value::Array((1..=n).map(|i|json!({"type":"toolCall","name":"echo","id":format!("call_{i}"),"arguments":{}})).collect())
    };
    let mut m = message("assistant", content);
    m.fields.insert("stop_reason".into(), json!(stop));
    m
}
#[derive(Default)]
struct Fixed {
    case: &'static str,
    first: Option<Message>,
    requests: Mutex<Vec<Vec<String>>>,
    calls: Mutex<Vec<Value>>,
    decisions: Mutex<Vec<String>>,
}
impl Callbacks for Fixed {
    fn after_tool_call(&self, _: &Value, result: ToolResult) -> ToolResult {
        if self.case == "after" || self.case == "denial" {
            ToolResult::Success {
                text: "changed".into(),
                terminate: true,
            }
        } else {
            result
        }
    }
    fn respond(&self, history: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        requests.push(history.iter().map(|m| m.role.clone()).collect());
        let m = if requests.len() == 1 {
            self.first.clone().unwrap_or_else(|| reply("stop", 0))
        } else {
            reply("stop", 0)
        };
        Response {
            message: m,
            events: if self.case == "stream_error" {
                vec!["start", "error"]
            } else if self.case == "late_delta" {
                vec!["start", "done", "text_delta"]
            } else if self.case == "late_error" {
                vec!["start", "done", "error"]
            } else if self.case == "bad" {
                vec!["start", "start"]
            } else if self.first.is_some() && requests.len() == 1 {
                vec![
                    "start",
                    "toolcall_start",
                    "toolcall_delta",
                    "toolcall_end",
                    "done",
                ]
            } else {
                vec!["start", "text_start", "text_delta", "text_end", "done"]
            },
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        let deny = self.case == "denial";
        self.decisions
            .lock()
            .unwrap()
            .push(if deny { "deny" } else { "allow" }.into());
        if deny { Err("denied".into()) } else { Ok(()) }
    }
    fn execute(&self, c: &Value, abort: &AtomicBool) -> ToolResult {
        self.calls
            .lock()
            .unwrap()
            .push(json!([c["id"], c["arguments"]]));
        if self.case == "cancel" {
            abort.store(true, SeqCst);
            return ToolResult::Error("Operation aborted".into());
        }
        ToolResult::Success {
            text: "ok".into(),
            terminate: self.case == "all" || (self.case == "mixed" && c["id"] == "call_1"),
        }
    }
    fn sequential(&self, c: &Value) -> bool {
        self.case == "serial" && c["id"] == "call_2"
    }
}
fn fixture(case: &'static str) {
    let f = Fixed {
        case,
        first: matches!(case, "approval" | "denial" | "cancel").then(|| reply("toolUse", 1)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    let req = if case == "continuation" {
        s.history.push(message("user", json!("hello")));
        request(Turn::Continuation)
    } else {
        prompt()
    };
    let out = run_turn(&mut s, req).unwrap();
    let traces: Value =
        serde_json::from_str(include_str!("../../../tests/parity/fixtures/traces.json")).unwrap();
    let t = &traces[case];
    assert_eq!(
        json!(out.events.iter().map(|e| e.kind).collect::<Vec<_>>()),
        t["events"]
    );
    assert_eq!(
        json!(out.messages.iter().map(Message::trace).collect::<Vec<_>>()),
        t["messages"]
    );
    assert_eq!(json!(*f.requests.lock().unwrap()), t["requests"]);
    assert_eq!(json!(*f.decisions.lock().unwrap()), t["decisions"]);
    assert_eq!(json!(*f.calls.lock().unwrap()), t["effects"]);
    assert_eq!(out.cancelled, case == "cancel");
}
#[test]
fn prompt_trace() {
    fixture("prompt")
}
#[test]
fn continuation_trace() {
    fixture("continuation")
}
#[test]
fn approval() {
    fixture("approval")
}
#[test]
fn denial() {
    fixture("denial")
}
#[test]
fn cancellation() {
    fixture("cancel")
}
#[test]
fn invalid_continuation() {
    let f = Fixed::default();
    let mut s = SessionState::new(&f);
    for _ in 0..2 {
        assert!(matches!(
            run_turn(&mut s, request(Turn::Continuation)),
            Err(Error::Invalid)
        ));
        s.history.push(reply("stop", 0));
    }
    assert!(f.requests.lock().unwrap().is_empty());
}
#[test]
fn steering_before_follow_up() {
    let f = Fixed::default();
    let mut s = SessionState::new(&f);
    s.history.push(reply("stop", 0));
    s.follow_up.push_back("later".into());
    for t in ["a", "b"] {
        run_turn(&mut s, request(Turn::Steering(t.into()))).unwrap();
    }
    assert!(f.requests.lock().unwrap().is_empty());
    let o = run_turn(&mut s, request(Turn::Continuation)).unwrap();
    assert_eq!(
        o.messages.iter().map(Message::text).collect::<Vec<_>>(),
        ["a", "done", "b", "done", "later", "done"]
    );
}
#[test]
fn zero_iterations_preserve_history_and_leave_queued_input_untouched() {
    let f = Fixed {
        first: Some(reply("toolUse", 1)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    s.limit = Some(0);
    s.history.push(reply("stop", 0));
    s.steering.push_back("steer".into());
    s.follow_up.push_back("later".into());
    let prior = s.history.clone();
    for request in [prompt(), request(Turn::Continuation)] {
        let outcome = run_turn(&mut s, request).unwrap();
        assert!(outcome.messages.is_empty());
        assert_eq!(s.history, prior);
        assert_eq!(s.steering, ["steer"]);
        assert_eq!(s.follow_up, ["later"]);
    }
    assert!(f.requests.lock().unwrap().is_empty());
    assert!(f.decisions.lock().unwrap().is_empty());
    assert!(f.calls.lock().unwrap().is_empty());
}
#[test]
fn stop_after_complete_batch() {
    let f = Fixed {
        first: Some(reply("toolUse", 2)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    s.limit = Some(1);
    s.follow_up.push_back("later".into());
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(o.messages.len(), 4);
    assert_eq!(s.follow_up.len(), 1);
    assert_eq!(f.requests.lock().unwrap().len(), 1);
}
#[test]
fn protocol_failure() {
    let f = Fixed {
        case: "bad",
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(
        o.messages.last().unwrap().fields.get("stop_reason"),
        Some(&json!("error"))
    );
    assert_eq!(
        o.events.iter().filter(|e| e.kind == "message_end").count(),
        2
    );
}
#[test]
fn truncated() {
    let f = Fixed {
        first: Some(reply("length", 2)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(o.messages.len(), 5);
    for (index, failure) in o.messages[2..4].iter().enumerate() {
        assert_eq!(failure.role, "toolResult");
        assert_eq!(
            failure.fields["tool_call_id"],
            format!("call_{}", index + 1)
        );
        assert_eq!(failure.fields["is_error"], true);
        assert!(failure.text().contains("output token limit"));
        assert!(failure.text().len() < 512);
    }
    assert!(f.decisions.lock().unwrap().is_empty());
    assert!(f.calls.lock().unwrap().is_empty());
}
#[test]
fn batch_termination() {
    for (case, n) in [("mixed", 2), ("all", 1)] {
        let f = Fixed {
            case,
            first: Some(reply("toolUse", 2)),
            ..Default::default()
        };
        let mut s = SessionState::new(&f);
        run_turn(&mut s, prompt()).unwrap();
        assert_eq!(f.requests.lock().unwrap().len(), n);
        assert_eq!(f.calls.lock().unwrap().len(), 2);
    }
}
#[test]
fn sequential_override() {
    let f = Fixed {
        case: "serial",
        first: Some(reply("toolUse", 2)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(
        o.events
            .iter()
            .filter_map(|e| e.call_id.as_deref())
            .collect::<Vec<_>>(),
        ["call_1", "call_1", "call_2", "call_2"]
    );
}
#[test]
fn waiting_calls_abort() {
    let f = Fixed {
        case: "cancel",
        first: Some(reply("toolUse", 2)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    s.max_parallel_tools = 1;
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(f.calls.lock().unwrap().len(), 1);
    assert_eq!(o.messages.len(), 4);
    assert_eq!(o.messages[3].text(), "Operation aborted");
}
#[test]
fn bounded_completion_order() {
    use std::sync::{Condvar, atomic::AtomicUsize};
    struct Batch {
        active: AtomicUsize,
        peak: AtomicUsize,
        gate: (Mutex<bool>, Condvar),
    }
    impl Callbacks for Batch {
        fn respond(&self, _: &[Message]) -> Response {
            Response {
                message: reply("toolUse", 4),
                events: vec!["done"],
            }
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(&self, c: &Value, _: &AtomicBool) -> ToolResult {
            self.peak
                .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
            let (lock, cv) = &self.gate;
            if c["id"] == "call_2" {
                let start = std::time::Instant::now();
                while self.peak.load(SeqCst) < 2 {
                    assert!(start.elapsed().as_secs() < 3);
                    std::thread::yield_now();
                }
            }
            if c["id"] == "call_1" {
                let (released, _) = cv
                    .wait_timeout_while(
                        lock.lock().unwrap(),
                        std::time::Duration::from_secs(3),
                        |v| !*v,
                    )
                    .unwrap();
                assert!(*released);
            }
            self.active.fetch_sub(1, SeqCst);
            ToolResult::Success {
                text: "ok".into(),
                terminate: true,
            }
        }
        fn observe(&self, e: &LoopEvent) {
            if e.kind == "tool_execution_end" && e.call_id.as_deref() == Some("call_2") {
                *self.gate.0.lock().unwrap() = true;
                self.gate.1.notify_all();
            }
        }
    }
    let b = Batch {
        active: 0.into(),
        peak: 0.into(),
        gate: Default::default(),
    };
    let mut s = SessionState::new(&b);
    s.max_parallel_tools = 2;
    s.limit = Some(1);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(b.peak.load(SeqCst), 2);
    assert_eq!(
        o.events
            .iter()
            .find(|e| e.kind == "tool_execution_end")
            .unwrap()
            .call_id
            .as_deref(),
        Some("call_2")
    );
    assert_eq!(
        o.messages[2..]
            .iter()
            .map(|m| m.fields["tool_call_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["call_1", "call_2", "call_3", "call_4"]
    );
}
#[test]
fn fresh_abort() {
    let f = Fixed {
        case: "cancel",
        first: Some(reply("toolUse", 1)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    assert!(run_turn(&mut s, prompt()).unwrap().cancelled);
    assert!(!run_turn(&mut s, prompt()).unwrap().cancelled);
}
struct Recovery {
    case: &'static str,
    waits: Mutex<Vec<u64>>,
    seen: Mutex<Vec<usize>>,
}
impl Callbacks for Recovery {
    fn respond(&self, h: &[Message]) -> Response {
        let mut seen = self.seen.lock().unwrap();
        seen.push(h.len());
        let mut m = reply("stop", 0);
        if matches!(self.case, "partial" | "malformed") {
            m.fields.insert("stop_reason".into(), json!("length"));
            m.fields
                .insert("response_id".into(), json!("partial-stream-stub"));
            let code = if self.case == "partial" {
                "partial_stream_dropped_tool_calls"
            } else {
                "malformed_streamed_tool_call_arguments"
            };
            m.fields.insert(
                "diagnostics".into(),
                json!([{"code":code,"dropped_tool_names":["echo","echo"]}]),
            );
        } else if self.case != "prepare" && (seen.len() < 3 || self.case == "exhaust") {
            m.fields.insert("stop_reason".into(), json!("error"));
            m.fields.insert(
                "error_message".into(),
                json!(if self.case == "quota" {
                    "429 billing"
                } else if self.case == "correction" {
                    "Stream ended with malformed streamed tool-call arguments for echo; dropped."
                } else {
                    "429"
                }),
            );
        }
        Response {
            message: m,
            events: vec!["done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
    fn wait_retry(&self, ms: u64, abort: &AtomicBool) {
        self.waits.lock().unwrap().push(ms);
        if self.case == "abort" {
            abort.store(true, SeqCst)
        }
    }
    fn prepare_next_turn(&self, s: &mut SessionState) {
        if self.case == "prepare" {
            s.history.push(message("user", json!("snapshot")));
            s.steering.push_back("queued".into());
        }
    }
    fn should_stop_after_turn(&self, h: &[Message]) -> bool {
        h.last().unwrap().text() == "snapshot"
    }
}
fn recovery(case: &'static str) -> Recovery {
    Recovery {
        case,
        waits: Default::default(),
        seen: Default::default(),
    }
}
#[test]
fn prepare_then_stop() {
    let f = recovery("prepare");
    let mut s = SessionState::new(&f);
    s.limit = Some(2);
    run_turn(&mut s, prompt()).unwrap();
    assert_eq!(s.history.last().unwrap().text(), "snapshot");
    assert_eq!(s.steering.len(), 1);
    assert_eq!(*f.seen.lock().unwrap(), [1]);
}
#[test]
fn retry_budget() {
    for case in ["retry", "exhaust", "quota"] {
        let f = recovery(case);
        let mut s = SessionState::new(&f);
        s.max_retries = 2;
        s.retry_delay_ms = 3;
        let o = run_turn(&mut s, prompt()).unwrap();
        if case == "quota" {
            assert_eq!(*f.seen.lock().unwrap(), [1]);
            continue;
        }
        assert_eq!(*f.waits.lock().unwrap(), [3, 6]);
        assert_eq!(*f.seen.lock().unwrap(), [1, 1, 1]);
        assert_eq!(o.events.last().unwrap().kind, "auto_retry_end");
        assert_eq!(o.messages.len(), 4);
        assert_eq!(s.history.len(), 2);
        assert_eq!(
            s.history.last().unwrap().fields["stop_reason"],
            if case == "retry" { "stop" } else { "error" }
        );
    }
}
#[test]
fn cancel_retry() {
    let f = recovery("abort");
    let mut s = SessionState::new(&f);
    s.max_retries = 2;
    s.retry_delay_ms = 3;
    let o = run_turn(&mut s, prompt()).unwrap();
    assert!(o.cancelled);
    assert_eq!(*f.seen.lock().unwrap(), [1]);
    assert_eq!(o.events.last().unwrap().kind, "auto_retry_end");
}
#[test]
fn partial_stream_budget() {
    for case in ["partial", "malformed"] {
        let f = recovery(case);
        let mut s = SessionState::new(&f);
        s.limit = Some(6);
        let o = run_turn(&mut s, prompt()).unwrap();
        assert_eq!(*f.seen.lock().unwrap(), [1, 3, 5, 7]);
        assert!(o.messages[2].text().contains(if case == "partial" {
            "(echo)"
        } else {
            "malformed streamed tool-call arguments for echo"
        }));
    }
}
#[test]
fn all_queues() {
    let f = Fixed::default();
    let mut s = SessionState::new(&f);
    s.steer_all = true;
    s.follow_up_all = true;
    s.steering.extend(["a".into(), "b".into()]);
    s.follow_up.extend(["c".into(), "d".into()]);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(
        o.messages.iter().map(Message::text).collect::<Vec<_>>(),
        ["hello", "a", "b", "done", "c", "d", "done"]
    );
}
#[test]
fn after_invocation() {
    let f = Fixed {
        case: "after",
        first: Some(reply("toolUse", 1)),
        ..Default::default()
    };
    let mut s = SessionState::new(&f);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(o.messages.last().unwrap().text(), "changed");
    assert_eq!(f.requests.lock().unwrap().len(), 1);
}
#[test]
fn malformed_retry_context() {
    let f = recovery("correction");
    let mut s = SessionState::new(&f);
    s.max_retries = 2;
    run_turn(&mut s, prompt()).unwrap();
    assert_eq!(*f.seen.lock().unwrap(), [1, 2, 2]);
    assert!(s.history[1].text().starts_with(
        "The previous provider stream ended with malformed streamed tool-call arguments for echo."
    ));
}
#[test]
fn aborted_before_start() {
    let f = Fixed::default();
    let mut s = SessionState::new(&f);
    s.abort.store(true, SeqCst);
    let o = run_turn(&mut s, prompt()).unwrap();
    assert!(o.cancelled);
    assert_eq!(o.messages[1].text(), "");
    assert!(f.requests.lock().unwrap().is_empty());
}

#[test]
fn cancellation_at_finalization_blocks_next_claim() {
    use std::sync::{Arc, Condvar};
    #[derive(Default)]
    struct Cancel {
        abort: Arc<AtomicBool>,
        count: Mutex<usize>,
        changed: Condvar,
    }
    impl Callbacks for Cancel {
        fn respond(&self, _: &[Message]) -> Response {
            Response {
                message: reply("toolUse", 2),
                events: vec!["done"],
            }
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            *self.count.lock().unwrap() += 1;
            self.changed.notify_one();
            ToolResult::Success {
                text: "ok".into(),
                terminate: false,
            }
        }
        fn observe(&self, e: &LoopEvent) {
            if e.kind == "tool_execution_end" && e.call_id.as_deref() == Some("call_1") {
                let (_guard, _) = self
                    .changed
                    .wait_timeout_while(
                        self.count.lock().unwrap(),
                        std::time::Duration::from_millis(100),
                        |n| *n < 2,
                    )
                    .unwrap();
                self.abort.store(true, SeqCst);
            }
        }
    }
    let f = Cancel::default();
    let mut s = SessionState::new(&f);
    s.max_parallel_tools = 1;
    s.abort = f.abort.clone();
    s.limit = Some(1);
    let result = run_turn(&mut s, prompt()).unwrap();
    assert_eq!(*f.count.lock().unwrap(), 1);
    assert_eq!(result.messages[3].text(), "Operation aborted");
}

struct PolicyProbe {
    scripted: Fixed,
    block: bool,
    checked: Mutex<Vec<Value>>,
}
impl Callbacks for PolicyProbe {
    fn before_tool_call(
        &self,
        _name: &str,
        _id: &str,
        arguments: &mut Value,
    ) -> Result<(), String> {
        arguments["path"] = json!("after");
        if self.block {
            Err("extension denied".into())
        } else {
            Ok(())
        }
    }
    fn respond(&self, history: &[Message]) -> Response {
        self.scripted.respond(history)
    }
    fn authorize(&self, call: &Value) -> Result<(), String> {
        self.checked.lock().unwrap().push(call["arguments"].clone());
        Ok(())
    }
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.scripted.execute(call, abort)
    }
}

fn policy_probe(block: bool, serial: bool) {
    let mut first = reply("toolUse", 1);
    first.fields.get_mut("content").unwrap()[0]["arguments"] = json!({"path":"before"});
    let probe = PolicyProbe {
        scripted: Fixed {
            first: Some(first),
            ..Default::default()
        },
        block,
        checked: Mutex::default(),
    };
    let mut state = SessionState::new(&probe);
    state.sequential = serial;
    let out = run_turn(&mut state, prompt()).unwrap();
    let calls = probe.scripted.calls.lock().unwrap();
    let checked = probe.checked.lock().unwrap();
    if block {
        assert!(checked.is_empty() && calls.is_empty());
        assert!(
            out.messages
                .iter()
                .any(|m| m.role == "toolResult" && m.text() == "extension denied")
        );
    } else {
        assert_eq!(*checked, vec![json!({"path":"after"})]);
        assert_eq!(*calls, vec![json!(["call_1",{"path":"after"}])]);
        assert_eq!(
            out.messages[1].fields["content"][0]["arguments"]["path"],
            "before"
        );
    }
}
#[test]
fn policy_after_extension_serial() {
    policy_probe(false, true)
}
#[test]
fn policy_after_extension_parallel() {
    policy_probe(false, false)
}
#[test]
fn policy_blocked_serial() {
    policy_probe(true, true)
}
#[test]
fn policy_blocked_parallel() {
    policy_probe(true, false)
}

fn transformed_arguments(sequential: bool) {
    struct Transform {
        fixed: Fixed,
        validated: Mutex<Vec<Value>>,
        approved: Mutex<Vec<Value>>,
    }
    impl Callbacks for Transform {
        fn respond(&self, history: &[Message]) -> Response {
            self.fixed.respond(history)
        }
        fn validate(&self, call: &mut Value) -> Result<(), String> {
            self.validated.lock().unwrap().push(call["id"].clone());
            if let Some(path) = call["arguments"].get("path") {
                let path = path.as_str().ok_or("path must be text")?;
                call["arguments"]["path"] = json!(path.trim());
            }
            Ok(())
        }
        fn before_tool_call(&self, _: &str, id: &str, args: &mut Value) -> Result<(), String> {
            match id {
                "call_1" => args["path"] = Value::Null,
                "call_2" => *args = Value::Null,
                "call_3" => args["path"] = json!(" after "),
                _ => (),
            }
            Ok(())
        }
        fn authorize(&self, call: &Value) -> Result<(), String> {
            self.approved.lock().unwrap().push(json!([call["id"], call["arguments"]]));
            Ok(())
        }
        fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
            self.fixed.execute(call, abort)
        }
    }
    let mut first = reply("toolUse", 4);
    for call in first.fields["content"].as_array_mut().unwrap() {
        call["arguments"] = json!({"path":" before "});
    }
    let probe = Transform {
        fixed: Fixed { first: Some(first), ..Default::default() },
        validated: Mutex::default(),
        approved: Mutex::default(),
    };
    let mut state = SessionState::new(&probe);
    state.sequential = sequential;
    let out = run_turn(&mut state, prompt()).unwrap();
    let approved = vec![json!(["call_3",{"path":"after"}]), json!(["call_4",{"path":"before"}])];
    assert_eq!(*probe.approved.lock().unwrap(), approved);
    let mut executed = probe.fixed.calls.lock().unwrap().clone();
    executed.sort_by_key(|c| c[0].as_str().unwrap().to_owned());
    assert_eq!(executed, approved);
    let validated = probe.validated.lock().unwrap();
    assert_eq!(validated.iter().filter(|id| *id == "call_4").count(), 1);
    for (index, call) in out.messages[1].fields["content"].as_array().unwrap().iter().enumerate() {
        assert_eq!(call["arguments"]["path"], " before ");
        let mut ends = out.events.iter().filter(|e| e.kind == "tool_execution_end" && e.call == Some(index));
        assert_eq!(ends.next().unwrap().reason, (index < 2).then_some("invalid_arguments"));
        assert!(ends.next().is_none());
    }
}

#[test]
fn transformed_arguments_are_revalidated_serially() {
    transformed_arguments(true);
}

#[test]
fn transformed_arguments_are_revalidated_in_parallel() {
    transformed_arguments(false);
}

#[test]
fn cancellation_during_revalidation_prevents_approval() {
    struct Cancel {
        fixed: Fixed,
        signal: std::sync::Arc<AtomicBool>,
    }
    impl Callbacks for Cancel {
        fn respond(&self, history: &[Message]) -> Response {
            self.fixed.respond(history)
        }
        fn before_tool_call(&self, _: &str, _: &str, args: &mut Value) -> Result<(), String> {
            args["changed"] = json!(true);
            Ok(())
        }
        fn validate(&self, call: &mut Value) -> Result<(), String> {
            if call["arguments"]["changed"] == true {
                self.signal.store(true, SeqCst);
            }
            Ok(())
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            panic!("approval after cancellation")
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            panic!("execution after cancellation")
        }
    }
    let probe = Cancel {
        fixed: Fixed { first: Some(reply("toolUse", 1)), ..Default::default() },
        signal: Default::default(),
    };
    let mut state = SessionState::new(&probe);
    state.abort = probe.signal.clone();
    let out = run_turn(&mut state, prompt()).unwrap();
    assert!(out.cancelled);
    assert!(out.events.iter().any(|e| e.kind == "tool_execution_end" && e.reason == Some("aborted")));
}

fn reject_unfinished(case: &'static str) {
    let f = Fixed {
        case,
        first: Some(reply("toolUse", 1)),
        ..Fixed::default()
    };
    let mut s = SessionState::new(&f);
    let out = run_turn(&mut s, prompt()).unwrap();
    assert!(
        f.calls.lock().unwrap().is_empty(),
        "incomplete response reached tool"
    );
    assert!(f.decisions.lock().unwrap().is_empty());
    assert_eq!(out.messages[1].fields["stop_reason"], "error");
}
// A stream that ends without a terminal event keeps its answer, as the
// reference does: tests/loop_events.rs `a_tool_call_without_a_terminal_event_runs`.
#[test]
fn no_tool_after_stream_error() {
    reject_unfinished("stream_error")
}

#[test]
fn provider_reported_abort_never_retries() {
    let mut aborted = reply("aborted", 0);
    aborted
        .fields
        .insert("error_message".into(), json!("overloaded"));
    let f = Fixed {
        case: "stream_error",
        first: Some(aborted),
        ..Fixed::default()
    };
    let mut s = SessionState::new(&f);
    s.max_retries = 1;
    let out = run_turn(&mut s, prompt()).unwrap();
    assert!(out.cancelled);
    assert_eq!(f.requests.lock().unwrap().len(), 1);
}
#[test]
fn cancel_before_permission_callbacks() {
    #[derive(Default)]
    struct Probe {
        abort: std::sync::Arc<AtomicBool>,
        on_start: bool,
        seen: Mutex<Vec<&'static str>>,
    }
    impl Callbacks for Probe {
        fn respond(&self, _: &[Message]) -> Response {
            Response {
                message: reply("toolUse", 1),
                events: vec!["done"],
            }
        }
        fn observe(&self, e: &LoopEvent) {
            if self.on_start && e.kind == "tool_execution_start" {
                self.abort.store(true, SeqCst);
            }
        }
        fn before_tool_call(&self, _: &str, _: &str, _: &mut Value) -> Result<(), String> {
            self.seen.lock().unwrap().push("prepare");
            self.abort.store(true, SeqCst);
            Ok(())
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            self.seen.lock().unwrap().push("authorize");
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            panic!("cancelled")
        }
    }
    for sequential in [true, false] {
        for on_start in [true, false] {
            let f = Probe {
                on_start,
                ..Default::default()
            };
            let mut s = SessionState::new(&f);
            s.sequential = sequential;
            s.abort = f.abort.clone();
            let out = run_turn(&mut s, prompt()).unwrap();
            assert!(out.cancelled);
            assert_eq!(out.messages.last().unwrap().text(), "Operation aborted");
            assert_eq!(
                *f.seen.lock().unwrap(),
                if on_start { vec![] } else { vec!["prepare"] }
            );
        }
    }
}

#[test]
fn no_tool_after_trailing_delta() {
    reject_unfinished("late_delta")
}

#[test]
fn no_tool_after_trailing_error() {
    reject_unfinished("late_error")
}

struct FinalCancel {
    phase: &'static str,
    signal: std::sync::Arc<AtomicBool>,
}
impl Callbacks for FinalCancel {
    fn respond(&self, _: &[Message]) -> Response {
        Response {
            message: reply("stop", 0),
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
    fn prepare_next_turn(&self, state: &mut SessionState) {
        state.steering.push_back("steer".into());
        state.follow_up.push_back("follow".into());
        if self.phase == "prepare" {
            state.abort.store(true, SeqCst);
        }
    }
    fn should_stop_after_turn(&self, _: &[Message]) -> bool {
        if self.phase == "stop" || self.phase == "continue" {
            self.signal.store(true, SeqCst);
        }
        self.phase == "stop"
    }
    fn observe(&self, event: &LoopEvent) {
        if self.phase == "end" && event.kind == "agent_end" {
            self.signal.store(true, SeqCst);
        }
    }
}

fn cancelled_restart(phase: &'static str) {
    use waing_host::runtime::execute_with_state;
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        Owner::open_persistent(
            dir.path(),
            Config {
                version: (1, 0),
                principal: "member".into(),
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap()
    };
    let key = SessionKey {
        id: SessionId::new("loop").unwrap(),
        generation: 1,
    };
    {
        let h = open().session(SessionSpec::Create(key.clone())).unwrap();
        let driver = FinalCancel {
            phase,
            signal: Default::default(),
        };
        let mut state = SessionState::new(&driver);
        state.abort = driver.signal.clone();
        if phase == "end" {
            state.limit = Some(1);
        }
        execute_with_state(&h, 1, prompt(), None, &mut state).unwrap();
        assert!(!state.abort.load(SeqCst));
    }
    let h = open().session(SessionSpec::Resume(key)).unwrap();
    let OperationState::Terminal { result, .. } = h.lookup(prompt().operation).unwrap() else {
        panic!("missing terminal result")
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(trace["cancelled"], true);
    assert_eq!(trace["transcript"].as_array().unwrap().len(), 2);
    let driver = Fixed::default();
    let mut state = SessionState::new(&driver);
    let mut next = request(Turn::Continuation);
    next.operation = OperationId::new("resume").unwrap();
    execute_with_state(&h, 1, next, None, &mut state).unwrap();
    assert_eq!(
        state.history.iter().map(Message::text).collect::<Vec<_>>(),
        ["hello", "done", "steer", "done", "follow", "done"]
    );
}

#[test]
fn prepare_cancel_preserves_queues_across_restart() {
    cancelled_restart("prepare")
}
#[test]
fn stop_cancel_persists_across_restart() {
    cancelled_restart("stop")
}
#[test]
fn continue_cancel_preserves_queues_across_restart() {
    cancelled_restart("continue")
}
#[test]
fn agent_end_cancel_persists_across_restart() {
    cancelled_restart("end")
}
#[test]
fn precancel_preserves_queues_and_history() {
    for continuation in [false, true] {
        let f = Fixed::default();
        let mut s = SessionState::new(&f);
        s.history.push(reply("stop", 0));
        if !continuation {
            s.steering.push_back("queued".into());
        }
        s.follow_up.push_back("later".into());
        let before = s.history.clone();
        s.abort.store(true, SeqCst);
        let result = run_turn(
            &mut s,
            if continuation {
                request(Turn::Continuation)
            } else {
                prompt()
            },
        )
        .unwrap();
        assert!(result.cancelled);
        assert_eq!(s.steering.len(), usize::from(!continuation));
        assert_eq!(s.follow_up.len(), 1);
        // agent_loop.py:289-290, :448-478: the prompt and an empty aborted
        // answer are in the context, as they are in the new messages.
        // The context holds what the record holds, so a later cut counts
        // the same rows in both.
        assert_eq!(s.history, [before, result.messages.clone()].concat());
        assert_eq!(result.messages.len(), if continuation { 1 } else { 2 });
        let live = run_turn(&mut s, prompt()).unwrap();
        let mut expected = vec!["hello"];
        if !continuation {
            expected.push("queued");
        }
        expected.extend(["done", "later", "done"]);
        assert_eq!(
            live.messages.iter().map(Message::text).collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn reservations_survive_retry_continuation_and_partial_drains() {
    struct Interrupted {
        signal: std::sync::Arc<AtomicBool>,
        events: Mutex<Vec<(&'static str, String)>>,
        phase: &'static str,
        remaining: std::sync::atomic::AtomicUsize,
        retry: bool,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl Callbacks for Interrupted {
        fn observe(&self, event: &LoopEvent) {
            if matches!(event.kind, "message_start" | "message_end") {
                let text = event
                    .message
                    .as_ref()
                    .expect("a complete message boundary")
                    .text();
                self.events.lock().unwrap().push((event.kind, text));
            }
            if event.kind == self.phase && self.remaining.fetch_sub(1, SeqCst) == 1 {
                self.signal.store(true, SeqCst);
            }
        }
        fn respond(&self, _: &[Message]) -> Response {
            self.calls.fetch_add(1, SeqCst);
            if self.retry {
                recovery("retry").respond(&[])
            } else {
                Fixed::default().respond(&[])
            }
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            unreachable!()
        }
    }
    for (case, phase, n) in [
        ("retry", "agent_start", 2),
        ("later", "turn_start", 2),
        ("continue", "message_start", 1),
        ("multi", "message_start", 3),
        ("first", "message_start", 2),
        ("single", "message_start", 2),
    ] {
        let cb = Interrupted {
            signal: Default::default(),
            events: Default::default(),
            phase,
            remaining: n.into(),
            retry: case == "retry",
            calls: Default::default(),
        };
        let mut state = SessionState::new(&cb);
        state.abort = cb.signal.clone();
        state.max_retries = 1;
        state.limit = Some(2);
        state.steer_all = matches!(case, "multi" | "first");
        state.follow_up_all = true;
        let mut turn = prompt();
        if case == "continue" {
            state.history.push(reply("stop", 0));
            state.follow_up.extend(["first".into(), "second".into()]);
            turn = request(Turn::Continuation);
        } else {
            state.steering.extend(["first".into(), "second".into()]);
        }
        let outcome = run_turn(&mut state, turn).unwrap();
        assert!(outcome.cancelled);
        // agent_loop.py:201-206 finishes the selected batch even if its
        // first message_start aborts the run. No provider or tool runs.
        if phase == "message_start" {
            let expected = match case {
                "continue" => vec!["first", "second", ""],
                "single" => vec!["hello", "first", ""],
                _ => vec!["hello", "first", "second", ""],
            };
            assert_eq!(
                outcome
                    .messages
                    .iter()
                    .map(Message::text)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                outcome.messages.last().unwrap().fields["stop_reason"],
                "aborted"
            );
            let boundaries: Vec<_> = expected
                .iter()
                .flat_map(|text| {
                    [
                        ("message_start", text.to_string()),
                        ("message_end", text.to_string()),
                    ]
                })
                .collect();
            assert_eq!(*cb.events.lock().unwrap(), boundaries);
            assert!(
                outcome
                    .events
                    .iter()
                    .all(|e| !e.kind.starts_with("tool_execution"))
            );
        }
        assert_eq!(
            cb.calls.load(SeqCst),
            usize::from(matches!(case, "retry" | "later"))
        );
        if matches!(case, "retry" | "later" | "single") {
            assert_eq!(state.steering.iter().collect::<Vec<_>>(), ["second"]);
        } else {
            assert!(state.steering.is_empty());
        }
        assert!(state.follow_up.is_empty());
        let resumed = Fixed::default();
        state.callbacks = &resumed;
        // A completed batch leaves no continuation to drain. A fresh prompt
        // must not replay it, and still receives any unselected text.
        let next = run_turn(&mut state, prompt()).unwrap();
        assert!(!next.cancelled);
        assert!(next.messages.iter().all(|m| m.text() != "first"));
        assert!(resumed.calls.lock().unwrap().is_empty());
        assert!(state.steering.is_empty() && state.follow_up.is_empty());
        assert_eq!(
            state
                .history
                .iter()
                .map(Message::text)
                .filter(|m| matches!(m.as_str(), "first" | "second"))
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }
}

/// A hook's index counts as a compaction only when the hook left a summary
/// first in the context; the record of the compaction holds that summary.
struct Hook {
    summary: bool,
}
impl Callbacks for Hook {
    fn respond(&self, _: &[Message]) -> Response {
        Response {
            message: reply("stop", 0),
            events: vec!["done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
    fn before_model_call(&self, history: &mut Vec<Message>) -> Option<usize> {
        if self.summary {
            let summary = json!({"role":"compactionSummary","summary":"earlier"});
            history.insert(0, serde_json::from_value(summary).unwrap());
        }
        Some(0)
    }
}
#[test]
fn a_hook_that_left_no_summary_has_not_compacted() {
    for summary in [false, true] {
        let f = Hook { summary };
        let mut s = SessionState::new(&f);
        let o = run_turn(&mut s, prompt()).unwrap();
        assert_eq!(
            o.compactions.len(),
            usize::from(summary),
            "summary {summary}"
        );
        if summary {
            assert_eq!(o.compactions[0].summary.role, "compactionSummary");
        }
    }
}

/// A recovery took the failed answer out and asked for a repeat, but the
/// iteration limit ended the run first. No answer arrived, so the hook that
/// examines an answer after a run is not called (review of K1 slice 3,
/// finding 2: an older answer's usage would be read again).
struct Unanswered {
    after: std::sync::atomic::AtomicUsize,
}
impl Callbacks for Unanswered {
    fn respond(&self, _: &[Message]) -> Response {
        let refusal = json!({"role":"assistant","content":[],"stop_reason":"error","error_message":"prompt is too long"});
        Response {
            message: serde_json::from_value(refusal).unwrap(),
            events: vec!["start", "error"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
    fn recover(&self, history: &mut Vec<Message>) -> Option<waing_host::r#loop::Recovery> {
        // Only a refusal that ends the context is recovered.
        let last = history.last()?;
        if last.role != "assistant" {
            return None;
        }
        history.pop();
        Some(waing_host::r#loop::Recovery {
            again: true,
            context: history.len(),
            first_kept: None,
        })
    }
    fn after_run(&self, _: &mut Vec<Message>) -> Option<usize> {
        self.after.fetch_add(1, SeqCst);
        None
    }
}
#[test]
fn a_recovery_cut_short_by_the_limit_examines_no_answer() {
    let f = Unanswered {
        after: Default::default(),
    };
    let mut s = SessionState::new(&f);
    s.limit = Some(1);
    run_turn(&mut s, prompt()).unwrap();
    assert_eq!(s.history.len(), 1, "the prompt; the refusal is out");
    assert_eq!(f.after.load(SeqCst), 0);
}
