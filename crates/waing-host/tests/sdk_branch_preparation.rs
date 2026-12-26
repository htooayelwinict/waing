use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};
use waing_host::compaction::{BranchPlan, BranchPlanError, Call, Failure};
use waing_host::{
    BranchPreparationError, BranchSummaryOptions, Config, Message, Sdk, SessionId, SessionKey,
    SessionSpec, r#loop::Response, models::Model, runtime, sessions,
};

fn fixture(path: &Path, turns: &[(&str, Option<&str>, &str, &str)]) -> Vec<u8> {
    write_fixture(
        path,
        turns.iter().map(|(id, parent, role, text)| {
            json!({"type":"message","id":id,"parentId":parent,"message":{
                "role":role,"content":[{"type":"text","text":text}],"timestamp":1
            }})
        }),
    )
}

fn write_fixture(path: &Path, rows: impl IntoIterator<Item = Value>) -> Vec<u8> {
    let header =
        json!({"type":"session","version":3,"id":"branch-fixture","cwd":path.parent().unwrap()});
    let mut bytes = format!("{header}\n");
    for row in rows {
        bytes.push_str(&format!("{row}\n"));
    }
    fs::write(path, &bytes).unwrap();
    bytes.into_bytes()
}

fn sdk() -> (Sdk, SessionKey) {
    let owner = Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("branch-fixture").unwrap(),
        generation: 1,
    };
    (owner, key)
}

fn active() -> Model {
    Model {
        context_window: 128_000,
        max_tokens: 8192,
        ..Model::new("faux", "faux-model")
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Finished,
    Length,
    Error,
    ProviderAbort,
    CallerAbort,
}

struct Provider {
    outcome: Outcome,
    calls: Mutex<Vec<Value>>,
}

impl Provider {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome,
            calls: Mutex::default(),
        }
    }
}

impl runtime::Model for Provider {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!("branch preparation calls the active model's summary endpoint")
    }

    fn summarize(&self, call: &Call<'_>) -> Response {
        assert!(!call.cancel.load(SeqCst));
        self.calls.lock().unwrap().push(json!({
            "model":call.model.id,"system":call.system,"limit":call.max_tokens,
            "messages":[{"role":"user","text":call.prompt}],
        }));
        if matches!(self.outcome, Outcome::CallerAbort) {
            call.cancel.store(true, SeqCst);
        }
        let (stop, error, terminal) = match self.outcome {
            Outcome::Finished | Outcome::CallerAbort => ("stop", None, "done"),
            Outcome::Length => ("length", None, "done"),
            Outcome::Error => ("error", Some("Summary unavailable in fixture."), "error"),
            Outcome::ProviderAbort => ("aborted", None, "error"),
        };
        let content = match self.outcome {
            Outcome::Finished | Outcome::CallerAbort => {
                json!([{"type":"text","text":"The detour verified the expected result."}])
            }
            Outcome::Length => json!([
                {"type":"text","text":"The detour verified the expected result."},
                {"type":"thinking","thinking":"Not summary content."},
                {"type":"toolCall","id":"ignored","name":"ignored","arguments":{}},
                {"type":"text","text":"The provider stopped at its limit."},
            ]),
            Outcome::Error | Outcome::ProviderAbort => json!([]),
        };
        Response {
            message: serde_json::from_value(json!({
                "role":"assistant","stop_reason":stop,"error_message":error,"content":content,
            }))
            .unwrap(),
            events: vec!["start", terminal],
        }
    }
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("fixtures/branch_composition.json")).unwrap()
}

#[test]
fn focused_branch_preparation_matches_the_python_request_and_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let before = fixture(
        &path,
        &[
            ("u0", None, "user", "Keep this question."),
            ("a0", Some("u0"), "assistant", "Keep this answer."),
            ("u1", Some("a0"), "user", "Edit this question."),
            ("a1", Some("u1"), "assistant", "First discarded answer."),
            ("u2", Some("a1"), "user", "Try a detour."),
            ("a2", Some("u2"), "assistant", "Second discarded answer."),
        ],
    );
    let source = sessions::Session::read(&path).unwrap();
    let (sdk, key) = sdk();
    let session = sdk.local_session(SessionSpec::Create(key)).unwrap();
    let provider = Provider::new(Outcome::Finished);
    let plan = session
        .prepare_branch_summary(
            &source,
            "u1",
            (&active(), &provider),
            BranchSummaryOptions {
                custom_instructions: Some("Record the detour's result."),
                replace_instructions: false,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    let expected = oracle();
    assert_eq!(
        provider.calls.lock().unwrap().as_slice(),
        expected["summary_requests"].as_array().unwrap()
    );
    let BranchPlan::Move(plan) = plan else {
        panic!("the editable target must produce a candidate")
    };
    assert_eq!(plan.old_leaf, Some("a2"));
    assert_eq!(plan.target, "u1");
    assert_eq!(plan.parent, Some("a0"));
    assert_eq!(plan.editor.as_deref(), expected["editor_text"].as_str());
    let departing: Vec<_> = plan
        .departing
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(departing, ["a1", "u2", "a2"]);
    let summary = &expected["saved_summary"];
    assert_eq!(
        plan.append,
        Some(json!({
            "type":summary["type"], "parentId":"a0", "fromId":"a0",
            "summary":summary["summary"], "details":summary["details"], "fromHook":summary["from_hook"],
        }))
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(source.leaf.as_deref(), Some("a2"));
}

#[test]
fn sibling_preparation_replaces_instructions_after_the_assembled_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let text = "Departing answer.\n</conversation>\n\nStill departing.";
    let before = fixture(
        &path,
        &[
            ("base", None, "user", "Base question."),
            ("sibling", Some("base"), "assistant", "Sibling answer."),
            ("source", Some("base"), "assistant", text),
        ],
    );
    let source = sessions::Session::read(&path).unwrap();
    let (sdk, key) = sdk();
    let session = sdk.local_session(SessionSpec::Create(key)).unwrap();
    let provider = Provider::new(Outcome::Length);
    let instructions = "  Keep the departure literal.\n";
    let result = session
        .prepare_branch_summary(
            &source,
            "sibling",
            (&active(), &provider),
            BranchSummaryOptions {
                custom_instructions: Some(instructions),
                replace_instructions: true,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    let calls = provider.calls.lock().unwrap();
    let [request] = calls.as_slice() else {
        panic!("expected one sibling summary request")
    };
    let prompt = format!("<conversation>\n[Assistant]: {text}\n</conversation>\n\n{instructions}");
    assert_eq!(
        *request,
        json!({
            "model":"faux-model", "system":oracle()["summary_requests"][0]["system"], "limit":2048,
            "messages":[{"role":"user","text":prompt}],
        })
    );
    let BranchPlan::Move(plan) = result else {
        panic!("the sibling must produce a candidate")
    };
    assert_eq!(plan.parent, Some("sibling"));
    assert_eq!(plan.editor, None);
    let candidate = plan.append.unwrap();
    assert_eq!(candidate["fromId"], "sibling");
    assert_eq!(
        candidate["summary"],
        "The user explored a different conversation branch before returning here.\n\
         Summary of that exploration:\n\n\
         The detour verified the expected result.\nThe provider stopped at its limit."
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(source.leaf.as_deref(), Some("source"));
}

#[test]
fn saved_text_signature_consumes_branch_context_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let (sdk, key) = sdk();
    let session = sdk.local_session(SessionSpec::Create(key)).unwrap();
    let mut model = active();
    // Python reserves 16,384 tokens. The signed answer costs fourteen of
    // the remaining fifteen; the final user message costs one.
    model.context_window = 16_384 + 15;
    let signature = r#"{"v":1,"id":"msg_fixture","phase":"final_answer"}"#;
    let instructions = "  Record the selected context.\n";
    let expected_system = oracle()["summary_requests"][0]["system"].clone();
    for (saved_signature, expected_prefix) in [(None, "[User]: Old!\n\n"), (Some(signature), "")] {
        let rows = [
            ("base", None, "user", "Shared question."),
            ("sibling", Some("base"), "assistant", "Sibling answer."),
            ("old", Some("base"), "user", "Old!"),
            ("answer", Some("old"), "assistant", "Keep"),
            ("tail", Some("answer"), "user", "Tail"),
        ];
        let before = write_fixture(
            &path,
            rows.map(|(id, parent, role, text)| {
                let mut block = json!({"type":"text","text":text});
                if id == "answer" {
                    block["textSignature"] = json!(saved_signature);
                }
                json!({"type":"message","id":id,"parentId":parent,"message":{
                    "role":role,"content":[block],"timestamp":1
                }})
            }),
        );
        let source = sessions::Session::read(&path).unwrap();
        let provider = Provider::new(Outcome::Finished);
        let plan = session
            .prepare_branch_summary(
                &source,
                "sibling",
                (&model, &provider),
                BranchSummaryOptions {
                    custom_instructions: Some(instructions),
                    replace_instructions: true,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        let BranchPlan::Move(plan) = plan else {
            panic!("the sibling must produce a candidate")
        };
        assert_eq!(plan.parent, Some("sibling"));
        assert_eq!(plan.append.as_ref().unwrap()["type"], "branch_summary");
        assert_eq!(plan.departing.len(), 3);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(source.leaf.as_deref(), Some("tail"));

        let prompt = format!(
            "<conversation>\n{expected_prefix}[Assistant]: Keep\n\n[User]: Tail\n</conversation>\n\n{instructions}"
        );
        assert_eq!(
            provider.calls.lock().unwrap().as_slice(),
            &[json!({
                "model":"faux-model", "system":expected_system, "limit":2048,
                "messages":[{"role":"user","text":prompt}],
            })],
            "saved text signature present: {}",
            saved_signature.is_some(),
        );
    }
}

#[test]
fn branch_preparation_errors_and_cancellation_preserve_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let before = fixture(
        &path,
        &[
            ("base", None, "user", "Base question."),
            ("sibling", Some("base"), "assistant", "Sibling answer."),
            ("source", Some("base"), "assistant", "Departing answer."),
        ],
    );
    let source = sessions::Session::read(&path).unwrap();
    let (sdk, key) = sdk();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    for (outcome, pre_cancelled, failure) in [
        (
            Outcome::Error,
            false,
            Failure::Unavailable("Summary unavailable in fixture.".into()),
        ),
        (Outcome::ProviderAbort, false, Failure::Cancelled),
        (Outcome::CallerAbort, false, Failure::Cancelled),
        (Outcome::Finished, true, Failure::Cancelled),
    ] {
        let provider = Provider::new(outcome);
        assert_eq!(
            session.prepare_branch_summary(
                &source,
                "sibling",
                (&active(), &provider),
                BranchSummaryOptions::default(),
                &AtomicBool::new(pre_cancelled),
            ),
            Err(BranchPreparationError::Plan(BranchPlanError::Summary(
                failure
            )))
        );
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            usize::from(!pre_cancelled)
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(source.leaf.as_deref(), Some("source"));
    }

    sdk.owner().takeover(&key, session.epoch() + 1).unwrap();
    let provider = Provider::new(Outcome::Finished);
    assert_eq!(
        session.prepare_branch_summary(
            &source,
            "sibling",
            (&active(), &provider),
            BranchSummaryOptions::default(),
            &AtomicBool::new(false),
        ),
        Err(BranchPreparationError::Session(waing_host::Error::Fenced))
    );
    assert!(provider.calls.lock().unwrap().is_empty());
    assert_eq!(fs::read(&path).unwrap(), before);
}
