use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use waing_host::{
    contracts::{Config, Message, OperationId, OperationState, Owner, SessionId, SessionKey, SessionSpec, Turn, TurnRequest},
    r#loop::{ToolExecution, ToolOutcome, ToolResult},
    runtime::{Driver, LocalModel, Tools},
};

#[derive(Default)]
struct Fixture(AtomicUsize);

impl Tools for Fixture {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("same error".into())
    }

    fn execute_outcome(
        &self,
        _: &Value,
        _: &ToolExecution<'_>,
        _: &mut dyn FnMut(&str),
    ) -> ToolOutcome {
        let mut outcome = ToolOutcome::from(ToolResult::Error("same error".into()));
        outcome.details = Some(json!({"original": true}));
        outcome
    }

    fn after_tool_outcome(&self, _: &Value, mut outcome: ToolOutcome) -> ToolOutcome {
        assert!(outcome.is_error);
        assert_eq!(outcome.details, Some(json!({"original": true})));
        self.0.fetch_add(1, Ordering::Relaxed);
        outcome.details = Some(json!({"replacement": true}));
        outcome
    }
}

#[test]
fn driver_routes_detailed_errors_through_the_tools_finalizer() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    }).unwrap();
    let handle = owner.session(SessionSpec::Create(SessionKey {
        id: SessionId::new("test").unwrap(),
        generation: 1,
    })).unwrap();
    let fixture = Fixture::default();
    let driver = Driver::new(&LocalModel, &fixture);
    let operation = OperationId::new("outcome-hook").unwrap();
    driver.run(&handle, 1, TurnRequest {
        operation: operation.clone(),
        turn: Turn::Prompt { text: "/tool fixture {}".into(), images: vec![] },
    }, None).unwrap();
    let OperationState::Terminal { result, .. } = handle.lookup(operation).unwrap() else {
        panic!("the driver did not settle");
    };
    let record: Value = serde_json::from_str(&result).unwrap();
    let result: Message = serde_json::from_value(record["transcript"][2].clone()).unwrap();
    assert_eq!(result.role, "toolResult");
    assert_eq!(fixture.0.load(Ordering::Relaxed), 1);
    assert_eq!(result.fields["is_error"], true);
    assert_eq!(result.text(), "same error");
    assert_eq!(result.fields["details"], json!({"replacement": true}));
}
