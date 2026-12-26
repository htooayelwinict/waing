//! A projection must never repair the persisted journal or dispatch a tool.
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use waing_ai::{
    Message, Protocol,
    prepare::{Target, prepare_for},
};
use waing_core::{
    contracts::{
        Config, OperationId, Owner, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
    },
    r#loop::{Response, ToolResult},
    runtime::{Driver, Model, Tools},
    sessions::Session,
};

#[derive(Default)]
struct ToolCounts {
    authorizations: AtomicUsize,
    executions: AtomicUsize,
}

impl Tools for ToolCounts {
    fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
        self.authorizations.fetch_add(1, SeqCst);
        Ok(())
    }

    fn execute(&self, _: &serde_json::Value, _: &AtomicBool) -> ToolResult {
        self.executions.fetch_add(1, SeqCst);
        ToolResult::Success {
            text: "unexpected".into(),
            terminate: true,
        }
    }
}

struct ResumedModel<'a> {
    target: &'a Target,
    prior: &'a serde_json::Value,
    calls: AtomicUsize,
}

impl Model for ResumedModel<'_> {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let mut body = prepare_for(self.target, history, &[], Some(128)).unwrap();
        let prompt = body["messages"].as_array_mut().unwrap().pop().unwrap();
        assert_eq!(prompt["content"], "resume");
        assert_eq!(&body, self.prior);
        self.calls.fetch_add(1, SeqCst);
        Response {
            message: serde_json::from_value(json!({
                "role":"assistant","stop_reason":"stop","content":[{"type":"text","text":"done"}]
            }))
            .unwrap(),
            events: vec!["start", "done"],
        }
    }
}

#[test]
fn model_handoff_reopens_with_one_missing_result_and_an_aborted_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let mut journal = Session::create(&path, "/workspace", "handoff").unwrap();
    let mut messages: Vec<Message> = serde_json::from_value(json!([
        {"role":"user","content":"begin"},
        {"role":"assistant","api":"openai-completions","provider":"source","model":"a",
         "stop_reason":"toolUse","content":[
            {"type":"thinking","thinking":"only-a","thinking_signature":"reasoning"},
            {"type":"text","text":"visible"},
            {"type":"toolCall","id":"call|first","name":"read","arguments":{"line":1}},
            {"type":"toolCall","id":"call|second","name":"read","arguments":{"line":2}}
         ]},
        {"role":"toolResult","tool_call_id":"call|second","tool_name":"read","content":"second result"},
        {"role":"user","content":"cancelled question"},
        {"role":"assistant","stop_reason":"aborted","content":[
            {"type":"toolCall","id":"unfinished","name":"read","arguments":{}}
        ]},
        {"role":"user","content":"next"},
        {"role":"assistant","api":"openai-completions","provider":"openai","model":"b",
         "stop_reason":"stop","content":[
            {"type":"thinking","thinking":"only-b","thinking_signature":"reasoning"},
            {"type":"text","text":"reply from b"}
         ]}
    ])).unwrap();
    for (i, message) in messages.iter_mut().enumerate() {
        message.fields.insert("timestamp".into(), json!(1000 + i));
    }
    journal.append_transcript("handoff", &messages).unwrap();
    let stored = std::fs::read(&path).unwrap();
    let entries = journal.history_entries().unwrap();
    let canonical = journal.history().unwrap();
    assert_eq!(canonical, messages);

    let a = Target::new(Protocol::Chat, "source", "a");
    let b = Target::new(Protocol::Chat, "openai", "b");
    let project = |target, history: &[Message]| {
        let body = prepare_for(target, history, &[], Some(128)).unwrap();
        assert_eq!(body["max_completion_tokens"], 128);
        let rows = body["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0]["content"], "begin");
        assert_eq!(rows[1]["content"], "visible");
        let calls = rows[1]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["function"]["arguments"], r#"{"line":1}"#);
        assert_eq!(calls[1]["function"]["arguments"], r#"{"line":2}"#);
        for call in calls {
            assert!(call["id"].as_str().is_some_and(|id| !id.is_empty()));
        }
        assert_ne!(calls[0]["id"], calls[1]["id"]);
        // The only real result belongs to the second call, even when both
        // source IDs shorten to the same string on the destination route.
        assert_eq!(rows[2]["role"], "tool");
        assert_eq!(rows[2]["tool_call_id"], calls[1]["id"]);
        assert_eq!(rows[2]["content"], "second result");
        assert_eq!(rows[3]["role"], "tool");
        assert_eq!(rows[3]["tool_call_id"], calls[0]["id"]);
        assert_eq!(rows[3]["content"], "No result provided");
        assert_eq!(rows[4]["content"], "next");
        assert_eq!(rows[5]["content"], "reply from b");
        assert!(!body.to_string().contains("unfinished"));
        body
    };
    let original = project(&a, &canonical);
    assert_eq!(original["messages"][1]["reasoning"], "only-a");
    assert!(!original.to_string().contains("only-b"));
    let native = &original["messages"][1]["tool_calls"];
    assert_eq!(native[0]["id"], "call|first");
    assert_eq!(native[1]["id"], "call|second");
    let foreign = project(&b, &canonical);
    assert!(!foreign.to_string().contains("only-a"));
    assert_eq!(foreign["messages"][5]["reasoning"], "only-b");
    assert_eq!(foreign["messages"][1]["tool_calls"][0]["id"], "call");
    // The personal runner uses Responses, where an item ID and a call ID
    // are separate. A collision in the call prefix must not redirect a reply.
    let responses = Target::new(Protocol::Responses, "openai", "gpt-5.4");
    let for_runner = |history: &[Message]| {
        let body = prepare_for(&responses, history, &[], Some(128)).unwrap();
        assert_eq!(body["max_output_tokens"], 128);
        assert!(body.get("tools").is_none());
        let items = body["input"].as_array().unwrap();
        assert_eq!(items.len(), 8);
        assert_eq!(items[0]["content"][0]["text"], "begin");
        assert_eq!(items[1]["content"][0]["text"], "visible");
        let calls = &items[2..4];
        for call in calls {
            assert_eq!(call["type"], "function_call");
            assert!(call["call_id"].as_str().is_some_and(|id| !id.is_empty()));
        }
        assert_ne!(calls[0]["call_id"], calls[1]["call_id"]);
        for (item, call, text) in [
            (&items[4], &calls[1], "second result"),
            (&items[5], &calls[0], "No result provided"),
        ] {
            assert_eq!(item["type"], "function_call_output");
            assert_eq!(item["call_id"], call["call_id"]);
            assert_eq!(item["output"], text);
        }
        assert_eq!(items[6]["content"][0]["text"], "next");
        assert_eq!(items[7]["content"][0]["text"], "reply from b");
        let encoded = body.to_string();
        for excluded in ["only-a", "only-b", "unfinished", "cancelled question"] {
            assert!(!encoded.contains(excluded));
        }
        body
    };
    let runner_request = for_runner(&canonical);
    assert_eq!(canonical, messages);
    drop(journal);

    let reopened = Session::open(&path).unwrap();
    assert_eq!(reopened.history_entries().unwrap(), entries);
    assert_eq!(for_runner(&reopened.history().unwrap()), runner_request);
    assert_eq!(project(&a, &reopened.history().unwrap()), original);
    assert_eq!(project(&b, &reopened.history().unwrap()), foreign);

    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let handle = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("handoff").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let model = ResumedModel {
        target: &a,
        prior: &original,
        calls: AtomicUsize::new(0),
    };
    let tools = ToolCounts::default();
    let mut driver = Driver::new(&model, &tools);
    driver.history = reopened.history().unwrap();
    driver
        .run(
            &handle,
            1,
            TurnRequest {
                operation: OperationId::new("resume").unwrap(),
                turn: Turn::Prompt {
                    text: "resume".into(),
                    images: vec![],
                },
            },
            None,
        )
        .unwrap();
    assert_eq!(model.calls.load(SeqCst), 1);
    assert_eq!(tools.authorizations.load(SeqCst), 0);
    assert_eq!(tools.executions.load(SeqCst), 0);
    assert_eq!(std::fs::read(&path).unwrap(), stored);
}
