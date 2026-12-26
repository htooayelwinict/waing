use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    automation::{NativeSession, SessionState, run_rpc},
    contracts::{
        Config, Message, OperationId, OperationState, Owner, SessionId, SessionKey, SessionSpec,
    },
    r#loop::{LoopEvent, Response, ToolResult},
    runtime::{Driver, Model, Tools},
};

#[derive(Default)]
struct RetryOnce(AtomicUsize);

impl Model for RetryOnce {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let (message, terminal) = match self.0.fetch_add(1, SeqCst) {
            0 => (
                json!({"role":"assistant","content":[],"stop_reason":"error",
                    "error_message":"503 service unavailable"}),
                "error",
            ),
            1 => (
                json!({"role":"assistant","content":[{"type":"text","text":"accepted"}],
                    "stop_reason":"stop"}),
                "done",
            ),
            _ => panic!("the fixture allows one retry"),
        };
        Response {
            message: serde_json::from_value(message).unwrap(),
            events: vec!["start", terminal],
        }
    }
}

impl Tools for RetryOnce {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        panic!("the fixture never calls a tool")
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("the fixture never calls a tool")
    }
}

#[test]
fn replayed_retry_end_reports_cancellation_before_settlement() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("retry-replay").unwrap(),
            generation: 1,
        }))
        .unwrap();

    let operation = Mutex::new(None::<OperationId>);
    let cancel_at_successful_turn_end = |event: &LoopEvent| {
        if event.kind == "turn_end"
            && event
                .message
                .as_ref()
                .is_some_and(|message| message.fields["stop_reason"] == "stop")
        {
            // Cancel the admitted operation at the same boundary as the Python RPC abort.
            let id = operation.lock().unwrap().clone().unwrap();
            handle.cancel(id).unwrap();
        }
    };

    let fixture = RetryOnce::default();
    let mut driver = Driver::new(&fixture, &fixture);
    driver.max_retries = 1;
    driver.retry_delay_ms = 0;
    driver.on_event = Some(&cancel_at_successful_turn_end);
    let app = NativeSession::notifying(
        SessionState {
            session_id: "retry-replay".into(),
            cwd: "/fixture".into(),
            provider: "local".into(),
            model: "fixture".into(),
            thinking: "off".into(),
            count: 0,
        },
        &handle,
        |request, started| {
            driver.run_notifying(&handle, epoch, request, None, |receipt| {
                *operation.lock().unwrap() = Some(receipt.operation.clone());
                started(receipt);
            })
        },
    )
    .with_retries(driver.max_retries, driver.retry_delay_ms);

    let input = br#"{"id":1,"method":"prompt","params":{"text":"retry once"}}"#;
    let mut output = Vec::new();
    assert_eq!(run_rpc(&app, &input[..], &mut output).unwrap(), 0);
    assert_eq!(fixture.0.load(SeqCst), 2);

    let id = operation.lock().unwrap().clone().unwrap();
    let OperationState::Terminal { result, .. } = handle.lookup(id).unwrap() else {
        panic!("the cancelled retry did not settle")
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(trace["cancelled"], true);
    assert_eq!(trace["transcript"][2]["stop_reason"], "stop");

    let output = String::from_utf8(output).unwrap();
    let frames: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let expected = [
        json!({"id":1,"event":{"type":"auto_retry_end","success":false,"attempt":1,
            "finalError":"Retry cancelled"}}),
        json!({"id":1,"event":{"type":"agent_settled"}}),
        json!({"id":1,"result":{"stopReason":"stop","text":"accepted"}}),
    ];
    assert!(frames.ends_with(&expected), "RPC frames were {frames:#?}");
}
