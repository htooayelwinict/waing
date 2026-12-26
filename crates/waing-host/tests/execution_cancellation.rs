//! agent_loop.py:842-850 distinguishes an execution exception from the
//! ToolExecutionAborted raised at tool_coordinator.py's capacity boundary.
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};
use waing_host::{
    contracts::{Message, OperationId, Turn, TurnRequest},
    r#loop::{Callbacks, LoopEvent, Response, SessionState, ToolResult, run_turn},
};

#[derive(Default)]
struct Probe {
    ends: Mutex<Vec<(String, Option<&'static str>)>>,
}

impl Callbacks for Probe {
    fn respond(&self, _: &[Message]) -> Response {
        let call = |id: &str| json!({"type":"toolCall","name":"probe","id":id,"arguments":{}});
        Response {
            message: serde_json::from_value(json!({
                "role":"assistant", "stop_reason":"toolUse",
                "content":[call("failed"), call("waiting")]
            }))
            .unwrap(),
            events: vec!["start", "done"],
        }
    }

    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        assert_eq!(call["id"], "failed");
        // The error already exists when cancellation arrives. Its wording
        // deliberately coincides with the waiting call's cancellation.
        let failure = ToolResult::Error("Operation aborted".into());
        abort.store(true, SeqCst);
        failure
    }

    fn observe(&self, event: &LoopEvent) {
        if event.kind == "tool_execution_end" {
            assert_eq!(event.result.as_ref().unwrap().fields["is_error"], true);
            self.ends
                .lock()
                .unwrap()
                .push((event.call_id.clone().unwrap(), event.reason));
        }
    }
}

#[test]
fn concurrent_cancellation_does_not_relabel_a_tool_failure() {
    let probe = Probe::default();
    let mut state = SessionState::new(&probe);
    // Both calls are prepared before either runs. The first holds the
    // only slot until its failure has been delivered to the observer.
    state.max_parallel_tools = 1;
    state.limit = Some(1);
    let outcome = run_turn(
        &mut state,
        TurnRequest {
            operation: OperationId::new("execution-cancellation").unwrap(),
            turn: Turn::Prompt {
                text: "go".into(),
                images: vec![],
            },
        },
    )
    .unwrap();
    assert!(outcome.cancelled);
    let settled: Vec<_> = outcome
        .events
        .iter()
        .filter(|event| event.kind == "tool_execution_end")
        .map(|event| (event.call_id.clone().unwrap(), event.reason))
        .collect();
    assert_eq!(*probe.ends.lock().unwrap(), settled);
    assert_eq!(
        settled,
        [("failed".into(), None), ("waiting".into(), Some("aborted"))]
    );
}
