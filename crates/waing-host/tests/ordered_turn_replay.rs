use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{Mutex, atomic::AtomicBool},
    task::{Context, Poll, Waker},
};
use waing_host::{
    Config, Cursor, EventKind, Message, OperationId, OperationState, Sdk, SessionId, SessionKey,
    SessionSpec, Turn, TurnRequest,
    r#loop::{Response, StreamEvent, ToolResult},
    runtime::{Call, Driver, Model, Tools},
};

fn ready<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("offline SDK call blocked"),
    }
}

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn assistant(text: &str) -> Message {
    message(json!({
        "role": "assistant",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "stop",
    }))
}

#[derive(Default)]
struct FauxText {
    inputs: Mutex<Vec<Vec<Message>>>,
}

impl Model for FauxText {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        panic!("the observed turn must consume the stream")
    }

    fn stream(&self, call: Call<'_>) -> Response {
        self.inputs.lock().unwrap().push(call.history.to_vec());

        // The successful "ok" stream in waing/ai/providers/faux.py.
        let blank = assistant("");
        let answer = assistant("ok");
        for (kind, fields, partial) in [
            ("start", None, &blank),
            ("text_start", Some(json!({"content_index": 0})), &blank),
            (
                "text_delta",
                Some(json!({"content_index": 0, "delta": "ok"})),
                &answer,
            ),
            (
                "text_end",
                Some(json!({"content_index": 0, "content": "ok"})),
                &answer,
            ),
        ] {
            (call.event)(StreamEvent {
                kind,
                fields,
                partial: Some(partial),
            });
        }
        Response {
            message: answer,
            events: vec!["done"],
        }
    }
}

struct NoTools;

impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        panic!("the text fixture does not call tools")
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("the text fixture does not call tools")
    }
}

fn prompt(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}

#[test]
fn successful_turn_replays_python_event_order_and_restores_history() {
    // tests/test_agent_loop_compatibility.py::
    // test_successful_text_turn_matches_waing_243_event_contract
    let python_order = [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_update",
        "message_update",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
    ];
    let user = message(json!({"role": "user", "content": "hello"}));
    let answer = assistant("ok");
    let transcript = [user.clone(), answer.clone()];

    let directory = tempfile::tempdir().unwrap();
    let config = || Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("ordered-replay").unwrap(),
        generation: 1,
    };
    let sdk = Sdk::persistent(directory.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    let model = FauxText::default();
    let request = prompt("first", "hello");
    let operation = request.operation.clone();
    let observed = Mutex::new(Vec::new());
    let mut started = None;
    let receipt = session
        .run_observed(
            &Driver::new(&model, &NoTools),
            request,
            &mut |receipt| started = Some(receipt.clone()),
            &|event| {
                if event.kind == "agent_end" {
                    assert_eq!(
                        ready(session.lookup(operation.clone())).unwrap(),
                        OperationState::Running,
                        "the final live event precedes settlement"
                    );
                }
                observed.lock().unwrap().push((
                    event.kind,
                    event.message.clone(),
                    event.update.clone(),
                    event.messages.clone(),
                ));
            },
        )
        .unwrap();
    assert_eq!(started.as_ref(), Some(&receipt));
    assert_eq!(receipt.operation, operation);
    assert_eq!(receipt.cursor, Cursor(1));

    let observed = observed.into_inner().unwrap();
    let kinds: Vec<_> = observed.iter().map(|(kind, ..)| *kind).collect();
    assert_eq!(kinds, python_order);
    let updates: Vec<_> = observed
        .iter()
        .filter_map(|(_, message, update, _)| {
            let update = update.as_ref()?;
            Some(json!([update, message.as_ref().unwrap().text()]))
        })
        .collect();
    assert_eq!(
        updates,
        [
            json!([{"type": "text_start", "content_index": 0}, ""]),
            json!([{"type": "text_delta", "content_index": 0, "delta": "ok"}, "ok"]),
            json!([{"type": "text_end", "content_index": 0, "content": "ok"}, "ok"]),
        ]
    );
    assert_eq!(observed[8].1.as_ref(), Some(&answer));
    assert_eq!(observed[9].1.as_ref(), Some(&answer));
    assert_eq!(observed[10].3, transcript);

    let events: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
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
    let terminal = &events[2];
    assert!(!terminal.result_in_lookup);
    let trace: Value = serde_json::from_str(&terminal.payload).unwrap();
    assert_eq!(trace["events"], json!(python_order));
    assert_eq!(trace["result"], "ok");
    assert_eq!(trace["transcript"], json!(transcript));
    let settled = OperationState::Terminal {
        result: terminal.payload.clone(),
        cursor: terminal.cursor,
    };
    assert_eq!(ready(session.lookup(operation.clone())).unwrap(), settled);

    drop(session);
    drop(sdk);

    let sdk = Sdk::persistent(directory.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let replay: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(replay, events);
    assert_eq!(ready(session.lookup(operation)).unwrap(), settled);

    // A fresh driver has no history of its own. The reopened SDK must supply it.
    let resumed_model = FauxText::default();
    session
        .run(
            &Driver::new(&resumed_model, &NoTools),
            prompt("second", "next"),
        )
        .unwrap();
    assert_eq!(model.inputs.into_inner().unwrap(), [vec![user.clone()]]);
    let next = message(json!({"role": "user", "content": "next"}));
    assert_eq!(
        resumed_model.inputs.into_inner().unwrap(),
        [vec![user, answer, next]]
    );
}
