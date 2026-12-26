use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    task::{Context, Poll, Waker},
    time::Duration,
};
use waing_host::{
    Config, Cursor, EventKind, Message, OperationId, OperationState, Sdk, SessionId, SessionKey,
    SessionSpec, Turn, TurnRequest,
    r#loop::{Response, ToolResult},
    runtime::{Driver, Model, Tools},
};

const CALL: &str = "call_host_replay";
const TOOL: &str = "host_echo";

fn ready<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("local SDK request blocked"),
    }
}

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn tool_call() -> Message {
    message(json!({
        "role": "assistant",
        "content": [{"type": "toolCall", "id": CALL, "name": TOOL, "arguments": {"text": "hello"}}],
        "stop_reason": "toolUse",
    }))
}

fn answer(text: &str) -> Message {
    message(json!({
        "role": "assistant", "content": [{"type": "text", "text": text}], "stop_reason": "stop",
    }))
}

fn prompt(operation: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(operation).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}

#[derive(Default)]
struct Scripted {
    inputs: Mutex<Vec<Vec<Message>>>,
    timeline: Mutex<Vec<&'static str>>,
}

impl Model for Scripted {
    fn respond(&self, history: &[Message], abort: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        assert!(!abort.load(SeqCst));
        let mut inputs = self.inputs.lock().unwrap();
        inputs.push(history.to_vec());
        let (stage, message) = match inputs.len() {
            1 => ("model_1", tool_call()),
            2 => ("model_2", answer("done")),
            3 => ("model_reopened", answer("resumed")),
            _ => panic!("unexpected model invocation"),
        };
        self.timeline.lock().unwrap().push(stage);
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
}

struct HostTool {
    calls: AtomicUsize,
    update_seen: Mutex<mpsc::Receiver<()>>,
}

impl Tools for HostTool {
    fn authorize(&self, call: &Value) -> Result<(), String> {
        if call["name"] == TOOL {
            Ok(())
        } else {
            Err("unexpected host tool".into())
        }
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("the observed SDK run must pass the update sink to the host")
    }

    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        assert_eq!(call["id"], CALL);
        assert_eq!(call["name"], TOOL);
        assert_eq!(call["arguments"], json!({"text": "hello"}));
        assert!(!abort.load(SeqCst));
        assert_eq!(self.calls.fetch_add(1, SeqCst), 0);
        update("half");
        self.update_seen
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .expect("the SDK observer never received the live host update");
        ToolResult::Detailed {
            text: "from host".into(),
            details: json!({}),
            terminate: false,
        }
    }
}

#[test]
fn public_sdk_host_tool_updates_before_completion_and_replays_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("host-tool-replay").unwrap(),
        generation: 1,
    };
    let user = message(json!({"role": "user", "content": "hello"}));
    let result = message(json!({
        "role": "toolResult", "tool_call_id": CALL, "tool_name": TOOL,
        "content": [{"type": "text", "text": "from host"}], "details": {}, "is_error": false,
    }));
    let transcript = vec![user.clone(), tool_call(), result.clone(), answer("done")];
    let expected_tools = [
        ("tool_execution_start", None, None),
        ("tool_execution_update", Some("half".to_owned()), None),
        ("tool_execution_end", None, Some(result)),
    ];
    let model = Scripted::default();
    let (seen, update_seen) = mpsc::channel();
    let tool = HostTool {
        calls: AtomicUsize::new(0),
        update_seen: Mutex::new(update_seen),
    };
    let sdk = Sdk::persistent(directory.path(), config.clone()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let request = prompt("tool-turn", "hello");
    let operation = request.operation.clone();
    let caller = std::thread::current().id();
    let observations = Mutex::new(Vec::new());
    let mut admitted = None;
    let receipt = session
        .run_observed(
            &Driver::new(&model, &tool),
            request,
            &mut |receipt| admitted = Some(receipt.clone()),
            &|event| {
                assert_eq!(std::thread::current().id(), caller);
                if event.kind.starts_with("tool_execution_") {
                    assert_eq!(event.call, Some(0));
                    assert_eq!(event.call_id.as_deref(), Some(CALL));
                    assert_eq!(event.name.as_deref(), Some(TOOL));
                    assert_eq!(event.args, Some(json!({"text": "hello"})));
                    assert_eq!(event.reason, None);
                    assert!(!event.terminate);
                    observations.lock().unwrap().push((
                        event.kind,
                        event.partial.clone(),
                        event.result.clone(),
                    ));
                }
                if event.kind.starts_with("tool_execution_")
                    || matches!(event.kind, "turn_start" | "turn_end" | "agent_end")
                {
                    model.timeline.lock().unwrap().push(event.kind);
                }
                if event.kind == "tool_execution_update" {
                    seen.send(()).unwrap();
                }
                if event.kind == "agent_end" {
                    assert_eq!(event.messages, transcript);
                    assert_eq!(
                        ready(session.lookup(operation.clone())).unwrap(),
                        OperationState::Running
                    );
                }
            },
        )
        .unwrap();
    assert_eq!(admitted, Some(receipt.clone()));
    assert_eq!(receipt.operation, operation);
    assert_eq!(observations.into_inner().unwrap(), expected_tools);
    assert_eq!(
        *model.timeline.lock().unwrap(),
        [
            "turn_start",
            "model_1",
            "tool_execution_start",
            "tool_execution_update",
            "tool_execution_end",
            "turn_end",
            "turn_start",
            "model_2",
            "turn_end",
            "agent_end",
        ]
    );
    let mut model_history = transcript.clone();
    assert_eq!(
        model_history[2].fields.shift_remove("details"),
        Some(json!({}))
    );
    assert_eq!(
        *model.inputs.lock().unwrap(),
        [vec![user], model_history[..3].to_vec()]
    );

    let events: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(events.len(), 3);
    for (index, (event, kind)) in events
        .iter()
        .zip([EventKind::Accepted, EventKind::Running, EventKind::Settled])
        .enumerate()
    {
        assert_eq!(event.kind, kind);
        assert_eq!(event.operation, operation);
        assert_eq!(event.cursor, Cursor(index as u64 + 1));
    }
    assert_eq!(receipt.cursor, events[0].cursor);
    let terminal = &events[2];
    assert!(!terminal.result_in_lookup);
    let trace: Value = serde_json::from_str(&terminal.payload).unwrap();
    assert_eq!(trace["result"], "done");
    assert_eq!(trace["cancelled"], false);
    assert_eq!(trace["transcript"], json!(transcript));
    // Partial updates are live-only. Replay keeps the durable tool boundaries.
    let tool_trace: Vec<_> = trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .zip(trace["tools"].as_array().unwrap())
        .filter(|(kind, _)| kind.as_str().unwrap().starts_with("tool_execution_"))
        .collect();
    assert_eq!(
        tool_trace,
        [
            (&json!("tool_execution_start"), &json!({"call": 0})),
            (&json!("tool_execution_end"), &json!({"call": 0, "reason": null, "terminate": false})),
        ]
    );
    let settled = OperationState::Terminal {
        result: terminal.payload.clone(),
        cursor: terminal.cursor,
    };
    assert_eq!(ready(session.lookup(operation.clone())).unwrap(), settled);
    drop(session);
    drop(sdk);

    let sdk = Sdk::persistent(directory.path(), config).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let replay: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(replay, events);
    assert_eq!(ready(session.lookup(operation)).unwrap(), settled);

    session
        .run(&Driver::new(&model, &tool), prompt("follow-up", "next"))
        .unwrap();
    model_history.push(message(json!({"role": "user", "content": "next"})));
    assert_eq!(model.inputs.into_inner().unwrap()[2], model_history);
    assert_eq!(tool.calls.load(SeqCst), 1);
}

#[cfg(feature = "coding")]
#[test]
fn registered_snapshots_are_live_and_only_the_final_result_survives_reopen() {
    use waing_host::tools::{CustomTool, Effect, ToolProgress};
    let directory = tempfile::tempdir().unwrap();
    let config = Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("registered-progress").unwrap(),
        generation: 1,
    };
    let sdk = Sdk::persistent(directory.path(), config.clone()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let (seen, received) = mpsc::channel();
    let received = Mutex::new(received);
    let tool = CustomTool::with_progress(
        json!({"name":TOOL,"description":"Live echo","parameters":{"type":"object",
            "properties":{"text":{"type":"string"}},"required":["text"]}}),
        [Effect::Read],
        move |ctx, args, update| {
            assert_eq!(ctx.call_id, CALL);
            assert_eq!(args["text"], "hello");
            for n in 1..=2 {
                let mut snapshot = ToolProgress::text(format!("preview-{n}"));
                snapshot.details = json!({"step":n});
                snapshot.terminate = Some(true);
                snapshot.added_tool_names = Some(vec!["preview-tool".into()]);
                update(snapshot);
                assert_eq!(received.lock().unwrap().recv_timeout(Duration::from_secs(5)), Ok(n));
            }
            ToolResult::Success { text: "final echo".into(), terminate: false }
        },
    );
    let tools = session.with_tools(directory.path(), vec![tool]).unwrap();
    let model = Scripted::default();
    let caller = std::thread::current().id();
    let count = AtomicUsize::new(0);
    let receipt = tools.run_with_progress(
        &model, "script", prompt("progress-turn", "hello"), &|event| {
            assert_eq!(std::thread::current().id(), caller);
            assert_eq!(event.name, TOOL);
            assert_eq!(event.call_id, CALL);
            let n = count.fetch_add(1, SeqCst) + 1;
            assert_eq!(event.partial_result["content"][0]["text"], format!("preview-{n}"));
            assert_eq!(event.partial_result["details"], json!({"step":n}));
            assert_eq!(event.partial_result["terminate"], true);
            assert_eq!(event.partial_result["addedToolNames"], json!(["preview-tool"]));
            seen.send(n).unwrap();
        },
    ).unwrap();
    assert_eq!(count.load(SeqCst), 2);
    assert_eq!(tools.active_tool_names(), [TOOL]);
    let inputs = model.inputs.lock().unwrap();
    assert_eq!(inputs.len(), 2);
    let second = serde_json::to_string(&inputs[1]).unwrap();
    assert!(second.contains("final echo") && !second.contains("preview-"));
    drop(inputs);
    drop(tools);
    drop(session);
    drop(sdk);
    let sdk = Sdk::persistent(directory.path(), config).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let replay = ready(session.events(receipt.cursor)).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(replay.len(), 2);
    assert_eq!(replay[1].kind, EventKind::Settled);
    assert!(replay[1].payload.contains("final echo"));
    assert!(replay.iter().all(|event| !event.payload.contains("preview-")
        && !event.payload.contains("tool_execution_update")));
}
