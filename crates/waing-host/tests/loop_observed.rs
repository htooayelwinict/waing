//! What an observer is given with each event of a run, at the moment the
//! event happens: the content the reference puts in its events
//! (waing/agent/types.py:210-276, agent_loop.py:134-268, 342-363, 545-967).
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool};
use waing_host::{contracts::*, r#loop::*, runtime};

fn prompt(text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("fixture").unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}
fn assistant(content: Value, stop: &str) -> Message {
    serde_json::from_value(json!({"role":"assistant","content":content,"stop_reason":stop}))
        .unwrap()
}
fn call(n: usize) -> Value {
    json!({"type":"toolCall","name":"echo","id":format!("call_{n}"),"arguments":{"n":n}})
}
fn result(n: usize, text: &str, error: bool) -> Value {
    json!({"role":"toolResult","tool_call_id":format!("call_{n}"),"tool_name":"echo",
        "content":[{"type":"text","text":text}],"is_error":error})
}
/// An event as one JSON value: its kind and every payload field that is set.
fn shown(e: &LoopEvent) -> Value {
    let mut v = json!({"kind":e.kind});
    let mut set = |key: &str, value: Value| {
        if !value.is_null() && value != json!([]) {
            v[key] = value
        }
    };
    set("message", json!(e.message));
    set("update", json!(e.update));
    set("call", json!(e.call));
    set("name", json!(e.name));
    set("args", json!(e.args));
    set("result", json!(e.result));
    set("reason", json!(e.reason));
    set("partial", json!(e.partial));
    set("messages", json!(e.messages));
    if let Some(r) = &e.retry {
        set(
            "retry",
            json!([r.attempt, r.max_attempts, r.delay_ms, r.error, r.success]),
        );
    }
    v
}

/// Two sequential tool calls, the second refused, then a streamed answer.
#[derive(Default)]
struct Scripted {
    disabled: bool,
    requests: Mutex<usize>,
    seen: Mutex<Vec<Value>>,
    /// What the observer had seen when each tool began to run.
    at_execute: Mutex<Vec<usize>>,
}
impl Callbacks for Scripted {
    fn observes(&self) -> bool {
        !self.disabled
    }
    fn observe(&self, event: &LoopEvent) {
        self.seen.lock().unwrap().push(shown(event));
    }
    fn respond(&self, _: &[Message]) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, _: &[Message], event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        if *requests == 1 {
            // A model that reports nothing while it runs.
            return Response {
                message: assistant(json!([call(1), call(2)]), "toolUse"),
                events: vec!["start", "toolcall_start", "toolcall_end", "done"],
            };
        }
        let mut partial = assistant(json!([]), "stop");
        event(StreamEvent {
            kind: "start",
            fields: None,
            partial: Some(&partial),
        });
        for (kind, fields, text) in [
            ("text_start", json!({"content_index":0}), ""),
            ("text_delta", json!({"content_index":0,"delta":"He"}), "He"),
            ("text_delta", json!({"content_index":0,"delta":"y"}), "Hey"),
            ("text_end", json!({"content_index":0,"content":"Hey"}), "Hey"),
        ] {
            partial
                .fields
                .insert("content".into(), json!([{"type":"text","text":text}]));
            event(StreamEvent {
                kind,
                fields: Some(fields),
                partial: Some(&partial),
            });
        }
        Response {
            message: partial,
            events: vec!["done"],
        }
    }
    fn sequential(&self, _: &Value) -> bool {
        true
    }
    fn validate(&self, call: &mut Value) -> Result<(), String> {
        // The tool runs with a coerced argument.
        call["arguments"]["coerced"] = json!(true);
        Ok(())
    }
    fn authorize(&self, call: &Value) -> Result<(), String> {
        match call["id"] == "call_2" {
            true => Err("not allowed".into()),
            false => Ok(()),
        }
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        let seen = self.seen.lock().unwrap().len();
        self.at_execute.lock().unwrap().push(seen);
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

#[test]
fn each_event_carries_the_content_of_the_reference_event() {
    let callbacks = Scripted::default();
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();

    let user = json!({"role":"user","content":"hello"});
    let calls = json!({"role":"assistant","content":[call(1), call(2)],"stop_reason":"toolUse"});
    let answer = |text: &str| {
        json!({"role":"assistant","content":[{"type":"text","text":text}],"stop_reason":"stop"})
    };
    let update = |kind: &str, fields: Value, text: &str| {
        let mut update = json!({"type":kind});
        update.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        json!({"kind":"message_update","update":update,"message":answer(text)})
    };
    let expected = vec![
        json!({"kind":"agent_start"}),
        json!({"kind":"turn_start"}),
        json!({"kind":"message_start","message":user}),
        json!({"kind":"message_end","message":user}),
        // No start was reported while the call ran: the answer starts whole.
        json!({"kind":"message_start","message":calls}),
        json!({"kind":"message_update"}),
        json!({"kind":"message_update"}),
        json!({"kind":"message_end","message":calls}),
        json!({"kind":"tool_execution_start","call":0,"name":"echo","args":{"n":1}}),
        // agent_loop.py:900: a call that ran shows the arguments it ran with.
        json!({"kind":"tool_execution_end","call":0,"name":"echo",
            "args":{"n":1,"coerced":true},"result":result(1, "ok", false)}),
        json!({"kind":"message_start","message":result(1, "ok", false)}),
        json!({"kind":"message_end","message":result(1, "ok", false)}),
        json!({"kind":"tool_execution_start","call":1,"name":"echo","args":{"n":2}}),
        // agent_loop.py:731-757, 912: a call that a hook refused shows the
        // prepared arguments too.
        json!({"kind":"tool_execution_end","call":1,"name":"echo","args":{"n":2,"coerced":true},
            "reason":"before_hook_block","result":result(2, "not allowed", true)}),
        json!({"kind":"message_start","message":result(2, "not allowed", true)}),
        json!({"kind":"message_end","message":result(2, "not allowed", true)}),
        json!({"kind":"turn_end","message":calls,
            "messages":[result(1, "ok", false), result(2, "not allowed", true)]}),
        json!({"kind":"turn_start"}),
        json!({"kind":"message_start","message":{"role":"assistant","content":[],"stop_reason":"stop"}}),
        update("text_start", json!({"content_index":0}), ""),
        update("text_delta", json!({"content_index":0,"delta":"He"}), "He"),
        update("text_delta", json!({"content_index":0,"delta":"y"}), "Hey"),
        update("text_end", json!({"content_index":0,"content":"Hey"}), "Hey"),
        json!({"kind":"message_end","message":answer("Hey")}),
        json!({"kind":"turn_end","message":answer("Hey")}),
        json!({"kind":"agent_end","messages":[user, calls, result(1, "ok", false),
            result(2, "not allowed", true), answer("Hey")]}),
    ];
    let seen = callbacks.seen.lock().unwrap();
    for (i, (seen, expected)) in seen.iter().zip(&expected).enumerate() {
        assert_eq!(seen, expected, "event {i}");
    }
    assert_eq!(seen.len(), expected.len());
    // The first call's start was told before the tool ran, and nothing else.
    assert_eq!(*callbacks.at_execute.lock().unwrap(), [9]);

    // The outcome keeps what the settled record needs, and no second copy.
    let kinds: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
    let told: Vec<&str> = expected.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, told);
    for e in &outcome.events {
        assert_eq!(e.message.is_some(), e.kind == "message_end", "{}", e.kind);
        assert!(e.update.is_none() && e.result.is_none() && e.args.is_none());
        assert!(e.messages.is_empty() && e.retry.is_none());
    }
}

#[test]
fn settled_events_are_identical_with_and_without_an_observer() {
    let record = |disabled| {
        let callbacks = Scripted {
            disabled,
            ..Scripted::default()
        };
        let mut state = SessionState::new(&callbacks);
        run_turn(&mut state, prompt("hello"))
            .unwrap()
            .events
            .into_iter()
            .map(|e| {
                assert!(e.compaction.is_none());
                (shown(&e), e.call_id, e.terminate)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(record(true), record(false));
}

#[derive(Default)]
struct Whole(Mutex<Vec<Value>>);
impl Callbacks for Whole {
    fn observe(&self, event: &LoopEvent) {
        self.0.lock().unwrap().push(shown(event));
    }
    fn respond(&self, _: &[Message]) -> Response {
        Response {
            message: assistant(json!([{"type":"text","text":"whole"}]), "stop"),
            events: vec!["done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}

// agent_loop.py:189-207, 260-268, 358-364.
#[test]
fn steering_follow_up_and_answers_without_start_are_told_whole() {
    let callbacks = Whole::default();
    let mut state = SessionState::new(&callbacks);
    state.steering.push_back("steer".into());
    state.follow_up.push_back("follow".into());
    run_turn(&mut state, prompt("hi")).unwrap();
    let user = |text| json!({"role":"user","content":text});
    let answer =
        json!({"role":"assistant","content":[{"type":"text","text":"whole"}],"stop_reason":"stop"});
    let seen = callbacks.0.lock().unwrap();
    for kind in ["message_start", "message_end"] {
        let messages: Vec<_> = seen
            .iter()
            .filter(|e| e["kind"] == kind)
            .map(|e| e["message"].clone())
            .collect();
        assert_eq!(
            messages,
            [
                user("hi"),
                user("steer"),
                answer.clone(),
                user("follow"),
                answer.clone()
            ]
        );
    }
}

/// Two tools that run side by side; the second ends first.
struct Parallel {
    requests: Mutex<usize>,
    seen: Mutex<Vec<Value>>,
    first_may_end: Mutex<std::sync::mpsc::Receiver<()>>,
    second_ended: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}
impl Callbacks for Parallel {
    fn observe(&self, event: &LoopEvent) {
        if event.kind == "tool_execution_end" && event.call == Some(1) {
            // The observer has the second result while the first still runs.
            if let Some(tx) = self.second_ended.lock().unwrap().take() {
                assert_eq!(json!(event.result), result(2, "two", false));
                tx.send(()).unwrap();
            }
        }
        self.seen.lock().unwrap().push(shown(event));
    }
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        Response {
            message: match *requests {
                1 => assistant(json!([call(1), call(2), call(3)]), "toolUse"),
                _ => assistant(json!([{"type":"text","text":"done"}]), "stop"),
            },
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, call: &Value) -> Result<(), String> {
        if call["id"] == "call_3" {
            return Err("refused".into());
        }
        Ok(())
    }
    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        update(if call["id"] == "call_1" {
            "first"
        } else {
            "second"
        });
        self.execute(call, abort)
    }
    fn execute(&self, call: &Value, _: &AtomicBool) -> ToolResult {
        let text = if call["id"] == "call_1" {
            // Ends only after the observer was told the second call's end.
            self.first_may_end
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the second call's end was not told while the first ran");
            "one"
        } else {
            "two"
        };
        ToolResult::Success {
            text: text.into(),
            terminate: false,
        }
    }
}

// agent_loop.py:942-950: the end of a call carries its result when the call
// ends, not when the batch does.
#[test]
fn a_tool_result_is_told_when_its_call_ends_not_when_the_batch_does() {
    let (tx, rx) = std::sync::mpsc::channel();
    let callbacks = Parallel {
        requests: Mutex::default(),
        seen: Mutex::default(),
        first_may_end: Mutex::new(rx),
        second_ended: Mutex::new(Some(tx)),
    };
    let mut state = SessionState::new(&callbacks);
    run_turn(&mut state, prompt("hello")).unwrap();
    let seen = callbacks.seen.lock().unwrap();
    for (i, partial) in [(0, "first"), (1, "second")] {
        let events: Vec<_> = seen.iter().filter(|e| e["call"] == i).collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["kind"], "tool_execution_start");
        assert_eq!(
            *events[1],
            json!({"kind":"tool_execution_update","call":i,
            "name":"echo","args":{"n":i+1},"partial":partial})
        );
        assert_eq!(events[2]["kind"], "tool_execution_end");
    }
    let refused: Vec<_> = seen.iter().filter(|e| e["call"] == 2).collect();
    assert_eq!(refused.len(), 2);
    assert_eq!(
        *refused[1],
        json!({"kind":"tool_execution_end","call":2,"name":"echo",
        "args":{"n":3},"reason":"before_hook_block","result":result(3,"refused",true)})
    );
    let tools: Vec<_> = seen
        .iter()
        .filter(|e| e["kind"] == "tool_execution_start" || e["kind"] == "tool_execution_end")
        .map(|e| (e["kind"].as_str().unwrap(), e["call"].as_u64().unwrap(), e["result"]["content"][0]["text"].clone()))
        .collect();
    assert_eq!(
        tools,
        [
            ("tool_execution_start", 0, Value::Null),
            ("tool_execution_start", 1, Value::Null),
            ("tool_execution_start", 2, Value::Null),
            ("tool_execution_end", 2, json!("refused")),
            ("tool_execution_end", 1, json!("two")),
            ("tool_execution_end", 0, json!("one")),
        ]
    );
    // The result messages follow in call order.
    let results: Vec<_> = seen
        .iter()
        .filter(|e| e["kind"] == "message_end" && e["message"]["role"] == "toolResult")
        .map(|e| e["message"]["tool_call_id"].clone())
        .collect();
    assert_eq!(results, ["call_1", "call_2", "call_3"]);
}

/// Answers that fail with a retryable error until `ok_at`.
struct Failing {
    ok_at: usize,
    abort_in_wait: bool,
    requests: Mutex<usize>,
    seen: Mutex<Vec<Value>>,
}
impl Callbacks for Failing {
    fn observe(&self, event: &LoopEvent) {
        if event.kind.starts_with("auto_retry") || event.kind == "agent_end" {
            self.seen.lock().unwrap().push(shown(event));
        }
    }
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        let mut message = assistant(json!([{"type":"text","text":"fine"}]), "stop");
        if *requests < self.ok_at {
            message = assistant(json!([]), "error");
            message.fields.insert("error_message".into(), json!("overloaded"));
            message.fields.insert("retryable".into(), json!(true));
        }
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
    fn wait_retry(&self, _: u64, abort: &AtomicBool) {
        if self.abort_in_wait {
            abort.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}
fn failing(ok_at: usize, abort_in_wait: bool) -> Vec<Value> {
    let callbacks = Failing {
        ok_at,
        abort_in_wait,
        requests: Mutex::default(),
        seen: Mutex::default(),
    };
    let mut state = SessionState::new(&callbacks);
    state.max_retries = 2;
    state.retry_delay_ms = 100;
    run_turn(&mut state, prompt("hello")).unwrap();
    callbacks.seen.into_inner().unwrap()
}
fn kinds_and_retries(seen: &[Value]) -> Vec<Value> {
    seen.iter()
        .map(|e| match e.get("retry") {
            Some(retry) => json!([e["kind"], retry]),
            None => json!([e["kind"], e["messages"].as_array().map_or(0, Vec::len)]),
        })
        .collect()
}

// session_types.py:295-312: the attempt, the limit, this attempt's wait
// with the backoff applied, and the error that is retried; then how it ended.
#[test]
fn retry_events_say_the_attempt_the_wait_and_the_outcome() {
    assert_eq!(
        kinds_and_retries(&failing(3, false)),
        [
            // The run that failed: the prompt and the failed answer.
            json!(["agent_end", 2]),
            json!(["auto_retry_start", [1, 2, 100, "overloaded", false]]),
            json!(["agent_end", 1]),
            json!(["auto_retry_start", [2, 2, 200, "overloaded", false]]),
            json!(["agent_end", 1]),
            json!(["auto_retry_end", [2, 2, 0, null, true]]),
        ]
    );
    // Every attempt failed: the end carries the last error.
    assert_eq!(
        kinds_and_retries(&failing(9, false)).last().unwrap(),
        &json!(["auto_retry_end", [2, 2, 0, "overloaded", false]])
    );
}
// An abort during the wait ends the retry, and the end says so.
#[test]
fn an_aborted_retry_ends_as_cancelled() {
    assert_eq!(
        kinds_and_retries(&failing(9, true)),
        [
            json!(["agent_end", 2]),
            json!(["auto_retry_start", [1, 2, 100, "overloaded", false]]),
            json!(["auto_retry_end", [1, 2, 0, "Retry cancelled", false]]),
        ]
    );
}

struct Streaming;
impl runtime::Model for Streaming {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, call: runtime::Call<'_>) -> Response {
        let mut partial = assistant(json!([]), "stop");
        (call.event)(StreamEvent {
            kind: "start",
            fields: None,
            partial: Some(&partial),
        });
        partial
            .fields
            .insert("content".into(), json!([{"type":"text","text":"Hi"}]));
        (call.event)(StreamEvent {
            kind: "text_delta",
            fields: Some(json!({"content_index":0,"delta":"Hi"})),
            partial: Some(&partial),
        });
        Response {
            message: partial,
            events: vec!["done"],
        }
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("no tools".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("no tools".into())
    }
}
fn handle() -> Handle {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("test").unwrap(),
            generation: 1,
        }))
        .unwrap()
}

// The observer belongs to one run: the driver is not changed, the fixed
// observer is told first, and a later run without one tells only that.
#[test]
fn a_run_has_its_own_observer() {
    let h = handle();
    let order = Mutex::new(vec![]);
    let fixed = |e: &LoopEvent| order.lock().unwrap().push(("fixed", e.kind));
    let thread = std::thread::current().id();
    let deltas = Mutex::new(vec![]);
    let own = |e: &LoopEvent| {
        assert_eq!(std::thread::current().id(), thread);
        order.lock().unwrap().push(("own", e.kind));
        if let Some(update) = &e.update {
            deltas.lock().unwrap().push((update.clone(), e.message.as_ref().map(Message::text)));
        }
    };
    let mut driver = runtime::Driver::new(&Streaming, &NoTools);
    driver.on_event = Some(&fixed);
    driver
        .run_observed(&h, 1, prompt("hello"), None, |_| {}, &own)
        .unwrap();
    let seen = std::mem::take(&mut *order.lock().unwrap());
    assert_eq!(seen.len(), 18);
    for pair in seen.chunks(2) {
        assert_eq!((pair[0].0, pair[1].0), ("fixed", "own"));
        assert_eq!(pair[0].1, pair[1].1);
    }
    assert_eq!(
        *deltas.lock().unwrap(),
        [(
            json!({"type":"text_delta","content_index":0,"delta":"Hi"}),
            Some("Hi".to_owned())
        )]
    );
    // The settled record lists the same kinds once, and no content of them.
    let OperationState::Terminal { result, .. } =
        h.lookup(OperationId::new("fixture").unwrap()).unwrap()
    else {
        panic!()
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    let kinds: Vec<_> = seen.chunks(2).map(|pair| json!(pair[0].1)).collect();
    assert_eq!(trace["events"], json!(kinds));
}

/// A model that goes on after the abort: it lends the answer with more text
/// and returns the longer answer.
struct Late {
    abort: std::sync::Arc<AtomicBool>,
    seen: Mutex<Vec<Value>>,
}
impl Callbacks for Late {
    fn observe(&self, event: &LoopEvent) {
        self.seen.lock().unwrap().push(shown(event));
        // The person stops the answer when its first text shows.
        if event.kind == "message_update" {
            self.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn respond(&self, _: &[Message]) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, _: &[Message], event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        let mut partial = assistant(json!([]), "stop");
        event(StreamEvent {
            kind: "start",
            fields: None,
            partial: Some(&partial),
        });
        for text in ["A", "AB"] {
            partial
                .fields
                .insert("content".into(), json!([{"type":"text","text":text}]));
            event(StreamEvent {
                kind: "text_delta",
                fields: Some(json!({"content_index":0,"delta":&text[text.len() - 1..]})),
                partial: Some(&partial),
            });
        }
        Response {
            message: partial,
            events: vec!["done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}

// agent_loop.py:329-336, 448-463: an answer stopped while it streams ends as
// the last partial that was accepted, marked aborted. What the model lends or
// returns after the stop is not in the answer, the record or the context.
#[test]
fn an_answer_stopped_midstream_ends_as_the_last_accepted_partial() {
    let callbacks = Late {
        abort: Default::default(),
        seen: Mutex::default(),
    };
    let mut state = SessionState::new(&callbacks);
    state.abort = callbacks.abort.clone();
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();

    let stopped = json!({"role":"assistant","content":[{"type":"text","text":"A"}],
        "stop_reason":"aborted","error_message":"Operation aborted"});
    assert!(outcome.cancelled);
    assert_eq!(json!(outcome.messages.last()), stopped);
    assert_eq!(json!(state.history.last()), stopped);
    let seen = callbacks.seen.into_inner().unwrap();
    let of = |kind: &str| -> Vec<&Value> { seen.iter().filter(|e| e["kind"] == kind).collect() };
    // One update was accepted; the one after the stop was not told.
    assert_eq!(of("message_update").len(), 1);
    let ends = of("message_end");
    assert_eq!(ends.last().unwrap()["message"], stopped);
    assert_eq!(of("turn_end")[0]["message"], stopped);
    assert_eq!(of("agent_end")[0]["messages"][1], stopped);
}

/// The first answer fails and is retried; the retry asks for a tool, and the
/// person stops the run while the tool runs.
#[derive(Default)]
struct RetriedThenStopped {
    requests: Mutex<usize>,
    seen: Mutex<Vec<Value>>,
}
impl Callbacks for RetriedThenStopped {
    fn observe(&self, event: &LoopEvent) {
        self.seen.lock().unwrap().push(shown(event));
    }
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        let mut message = assistant(json!([call(1)]), "toolUse");
        if *requests == 1 {
            message = assistant(json!([]), "error");
            message.fields.insert("error_message".into(), json!("overloaded"));
            message.fields.insert("retryable".into(), json!(true));
        }
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, abort: &AtomicBool) -> ToolResult {
        abort.store(true, std::sync::atomic::Ordering::SeqCst);
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

// session_turns.py:636-644 with agent.py:450-453: a retried run that was
// stopped is cancelled, whatever its newest answer says.
// agent_loop.py:362-363: the start of an answer shows the message its end
// shows, so nothing that only describes the request.
#[test]
fn a_retry_stopped_after_a_good_answer_ends_as_cancelled() {
    let callbacks = RetriedThenStopped::default();
    let mut state = SessionState::new(&callbacks);
    state.max_retries = 2;
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    assert!(outcome.cancelled);
    let seen = callbacks.seen.into_inner().unwrap();
    assert_eq!(
        kinds_and_retries(&seen).last().unwrap(),
        &json!(["auto_retry_end", [1, 2, 0, "Retry cancelled", false]])
    );
    let starts: Vec<&Value> = seen
        .iter()
        .filter(|e| e["kind"] == "message_start" && e["message"]["role"] == "assistant")
        .collect();
    assert_eq!(starts.len(), 2);
    for start in starts {
        assert_eq!(start["message"].get("retryable"), None, "{start}");
    }
}

/// A model that starts its answer twice, which the protocol refuses, and
/// goes on.
#[derive(Default)]
struct Twice {
    seen: Mutex<Vec<Value>>,
}
impl Callbacks for Twice {
    fn observe(&self, event: &LoopEvent) {
        self.seen.lock().unwrap().push(shown(event));
    }
    fn respond(&self, _: &[Message]) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, _: &[Message], event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        let mut partial = assistant(json!([]), "stop");
        let mut tell = |kind, text: &str| {
            partial
                .fields
                .insert("content".into(), json!([{"type":"text","text":text}]));
            event(StreamEvent {
                kind,
                fields: None,
                partial: Some(&partial),
            });
        };
        tell("start", "");
        tell("text_delta", "A");
        tell("start", "AB");
        tell("text_delta", "ABC");
        Response {
            message: partial,
            events: vec!["done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}

// agent_loop.py:481-497: an answer whose stream broke the protocol ends as
// the last partial that was accepted, with the error.
#[test]
fn an_answer_whose_stream_broke_the_protocol_ends_as_the_last_accepted_partial() {
    let callbacks = Twice::default();
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    let last = json!(outcome.messages.last());
    assert_eq!(last["content"], json!([{"type":"text","text":"A"}]));
    assert_eq!(last["stop_reason"], "error");
    let error = last["error_message"].as_str().unwrap();
    assert!(error.starts_with("Provider stream protocol error"), "{error}");
    let seen = callbacks.seen.into_inner().unwrap();
    let end = seen.iter().rev().find(|e| e["kind"] == "message_end").unwrap();
    assert_eq!(end["message"], last);
}
