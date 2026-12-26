//! What an observer of a running turn is told, and when.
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
fn text() -> Message {
    assistant(json!([{"type":"text","text":"done"}]), "stop")
}

/// Two tool calls, then a plain answer for every later request.
#[derive(Default)]
struct Saver {
    /// The messages of the message_end events, in the order they were seen.
    saved: Mutex<Vec<Message>>,
    /// How many were saved when each model request and each tool began.
    at_request: Mutex<Vec<usize>>,
    at_tool: Mutex<Vec<usize>>,
    requests: Mutex<usize>,
}
impl Callbacks for Saver {
    fn observe(&self, event: &LoopEvent) {
        if event.kind == "message_end" {
            let message = event
                .message
                .clone()
                .expect("message_end carries its message");
            self.saved.lock().unwrap().push(message);
        }
    }
    fn respond(&self, _: &[Message]) -> Response {
        self.at_request
            .lock()
            .unwrap()
            .push(self.saved.lock().unwrap().len());
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        Response {
            message: if *requests == 1 { calls(2) } else { text() },
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        self.at_tool
            .lock()
            .unwrap()
            .push(self.saved.lock().unwrap().len());
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

// session_events.py:95-106 saves each user, assistant and tool-result message
// at its message_end, so the event carries the finished message and arrives
// before the loop goes on (agent_loop.py:200-206, :363, :965-967).
#[test]
fn message_end_carries_the_finished_message_before_the_loop_goes_on() {
    let saver = Saver::default();
    let mut state = SessionState::new(&saver);
    state.follow_up.push_back("one more".into());
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();

    let saved = saver.saved.lock().unwrap();
    let roles: Vec<&str> = saved.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "toolResult",
            "toolResult",
            "assistant",
            "user",
            "assistant"
        ]
    );
    // The saved messages are the turn's record, message for message.
    assert_eq!(*saved, outcome.messages);
    assert_eq!(saved[5].text(), "one more");
    // The prompt was saved before the first request, the call and its results
    // before the second, and the follow-up before the third.
    assert_eq!(*saver.at_request.lock().unwrap(), [1, 4, 6]);
    // The assistant's call was saved before either tool ran.
    assert_eq!(*saver.at_tool.lock().unwrap(), [2, 2]);
}

struct TwoCalls(Mutex<usize>);
impl runtime::Model for TwoCalls {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let mut requests = self.0.lock().unwrap();
        *requests += 1;
        Response {
            message: if *requests == 1 { calls(2) } else { text() },
            events: vec!["start", "done"],
        }
    }
}
struct Echo;
impl runtime::Tools for Echo {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

// The product's observer is `Driver.on_event`. It is called on the thread that
// runs the turn, also for a batch whose tools ran on workers, and it gets the
// exact messages that the settled record holds.
#[test]
fn the_driver_observer_gets_each_finished_message_on_the_turn_thread() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let handle = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("test").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let saved = Mutex::new(vec![]);
    let threads = Mutex::new(vec![]);
    let observer = |event: &LoopEvent| {
        threads.lock().unwrap().push(std::thread::current().id());
        // Other events carry a message too; the end has the finished one.
        if let Some(message) = event.message.as_ref().filter(|_| event.kind == "message_end") {
            saved.lock().unwrap().push(message.clone());
        }
    };
    let model = TwoCalls(Mutex::new(0));
    let mut driver = runtime::Driver::new(&model, &Echo);
    driver.on_event = Some(&observer);
    driver.run(&handle, 1, prompt("hello"), None).unwrap();

    let OperationState::Terminal { result, .. } =
        handle.lookup(OperationId::new("fixture").unwrap()).unwrap()
    else {
        panic!()
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(json!(*saved.lock().unwrap()), trace["transcript"]);
    assert_eq!(saved.lock().unwrap().len(), 5);
    let here = std::thread::current().id();
    assert!(threads.lock().unwrap().iter().all(|id| *id == here));
}

/// One tool call, then a plain answer. With `compact`, the context is said to
/// be replaced after the first turn.
struct Compacting {
    compact: bool,
    seen: Mutex<Vec<(String, Option<Compaction>)>>,
    requests: Mutex<usize>,
}
impl Compacting {
    fn new(compact: bool) -> Self {
        Self {
            compact,
            seen: Mutex::default(),
            requests: Mutex::default(),
        }
    }
}
impl Callbacks for Compacting {
    fn observe(&self, event: &LoopEvent) {
        self.seen
            .lock()
            .unwrap()
            .push((event.kind.into(), event.compaction.clone()));
    }
    fn prepare_next_turn(&self, state: &mut SessionState) {
        if self.compact && *self.requests.lock().unwrap() == 1 {
            state.compaction_applied(&Compaction {
                at: 3,
                first_kept: 2,
                context: 4,
                summary: text(),
            });
        }
    }
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        Response {
            message: if *requests == 1 { calls(1) } else { text() },
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

// The reference loop has no compaction event (its compaction events are
// session events), so an applied compaction is told to observers only: the
// outcome's events, which the settled record and every transcript are built
// from, are the same with and without it.
#[test]
fn a_compaction_event_reaches_observers_and_no_transcript() {
    let run = |compact: bool| {
        let callbacks = Compacting::new(compact);
        let mut state = SessionState::new(&callbacks);
        let outcome = run_turn(&mut state, prompt("hello")).unwrap();
        let events: Vec<&str> = outcome.events.iter().map(|e| e.kind).collect();
        let seen = callbacks.seen.into_inner().unwrap();
        (json!({"events":events,"messages":outcome.messages}), seen)
    };
    let (plain, plain_seen) = run(false);
    let (compacted, seen) = run(true);
    assert_eq!(compacted, plain);
    assert!(
        !compacted["events"]
            .as_array()
            .unwrap()
            .contains(&json!("compaction"))
    );

    let told: Vec<&Compaction> = seen.iter().filter_map(|(_, c)| c.as_ref()).collect();
    assert_eq!(told.len(), 1);
    assert_eq!((told[0].at, told[0].first_kept, told[0].context), (3, 2, 4));
    assert_eq!(told[0].summary, text());
    // It arrives where it was applied: after the first turn's end, before the
    // next turn starts. Every other event is as without it.
    let kinds: Vec<&str> = seen.iter().map(|(kind, _)| kind.as_str()).collect();
    let at = kinds.iter().position(|kind| *kind == "compaction").unwrap();
    assert_eq!((kinds[at - 1], kinds[at + 1]), ("turn_end", "turn_start"));
    let others: Vec<&str> = kinds
        .iter()
        .copied()
        .filter(|kind| *kind != "compaction")
        .collect();
    let plain_kinds: Vec<&str> = plain_seen.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(others, plain_kinds);
}

/// Answers with `first` over `events`, then with a plain answer.
struct Stream {
    first: Message,
    events: Vec<&'static str>,
    requests: Mutex<usize>,
    executed: Mutex<usize>,
}
impl Stream {
    fn new(first: Message, events: &[&'static str]) -> Self {
        Self {
            first,
            events: events.to_vec(),
            requests: Mutex::default(),
            executed: Mutex::default(),
        }
    }
}
impl Callbacks for Stream {
    fn respond(&self, _: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        if *requests == 1 {
            Response {
                message: self.first.clone(),
                events: self.events.clone(),
            }
        } else {
            Response {
                message: text(),
                events: vec!["start", "done"],
            }
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        *self.executed.lock().unwrap() += 1;
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}
fn kinds(outcome: &TurnOutcome) -> Vec<&'static str> {
    outcome.events.iter().map(|e| e.kind).collect()
}

// agent_loop.py:374-390: when the events end without `done` or `error` and
// the stream has its result, the result is the answer. No reference test
// pins this; the lines do.
#[test]
fn a_stream_without_a_terminal_event_keeps_its_answer() {
    let callbacks = Stream::new(text(), &["start", "text_start", "text_delta"]);
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    let answer = &outcome.messages[1];
    assert_eq!(answer.fields["stop_reason"], "stop");
    assert_eq!(answer.fields.get("error_message"), None);
    assert_eq!(answer.text(), "done");
    assert_eq!(
        kinds(&outcome),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_update",
            "message_update",
            "message_end",
            "turn_end",
            "agent_end"
        ]
    );
    // The answer is in the context as it was given.
    assert_eq!(state.history[1], *answer);
}
// The same lines, for an answer that calls a tool: the loop goes on to the
// call (agent_loop.py:216-223 looks only at the stop reason).
#[test]
fn a_tool_call_without_a_terminal_event_runs() {
    let callbacks = Stream::new(calls(1), &["start", "toolcall_delta"]);
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    assert_eq!(*callbacks.executed.lock().unwrap(), 1);
    let roles: Vec<&str> = outcome.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "toolResult", "assistant"]);
    assert_eq!(outcome.messages[1].fields["stop_reason"], "toolUse");
}
// agent_loop.py:289-290 and :448-478: an abort before the stream starts keeps
// the prompt and adds an empty aborted answer, in the context as well as in
// the outcome. No reference test pins this; the lines do.
#[test]
fn an_abort_before_the_stream_keeps_the_prompt_and_an_empty_aborted_answer() {
    let callbacks = Stream::new(text(), &["start", "done"]);
    let mut state = SessionState::new(&callbacks);
    state.abort.store(true, std::sync::atomic::Ordering::SeqCst);
    let outcome = run_turn(&mut state, prompt("hello")).unwrap();
    assert!(outcome.cancelled);
    assert_eq!(*callbacks.requests.lock().unwrap(), 0);
    let expected = json!([
        {"role":"user","content":"hello"},
        {"role":"assistant","content":[{"type":"text","text":""}],
         "stop_reason":"aborted","error_message":"Operation aborted"}
    ]);
    assert_eq!(json!(outcome.messages), expected);
    assert_eq!(json!(state.history), expected);
    assert_eq!(
        kinds(&outcome),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end"
        ]
    );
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
/// A model that records what each call was given: its name, the thinking
/// level and the text of the context. The first answer calls a tool.
struct Recording {
    name: &'static str,
    seen: std::sync::Arc<Mutex<Vec<(String, Option<String>, Vec<String>)>>>,
}
impl runtime::Model for Recording {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!("the loop calls stream")
    }
    fn stream(&self, call: runtime::Call<'_>) -> Response {
        let mut seen = self.seen.lock().unwrap();
        seen.push((
            self.name.into(),
            call.thinking.map(str::to_owned),
            call.history.iter().map(Message::text).collect(),
        ));
        Response {
            message: if seen.len() == 1 { calls(1) } else { text() },
            events: vec!["start", "done"],
        }
    }
}

// tests/test_agent_loop.py:618 and :655, agent_loop.py:240-251: the snapshot
// of prepare_next_turn replaces the model, the thinking level and the context
// of the next call. Acceptance 6: the level "off" turns reasoning off.
#[test]
fn prepare_next_turn_changes_the_model_the_thinking_level_and_the_context() {
    let seen = std::sync::Arc::new(Mutex::new(vec![]));
    let first = Recording {
        name: "first",
        seen: seen.clone(),
    };
    let second = Recording {
        name: "snapshot",
        seen: seen.clone(),
    };
    let replacement: Message =
        serde_json::from_value(json!({"role":"user","content":"snapshot context"})).unwrap();
    // agent_loop.py:239-241: asked after every turn, also after the last one.
    let asked = Mutex::new(vec![]);
    let prepare = |context: &[Message]| {
        asked
            .lock()
            .unwrap()
            .push(context.last().unwrap().role.clone());
        Some(runtime::NextTurn {
            model: Some(&second as &dyn runtime::Model),
            thinking: Some("off".into()),
            context: Some(vec![replacement.clone()]),
        })
    };
    let mut driver = runtime::Driver::new(&first, &Echo);
    driver.thinking = Some("high");
    driver.prepare_next_turn = Some(&prepare);
    driver.run(&handle(), 1, prompt("hello"), None).unwrap();
    assert_eq!(*asked.lock().unwrap(), ["toolResult", "assistant"]);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (
                "first".into(),
                Some("high".into()),
                vec!["hello".to_owned()]
            ),
            (
                "snapshot".into(),
                Some("off".into()),
                vec!["snapshot context".to_owned()]
            ),
        ]
    );
}
// agent_loop.py:243-250: a snapshot that names nothing keeps the model, the
// level and the context, and a driver without a level passes none.
#[test]
fn an_empty_snapshot_keeps_what_the_loop_has() {
    let seen = std::sync::Arc::new(Mutex::new(vec![]));
    let model = Recording {
        name: "first",
        seen: seen.clone(),
    };
    let prepare = |_: &[Message]| Some(runtime::NextTurn::default());
    let mut driver = runtime::Driver::new(&model, &Echo);
    driver.prepare_next_turn = Some(&prepare);
    driver.run(&handle(), 1, prompt("hello"), None).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[1].0.as_str(), &seen[1].1), ("first", &None));
    assert_eq!(seen[1].2, ["hello", "", "ok"]);
}
