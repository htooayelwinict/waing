//! agent_loop.py:953-961 keeps structured details alongside visible text.
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}};
use waing_host::{contracts::*, r#loop::*};

#[derive(Default)]
struct Fixture {
    details: Option<Value>,
    terminate: bool,
    replacement: Mutex<Option<Value>>,
    observed: Mutex<Vec<Message>>,
    requests: Mutex<Vec<Vec<Message>>>,
}

impl Callbacks for Fixture {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        let text = "visible".to_owned();
        let terminate = self.terminate;
        match &self.details {
            Some(details) => ToolResult::Detailed {
                text,
                details: details.clone(),
                terminate,
            },
            None => ToolResult::Success { text, terminate },
        }
    }

    fn after_tool_call(&self, _: &Value, result: ToolResult) -> ToolResult {
        if let Some(details) = self.replacement.lock().unwrap().take() {
            return ToolResult::Detailed {
                text: "visible".into(),
                details,
                terminate: self.terminate,
            };
        }
        result
    }

    fn observe(&self, event: &LoopEvent) {
        let message = match event.kind {
            "tool_execution_end" => event.result.as_ref(),
            "message_end" => event.message.as_ref().filter(|m| m.role == "toolResult"),
            _ => None,
        };
        if let Some(m) = message {
            self.observed.lock().unwrap().push(m.clone());
        }
    }

    fn respond(&self, history: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        requests.push(history.to_vec());
        let block = if requests.len() == 1 {
            json!({"type":"toolCall","id":"c","name":"fixture","arguments":{}})
        } else {
            json!({"type":"text","text":"done"})
        };
        Response {
            message: serde_json::from_value(json!({"role":"assistant","content":[block]})).unwrap(),
            events: vec!["start", "done"],
        }
    }
}

fn run(state: &mut SessionState<'_>) -> TurnOutcome {
    run_turn(
        state,
        TurnRequest {
            operation: OperationId::new("details").unwrap(),
            turn: Turn::Prompt {
                text: "go".into(),
                images: vec![],
            },
        },
    )
    .unwrap()
}

struct RichErrorIdentity(Fixture);

impl Callbacks for RichErrorIdentity {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("expected the rich execution path");
    }

    fn execute_outcome(&self, _: &Value, _: &ToolExecution<'_>, _: &mut dyn FnMut(&str)) -> ToolOutcome {
        ToolOutcome {
            content: ToolContent::Blocks(vec![
                json!({"type":"text","text":"same text"}),
                json!({"type":"image","mime_type":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"}),
            ]),
            details: Some(json!({"retained":true})),
            is_error: true,
            terminate: true,
        }
    }

    fn respond(&self, history: &[Message]) -> Response {
        self.0.respond(history)
    }
}

#[test]
fn default_finalizer_preserves_rich_error_identity() {
    let fixture = RichErrorIdentity(Fixture::default());
    let mut state = SessionState::new(&fixture);
    let out = run(&mut state);
    let result = &out.messages[2];
    assert_eq!(result.fields["is_error"], true);
    assert_eq!(result.fields["details"], json!({"retained":true}));
    assert_eq!(result.fields["content"][0], json!({"type":"text","text":"same text"}));
    assert_eq!(
        result.fields["content"][1],
        json!({"type":"image","mime_type":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"}),
        "a no-op finalizer must preserve structured error content"
    );
    assert_eq!(fixture.0.requests.lock().unwrap().len(), 1);
}

#[derive(Clone, Copy)]
enum ErrorOwnership {
    Discard,
    KeepInHook,
    ReplaceInHook,
    DropInHook,
    ClearField,
    SetEmpty,
    EditTextAndStatus,
}

struct ErrorFixture {
    fixture: Fixture,
    case: ErrorOwnership,
    hook_details: Mutex<Option<Value>>,
}

impl Callbacks for ErrorFixture {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("same error".into())
    }

    fn execute_outcome(&self, _: &Value, _: &ToolExecution<'_>, _: &mut dyn FnMut(&str)) -> ToolOutcome {
        let mut detailed = ToolOutcome::from(ToolResult::Error("same error".into()));
        detailed.details = Some(json!({"original": true}));
        match self.case {
            ErrorOwnership::Discard => {
                drop(detailed);
                ToolResult::Error("same error".into()).into()
            }
            _ => detailed,
        }
    }

    fn after_tool_outcome(&self, _: &Value, mut outcome: ToolOutcome) -> ToolOutcome {
        assert!(outcome.is_error);
        *self.hook_details.lock().unwrap() = outcome.details.clone();
        match self.case {
            ErrorOwnership::Discard | ErrorOwnership::KeepInHook => {}
            ErrorOwnership::ReplaceInHook => outcome.details = Some(json!({"replacement": true})),
            ErrorOwnership::DropInHook => return ToolResult::Error("same error".into()).into(),
            ErrorOwnership::ClearField => outcome.details = None,
            ErrorOwnership::SetEmpty => outcome.details = Some(json!({})),
            ErrorOwnership::EditTextAndStatus => {
                outcome.content = ToolContent::Text("from hook".into());
                outcome.is_error = false;
            }
        }
        outcome
    }

    fn observe(&self, event: &LoopEvent) {
        self.fixture.observe(event);
    }

    fn respond(&self, history: &[Message]) -> Response {
        self.fixture.respond(history)
    }
}

fn verify_error_ownership(case: ErrorOwnership, expected: Option<Value>) {
    for sequential in [false, true] {
        let fixture = ErrorFixture { fixture: Fixture::default(), case, hook_details: Mutex::default() };
        let mut state = SessionState::new(&fixture);
        state.sequential = sequential;
        let out = run(&mut state);
        let result = &out.messages[2];
        let edited = matches!(case, ErrorOwnership::EditTextAndStatus);
        assert_eq!(result.fields["is_error"], !edited);
        assert_eq!(result.text(), if edited { "from hook" } else { "same error" });
        assert_eq!(result.fields.get("details"), expected.as_ref(), "sequential={sequential}");
        if !matches!(case, ErrorOwnership::Discard) {
            assert_eq!(*fixture.hook_details.lock().unwrap(), Some(json!({"original": true})));
        }
        assert_eq!(*fixture.fixture.observed.lock().unwrap(), [result.clone(), result.clone()]);
        assert_eq!(&state.history[2], result);
        assert!(!fixture.fixture.requests.lock().unwrap()[1][2].fields.contains_key("details"));
    }
}

#[test]
fn error_outcome_discards_unreturned_same_text_metadata() {
    verify_error_ownership(ErrorOwnership::Discard, None);
}

#[test]
fn error_outcome_hook_can_replace_metadata() {
    verify_error_ownership(ErrorOwnership::ReplaceInHook, Some(json!({"replacement": true})));
}

#[test]
fn error_outcome_hook_can_drop_metadata() {
    verify_error_ownership(ErrorOwnership::DropInHook, None);
}

#[test]
fn error_outcome_hook_no_override_retains_metadata() {
    verify_error_ownership(ErrorOwnership::KeepInHook, Some(json!({"original": true})));
}

#[test]
fn error_outcome_hook_text_and_status_edits_retain_metadata() {
    verify_error_ownership(ErrorOwnership::EditTextAndStatus, Some(json!({"original": true})));
}

#[test]
fn error_outcome_hook_can_set_empty_or_clear_only_metadata() {
    verify_error_ownership(ErrorOwnership::SetEmpty, Some(json!({})));
    verify_error_ownership(ErrorOwnership::ClearField, None);
}

struct LegacyErrorHook {
    fixture: Fixture,
    detailed: bool,
    hook_calls: AtomicUsize,
}

impl Callbacks for LegacyErrorHook {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("from tool".into())
    }

    fn execute_outcome(&self, call: &Value, execution: &ToolExecution<'_>, _: &mut dyn FnMut(&str)) -> ToolOutcome {
        if self.detailed {
            let mut outcome = ToolOutcome::from(ToolResult::Error("from tool".into()));
            outcome.details = Some(json!({"marker": true}));
            outcome
        } else {
            self.execute(call, execution.signal).into()
        }
    }

    fn after_tool_call(&self, _: &Value, result: ToolResult) -> ToolResult {
        let ToolResult::Error(text) = result else {
            panic!("the legacy hook must receive an error");
        };
        assert_eq!(text, "from tool");
        self.hook_calls.fetch_add(1, Ordering::Relaxed);
        ToolResult::Error("from hook".into())
    }

    fn respond(&self, history: &[Message]) -> Response {
        self.fixture.respond(history)
    }
}

fn check_legacy_error_hook(detailed: bool, sequential: bool) {
    let fixture = LegacyErrorHook {
        fixture: Fixture::default(),
        detailed,
        hook_calls: AtomicUsize::new(0),
    };
    let mut state = SessionState::new(&fixture);
    state.sequential = sequential;
    let out = run(&mut state);
    let result = &out.messages[2];
    assert_eq!(fixture.hook_calls.load(Ordering::Relaxed), 1);
    assert_eq!(result.fields["is_error"], true);
    assert_eq!(result.text(), "from hook");
    assert_eq!(result.fields.get("details").cloned(), detailed.then(|| json!({"marker": true})));
}

#[test]
fn legacy_hook_remains_reachable_for_ordinary_errors() {
    for sequential in [false, true] {
        check_legacy_error_hook(false, sequential);
    }
}

#[test]
fn legacy_hook_runs_on_detailed_error_in_serial_mode() {
    check_legacy_error_hook(true, true);
}

#[test]
fn legacy_hook_runs_on_detailed_error_in_parallel_mode() {
    check_legacy_error_hook(true, false);
}

#[test]
fn details_survive_both_ends_and_history_without_changing_the_text_or_stop() {
    for details in [
        None,
        Some(json!({})),
        Some(json!({"action":"stop","alreadyAbsent":false,"nested":[{"lines":5}]})),
    ] {
        for terminate in [false, true] {
            let fixture = Fixture {
                details: details.clone(),
                terminate,
                ..Default::default()
            };
            let mut state = SessionState::new(&fixture);
            let out = run(&mut state);
            let result = &out.messages[2];
            assert_eq!(result.fields.get("details"), fixture.details.as_ref());
            assert_eq!(
                result.fields["content"],
                json!([{"type":"text","text":"visible"}])
            );
            assert_eq!(state.history[2], *result);
            assert_eq!(
                *fixture.observed.lock().unwrap(),
                [result.clone(), result.clone()]
            );
            assert_eq!(
                out.events
                    .iter()
                    .find(|e| e.kind == "tool_execution_end")
                    .unwrap()
                    .terminate,
                terminate
            );
            let calls = fixture.requests.lock().unwrap();
            assert_eq!(calls.len(), if terminate { 1 } else { 2 });
            if !terminate {
                assert!(!calls[1][2].fields.contains_key("details"));
                assert_eq!(calls[1][2].fields["content"], result.fields["content"]);
            }
        }
    }
}

#[test]
fn resumed_tool_details_stay_local() {
    let fixture = Fixture::default();
    let mut state = SessionState::new(&fixture);
    state.history.push(
        serde_json::from_value(
            json!({"role":"toolResult","details":{"internal":true},"content":[]}),
        )
        .unwrap(),
    );
    run(&mut state);
    assert_eq!(state.history[0].fields["details"]["internal"], true);
    assert!(
        !fixture.requests.lock().unwrap()[0][0]
            .fields
            .contains_key("details")
    );
}

fn nested(depth: usize) -> Value {
    (0..depth).fold(json!(42), |v, _| Value::Array(vec![v]))
}

// Settle, release all owners, replay through a fresh journal handle, and
// submit the identical request. No second call or tool event is allowed.
fn durable(details: Value, keep: bool, hook: bool) {
    let dir = tempfile::tempdir().unwrap();
    let open = |spec| {
        Owner::open_persistent(
            dir.path(),
            Config {
                version: (1, 0),
                principal: "fixture".into(),
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap()
        .session_with_epoch(spec)
        .unwrap()
    };
    let key = SessionKey {
        id: SessionId::new("metadata").unwrap(),
        generation: 1,
    };
    let request = TurnRequest {
        operation: OperationId::new("one").unwrap(),
        turn: Turn::Prompt {
            text: "go".into(),
            images: vec![],
        },
    };
    let expected = if keep { details.clone() } else { Value::Null };
    let fixture = Fixture {
        details: (!hook).then(|| details.clone()),
        replacement: Mutex::new(hook.then_some(details)),
        terminate: true,
        ..Default::default()
    };
    let execute = |spec| {
        let (h, epoch) = open(spec);
        let mut state = SessionState::new(&fixture);
        state.sequential = hook;
        waing_host::runtime::execute_with_state(&h, epoch, request.clone(), None, &mut state)
            .unwrap();
        let OperationState::Terminal { result, .. } = h.lookup(request.operation.clone()).unwrap()
        else {
            panic!("not settled")
        };
        let last = h.events(Cursor(0)).unwrap().last().unwrap().unwrap();
        assert_eq!(last.kind, EventKind::Settled);
        if !last.result_in_lookup {
            assert_eq!(last.payload, result);
        }
        let trace: Value = serde_json::from_str(&result).unwrap();
        let m: Message = serde_json::from_value(trace["transcript"][2].clone()).unwrap();
        assert_eq!(m, state.history[2]);
        assert_eq!(m.text(), "visible");
        assert_eq!(trace["transcript"].as_array().unwrap().len(), 3);
        (m, last.result_in_lookup)
    };
    let (live, large) = execute(SessionSpec::Create(key.clone()));
    let (replayed, _) = execute(SessionSpec::Resume(key));
    assert_eq!(live, replayed);
    assert_eq!(
        *fixture.observed.lock().unwrap(),
        [live.clone(), live.clone()]
    );
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert!(
        live.fields.get("details") == Some(&expected),
        "unexpected metadata, lookup fallback: {large}"
    );
}

#[test]
fn checkpoint_depth_and_hook_replacements() {
    durable(nested(128), false, false);
    durable(nested(64), true, true);
    durable(nested(65), false, true);
}

#[test]
fn metadata_budget_counts_encoded_bytes_including_escapes() {
    let limit = 1 << 20;
    durable(Value::String("\n".repeat(limit / 2 - 1)), true, false);
    durable(Value::String("\n".repeat(limit / 2 - 1) + "x"), false, true);
}
