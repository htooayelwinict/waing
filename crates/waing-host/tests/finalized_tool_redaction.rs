use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool};
use waing_host::{contracts::*, r#loop::*, runtime};

const SYNTHETIC: &str = "fixture-only-protected-value";
const FRAME_LIMIT: usize = 1 << 20;

#[derive(Default)]
struct Fixture {
    oversized: bool,
    model_inputs: Mutex<Vec<Vec<Message>>>,
    observed: Mutex<Vec<Message>>,
}

impl Callbacks for Fixture {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("before hook".into())
    }

    fn after_tool_outcome(&self, _: &Value, _: ToolOutcome) -> ToolOutcome {
        if self.oversized {
            let oversized = "x".repeat(FRAME_LIMIT + 1);
            let mut outcome = ToolOutcome::from(ToolResult::Error(oversized.clone()));
            outcome.details = Some(Value::String(oversized));
            return outcome;
        }
        let mut outcome = ToolOutcome::from(ToolResult::Error(format!("from hook {SYNTHETIC}")));
        outcome.details = Some(json!({"value": SYNTHETIC}));
        outcome
    }

    fn sanitize_tool_outcome(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        let ToolContent::Text(text) = &mut outcome.content else {
            panic!("fixture expects text");
        };
        if self.oversized {
            assert!(text.len() < FRAME_LIMIT);
            assert_eq!(outcome.details, Some(Value::Null));
            return outcome;
        }
        *text = text.replace(SYNTHETIC, "[redacted]");
        let details = outcome.details.as_mut().expect("fixture should have details to redact");
        assert_eq!(details["value"], SYNTHETIC);
        details["value"] = json!("[redacted]");
        outcome
    }

    fn observe(&self, event: &LoopEvent) {
        let result = match event.kind {
            "tool_execution_end" => event.result.as_ref(),
            "message_end" => event.message.as_ref().filter(|m| m.role == "toolResult"),
            _ => None,
        };
        if let Some(result) = result {
            self.observed.lock().unwrap().push(result.clone());
        }
    }

    fn respond(&self, history: &[Message]) -> Response {
        self.model_inputs.lock().unwrap().push(history.to_vec());
        let content = if history.iter().any(|m| m.role == "toolResult") {
            json!([{"type":"text","text":"done"}])
        } else {
            json!([{"type":"toolCall","name":"fixture","id":"call","arguments":{}}])
        };
        Response {
            message: serde_json::from_value(json!({"role":"assistant","content":content})).unwrap(),
            events: vec![],
        }
    }
}

#[test]
fn callback_output_is_bounded_before_redaction_and_publication() {
    let fixture = Fixture { oversized: true, ..Fixture::default() };
    let mut state = SessionState::new(&fixture);
    let outcome = run_turn(&mut state, TurnRequest {
        operation: OperationId::new("size").unwrap(),
        turn: Turn::Prompt { text: "go".into(), images: vec![] },
    }).unwrap();
    let saved = &outcome.messages[2];
    assert_eq!(saved.fields["is_error"], true);
    assert_eq!(saved.text(), "[Tool output exceeded the frame limit]");
    assert_eq!(saved.fields["details"], Value::Null);
    assert_eq!(*fixture.observed.lock().unwrap(), [saved.clone(), saved.clone()]);
}

#[test]
fn callback_output_is_redacted_before_publication() {
    let owner = Owner::open(Config {
        version: (1, 0), principal: "fixture".into(), policy_revision: 1, required: vec![],
    }).unwrap();
    let handle = owner.session(SessionSpec::Create(SessionKey {
        id: SessionId::new("redaction").unwrap(), generation: 1,
    })).unwrap();
    let request = TurnRequest {
        operation: OperationId::new("one").unwrap(),
        turn: Turn::Prompt { text: "go".into(), images: vec![] },
    };
    let fixture = Fixture::default();
    let mut state = SessionState::new(&fixture);
    runtime::execute_with_state(&handle, 1, request.clone(), None, &mut state).unwrap();
    let OperationState::Terminal { result, .. } = handle.lookup(request.operation).unwrap() else {
        panic!("the tool operation did not settle");
    };
    assert!(!result.contains(SYNTHETIC), "callback output reached the journal without redaction");
    let saved: Value = serde_json::from_str(&result).unwrap();
    let saved: Message = serde_json::from_value(saved["transcript"][2].clone()).unwrap();
    assert_eq!(saved.fields["is_error"], true);
    assert_eq!(saved.text(), "from hook [redacted]");
    assert_eq!(saved.fields["details"], json!({"value":"[redacted]"}));
    assert_eq!(&state.history[2], &saved);
    assert_eq!(*fixture.observed.lock().unwrap(), [saved.clone(), saved.clone()]);
    let inputs = fixture.model_inputs.lock().unwrap();
    let result = &inputs[1][2];
    assert_eq!(result.text(), saved.text());
    assert!(!result.fields.contains_key("details"));
}
