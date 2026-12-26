use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "coding")]
use waing_host::resources;
use waing_host::{
    contracts::*,
    r#loop::{Response, ToolResult},
    runtime::{Driver, Inbox, Model, Tools},
};
#[derive(Default)]
struct Recorder(Mutex<Vec<Vec<Message>>>);
impl Model for Recorder {
    fn respond(&self, history: &[Message], _: &AtomicBool, emit: &mut dyn FnMut(&str)) -> Response {
        self.0.lock().unwrap().push(history.to_vec());
        emit("answer");
        Response {
            message: msg(
                json!({"role":"assistant","content":[{"type":"text","text":"answer"}],"stop_reason":"stop","usage":{"input":12,"output":3}}),
            ),
            events: vec!["start", "text_delta", "done"],
        }
    }
}
impl Tools for Recorder {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("blocked".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("unexpected effect")
    }
}
fn msg(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}
fn setup(dir: &std::path::Path, resume: bool) -> Handle {
    let o = Owner::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "local".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    };
    o.session(if resume {
        SessionSpec::Resume(key)
    } else {
        SessionSpec::Create(key)
    })
    .unwrap()
}
fn prompt(id: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: "new".into(),
            images: vec![],
        },
    }
}
#[test]
fn summary_roles_materialize_for_provider_only() {
    let d = tempfile::tempdir().unwrap();
    let h = setup(d.path(), false);
    let recorder = Recorder::default();
    let mut driver = Driver::new(&recorder, &recorder);
    driver.history = vec![
        msg(json!({"role":"compactionSummary","summary":"old facts","timestamp":1})),
        msg(json!({"role":"branchSummary","summary":"branch facts"})),
        msg(json!({"role":"bashExecution","command":"hidden","exclude_from_context":true})),
        msg(json!({"role":"custom","content":"note"})),
    ];
    driver.run(&h, 1, prompt("turn"), None).unwrap();
    let calls = recorder.0.lock().unwrap();
    let history = &calls[0];
    assert_eq!(history.len(), 4);
    assert!(history.iter().all(|m| m.role == "user"));
    assert!(
        history[0]
            .text()
            .starts_with(waing_host::compaction::PREFIX)
    );
    assert!(history[0].text().contains("old facts"));
    assert!(
        history[1]
            .text()
            .contains("<summary>\nbranch facts</summary>")
    );
    assert_eq!(history[2].text(), "note");
}
#[test]
fn streamed_cancel_stops_the_provider_before_the_next_delta() {
    struct Poll;
    impl Model for Poll {
        fn respond(
            &self,
            _: &[Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> Response {
            emit("first");
            assert!(abort.load(Ordering::SeqCst));
            emit("second");
            Response {
                message: msg(json!({"role":"assistant","content":"discard","stop_reason":"stop"})),
                events: vec!["start", "done"],
            }
        }
    }
    let d = tempfile::tempdir().unwrap();
    let h = setup(d.path(), false);
    let tools = Recorder::default();
    let mut driver = Driver::new(&Poll, &tools);
    let seen = Mutex::new(String::new());
    let receive = |s: &str| {
        seen.lock().unwrap().push_str(s);
        h.cancel(OperationId::new("one").unwrap()).unwrap();
    };
    driver.on_text = Some(&receive);
    driver.run(&h, 1, prompt("one"), None).unwrap();
    assert_eq!(*seen.lock().unwrap(), "first");
    let OperationState::Terminal { result, .. } =
        h.lookup(OperationId::new("one").unwrap()).unwrap()
    else {
        panic!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["cancelled"],
        true
    );
}
#[cfg(feature = "coding")]
#[test]
fn custom_prompt_gates_skills_and_preserves_context_order() {
    let files = vec![("AGENTS.md".into(), "rules".into())];
    let skills = [resources::SkillInfo {
        name: "a&b",
        description: "desc",
        location: "path",
        disable_model_invocation: false,
    }];
    let mut prompt = resources::Prompt {
        custom: "custom",
        append: "extra",
        date: "2026-12-18",
        cwd: r"work\tree",
        context: &files,
        skills: &skills,
        tools: Some(&[]),
        ..Default::default()
    };
    let actual = prompt.render();
    prompt.tools = Some(&["read"]);
    assert!(prompt.render().contains("<name>a&amp;b</name>"));
    assert_eq!(
        actual,
        format!(
            "custom\n\nextra{}\nCurrent date: 2026-12-18\nCurrent working directory: work/tree",
            resources::context_section(&files)
        )
    );
}

struct ToolModel;
impl Model for ToolModel {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let m = if history.last().unwrap().role == "user" {
            json!({"role":"assistant","content":[{"type":"toolCall","id":"r","name":"write","arguments":{}}],"stop_reason":"toolUse"})
        } else {
            json!({"role":"assistant","content":"wrong model","stop_reason":"stop"})
        };
        Response {
            message: msg(m),
            events: vec!["start", "done"],
        }
    }
}
#[test]
fn select_next_model_after_tool_and_before_stop() {
    let d = tempfile::tempdir().unwrap();
    let h = setup(d.path(), false);
    let next = Recorder::default();
    let mut driver = Driver::new(&ToolModel, &next);
    let order = Mutex::new(Vec::<String>::new());
    let event = |e: &waing_host::r#loop::LoopEvent| order.lock().unwrap().push(e.kind.into());
    driver.on_event = Some(&event);
    let select = |_: &[Message]| {
        order.lock().unwrap().push("select".into());
        Some(waing_host::runtime::NextTurn {
            model: Some(&next as &dyn Model),
            ..Default::default()
        })
    };
    let stop = |_: &[Message]| {
        order.lock().unwrap().push("stop".into());
        false
    };
    driver.prepare_next_turn = Some(&select);
    driver.should_stop = Some(&stop);
    driver.active_tools = Some(&[]);
    driver.run(&h, 1, prompt("switch"), None).unwrap();
    assert_eq!(next.0.lock().unwrap().len(), 1);
    let events = order.lock().unwrap();
    let i = events.iter().position(|s| s == "turn_end").unwrap();
    assert_eq!(&events[i + 1..i + 4], ["select", "stop", "turn_start"]);
    assert_eq!(
        next.0.lock().unwrap()[0].last().unwrap().text(),
        "Tool write not found"
    );
}

fn settled_trace(h: &Handle, id: &str) -> Value {
    let OperationState::Terminal { result, .. } = h.lookup(OperationId::new(id).unwrap()).unwrap()
    else {
        panic!("operation {id} did not settle");
    };
    serde_json::from_str(&result).unwrap()
}

fn trace_users(trace: &Value) -> Vec<String> {
    serde_json::from_value::<Vec<Message>>(trace["transcript"].clone())
        .unwrap()
        .iter()
        .filter(|message| message.role == "user")
        .map(Message::text)
        .collect()
}

#[test]
fn terminal_inbox_cancellation_cannot_replay_unread_text_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = Inbox::terminal();
    inbox.try_steer("reserved input".into()).unwrap();
    let recorder = Recorder::default();
    {
        let h = setup(dir.path(), false);
        let cancel_before_delivery = |event: &waing_host::r#loop::LoopEvent| {
            if event.kind == "turn_start" {
                h.cancel(OperationId::new("cancelled").unwrap()).unwrap();
            }
        };
        let mut driver = Driver::new(&recorder, &recorder);
        driver.inbox = Some(&inbox);
        driver.on_event = Some(&cancel_before_delivery);
        driver.run(&h, 1, prompt("cancelled"), None).unwrap();
        let trace = settled_trace(&h, "cancelled");
        assert_eq!(trace["cancelled"], true);
        assert_eq!(trace_users(&trace), ["new"]);
        assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
    }

    // The original inbox has never been drained or passed to this operation.
    // A reopened owner can only get the old input from its persisted state.
    let reopened = setup(dir.path(), true);
    Driver::new(&recorder, &recorder)
        .run(&reopened, 1, prompt("reopened"), None)
        .unwrap();
    assert_eq!(
        trace_users(&settled_trace(&reopened, "reopened")),
        ["new"],
        "the durable conversation must not replay an unread terminal reservation"
    );
    assert_eq!(inbox.clear(), (vec!["reserved input".to_owned()], vec![]));
}

fn check_terminal_inbox_during_pre_prompt_recovery(again: bool) {
    struct OutputCap {
        recorder: Recorder,
    }
    impl Model for OutputCap {
        fn limit_output(&self, tokens: u64) -> bool {
            assert_eq!(tokens, 100);
            true
        }
        fn respond(
            &self,
            history: &[Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> Response {
            self.recorder.respond(history, abort, emit)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let h = setup(dir.path(), false);
    let inbox = Inbox::terminal();
    inbox.try_steer("carried input".into()).unwrap();
    let tools = Recorder::default();
    let model = OutputCap {
        recorder: Recorder::default(),
    };
    let compaction = waing_host::compaction_owner::Owner::new(
        waing_host::models::Model {
            max_tokens: 8192,
            ..waing_host::models::Model::new("test", "main")
        },
        &model,
    );
    let mut driver = Driver::new(&model, &tools);
    driver.inbox = Some(&inbox);
    driver.compaction = Some(&compaction);
    driver.history = vec![msg(json!({"role":"user","content":"prior question"}))];
    if !again {
        driver.history.push(msg(
            json!({"role":"assistant","content":"prior answer","stop_reason":"stop"}),
        ));
    }
    driver.history.push(msg(json!({
        "role": "assistant",
        "content": [],
        "stop_reason": "error",
        "error_message": "max_tokens: 8192 > context_window: 2000 - input_tokens: 1900 = available_tokens: 100",
    })));
    let saw_start = AtomicBool::new(false);
    let observe = |event: &waing_host::r#loop::LoopEvent| {
        if event.kind == "agent_start" {
            assert!(
                !saw_start.swap(true, Ordering::SeqCst),
                "recovery started twice"
            );
            assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
        }
    };
    driver.on_event = Some(&observe);
    driver.run(&h, 1, prompt("recovery"), None).unwrap();
    assert_eq!(
        saw_start.load(Ordering::SeqCst),
        again,
        "recovery agent_start"
    );
    let trace = settled_trace(&h, "recovery");
    let calls = model.recorder.0.lock().unwrap();
    if again {
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].len(), 1);
        assert_eq!(calls[0][0].role, "user");
        assert_eq!(calls[0][0].text(), "prior question");
        assert!(trace_users(&trace).is_empty());
        assert_eq!(trace["transcript"][0]["role"], "assistant");
        assert_eq!(trace["transcript"].as_array().unwrap().len(), 1);
    } else {
        assert!(
            calls.is_empty(),
            "pre-prompt recovery left an answered context"
        );
        assert_eq!(trace["transcript"], json!([]));
        assert_eq!(trace["events"], json!([]));
    }
    assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
    assert_eq!(
        inbox.clear(),
        (vec!["carried input".to_owned()], vec![]),
        "early recovery must leave the terminal holding the suppressed prompt's steering"
    );
}

#[test]
fn terminal_inbox_early_recovery_keeps_the_reserved_text_drainable() {
    check_terminal_inbox_during_pre_prompt_recovery(false);
}

#[test]
fn terminal_inbox_recovery_resume_answers_only_the_prior_question() {
    check_terminal_inbox_during_pre_prompt_recovery(true);
}

#[test]
fn terminal_inbox_provider_error_leaves_late_input_unread() {
    struct Refused;
    impl Model for Refused {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            Response {
                message: msg(
                    json!({"role":"assistant","content":[],"stop_reason":"error",
                    "error_message":"fixture refused"}),
                ),
                events: vec!["start", "error"],
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let h = setup(dir.path(), false);
    let inbox = Inbox::terminal();
    let tools = Recorder::default();
    let saw_end = AtomicBool::new(false);
    let observe = |event: &waing_host::r#loop::LoopEvent| match event.kind {
        "agent_start" => inbox
            .try_steer("unread during provider error".into())
            .unwrap(),
        "agent_end" => {
            assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
            assert!(!saw_end.swap(true, Ordering::SeqCst));
        }
        _ => {}
    };
    let mut driver = Driver::new(&Refused, &tools);
    driver.inbox = Some(&inbox);
    driver.on_event = Some(&observe);
    driver.run(&h, 1, prompt("error"), None).unwrap();
    assert!(saw_end.load(Ordering::SeqCst));
    let trace = settled_trace(&h, "error");
    assert_eq!(trace_users(&trace), ["new"]);
    assert_eq!(trace["transcript"][1]["stop_reason"], "error");
    assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
    assert_eq!(
        inbox.clear(),
        (vec!["unread during provider error".to_owned()], vec![])
    );
    assert!(inbox.is_empty());
}

#[test]
fn terminal_inbox_closes_at_the_limit_before_final_observers() {
    let dir = tempfile::tempdir().unwrap();
    let h = setup(dir.path(), false);
    let inbox = Inbox::terminal();
    let recorder = Recorder::default();
    let mut driver = Driver::new(&recorder, &recorder);
    let observe = |event: &waing_host::r#loop::LoopEvent| match event.kind {
        "agent_start" => inbox.try_steer("unread at the limit".into()).unwrap(),
        "agent_end" => assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into())),
        _ => {}
    };
    driver.inbox = Some(&inbox);
    driver.limit = Some(1);
    driver.on_event = Some(&observe);
    driver.run(&h, 1, prompt("limited"), None).unwrap();
    assert_eq!(trace_users(&settled_trace(&h, "limited")), ["new"]);
    assert_eq!(inbox.clear(), (vec!["unread at the limit".into()], vec![]));
    assert!(inbox.is_empty());
}

#[test]
fn terminal_inbox_closes_and_keeps_unread_text_when_an_observer_unwinds() {
    let dir = tempfile::tempdir().unwrap();
    let h = setup(dir.path(), false);
    let inbox = Inbox::terminal();
    inbox.try_steer("reserved input".into()).unwrap();
    let recorder = Recorder::default();
    let mut driver = Driver::new(&recorder, &recorder);
    let unwind = |event: &waing_host::r#loop::LoopEvent| {
        if event.kind == "turn_start" {
            panic!("observer unwound before delivery");
        }
    };
    driver.inbox = Some(&inbox);
    driver.on_event = Some(&unwind);
    let panic = catch_unwind(AssertUnwindSafe(|| {
        driver.run(&h, 1, prompt("unwind"), None).unwrap();
    }))
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"observer unwound before delivery")
    );
    assert_eq!(inbox.try_steer("遅い".into()), Err("遅い".into()));
    assert_eq!(inbox.clear(), (vec!["reserved input".into()], vec![]));
    assert!(inbox.is_empty());
    assert_eq!(
        h.lookup(OperationId::new("unwind").unwrap()).unwrap(),
        OperationState::Uncertain
    );
}

#[test]
fn switched_model_supplies_its_own_compaction_budget_and_summary_client() {
    use std::sync::Arc;
    use waing_host::{compaction_owner, models, runtime};
    struct Selected {
        summaries: Arc<Recorder>,
        turns: Recorder,
    }
    impl Model for Selected {
        fn compaction_route(&self) -> Option<(models::Model, Arc<dyn Model + Send>)> {
            let mut model = models::Model::new("test", "small");
            model.context_window = 2000;
            Some((model, self.summaries.clone()))
        }
        fn respond(
            &self,
            history: &[Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> Response {
            self.turns.respond(history, abort, emit)
        }
    }
    let d = tempfile::tempdir().unwrap();
    let h = setup(d.path(), false);
    let original = Recorder::default();
    let selected = Selected {
        summaries: Arc::default(),
        turns: Recorder::default(),
    };
    let mut wide = models::Model::new("test", "wide");
    wide.context_window = 1_000_000;
    let owner = compaction_owner::Owner::new(wide, &original);
    let mut driver = Driver::new(&ToolModel, &original);
    driver.compaction = Some(&owner);
    driver.history = (0..40)
        .map(|i| msg(json!({"role":"user","content":format!("entry {i} ").repeat(200)})))
        .collect();
    let select = |history: &[Message]| {
        (history.last()?.role == "toolResult").then_some(runtime::NextTurn {
            model: Some(&selected as &dyn Model),
            ..Default::default()
        })
    };
    driver.prepare_next_turn = Some(&select);
    driver.active_tools = Some(&[]);
    driver.limit = Some(2);
    driver.run(&h, 1, prompt("switch-compact"), None).unwrap();
    assert_eq!(owner.status().trigger, 1700);
    assert!(original.0.lock().unwrap().is_empty());
    assert!(!selected.summaries.0.lock().unwrap().is_empty());
    assert_eq!(selected.turns.0.lock().unwrap().len(), 1);
    assert_eq!(owner.status().compressions, 1);
    assert_eq!(
        owner.ledger()[0].summary_model_requested.as_deref(),
        Some("test/small")
    );
    let previous = selected.summaries.0.lock().unwrap().len();
    driver.prepare_next_turn = None;
    let mut follow = prompt("reused-driver");
    follow.turn = Turn::Prompt {
        text: "wide ".repeat(6000),
        images: vec![],
    };
    driver.run(&h, 1, follow, None).unwrap();
    assert_eq!(owner.status().trigger, 500_000);
    assert_eq!(selected.summaries.0.lock().unwrap().len(), previous);
}

#[test]
fn switched_model_without_compaction_route_cannot_send_against_stale_capacity() {
    use waing_host::{compaction_owner, models, runtime};
    let d = tempfile::tempdir().unwrap();
    let original = Recorder::default();
    let next = Recorder::default();
    let owner = compaction_owner::Owner::new(models::Model::new("test", "initial"), &original);
    let mut driver = Driver::new(&ToolModel, &original);
    driver.compaction = Some(&owner);
    driver.active_tools = Some(&[]);
    let select = |_: &[Message]| {
        Some(runtime::NextTurn {
            model: Some(&next as &dyn Model),
            ..Default::default()
        })
    };
    driver.prepare_next_turn = Some(&select);
    driver
        .run(&setup(d.path(), false), 1, prompt("no-route"), None)
        .unwrap();
    assert!(next.0.lock().unwrap().is_empty());
    assert!(original.0.lock().unwrap().is_empty());
}

#[test]
fn effective_switch_during_preflight_never_sends_to_the_retired_model() {
    use std::sync::{Arc, OnceLock};
    use waing_host::{compaction_owner, models};
    let d = tempfile::tempdir().unwrap();
    let h = setup(d.path(), false);
    let chat = Recorder::default();
    let summary = Recorder::default();
    let active = OnceLock::<&compaction_owner::Owner<'_>>::new();
    let update = |_: &[Message]| {
        assert!(active.get().unwrap().apply_pending_model());
        vec![]
    };
    let mut small = models::Model::new("test", "initial");
    small.context_window = 2000;
    let owner = compaction_owner::Owner::new(small, &summary).with_process_context(&update);
    assert!(active.set(&owner).is_ok());
    owner.queue_model(
        models::Model::new("test", "next"),
        Arc::new(Recorder::default()),
    );
    let mut driver = Driver::new(&chat, &chat);
    driver.compaction = Some(&owner);
    driver.history = (0..40)
        .map(|i| msg(json!({"role":"user","content":format!("entry {i} ").repeat(200)})))
        .collect();
    driver.run(&h, 1, prompt("switched"), None).unwrap();
    assert!(!summary.0.lock().unwrap().is_empty());
    assert_eq!(owner.status().compressions, 0);
    assert!(chat.0.lock().unwrap().is_empty());
}
