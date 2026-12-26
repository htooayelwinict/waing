use serde_json::json;
#[cfg(feature = "coding")]
use serde_json::Value;
use std::sync::atomic::AtomicBool;
#[cfg(feature = "coding")]
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
#[cfg(feature = "coding")]
use waing_host::automation as a;
use waing_host::{compaction as c, contracts::*, models::Model};
const MARK: &str = "SYNTHETICMARKER";
#[cfg(feature = "coding")]
#[derive(Default)]
struct App {
    parts: Vec<String>,
    scripted: Vec<Value>,
    interleave: bool,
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
        if self.parts.is_empty() && !cancel.cancelled() {
            self.effects.fetch_add(1, SeqCst);
        }
        if !self.scripted.is_empty() {
            for e in &self.scripted {
                event(e.clone());
            }
            return Ok(vec![self.scripted.last().unwrap()["message"].clone()]);
        }
        if self.parts.len() > 1 {
            for (index, part) in self.parts.iter().enumerate() {
                event(
                    json!({"type":"message_update","delta":{"type":"text_delta","text":part,"index":index,"metadata":"fixture"}}),
                );
                if self.interleave && index == 0 {
                    event(
                        json!({"type":"message_end","message":{"role":"user","content":"unrelated"}}),
                    );
                    event(
                        json!({"type":"message_update","delta":{"type":"thinking_delta","thinking":"note"}}),
                    );
                }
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
        Ok(waing_host::context::feedback(
            &[1, 2, 3],
            &[1],
            1000,
            1200,
        ))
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
fn stream(parts: Vec<String>, interleave: bool) -> Vec<Value> {
    let app = App {
        parts,
        interleave,
        ..Default::default()
    };
    let mut bytes = vec![];
    a::run_rpc(&app, PROMPT.as_bytes(), &mut bytes).unwrap();
    frames(bytes)
}
#[cfg(feature = "coding")]
fn increments(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| e["event"]["delta"]["text"].as_str())
        .collect()
}
#[cfg(feature = "coding")]
#[test]
fn aliases_rejected_before_dispatch() {
    for key in [
        "connection_string",
        "connectionString",
        "DB-CONNECTION.STRING",
        "password",
        "clientSecretValue",
    ] {
        let app = App::default();
        let mut out = vec![];
        let req = json!({"method":"prompt","id":[{"nested":{(key):MARK}}],"params":{"text":"hi"}})
            .to_string()
            + "\n";
        a::run_rpc(&app, req.as_bytes(), &mut out).unwrap();
        assert_eq!(app.effects.load(SeqCst), 0, "{key}");
        assert!(!String::from_utf8_lossy(&out).contains(MARK));
        let replies = frames(out);
        assert_eq!(replies.len(), 1);
        assert!(replies[0]["id"].is_null() && replies[0]["error"].is_object());
    }
}
#[test]
fn usage_and_restore() {
    let mut u = Usage::default();
    u.extra.insert(
        "extra".into(),
        json!([{"connection_string":MARK,"count":2}]),
    );
    u.extra.insert("cached_tokens".into(), json!(17));
    u.extra.insert("tiers".into(),json!([{"inputTokensAbove":100000},{"input_tokens_above":200000},{"inputTokensAbove":MARK}]));
    u.extra.insert(
        "input_tokens_details".into(),
        json!({"cached_tokens":12,"access_token":MARK}),
    );
    let model = Model {
        context_window: 64000,
        ..Model::new("fixture", "model")
    };
    let m = serde_json::from_value(
        json!({"role":"assistant","content":[{"type":"text","text":"hello"}]}),
    )
    .unwrap();
    let mut cp = c::Request {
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
        |_| Ok(("clean".into(), u.clone())),
    )
    .unwrap();
    assert!(!serde_json::to_string(&cp).unwrap().contains(MARK));
    assert_eq!(cp.usage[0].extra["extra"][0]["count"], 2);
    assert_eq!(cp.usage[0].extra["cached_tokens"], 17);
    assert_eq!(
        cp.usage[0].extra["input_tokens_details"]["cached_tokens"],
        12
    );
    assert_eq!(
        cp.usage[0].extra["tiers"],
        json!([{"inputTokensAbove":100000},{"input_tokens_above":200000},{"inputTokensAbove":"[REDACTED]"}])
    );
    cp.mode = c::Mode::Normal;
    cp.details = json!({"nested":{"connectionString":MARK}});
    assert!(
        !serde_json::to_string(&cp.restore(&[]).unwrap()[0].message)
            .unwrap()
            .contains(MARK)
    );
}

#[cfg(feature = "coding")]
#[test]
fn rejection_leaves_next_turn_available() {
    let app = App::default();
    let mut out = vec![];
    let id = json!({"request_id":"one","requestId":"two","total_tokens":3});
    let mut input = String::new();
    for request_id in [json!({"access_tokens":[MARK]}), id.clone()] {
        input.push_str(&(json!({"method":"continue","id":request_id}).to_string() + "\n"));
    }
    a::run_rpc(&app, input.as_bytes(), &mut out).unwrap();
    assert!(!String::from_utf8_lossy(&out).contains(MARK));
    let replies = frames(out);
    assert!(replies[0]["id"].is_null());
    assert!(replies[1..].iter().all(|f| f["id"] == id));
    assert!(replies.last().unwrap()["result"].is_object());
    assert_eq!(app.effects.load(SeqCst), 1);
}

#[cfg(feature = "coding")]
#[test]
fn typed_ids_rejected_before_registration() {
    let bad = json!([{"type":"text","text":"pass"},{"type":"text","text":"word=SYNTHETICMARKER"}]);
    for id in [
        bad.clone(),
        json!({"nested":bad}),
        json!({"total_tokens":MARK}),
        json!({"input_tokens_above":MARK}),
        json!({"inputTokensAbove":true}),
        json!({"inputTokensAbove":{"value":100000}}),
        json!({"accessTokens":100000}),
        json!({"secretInputTokensAbove":100000}),
        json!({"input_tokens_details":{"access_token":MARK}}),
        json!({"password":"[REDACTED]"}),
    ] {
        let app = App::default();
        let mut out = vec![];
        let req = json!({"method":"prompt","id":id,"params":{"text":"fixture"}}).to_string() + "\n";
        a::run_rpc(&app, req.as_bytes(), &mut out).unwrap();
        assert_eq!(app.effects.load(SeqCst), 0);
        assert!(!String::from_utf8_lossy(&out).contains(MARK));
        let replies = frames(out);
        assert_eq!(replies.len(), 1);
        assert!(replies[0]["id"].is_null() && replies[0]["error"].is_object());
    }
}
#[cfg(feature = "coding")]
#[test]
fn accounting_ids_remain_exact_after_typed_rejection() {
    let id = json!({"request_id":1,"requestId":2,"cached_tokens":7,"input_tokens_details":{"cached_tokens":3}});
    let app = App::default();
    let mut out = vec![];
    let mut input = String::new();
    for request_id in [
        json!([{"type":"text","text":"pass"},{"type":"text","text":"word=SYNTHETICMARKER"}]),
        id.clone(),
    ] {
        input.push_str(&(json!({"method":"continue","id":request_id}).to_string() + "\n"));
    }
    a::run_rpc(&app, input.as_bytes(), &mut out).unwrap();
    let replies = frames(out);
    assert_eq!(replies.len(), 3);
    assert!(replies[0]["id"].is_null() && replies[0]["error"].is_object());
    assert!(replies[1..].iter().all(|f| f["id"] == id));
    assert!(replies.last().unwrap()["result"].is_object());
    assert_eq!(app.effects.load(SeqCst), 1);
}

#[cfg(feature = "coding")]
#[test]
fn pricing_threshold_preserves_exact_ids() {
    for id in [
        json!({"inputTokensAbove":100000}),
        json!({"input_tokens_above":200000}),
        json!({"inputTokensAbove":100000,"input_tokens_above":200000}),
    ] {
        let app = App::default();
        let mut out = vec![];
        let input = json!({"method":"continue","id":id}).to_string() + "\n";
        a::run_rpc(&app, input.as_bytes(), &mut out).unwrap();
        assert_eq!(app.effects.load(SeqCst), 1);
        let replies = frames(out);
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().all(|r| r["id"] == id));
    }
}

#[cfg(feature = "coding")]
#[test]
fn rpc_tool_progress_projects_nested_fields_before_writing_one_correlated_event() {
    // rpc.py serializes _on_session_event's payload and then the outgoing frame.
    let app = App {
        scripted: vec![
            json!({"type":"tool_execution_update","tool_call_id":"call__1","tool_name":"work",
                "args":{"file__path":"path"},"partial_result":{"details":{
                    "phase__name":"start","raw_headers":{"x":"discarded"}}}}),
            json!({"type":"message_end","message":{"role":"assistant","stop_reason":"stop",
                "content":[{"type":"text","text":"done"}]}}),
        ],
        ..Default::default()
    };
    let input = br#"{"id":"turn__1","method":"continue"}"#;
    let mut bytes = vec![];
    assert_eq!(a::run_rpc(&app, &input[..], &mut bytes).unwrap(), 0);
    let frames = frames(bytes);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0], json!({"id":"turn__1","event":{"type":"tool_execution_update",
        "toolCallId":"call__1","toolName":"work","args":{"filePath":"path"},
        "partialResult":{"details":{"phaseName":"start"}}}}));
    assert_eq!(frames[1]["event"]["type"], "message_end");
    assert_eq!(frames[2], json!({"id":"turn__1","result":{"stopReason":"stop","text":"done"}}));
}

#[cfg(feature = "coding")]
#[test]
fn compression_feedback_machine_and_compact_wire() {
    let feedback = waing_host::context::feedback(&[1, 2, 3], &[1], 1000, 1200);
    let expected = json!({"noop":false,"headline":"Compressed: 3 → 1 messages","tokenLine":"Approx request size: ~1,000 → ~1,200 tokens","note":feedback["note"]});
    assert_eq!(a::machine(feedback), expected);
    let mut bytes = vec![];
    a::run_rpc(
        &App::default(),
        b"{\"id\":1,\"method\":\"compact\"}\n".as_slice(),
        &mut bytes,
    )
    .unwrap();
    assert_eq!(
        frames(bytes),
        [json!({"id":1,"result":{"compaction":expected}})]
    );
}
#[cfg(feature = "coding")]
#[test]
fn feedback_ids_preserve_both_spellings() {
    let mut id = waing_host::context::feedback(&[1], &[1], 10, 10);
    id["tokenLine"] = json!("Approx request size: ~10 → ~0 tokens");
    let input = json!({"id":id,"method":"continue"}).to_string() + "\n";
    let app = App::default();
    let mut bytes = vec![];
    a::run_rpc(&app, input.as_bytes(), &mut bytes).unwrap();
    assert_eq!(app.effects.load(SeqCst), 1);
    let replies = frames(bytes);
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().all(|frame| frame["id"] == id));
}

/// WP-R1: increments leave when they happen, as they were sent, and other
/// events keep their place between them. Nothing is held back or masked on
/// the way out (`session_store.py:921-940` prints and saves messages
/// exactly); provider error text is masked where it enters.
#[cfg(feature = "coding")]
#[test]
fn increments_and_other_events_keep_their_order_and_their_text() {
    let events = stream(
        vec!["α pass".into(), "word=SYNTHETIC".into(), "MARKER β".into()],
        true,
    );
    assert_eq!(
        increments(&events),
        ["α pass", "word=SYNTHETIC", "MARKER β"]
    );
    let kinds: Vec<_> = events
        .iter()
        .filter_map(|v| v["event"]["type"].as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "message_update",
            "message_end",
            "message_update",
            "message_update",
            "message_update",
            "message_end"
        ]
    );
    assert_eq!(events[2]["event"]["delta"]["thinking"], "note");
    assert_eq!(events[0]["event"]["delta"]["metadata"], "fixture");
}

/// Machine output spells keys for the wire and leaves out a field whose name
/// is one of the reference's eleven, compared without case or punctuation
/// (`automation.py:17-29`, `:130-154`, `:184-186`). Nothing else is left out,
/// and no value is changed.
#[cfg(feature = "coding")]
#[test]
fn machine_output_leaves_out_only_the_fields_the_reference_names() {
    let v = a::machine(
        json!({"cached_tokens":17,"input_tokens_details":{"cached_tokens":12,"access_token":MARK},"total_tokens":MARK,"request_id":1,"requestId":2}),
    );
    assert_eq!(
        v,
        json!({"cachedTokens":17,"inputTokensDetails":{"cachedTokens":12},"totalTokens":MARK,"requestId":2})
    );
    let named = [
        "apikey", "authorization", "credentials", "headers", "password", "providerheaders",
        "rawheaders", "refreshtoken", "secret", "token", "accesstoken",
    ];
    for name in named {
        let spelled = [name.to_owned(), name.to_uppercase(), format!("_{name}-")];
        for key in spelled {
            let out = a::machine(json!({"kept":1,"list":[{key.clone():MARK,"kept":2}],key.clone():{"x":1}}));
            assert_eq!(out, json!({"kept":1,"list":[{"kept":2}]}), "{key}");
        }
    }
    assert_eq!(
        a::machine(json!({"api_key":1,"Api-Key":2,"refresh_token":3,"provider_headers":4,"raw_headers":5})),
        json!({})
    );
    // Names that only contain one of them stay, with their values.
    let stays = json!({"tokens":MARK,"tokenCount":1,"secretNote":MARK,"note":"token: abc","header":MARK});
    assert_eq!(a::machine(stays.clone()), stays);
}
