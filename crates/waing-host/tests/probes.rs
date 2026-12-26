use serde_json::{Value, json};
#[cfg(feature = "coding")]
use std::sync::atomic::AtomicUsize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::SeqCst},
};
#[cfg(feature = "coding")]
use waing_host::automation as a;
use waing_host::{
    compaction as c, contracts::*, r#loop as l, models::Model, runtime::Offline,
};
const MARK: &str = "SYNTHETICMARKER";
#[cfg(feature = "coding")]
#[derive(Default)]
struct App {
    parts: Vec<String>,
    wait_for_abort: bool,
    effects: AtomicUsize,
}
#[cfg(feature = "coding")]
impl a::Session for App {
    fn bind(&self, _: &str, _: bool) {}
    fn dispose(&self) {}
    fn state(&self) -> a::Reply<a::SessionState> {
        Ok(a::SessionState {
            session_id: "fixture".into(),
            cwd: ".".into(),
            provider: "test".into(),
            model: "test".into(),
            thinking: "".into(),
            count: 0,
        })
    }
    fn history(&self) -> Vec<Value> {
        vec![]
    }
    fn turn(
        &self,
        _: a::Turn,
        cancel: &a::Cancellation,
        event: &mut dyn FnMut(Value),
    ) -> a::Reply<Vec<Value>> {
        if self.wait_for_abort {
            assert!(cancel.wait(std::time::Duration::from_secs(3)));
        }
        if self.parts.is_empty() && !cancel.cancelled() {
            self.effects.fetch_add(1, SeqCst);
        }
        if self.parts.len() > 1 {
            for part in &self.parts {
                event(json!({"type":"message_update","delta":part}));
            }
        }
        let content: Vec<_> = self
            .parts
            .iter()
            .map(|s| json!({"type":"text","text":s}))
            .collect();
        let m = json!({"role":"assistant","content":content,"stop_reason":"stop"});
        event(json!({"type":"message_end","message":m}));
        Ok(vec![m])
    }
    fn set_model(&self, _: &str, _: &str) -> a::Reply<bool> {
        unreachable!()
    }
    fn set_thinking(&self, _: &str) -> a::Reply<String> {
        unreachable!()
    }
    fn compact(&self, _: Option<&str>, _: bool) -> a::Reply<Value> {
        unreachable!()
    }
}
#[cfg(feature = "coding")]
const PROMPT: &str = "{\"id\":1,\"method\":\"prompt\",\"params\":{\"text\":\"test\"}}\n";
#[cfg(feature = "coding")]
fn frames(bytes: Vec<u8>) -> Vec<Value> {
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}
#[cfg(feature = "coding")]
fn exposures(parts: &[&str]) -> [bool; 6] {
    let a = App {
        parts: parts.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let (mut p, mut j, mut r) = (vec![], vec![], vec![]);
    a::run_print(&a, "", &[], &mut p).unwrap();
    a::run_json(&a, "", &[], &mut j).unwrap();
    a::run_rpc(&a, PROMPT.as_bytes(), &mut r).unwrap();
    let (j, r) = (frames(j), frames(r));
    let r: Vec<_> = r
        .into_iter()
        .filter(|v| v["event"]["type"] != "message_update")
        .collect();
    assert_eq!((j.len(), r.len()), (3, 2));
    [
        String::from_utf8(p).unwrap().contains(MARK),
        j[1]["message"].to_string().contains(MARK),
        j[2]["message"].to_string().contains(MARK),
        j[2]["text"].to_string().contains(MARK),
        r[0]["event"].to_string().contains(MARK),
        r[1]["result"]["text"].to_string().contains(MARK),
    ]
}
/// WP-R1: what a model says leaves as it was said, on every output, as the
/// Python reference prints and saves it (`session_store.py:921-940`). Text
/// that must not be shown is masked where it enters: provider error text in
/// the provider transport (`provider_errors.py:40-61`).
#[cfg(feature = "coding")]
#[test]
fn what_a_model_says_reaches_every_output_as_said() {
    for parts in [
        &["Authorization: Bearer SYNTHETICMARKER"][..],
        &["password=SYNTHETICMARKER"],
        &["password=", MARK],
    ] {
        assert_eq!(exposures(parts), [true; 6], "{parts:?}");
    }
}
#[test]
fn branch() {
    let m=serde_json::from_value(json!({"role":"assistant","content":[{"type":"toolCall","id":"a","name":"read","arguments":{"path":"password=SYNTHETICMARKER"}},{"type":"toolCall","id":"b","name":"write","arguments":{"file_path":"token=SYNTHETICMARKER"}}]})).unwrap();
    let model = Model {
        context_window: 64000,
        ..Model::new("fixture", "model")
    };
    let cp = c::Request {
        active: &model,
        summary: None,
        mode: c::Mode::Branch,
        now: 0,
        date: "",
        cancel: &AtomicBool::new(false),
    }
    .generate(
        &[c::Entry {
            id: "1".into(),
            message: m,
        }],
        |_| Ok(("clean".into(), Usage::default())),
    )
    .unwrap();
    assert!(!cp.summary.contains(MARK) && !cp.summary.contains("-files>"));
    let serialized = serde_json::to_value(&cp).unwrap();
    assert_eq!(
        ["readFiles", "modifiedFiles"].map(|k| serialized["details"][k].to_string().contains(MARK)),
        [false; 2]
    );
}
fn request() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("op").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    }
}
#[test]
fn admitted() {
    let dir = tempfile::tempdir().unwrap();
    let owner = || {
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
    };
    let key = SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    };
    let h = owner().session(SessionSpec::Create(key.clone())).unwrap();
    let admission = h.submit(request()).unwrap();
    let id = admission.operation.clone();
    let receipt = h.cancel(id.clone()).unwrap();
    drop(h);
    let d = Offline::default();
    for i in 0..2 {
        let h = owner().session(SessionSpec::Resume(key.clone())).unwrap();
        assert_eq!(h.cancel(id.clone()).unwrap(), receipt);
        assert_eq!(d.run(&h, 1, request(), None), Ok(admission.clone()));
        assert_eq!(d.calls(), 0);
        let events = h
            .events(Cursor(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            events.iter().map(|e| e.kind.clone()).collect::<Vec<_>>(),
            [
                EventKind::Accepted,
                EventKind::CancelRequested,
                EventKind::Settled
            ]
        );
        assert_eq!(events[1].cursor, receipt.cursor);
        let result: Value = serde_json::from_str(&events[2].payload).unwrap();
        assert_eq!(result["cancelled"], true);
        assert_eq!(result["transcript"], json!([]));
        if i == 1 {
            h.close().unwrap();
        }
    }
}
#[cfg(feature = "coding")]
#[test]
fn rpc_start() {
    let input = format!("{PROMPT}{}\n", r#"{"id":2,"method":"abort"}"#);
    let a = App {
        wait_for_abort: true,
        ..Default::default()
    };
    let mut bytes = vec![];
    a::run_rpc(&a, input.as_bytes(), &mut bytes).unwrap();
    let f = frames(bytes);
    assert!(
        f.iter()
            .any(|v| v["id"] == 2 && v["result"]["aborted"] == true)
    );
    assert!(
        f.iter()
            .any(|v| v["id"] == 1 && v["result"]["stopReason"] == "aborted")
    );
    assert_eq!(a.effects.load(SeqCst), 0);
}
struct Observer(&'static str, Arc<AtomicBool>);
impl l::Callbacks for Observer {
    fn observe(&self, e: &l::LoopEvent) {
        if e.kind == self.0 {
            self.1.store(true, SeqCst)
        }
    }
    fn respond(&self, _: &[Message]) -> l::Response {
        panic!("unexpected model call")
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> l::ToolResult {
        unreachable!()
    }
}
#[test]
fn startup() {
    let states = ["agent_start", "turn_start", "message_start", "message_end"].map(|phase| {
        let o = Observer(phase, Default::default());
        let mut s = l::SessionState::new(&o);
        s.abort = o.1.clone();
        s.steering.push_back("queued".into());
        assert!(l::run_turn(&mut s, request()).unwrap().cancelled);
        (
            s.steering.len(),
            s.history.iter().any(|m| m.text() == "queued"),
        )
    });
    assert_eq!(states, [(1, false); 4]);
}

#[cfg(feature = "coding")]
#[test]
fn unsafe_ids() {
    for raw in [
        r#"{"a":1,"\u0061":2}"#,
        "18446744073709551617",
        "1.234567890123456789",
        r#"["pass","word=","SYNTHETICMARKER"]"#,
        r#""Authorization: Basic SYNTHETICMARKER""#,
    ] {
        let a = App::default();
        let mut bytes = vec![];
        a::run_rpc(
            &a,
            format!("{{\"id\":{raw},\"method\":\"continue\"}}\n").as_bytes(),
            &mut bytes,
        )
        .unwrap();
        assert_eq!(a.effects.load(SeqCst), 0, "{raw}");
        let replies = frames(bytes);
        assert_eq!(replies.len(), 1);
        assert!(replies[0]["id"].is_null() && replies[0]["error"].is_object());
    }
}
#[cfg(feature = "coding")]
#[test]
fn machine_output_changes_no_text() {
    let said = json!({"nested":[{"text":"start pass","type":"text"},{"type":"image"},{"text":"word=SYNTHETICMARKER end","type":"text"},{"type":"thinking","text":"private"}]});
    assert_eq!(a::machine(said.clone()), said);
}
#[cfg(feature = "coding")]
#[test]
fn increments_leave_as_they_happen_in_order() {
    let a = App {
        parts: vec!["password=".into(), MARK.into()],
        ..Default::default()
    };
    let mut bytes = vec![];
    a::run_rpc(&a, PROMPT.as_bytes(), &mut bytes).unwrap();
    let replies = frames(bytes);
    let pieces: Vec<_> = replies
        .iter()
        .filter_map(|v| v["event"]["delta"].as_str())
        .collect();
    assert_eq!(pieces, ["password=", MARK]);
    // Every increment comes before the end of its message.
    let kinds: Vec<_> = replies
        .iter()
        .filter_map(|v| v["event"]["type"].as_str())
        .collect();
    assert_eq!(kinds, ["message_update", "message_update", "message_end"]);
}
#[test]
fn trace_and_restore() {
    let header = "Authorization: Basic SYNTHETICMARKER";
    let cp = c::Checkpoint {
        mode: c::Mode::Normal,
        summary: header.into(),
        details: json!({"model":header,"readFiles":["password=SYNTHETICMARKER"]}),
        first_kept_entry_id: String::new(),
        tokens_before: 1,
        usage: vec![],
    };
    let restored = cp.restore(&[]).unwrap();
    assert!(
        !serde_json::to_string(&restored[0].message)
            .unwrap()
            .contains(MARK)
    );
    assert!(!values::trace_text(header, &[]).contains(MARK));
}
#[test]
fn the_runtime_record_holds_steering_text_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Owner::open_persistent(
        dir.path(),
        Config {
            version: (1, 0),
            principal: "fixture".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let h = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let mut r = request();
    r.turn = Turn::Steering("password=SYNTHETICMARKER".into());
    let d = Offline::default();
    d.run(&h, 1, r, None).unwrap();
    let mut next = request();
    next.operation = OperationId::new("next").unwrap();
    let id = d.run(&h, 1, next, None).unwrap().operation;
    let OperationState::Terminal { result, .. } = h.lookup(id).unwrap() else {
        panic!()
    };
    assert!(result.contains("password=SYNTHETICMARKER"), "{result}");
}

#[test]
fn structured_redaction_matches_diagnostics() {
    let raw = json!({"note":"Authorization: Digest user=abc, response=SYNTHETICMARKER\nnext"});
    let projected = values::redact(&raw, &[]);
    assert_eq!(projected["note"], "Authorization: [REDACTED]\nnext");
}
#[cfg(feature = "coding")]
#[test]
fn text_split_at_any_character_arrives_whole() {
    for line in [
        "α password=SYNTHETICMARKER end",
        "α AUTHORIZATION: Digest q=42, proof=SYNTHETICMARKER\nnext",
    ] {
        for (cut, _) in line.char_indices() {
            let (left, right) = line.split_at(cut);
            let a = App {
                parts: vec![left.to_owned(), right.to_owned()],
                ..Default::default()
            };
            let mut bytes = vec![];
            a::run_rpc(&a, PROMPT.as_bytes(), &mut bytes).unwrap();
            let replies = frames(bytes);
            let text: String = replies
                .iter()
                .filter_map(|v| v["event"]["delta"].as_str())
                .collect();
            assert_eq!(text, line, "cut {cut}");
            assert_eq!(replies.last().unwrap()["result"]["text"], line);
        }
    }
}
#[cfg(feature = "coding")]
#[test]
fn a_long_answer_streams_every_increment() {
    let a = App {
        parts: vec!["x".repeat(65536), "password=".into(), MARK.into()],
        ..Default::default()
    };
    let mut bytes = vec![];
    a::run_rpc(&a, PROMPT.as_bytes(), &mut bytes).unwrap();
    let replies = frames(bytes);
    let pieces: Vec<_> = replies
        .iter()
        .filter_map(|v| v["event"]["delta"].as_str())
        .collect();
    assert_eq!(pieces.len(), 3);
    assert_eq!(pieces.concat().len(), 65536 + 9 + MARK.len());
}
#[cfg(feature = "coding")]
#[test]
fn safe_shapes_on_every_frame() {
    for id in [
        json!({"request_id":1,"requestId":[null,0.125,-1,18446744073709551615u64]}),
        json!([1, "auth"]),
        json!(false),
        json!(null),
    ] {
        let a = App::default();
        let mut bytes = vec![];
        a::run_rpc(
            &a,
            json!({"id":id,"method":"continue"}).to_string().as_bytes(),
            &mut bytes,
        )
        .unwrap();
        assert_eq!(a.effects.load(SeqCst), 1);
        assert!(frames(bytes).iter().all(|v| v["id"] == id));
    }
}
