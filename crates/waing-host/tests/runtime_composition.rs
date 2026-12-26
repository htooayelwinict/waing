use serde_json::{Value, json};
use waing_host::{context, contracts::*};
#[cfg(feature = "coding")]
use waing_host::{resources, runtime};

#[cfg(feature = "coding")]
use waing_host::r#loop::ToolResult;
#[cfg(feature = "coding")]
struct ReadOnly(waing_host::files::Files);
#[cfg(feature = "coding")]
impl runtime::Tools for ReadOnly {
    fn authorize(&self, c: &Value) -> Result<(), String> {
        if c["name"] == "read" {
            Ok(())
        } else {
            Err("denied".into())
        }
    }
    fn execute(&self, c: &Value, a: &AtomicBool) -> ToolResult {
        let out = self
            .0
            .execute(c["name"].as_str().unwrap(), c["arguments"].clone(), || {
                a.load(std::sync::atomic::Ordering::SeqCst)
            })
            .unwrap();
        ToolResult::Success {
            text: out.text,
            terminate: false,
        }
    }
}
#[cfg(feature = "coding")]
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
fn turn(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}
#[cfg(feature = "coding")]
fn trace(handle: &Handle, id: &str) -> Value {
    let OperationState::Terminal { result, .. } =
        handle.lookup(OperationId::new(id).unwrap()).unwrap()
    else {
        panic!()
    };
    serde_json::from_str(&result).unwrap()
}
#[cfg(feature = "coding")]
#[test]
fn explicit_local_tool_reads_sandbox_and_streams_real_result() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "actual content").unwrap();
    let h = handle();
    let req = turn("read", r#"/tool read {"path":"note"}"#);
    let observed = std::sync::Mutex::new(String::new());
    let tools = ReadOnly(waing_host::files::Files::new(root.path()).unwrap());
    let mut driver = runtime::Driver::new(&runtime::LocalModel, &tools);
    let stream = |s: &str| observed.lock().unwrap().push_str(s);
    driver.on_text = Some(&stream);
    driver.run(&h, 1, req, None).unwrap();
    let t = trace(&h, "read");
    assert_eq!(t["transcript"][1]["content"][0]["name"], "read");
    assert_eq!(t["result"], "actual content");
    assert_eq!(*observed.lock().unwrap(), "actual content");
}
#[test]
fn clamps_individual_negative_usage_components() {
    let msg: Message = serde_json::from_value(
        json!({"role":"assistant","usage":{"input":91,"cache_read":-1,"output":-2}}),
    )
    .unwrap();
    assert_eq!(context::measure("system", &[msg], &[]).usage, 91);
}
#[test]
fn context_orders_fractional_provider_timestamps() {
    let messages:Vec<Message>=serde_json::from_value(json!([{"role":"user","timestamp":2.8,"content":"newer"},{"role":"assistant","timestamp":2.7,"usage":{"input":91}}])).unwrap();
    assert_eq!(context::measure("", &messages, &[]).usage_index, None);
}
#[test]
fn known_values_across_typed_text_blocks_are_masked() {
    let data =
        json!([{"type":"text","text":"start synthetic-"},{"type":"text","text":"marker end"}]);
    let masked = values::redact(&data, &["synthetic-marker"]);
    assert_eq!(
        format!(
            "{}{}",
            masked[0]["text"].as_str().unwrap(),
            masked[1]["text"].as_str().unwrap()
        ),
        "start [REDACTED] end"
    );
}

use std::sync::atomic::AtomicBool;
use waing_host::{
    compaction::{Entry, Failure, Mode, Request},
    models,
};
#[cfg(feature = "coding")]
#[test]
fn packaged_defaults_cannot_shadow_user_skills() {
    use resources::{Candidate, Scope::*};
    let list = [
        Candidate::new("check", Packaged, "builtin.md"),
        Candidate::new("check", Global, "global.md"),
        Candidate::new("check", Project, "project.md"),
    ];
    assert_eq!(resources::skills(&list, false, false)[0].scope, Global);
    assert_eq!(resources::skills(&list, true, false)[0].scope, Project);
}
#[cfg(feature = "coding")]
#[test]
fn pinned_skill_rejects_replacement_link() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("SKILL.md");
    std::fs::write(&file, "original").unwrap();
    let list = [resources::Candidate::new(
        "check",
        resources::Scope::Global,
        &file,
    )];
    let entry = resources::skills(&list, false, false)[0];
    let other = root.path().join("other");
    std::fs::write(&other, "unexpected").unwrap();
    std::fs::remove_file(&file).unwrap();
    symlink(other, &file).unwrap();
    assert!(entry.invoke("").is_err());
}
fn row(id: &str, role: &str, content: Value) -> Entry {
    Entry {
        id: id.into(),
        message: serde_json::from_value(json!({"role":role,"content":content})).unwrap(),
    }
}
#[test]
fn deep_boundary_matches_visible_ids_even_when_the_result_precedes_the_call() {
    let active = models::Model::new("test", "coding");
    let mut orphan = row("1", "toolResult", json!("old"));
    orphan
        .message
        .fields
        .insert("tool_call_id".into(), json!("same"));
    let mut rows = [
        orphan,
        row(
            "2",
            "assistant",
            json!([{"type":"toolCall","name":"read","id":"same","arguments":{}}]),
        ),
        row("3", "assistant", json!("finished")),
    ];
    let r = Request {
        now: 0,
        date: "2026-12-18",
        active: &active,
        summary: None,
        mode: Mode::Deep,
        cancel: &AtomicBool::new(false),
    };
    // inspect_deep_boundary compares visible ID sets, independent of row order.
    let mut requests = 0;
    let result = r.generate(&rows, |_| {
        requests += 1;
        Err(Failure::Provider)
    });
    assert_eq!(requests, 1);
    assert_eq!(result.unwrap_err(), Failure::Provider);

    rows[0]
        .message
        .fields
        .insert("tool_call_id".into(), json!("other"));
    assert_eq!(
        r.generate(&rows, |_| panic!("unmatched call reached the summarizer"))
            .unwrap_err(),
        Failure::UnsafeBoundary
    );
}
#[test]
fn branch_checkpoint_roundtrip_keeps_the_summary() {
    let active = models::Model {
        context_window: 32000,
        ..models::Model::new("test", "coding")
    };
    let rows = [row("1", "user", json!("previous"))];
    let r = Request {
        now: 0,
        date: "2026-12-18",
        active: &active,
        summary: None,
        mode: Mode::Branch,
        cancel: &AtomicBool::new(false),
    };
    let cp = r
        .generate(&rows, |_| Ok(("stored branch".into(), Usage::default())))
        .unwrap();
    let data = serde_json::to_vec(&cp).unwrap();
    let cp: waing_host::compaction::Checkpoint = serde_json::from_slice(&data).unwrap();
    let restored = [cp.branch_entry("branch").unwrap()];
    assert_eq!(restored[0].message.role, "branchSummary");
    assert!(
        restored[0].message.fields["summary"]
            .as_str()
            .unwrap()
            .contains("stored branch")
    );
}

#[cfg(feature = "coding")]
#[test]
fn resume_seeded_history_and_replay_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("resume").unwrap(),
        generation: 1,
    };
    let h = Owner::open_persistent(root.path(), config.clone())
        .unwrap()
        .session(SessionSpec::Create(key.clone()))
        .unwrap();
    let req = TurnRequest {
        operation: OperationId::new("resume").unwrap(),
        turn: Turn::Continuation,
    };
    let seeded = vec![row("a", "user", json!("seed text")).message];
    let tools = ReadOnly(waing_host::files::Files::new(root.path()).unwrap());
    let mut driver = runtime::Driver::new(&runtime::LocalModel, &tools);
    driver.history = seeded;
    driver.run(&h, 1, req.clone(), None).unwrap();
    let saved = trace(&h, "resume");
    assert_eq!(saved["result"], "seed text");
    drop(h);
    let h = Owner::open_persistent(root.path(), config)
        .unwrap()
        .session(SessionSpec::Resume(key))
        .unwrap();
    driver.run(&h, 1, req, None).unwrap();
    assert_eq!(trace(&h, "resume"), saved);
}

#[test]
fn missing_arguments_never_reach_tool_executor() {
    use waing_host::r#loop::*;
    struct Probe(AtomicBool);
    impl Callbacks for Probe {
        fn respond(&self, _: &[Message]) -> Response {
            Response {
                message: row(
                    "t",
                    "assistant",
                    json!([{"type":"toolCall","name":"read","id":"c","arguments":null}]),
                )
                .message,
                events: vec!["start", "done"],
            }
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            ToolResult::Error("unexpected".into())
        }
    }
    let probe = Probe(AtomicBool::new(false));
    let mut state = SessionState::new(&probe);
    state.limit = Some(1);
    let output = run_turn(&mut state, turn("x", "go")).unwrap();
    assert!(!probe.0.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(output.messages.last().unwrap().fields["is_error"], true);
}
