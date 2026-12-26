//! One operation, one retry budget. Panics never hide an outcome or lock a session.
use serde_json::{Value, json};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    contracts::*,
    r#loop::{LoopEvent, Response, ToolResult},
    runtime::{Driver, Model, Tools},
};

struct Scripted<'a> {
    calls: AtomicUsize,
    reply: &'a (dyn Fn(usize, &[Message]) -> Response + Sync),
}
impl<'a> Scripted<'a> {
    fn new(reply: &'a (dyn Fn(usize, &[Message]) -> Response + Sync)) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            reply,
        }
    }
}
impl Model for Scripted<'_> {
    fn respond(&self, h: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        (self.reply)(self.calls.fetch_add(1, SeqCst), h)
    }
}
struct NoTools;
impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}
fn failed(error: &str, verdict: Option<bool>) -> Response {
    let mut message =
        json!({"role":"assistant","content":[],"stop_reason":"error","error_message":error});
    if let Some(verdict) = verdict {
        message["retryable"] = verdict.into();
    }
    Response {
        message: serde_json::from_value(message).unwrap(),
        events: vec!["start", "error"],
    }
}
fn answered(text: &str) -> Response {
    Response {
        message: serde_json::from_value(
            json!({"role":"assistant","content":text,"stop_reason":"stop"}),
        )
        .unwrap(),
        events: vec!["start", "done"],
    }
}
fn session() -> Handle {
    Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .session(SessionSpec::Create(SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    }))
    .unwrap()
}
fn prompt(id: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: id.into(),
            images: vec![],
        },
    }
}
fn result(h: &Handle, id: &str) -> Value {
    match h.lookup(OperationId::new(id).unwrap()).unwrap() {
        OperationState::Terminal { result, .. } => serde_json::from_str(&result).unwrap(),
        state => panic!("{id}: {state:?}"),
    }
}
/// Requests made for one prompt with this budget.
fn requests(model: &Scripted, budget: usize) -> (usize, Value) {
    let h = session();
    let mut driver = Driver::new(model, &NoTools);
    (driver.max_retries, driver.retry_delay_ms) = (budget, 0);
    driver.run(&h, 1, prompt("one"), None).unwrap();
    (model.calls.load(SeqCst), result(&h, "one"))
}

#[test]
fn a_refusal_may_use_the_whole_budget() {
    for budget in 0..3 {
        // The wording must not matter in either direction.
        let reply = |_, _: &[Message]| failed("refused", Some(true));
        assert_eq!(requests(&Scripted::new(&reply), budget).0, 1 + budget);
    }
}
#[test]
fn an_unknown_outcome_is_never_sent_again() {
    let reply = |_, _: &[Message]| failed("503 service unavailable, timeout", Some(false));
    assert_eq!(requests(&Scripted::new(&reply), 2).0, 1);
}
#[test]
fn a_rejected_response_cannot_authorize_a_retry() {
    // Out of order, no ending, and something after the ending.
    for events in [
        vec!["start", "start", "error"],
        vec!["start"],
        vec!["start", "error", "error"],
    ] {
        let reply = |_, _: &[Message]| Response {
            events: events.clone(),
            ..failed("refused", Some(true))
        };
        assert_eq!(requests(&Scripted::new(&reply), 2).0, 1, "{events:?}");
    }
}
#[test]
fn the_verdict_is_not_stored_or_sent() {
    let reply = |i, h: &[Message]| {
        assert!(h.iter().all(|m| !m.fields.contains_key("retryable")));
        match i {
            0 => failed("refused", Some(true)),
            _ => failed("unknown", Some(false)),
        }
    };
    let model = Scripted::new(&reply);
    let h = session();
    let mut driver = Driver::new(&model, &NoTools);
    (driver.max_retries, driver.retry_delay_ms) = (1, 0);
    driver.run(&h, 1, prompt("one"), None).unwrap();
    assert!(!result(&h, "one").to_string().contains("retryable"));
    // The next turn is sent the saved history.
    driver.run(&h, 1, prompt("two"), None).unwrap();
    assert_eq!(model.calls.load(SeqCst), 3);
}
#[test]
fn cancelling_the_wait_sends_nothing_more() {
    let reply = |_, _: &[Message]| failed("refused", Some(true));
    let model = Scripted::new(&reply);
    let h = session();
    let stop = |e: &LoopEvent| {
        if e.kind == "auto_retry_start" {
            h.cancel(OperationId::new("one").unwrap()).unwrap();
        }
    };
    let mut driver = Driver::new(&model, &NoTools);
    (driver.max_retries, driver.retry_delay_ms) = (2, 60_000);
    driver.on_event = Some(&stop);
    driver.run(&h, 1, prompt("one"), None).unwrap();
    assert_eq!(model.calls.load(SeqCst), 1);
    assert_eq!(result(&h, "one")["cancelled"], true);
}
#[test]
fn a_panic_leaves_one_uncertain_operation_and_a_usable_session() {
    let reply = |i, _: &[Message]| match i {
        0 => panic!("synthetic"),
        _ => answered("second answer"),
    };
    let model = Scripted::new(&reply);
    let h = session();
    let driver = Driver::new(&model, &NoTools);
    let one = OperationId::new("one").unwrap();
    let broken = catch_unwind(AssertUnwindSafe(|| driver.run(&h, 1, prompt("one"), None)));
    assert!(broken.is_err());
    assert_eq!(h.lookup(one.clone()), Ok(OperationState::Uncertain));
    // Asking again reports that. It never sends the request a second time.
    assert_eq!(
        driver.run(&h, 1, prompt("one"), None),
        Err(Error::Unavailable)
    );
    assert_eq!(model.calls.load(SeqCst), 1);
    let receipt = driver.run(&h, 1, prompt("two"), None).unwrap();
    assert_eq!(receipt.operation.as_str(), "two");
    assert_eq!(result(&h, "two")["result"], "second answer");
    assert_eq!(h.lookup(one), Ok(OperationState::Uncertain));
}
