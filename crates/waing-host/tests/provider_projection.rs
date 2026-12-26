//! Chat A -> B -> reopen -> A. Projection is read-only: B must omit foreign
//! reasoning and signatures while A returns with its native fields and links.
use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll, Waker},
};
use waing_host::{
    Config, Cursor, Message, OperationId, Sdk, SessionId, SessionKey, SessionSpec, Turn,
    TurnRequest,
    r#loop::{Response, ToolResult},
    openai::providers::{
        Protocol,
        prepare::{Target, prepare_for},
    },
    runtime::{Driver, Model, Tools},
};

fn ready<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("offline SDK call blocked"),
    }
}

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn transcript(events: &[waing_host::Event]) -> Vec<Message> {
    let terminal = events.last().expect("a settled event");
    let trace: Value = serde_json::from_str(&terminal.payload).unwrap();
    serde_json::from_value(trace["transcript"].clone()).unwrap()
}

struct SignedToolCall;

impl Model for SignedToolCall {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        Response {
            message: message(json!({
                "role": "assistant",
                "provider": "source",
                "api": "openai-completions",
                "model": "source-model",
                "stop_reason": "toolUse",
                "content": [
                    {"type": "thinking", "thinking": "private plan", "thinking_signature": "reasoning"},
                    {"type": "text", "text": "answer"},
                    {"type": "toolCall", "id": "call|foreign-item", "name": "read",
                     "arguments": {"path": "README.md"},
                     "thought_signature": "{\"type\":\"reasoning.encrypted\",\"id\":\"call-1\",\"data\":\"opaque\"}"}
                ]
            })),
            events: vec!["start", "done"],
        }
    }
}

struct ReadTool {
    executions: Arc<AtomicUsize>,
}

impl Tools for ReadTool {
    fn authorize(&self, call: &Value) -> Result<(), String> {
        assert_eq!(call["name"], "read");
        Ok(())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        self.executions.fetch_add(1, SeqCst);
        ToolResult::Success {
            text: "contents".into(),
            terminate: true,
        }
    }
}

#[test]
fn chat_a_b_reopen_a_omits_foreign_reasoning_without_mutating_history() {
    let directory = tempfile::tempdir().unwrap();
    let key = SessionKey {
        id: SessionId::new("provider-projection").unwrap(),
        generation: 1,
    };
    let executions = Arc::new(AtomicUsize::new(0));
    let tools = ReadTool {
        executions: executions.clone(),
    };
    let sdk = Sdk::persistent(
        directory.path(),
        Config {
            version: (1, 0),
            principal: "fixture".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    session
        .run(
            &Driver::new(&SignedToolCall, &tools),
            TurnRequest {
                operation: OperationId::new("first").unwrap(),
                turn: Turn::Prompt {
                    text: "read it".into(),
                    images: vec![],
                },
            },
        )
        .unwrap();
    assert_eq!(executions.load(SeqCst), 1);

    let events: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let canonical = transcript(&events);
    assert_eq!(canonical.len(), 3, "user, tool call, result");
    assert_eq!(canonical[2].role, "toolResult");
    let canonical_bytes = serde_json::to_vec(&canonical).unwrap();

    let a = Target::new(Protocol::Chat, "source", "source-model");
    let b = Target::new(Protocol::Chat, "openai", "target");
    let a_first = prepare_for(&a, &canonical, &[]).unwrap();
    let b_body = prepare_for(&b, &canonical, &[]).unwrap();

    // Projection is read-only and cannot execute another tool.
    assert_eq!(serde_json::to_vec(&canonical).unwrap(), canonical_bytes);
    assert_eq!(executions.load(SeqCst), 1);

    // A is same-origin: its native reasoning and call ID are still present.
    assert_eq!(
        a_first["messages"],
        json!([
            {"role": "user", "content": "read it"},
            {"role": "assistant", "content": "answer",
             "reasoning": "private plan",
             "reasoning_details": [
                 {"type": "reasoning.encrypted", "id": "call-1", "data": "opaque"}
             ],
             "tool_calls": [
                 {"id": "call|foreign-item", "type": "function",
                  "function": {"name": "read", "arguments": "{\"path\":\"README.md\"}"}}
             ]},
            {"role": "tool", "tool_call_id": "call|foreign-item", "content": "contents"}
        ])
    );

    // B is foreign: only visible text survives. The call and result keep the
    // same normalized ID, with no reasoning or signature fields.
    assert_eq!(
        b_body["messages"],
        json!([
            {"role": "user", "content": "read it"},
            {"role": "assistant", "content": "answer", "tool_calls": [
                {"id": "call", "type": "function",
                 "function": {"name": "read", "arguments": "{\"path\":\"README.md\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call", "content": "contents"}
        ])
    );
    let b_assistant = &b_body["messages"][1];
    assert!(b_assistant.get("reasoning").is_none());
    assert!(b_assistant.get("reasoning_content").is_none());
    assert!(b_assistant.get("reasoning_details").is_none());
    let b_text = b_body.to_string();
    assert!(!b_text.contains("private plan"));
    assert!(!b_text.contains("reasoning.encrypted"));

    drop(session);
    drop(sdk);

    // Reopen returns the canonical messages, not B's projected form.
    let sdk = Sdk::persistent(
        directory.path(),
        Config {
            version: (1, 0),
            principal: "fixture".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let events: Vec<_> = ready(session.events(Cursor(0)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let reopened = transcript(&events);
    assert_eq!(reopened, canonical);
    assert_eq!(serde_json::to_vec(&reopened).unwrap(), canonical_bytes);
    assert_eq!(
        reopened[1].fields["content"][0]["thinking_signature"],
        "reasoning"
    );
    assert_eq!(
        reopened[1].fields["content"][2]["thought_signature"],
        "{\"type\":\"reasoning.encrypted\",\"id\":\"call-1\",\"data\":\"opaque\"}"
    );

    let a_after = prepare_for(&a, &reopened, &[]).unwrap();
    assert_eq!(a_after, a_first);
    assert_eq!(executions.load(SeqCst), 1);
}
