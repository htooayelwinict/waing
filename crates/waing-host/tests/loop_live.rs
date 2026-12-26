//! What reaches a running turn from outside and what leaves it while it runs:
//! steering text, stream events and tool progress.
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool};
use std::thread::ThreadId;
use waing_host::{contracts::*, r#loop::*, runtime};

fn request(id: &str, turn: Turn) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn,
    }
}
fn prompt(text: &str) -> TurnRequest {
    request(
        "fixture",
        Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    )
}
fn assistant(content: Value, stop: &str) -> Message {
    let mut m: Message =
        serde_json::from_value(json!({"role":"assistant","content":content})).unwrap();
    m.fields.insert("stop_reason".into(), json!(stop));
    m
}
fn calls(n: usize) -> Message {
    let content = (1..=n)
        .map(|i| json!({"type":"toolCall","name":"echo","id":format!("call_{i}"),"arguments":{}}))
        .collect();
    assistant(Value::Array(content), "toolUse")
}
fn text(text: &str) -> Message {
    assistant(json!([{"type":"text","text":text}]), "stop")
}
fn ok() -> ToolResult {
    ToolResult::Success {
        text: "ok".into(),
        terminate: false,
    }
}
fn texts(messages: &[Message]) -> Vec<String> {
    messages.iter().map(Message::text).collect()
}
/// What PendingMessageQueue.drain takes: everything, or the oldest text.
fn drain(queue: &Mutex<Vec<String>>, all: bool) -> Vec<String> {
    let mut queue = queue.lock().unwrap();
    let count = if all { queue.len() } else { queue.len().min(1) };
    queue.drain(..count).collect()
}

/// One tool call, then the plain answers "answer 2", "answer 3" and so on.
/// The texts of `during_tool` arrive as steering while the tool runs.
#[derive(Default)]
struct Steered {
    steering: Mutex<Vec<String>>,
    follow_up: Mutex<Vec<String>>,
    during_tool: Vec<&'static str>,
    /// Without it, the first answer is plain as well.
    tool: bool,
    /// The text of the context of each model request.
    requests: Mutex<Vec<Vec<String>>>,
    /// The messages of the message_end events.
    saved: Mutex<Vec<Message>>,
}
impl Callbacks for Steered {
    fn observe(&self, event: &LoopEvent) {
        if let Some(message) = event.message.as_ref().filter(|_| event.kind == "message_end") {
            self.saved.lock().unwrap().push(message.clone());
        }
    }
    fn steering(&self, all: bool) -> Vec<String> {
        drain(&self.steering, all)
    }
    fn follow_up(&self, all: bool) -> Vec<String> {
        drain(&self.follow_up, all)
    }
    fn respond(&self, history: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        requests.push(texts(history));
        let message = if self.tool && requests.len() == 1 {
            calls(1)
        } else {
            text(&format!("answer {}", requests.len()))
        };
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        let arriving = self.during_tool.iter().map(|text| text.to_string());
        self.steering.lock().unwrap().extend(arriving);
        ok()
    }
}
fn owned(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|text| text.to_string()).collect()
}

// Acceptance 4 and the audit's row L5; agent_loop.py:260 reads the steering
// queue after every turn that goes on. Text that arrives while a tool runs is
// a user message before the next model call of the same run.
#[test]
fn steering_that_arrives_during_a_tool_is_read_before_the_next_model_call() {
    let callbacks = Steered {
        tool: true,
        during_tool: vec!["change course"],
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();

    let requests = callbacks.requests.lock().unwrap();
    assert_eq!(
        *requests,
        [
            owned(&["hello"]),
            owned(&["hello", "", "ok", "change course"])
        ]
    );
    let roles: Vec<&str> = outcome.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        ["user", "assistant", "toolResult", "user", "assistant"]
    );
    // The steering message is saved like every other: its message_end has it.
    assert_eq!(*callbacks.saved.lock().unwrap(), outcome.messages);
    // It starts a new turn, as in agent_loop.py:197-206.
    let kinds: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
    let end = kinds.iter().position(|kind| *kind == "turn_end").unwrap();
    assert_eq!(
        kinds[end + 1..end + 4],
        ["turn_start", "message_start", "message_end"]
    );
}

// agent.py:53-63: one-at-a-time takes the oldest text at each read, and "all"
// takes every text at once.
#[test]
fn the_queue_mode_decides_how_much_steering_one_read_takes() {
    let run = |all: bool| {
        let callbacks = Steered {
            tool: true,
            during_tool: vec!["one", "two"],
            ..Default::default()
        };
        let mut state = SessionState::new(&callbacks);
        state.steer_all = all;
        run_turn(&mut state, prompt("hello")).unwrap();
        callbacks.requests.into_inner().unwrap()
    };
    assert_eq!(
        run(false)[1..],
        [
            owned(&["hello", "", "ok", "one"]),
            owned(&["hello", "", "ok", "one", "answer 2", "two"])
        ]
    );
    assert_eq!(run(true)[1..], [owned(&["hello", "", "ok", "one", "two"])]);
}

// agent_loop.py:262: the follow-up queue is read only when the run would
// end, so steering that arrived meanwhile goes first.
#[test]
fn a_follow_up_is_read_only_when_the_run_would_end() {
    let callbacks = Steered {
        tool: true,
        during_tool: vec!["now"],
        follow_up: Mutex::new(owned(&["after"])),
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    run_turn(&mut state, prompt("hello")).unwrap();
    assert_eq!(
        callbacks.requests.lock().unwrap()[1..],
        [
            owned(&["hello", "", "ok", "now"]),
            owned(&["hello", "", "ok", "now", "answer 2", "after"])
        ]
    );
}

// tests/test_agent_state_and_events.py:400: continuing from an assistant tail
// takes the waiting steering texts, one per turn.
#[test]
fn a_continuation_from_an_assistant_tail_reads_the_steering_that_waits() {
    let callbacks = Steered {
        steering: Mutex::new(owned(&["steering 1", "steering 2"])),
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    state.history = vec![
        serde_json::from_value(json!({"role":"user","content":"initial"})).unwrap(),
        text("processed 1"),
    ];
    let outcome = run_turn(&mut state, request("next", Turn::Continuation)).unwrap();
    assert_eq!(
        texts(&outcome.messages),
        ["steering 1", "answer 1", "steering 2", "answer 2"]
    );
    // With nothing waiting it is refused, as before.
    let idle = Steered::default();
    let mut state = SessionState::new(&idle);
    state.history = vec![text("processed 1")];
    assert!(matches!(
        run_turn(&mut state, request("next", Turn::Continuation)),
        Err(Error::Invalid)
    ));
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
/// A model that calls one tool, then answers plainly, and records the text
/// of each context it was given.
#[derive(Default)]
struct Contexts(Mutex<Vec<Vec<String>>>);
impl runtime::Model for Contexts {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let mut seen = self.0.lock().unwrap();
        seen.push(texts(history));
        Response {
            message: if seen.len() == 1 {
                calls(1)
            } else {
                text("done")
            },
            events: vec!["start", "done"],
        }
    }
}
/// A tool during which a person sends text.
struct Typing<'a> {
    inbox: &'a runtime::Inbox,
    steering: &'a [&'a str],
}
impl runtime::Tools for Typing<'_> {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        // The tool runs on a worker, so this is another thread's send.
        for text in self.steering {
            self.inbox.clone().steer(*text);
        }
        ok()
    }
}

// The product's side of acceptance 4: text sent to the driver's inbox from
// another thread while the turn runs is in the next model call.
#[test]
fn text_sent_to_the_inbox_during_a_turn_is_in_the_next_model_call() {
    let inbox = runtime::Inbox::default();
    let model = Contexts::default();
    let tools = Typing {
        inbox: &inbox,
        steering: &["change course"],
    };
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    driver.run(&handle(), 1, prompt("hello"), None).unwrap();
    assert_eq!(
        *model.0.lock().unwrap(),
        [
            owned(&["hello"]),
            owned(&["hello", "", "ok", "change course"])
        ]
    );
    assert!(inbox.is_empty());
}
// The driver's queue mode reaches the loop, and what no turn read stays in
// the inbox for the host to take.
#[test]
fn the_inbox_follows_the_queue_mode_and_keeps_what_was_not_read() {
    let inbox = runtime::Inbox::default();
    let model = Contexts::default();
    let tools = Typing {
        inbox: &inbox,
        steering: &["one", "two"],
    };
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    driver.steer_all = true;
    driver.run(&handle(), 1, prompt("hello"), None).unwrap();
    assert_eq!(
        model.0.lock().unwrap()[1],
        owned(&["hello", "", "ok", "one", "two"])
    );

    inbox.steer("late");
    inbox.follow_up("later");
    assert!(!inbox.is_empty());
    assert_eq!(inbox.clear(), (owned(&["late"]), owned(&["later"])));
    assert!(inbox.is_empty());
}

// agent_loop.py:255-260: a run that the turn limit or the stop hook ends
// does not read the queue, so the text stays in the inbox for the host.
#[test]
fn a_run_that_ends_at_its_limit_leaves_the_text_in_the_inbox() {
    let inbox = runtime::Inbox::default();
    let model = Contexts::default();
    let tools = Typing {
        inbox: &inbox,
        steering: &["one", "two"],
    };
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    driver.limit = Some(1);
    driver.run(&handle(), 1, prompt("hello"), None).unwrap();
    assert_eq!(*model.0.lock().unwrap(), [owned(&["hello"])]);
    assert_eq!(inbox.clear(), (owned(&["one", "two"]), vec![]));
}

fn check_inbox_cancellation(
    steer_all: bool,
    at_message_start: bool,
    delivered: usize,
    unread: usize,
) {
    let inbox = runtime::Inbox::terminal();
    let model = Contexts::default();
    let tools = Typing {
        inbox: &inbox,
        steering: &["same text", "same text"],
    };
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    driver.steer_all = steer_all;
    let h = handle();
    let initial = prompt("hello");
    let operation = initial.operation.clone();
    let ends = Mutex::new(Vec::new());
    let saver = |e: &LoopEvent| {
        if e.kind == "message_end" {
            ends.lock().unwrap().push(e.message.clone().unwrap());
        }
    };
    driver.on_event = Some(&saver);
    let observer = |e: &LoopEvent| {
        let ends = ends.lock().unwrap();
        let interrupt = if at_message_start {
            e.kind == "message_start"
                && e.message
                    .as_ref()
                    .is_some_and(|m| m.role == "user" && m.text() == "same text")
        } else {
            // The first tool result has been appended and the next steering
            // prefix has been reserved, but its message has not started.
            e.kind == "turn_start" && ends.last().is_some_and(|m| m.role == "toolResult")
        };
        if interrupt {
            h.cancel(operation.clone()).unwrap();
        }
    };
    driver
        .run_observed(&h, 1, initial, None, |_| {}, &observer)
        .unwrap();

    let OperationState::Terminal { result, .. } = h.lookup(operation).unwrap() else {
        panic!("cancelled operation did not settle");
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(trace["cancelled"], true);
    let transcript: Vec<Message> = serde_json::from_value(trace["transcript"].clone()).unwrap();
    assert_eq!(*ends.lock().unwrap(), transcript);
    assert_eq!(transcript[2].role, "toolResult");
    if delivered > 0 {
        assert_eq!(transcript[3].role, "user");
        assert_eq!(transcript[3].text(), "same text");
    }
    assert_eq!(
        transcript
            .iter()
            .filter(|m| m.text() == "same text")
            .count(),
        delivered
    );
    assert_eq!(
        inbox.clear(),
        (vec!["same text".to_owned(); unread], vec![]),
        "the terminal must recover each undelivered entry once after settlement"
    );
    assert_eq!(inbox.clear(), (vec![], vec![]));
    assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));

    // The return path took ownership. A successor cannot read a hidden copy
    // from the durable conversation or from the drained inbox.
    runtime::Driver::new(&model, &tools)
        .run(
            &h,
            1,
            request(
                "successor",
                Turn::Prompt {
                    text: "next".into(),
                    images: vec![],
                },
            ),
            None,
        )
        .unwrap();
    assert_eq!(
        model
            .0
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .iter()
            .filter(|s| *s == "same text")
            .count(),
        delivered
    );
}

#[test]
fn cancelling_before_steering_delivery_returns_the_reserved_and_unread_entries() {
    check_inbox_cancellation(false, false, 0, 2);
}

#[test]
fn cancelling_at_steering_message_start_journals_that_entry_once_in_order() {
    check_inbox_cancellation(false, true, 1, 1);
}

#[test]
fn all_mode_cancellation_returns_the_batch_before_delivery() {
    check_inbox_cancellation(true, false, 0, 2);
}

#[test]
fn all_mode_cancellation_completes_the_batch_after_delivery_starts() {
    check_inbox_cancellation(true, true, 2, 0);
}

// agent.py:384-393: a chat that ended with an answer continues when text
// waits in the queues, and only then.
#[test]
fn text_that_waits_in_the_inbox_lets_a_finished_chat_continue() {
    let inbox = runtime::Inbox::default();
    let model = Contexts::default();
    let tools = Typing {
        inbox: &inbox,
        steering: &[],
    };
    let mut driver = runtime::Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    let h = handle();
    driver.run(&h, 1, prompt("hello"), None).unwrap();
    assert!(matches!(
        driver.run(&h, 1, request("idle", Turn::Continuation), None),
        Err(Error::Invalid)
    ));

    inbox.steer("more");
    driver
        .run(&h, 1, request("next", Turn::Continuation), None)
        .unwrap();
    assert_eq!(
        model.0.lock().unwrap().last().unwrap(),
        &owned(&["hello", "", "ok", "done", "more"])
    );
    assert!(inbox.is_empty());
}

/// A model call that reports its events while it runs and notes what the
/// observer had been told after each of them.
#[derive(Default)]
struct Live {
    events: Vec<&'static str>,
    /// The events the response returns instead of reporting.
    returned: Vec<&'static str>,
    seen: Mutex<Vec<&'static str>>,
    during: Mutex<Vec<Vec<&'static str>>>,
}
impl Callbacks for Live {
    fn observe(&self, event: &LoopEvent) {
        self.seen.lock().unwrap().push(event.kind);
    }
    fn respond(&self, _: &[Message]) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, _: &[Message], event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        for kind in &self.events {
            event((*kind).into());
            let seen = self.seen.lock().unwrap().clone();
            self.during.lock().unwrap().push(seen);
        }
        Response {
            message: text("ok"),
            events: self.returned.clone(),
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ok()
    }
}
const BEFORE_THE_ANSWER: [&str; 4] = ["agent_start", "turn_start", "message_start", "message_end"];

// Acceptance 5 and the audit's row L23; agent_loop.py:340-357 emits each
// event while the response is read. The observer has the start and every
// update before the model call returns, and the whole run is the event
// contract of tests/test_agent_loop_compatibility.py:62.
#[test]
fn stream_events_reach_the_observer_while_the_model_call_runs() {
    let callbacks = Live {
        events: vec!["start", "text_start", "text_delta", "text_end"],
        returned: vec!["done"],
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();

    let during = callbacks.during.lock().unwrap();
    let mut expected = BEFORE_THE_ANSWER.to_vec();
    expected.push("message_start");
    assert_eq!(during[0], expected);
    expected.extend(["message_update"; 3]);
    assert_eq!(during[3], expected);
    expected.extend(["message_end", "turn_end", "agent_end"]);
    let kinds: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, expected);
    assert_eq!(*callbacks.seen.lock().unwrap(), expected);
    assert_eq!(outcome.messages[1].text(), "ok");
    assert_eq!(outcome.messages[1].fields["stop_reason"], "stop");
}
// The terminal event may be reported too: nothing is told twice.
#[test]
fn a_stream_that_reports_every_event_is_told_once() {
    let callbacks = Live {
        events: vec!["start", "text_delta", "done"],
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    let kinds: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
    let mut expected = BEFORE_THE_ANSWER.to_vec();
    expected.extend([
        "message_start",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
    ]);
    assert_eq!(kinds, expected);
    assert_eq!(outcome.messages[1].fields["stop_reason"], "stop");
}
// agent_loop.py:339 and :402-410: a protocol violation in a reported event
// ends the answer as one error, with one start and one end, as it does for
// returned events.
#[test]
fn a_protocol_violation_in_a_reported_event_is_one_error_answer() {
    let callbacks = Live {
        events: vec!["start", "start", "text_delta"],
        returned: vec!["done"],
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    let answer = &outcome.messages[1];
    assert_eq!(answer.fields["stop_reason"], "error");
    assert_eq!(
        answer.fields["error_message"],
        "Provider stream protocol error: duplicate start event"
    );
    let kinds: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
    let mut expected = BEFORE_THE_ANSWER.to_vec();
    expected.extend(["message_start", "message_end", "turn_end", "agent_end"]);
    assert_eq!(kinds, expected);
}

/// A model whose call reports its events through the driver.
struct Reporting;
impl runtime::Model for Reporting {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, call: runtime::Call<'_>) -> Response {
        for kind in ["start", "text_delta"] {
            (call.event)(kind.into());
        }
        Response {
            message: text("ok"),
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

// The product's side of acceptance 5: a model's reported events reach
// `Driver.on_event` in order, and the settled record lists them once.
#[test]
fn a_model_reports_its_events_through_the_driver() {
    let h = handle();
    let seen = Mutex::new(vec![]);
    let observer = |event: &LoopEvent| seen.lock().unwrap().push(event.kind);
    let mut driver = runtime::Driver::new(&Reporting, &NoTools);
    driver.on_event = Some(&observer);
    driver.run(&h, 1, prompt("hello"), None).unwrap();

    let mut expected = BEFORE_THE_ANSWER.to_vec();
    expected.extend([
        "message_start",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
    ]);
    assert_eq!(*seen.lock().unwrap(), expected);
    let OperationState::Terminal { result, .. } =
        h.lookup(OperationId::new("fixture").unwrap()).unwrap()
    else {
        panic!()
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(trace["events"], json!(expected));
}

/// What an observer saw of the tools: the event, the call's position, the
/// partial result and the thread.
type Seen = Vec<(&'static str, Option<usize>, Option<String>, ThreadId)>;
/// Two tool calls, then a plain answer. Each tool reports `updates` partial
/// results before it ends.
struct Progress {
    updates: usize,
    requests: Mutex<usize>,
    seen: Mutex<Seen>,
}
impl Progress {
    fn new(updates: usize) -> Self {
        Self {
            updates,
            requests: Mutex::default(),
            seen: Mutex::default(),
        }
    }
}
impl Callbacks for Progress {
    fn observe(&self, event: &LoopEvent) {
        if event.kind.starts_with("tool_execution") {
            self.seen.lock().unwrap().push((
                event.kind,
                event.call,
                event.partial.clone(),
                std::thread::current().id(),
            ));
        } else {
            assert!(event.partial.is_none(), "{} has a partial", event.kind);
        }
    }
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        Response {
            message: if *requests == 1 {
                calls(2)
            } else {
                text("done")
            },
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!("the loop calls execute_updating")
    }
    fn execute_updating(
        &self,
        call: &Value,
        _: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        for n in 0..self.updates {
            update(&format!("{} {n}", call["id"].as_str().unwrap()));
        }
        ToolResult::Success {
            text: "final".into(),
            terminate: false,
        }
    }
}

// Acceptance 2 at the loop and the audit's row L14; agent_loop.py:772-786 and
// tests/test_agent_loop.py:694: every partial result is a
// tool_execution_update for its call, told on the turn's thread after the
// call's start and before its end, also when the tool ran on a worker.
#[test]
fn partial_results_are_told_between_the_start_and_the_end_of_their_call() {
    for sequential in [true, false] {
        let callbacks = Progress::new(2);
        let mut state = SessionState::new(&callbacks);
        state.sequential = sequential;
        let outcome = run_turn(&mut state, prompt("hello")).unwrap();

        let seen = callbacks.seen.lock().unwrap();
        let here = std::thread::current().id();
        assert!(seen.iter().all(|(.., thread)| *thread == here));
        for index in 0..2 {
            let of_call: Vec<(&str, Option<&str>)> = seen
                .iter()
                .filter(|(_, call, ..)| *call == Some(index))
                .map(|(kind, _, partial, _)| (*kind, partial.as_deref()))
                .collect();
            let id = format!("call_{}", index + 1);
            assert_eq!(
                of_call,
                [
                    ("tool_execution_start", None),
                    ("tool_execution_update", Some(format!("{id} 0").as_str())),
                    ("tool_execution_update", Some(format!("{id} 1").as_str())),
                    ("tool_execution_end", None),
                ],
                "sequential: {sequential}"
            );
        }
        // Partial results are for observers. The outcome's events, which the
        // settled record is built from, do not list them.
        assert!(
            outcome
                .events
                .iter()
                .all(|e| e.kind != "tool_execution_update" && e.partial.is_none())
        );
        let results: Vec<String> = outcome
            .messages
            .iter()
            .filter(|m| m.role == "toolResult")
            .map(Message::text)
            .collect();
        assert_eq!(results, ["final", "final"]);
    }
}
// tests/test_agent_loop.py:754: a tool on a worker that reports more partial
// results than the relay holds waits for the observer, so each one is told,
// in order, and the newest is told before the end.
#[test]
fn a_burst_of_partial_results_is_told_in_order_before_the_end() {
    let callbacks = Progress::new(100);
    let mut state = SessionState::new(&callbacks);
    run_turn(&mut state, prompt("hello")).unwrap();
    let seen = callbacks.seen.lock().unwrap();
    for index in 0..2 {
        let of_call: Vec<&(&str, Option<usize>, Option<String>, ThreadId)> = seen
            .iter()
            .filter(|(_, call, ..)| *call == Some(index))
            .collect();
        let id = format!("call_{}", index + 1);
        let partials: Vec<&str> = of_call
            .iter()
            .filter_map(|(_, _, partial, _)| partial.as_deref())
            .collect();
        let expected: Vec<String> = (0..100).map(|n| format!("{id} {n}")).collect();
        assert_eq!(partials, expected);
        assert_eq!(of_call.last().unwrap().0, "tool_execution_end");
        assert_eq!(of_call.len(), 102);
    }
}

#[cfg(all(unix, feature = "coding"))]
mod local {
    use super::*;
    use waing_host::policy::{LocalTools, Mode, Policy};

    // Acceptance 2: a long `bash` shows its output before it ends. bash.py:411
    // sends one empty update when the command starts, then the output so far
    // (bash.py:384-409), and the rest when it ends (bash.py:418-420).
    #[test]
    fn a_long_bash_shows_its_output_before_it_ends() {
        let root = tempfile::tempdir().unwrap();
        let tools = LocalTools::new(root.path(), Policy::new(Mode::Disabled, []))
            .unwrap()
            .with_shell();
        let seen = Mutex::new(vec![]);
        let observer = |event: &LoopEvent| {
            if event.kind.starts_with("tool_execution") {
                seen.lock()
                    .unwrap()
                    .push((event.kind, event.partial.clone()));
            }
        };
        let mut driver = runtime::Driver::new(&runtime::LocalModel, &tools);
        driver.on_event = Some(&observer);
        let command = r#"/tool bash {"command":"echo one; sleep 2; echo two"}"#;
        driver.run(&handle(), 1, prompt(command), None).unwrap();

        let seen = seen.lock().unwrap();
        let kinds: Vec<&str> = seen.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds.first(), Some(&"tool_execution_start"));
        assert_eq!(kinds.last(), Some(&"tool_execution_end"));
        let partials: Vec<&str> = seen
            .iter()
            .filter(|(kind, _)| *kind == "tool_execution_update")
            .map(|(_, partial)| partial.as_deref().unwrap())
            .collect();
        assert_eq!(partials.first(), Some(&""), "{partials:?}");
        // The first line was shown while the command still slept.
        assert!(partials.contains(&"one\n"), "{partials:?}");
        assert_eq!(partials.last(), Some(&"one\ntwo\n"), "{partials:?}");
    }
}
