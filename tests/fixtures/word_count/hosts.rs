#[path = "../../../crates/waing-bots-host/tests/support/row02.rs"]
mod row02;
#[path = "mod.rs"]
mod word_count;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use waing_core::{
    Config, Message, OperationId, Owner, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
    r#loop::{Response, ToolResult},
    runtime::{Model, Tools},
};
use waing_extensions::{Capability::*, Registry, Scope, core::CoreTools, json};
use waing_host::{
    Sdk,
    extensions::{Host, plugins::workspace},
};

fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    }
}
fn session(id: &str) -> SessionSpec {
    SessionSpec::Create(SessionKey {
        id: SessionId::new(id).unwrap(),
        generation: 1,
    })
}
fn check(tools: &dyn Tools) {
    let call = json!({"name":"sample_words","arguments":{"text":"one two three"},"id":"count"});
    tools.authorize(&call).unwrap();
    assert!(
        matches!(tools.execute(&call,&AtomicBool::new(false)),ToolResult::Success{text,terminate:false} if text=="3")
    );
}
struct Script(AtomicUsize);
impl Model for Script {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let message = match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => {
                json!({"role":"assistant","content":[{"type":"toolCall","name":"sample_words","arguments":{"text":"one two three"},"id":"count"}],"stop_reason":"toolUse"})
            }
            1 => {
                let result = waing_extensions::Value::from(
                    serde_json::to_value(history.last().unwrap()).unwrap(),
                );
                assert_eq!(result["content"][0]["text"], "3");
                json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"stop"})
            }
            2 => {
                json!({"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"fallback.txt"},"id":"builtin"}],"stop_reason":"toolUse"})
            }
            3 => {
                let result = serde_json::to_value(history.last().unwrap()).unwrap();
                assert!(
                    result["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("fallback-proof")
                );
                json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"stop"})
            }
            _ => panic!("duplicate result"),
        };
        Response {
            message: serde_json::from_value(message).unwrap(),
            events: vec!["start", "done"],
        }
    }
}
pub fn exercise() {
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let names = &["sample_words"];
    let grants = &[Compute, Progress];
    let scope = |id: &str| Scope::new("owner", id, 1);
    let make = |s| registry.bind(s, names, grants).unwrap();
    let owner = Owner::open(config()).unwrap();
    let (handle, epoch) = owner.session_with_epoch(session("core")).unwrap();
    let binding = make(scope("core"));
    let retained = binding.handle();
    let tools = CoreTools::new(&handle, epoch, binding).unwrap();
    check(&tools);
    let cancel = AtomicBool::new(true);
    let call = json!({"name":"sample_words","arguments":{"text":"one two three"},"id":"cancel"});
    assert!(matches!(
        tools.execute(&call, &cancel),
        ToolResult::Error(_)
    ));
    assert_eq!(tools.receipts().len(), 1);
    tools.revoke();
    assert!(tools.authorize(&call).is_err());
    assert!(retained.definitions().is_empty());
    let profile = tempfile::tempdir().unwrap();
    let sdk = Sdk::persistent(profile.path(), config()).unwrap();
    let code = sdk.local_session(session("code")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::load(json!({}), &[], None);
    let mut coding = scope("code");
    coding.workspace = Some(workspace(dir.path()).unwrap());
    let tools = code
        .with_plugins(dir.path(), &host, make(coding), vec![])
        .unwrap();
    let model = Script(AtomicUsize::new(0));
    let receipt = tools
        .run(
            &model,
            "fixture",
            TurnRequest {
                operation: OperationId::new("example").unwrap(),
                turn: Turn::Prompt {
                    text: "count".into(),
                    images: vec![],
                },
            },
        )
        .unwrap();
    assert_eq!(model.0.load(Ordering::SeqCst), 2);
    host.reload(&[], None);
    assert!(
        tools
            .definitions()
            .iter()
            .all(|d| d["name"] != "sample_words")
    );
    assert!(tools.definitions().iter().any(|d| d["name"] == "read"));
    std::fs::write(dir.path().join("fallback.txt"), "fallback-proof").unwrap();
    tools
        .run(
            &model,
            "fixture",
            TurnRequest {
                operation: OperationId::new("fallback").unwrap(),
                turn: Turn::Prompt {
                    text: "read".into(),
                    images: vec![],
                },
            },
        )
        .unwrap();
    assert_eq!(model.0.load(Ordering::SeqCst), 4);
    let snapshot = |s: &waing_host::Session| {
        let h = s.automation_handle();
        let next = h
            .resume(h.token(waing_core::Cursor(0), u64::MAX).unwrap())
            .unwrap()
            .next;
        (h.lookup(receipt.operation.clone()).unwrap(), next)
    };
    let before = snapshot(&code);
    assert!(matches!(
        before.0,
        waing_core::OperationState::Terminal { .. }
    ));
    assert!(before.1.0 >= receipt.cursor.0);
    drop((tools, code, sdk));
    let reopened = Sdk::persistent(profile.path(), config()).unwrap();
    let restored = reopened
        .local_session(SessionSpec::Resume(SessionKey {
            id: SessionId::new("code").unwrap(),
            generation: 1,
        }))
        .unwrap();
    assert_eq!(snapshot(&restored), before);
    let disabled = restored.with_custom_tools(dir.path(), vec![]).unwrap();
    assert!(
        disabled
            .definitions()
            .iter()
            .all(|t| t["name"] != "sample_words")
    );
    let restored_tools = restored
        .with_plugins(
            dir.path(),
            &host,
            make({
                let mut new_scope = scope("code");
                new_scope.workspace = Some(workspace(dir.path()).unwrap());
                new_scope
            }),
            vec![],
        )
        .unwrap();
    assert!(
        restored_tools
            .definitions()
            .iter()
            .any(|t| t["name"] == "sample_words")
    );
    assert_eq!(snapshot(&restored), before);
    let (_profile, bot_host) = row02::profile();
    let bot_host = Arc::new(bot_host);
    let bot = row02::create(&bot_host, "Pilot");
    let chat = bot_host
        .chats(&bot, waing_bots_host::turns::Audience::Owner)
        .home("waing")
        .unwrap()
        .id;
    let (handle, epoch) = owner.session_with_epoch(session(&chat)).unwrap();
    let mut personal = scope(&chat);
    let side = bot_host
        .chats(&bot, waing_bots_host::turns::Audience::Owner)
        .side("waing", "waing", &[], false)
        .unwrap()
        .id;
    personal.bot_chat = Some((bot.clone(), side));
    assert!(
        waing_bots_host::session_adapter::ChatPlugins::bind(
            &bot_host,
            &handle,
            epoch,
            &registry,
            personal.clone(),
            names,
            grants,
            None
        )
        .is_err()
    );
    personal.bot_chat = Some((bot, chat));
    let selected = waing_bots_host::session_adapter::ChatPlugins::bind(
        &bot_host, &handle, epoch, &registry, personal, names, grants, None,
    )
    .unwrap();
    check(selected.tools());
    drop(bot_host);
    assert!(selected.tools().definitions().is_empty());
}
