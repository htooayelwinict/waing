#![cfg(feature = "core")]
#[path = "../../../tests/fixtures/word_count/mod.rs"]
mod word_count;
use std::sync::atomic::AtomicBool;
use waing_core::{
    Config, Owner, SessionId, SessionKey, SessionSpec,
    r#loop::{ToolExecution, ToolResult},
    runtime::Tools,
};
use waing_extensions::{Capability::*, Registry, Scope, core::CoreTools, json};

#[test]
fn adapter_uses_the_live_owner_and_forwards_only_bound_progress() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "alice".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("s").unwrap(),
        generation: 1,
    };
    let (session, epoch) = owner
        .session_with_epoch(SessionSpec::Create(key.clone()))
        .unwrap();
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let make = |who: &str| {
        let mut scope = Scope::new(who, "s", 1);
        scope.workspace = Some([5; 32]);
        registry
            .bind(scope, &["sample_words"], &[Compute, Progress])
            .unwrap()
    };
    assert!(CoreTools::new(&session, epoch, make("bob")).is_err());
    let binding = make("alice");
    let previous = binding.handle();
    let tools = CoreTools::new(&session, epoch, binding).unwrap();
    assert!(previous.definitions().is_empty());
    let call = json!({"id":"call1","name":"sample_words","arguments":{"text":"one two three"}});
    assert_eq!(tools.workspace_identity().unwrap(), Some([5; 32]));
    assert!(!tools.sequential(&call));
    assert!(tools.authorize(&call).is_ok());
    let mut progress = Vec::new();
    let answer = tools.execute_updating(&call, &AtomicBool::new(false), &mut |s| {
        progress.push(s.to_owned())
    });
    assert!(matches!(answer,ToolResult::Success{text,terminate:false} if text=="3"));
    assert_eq!(progress, ["counting"]);
    let audit = tools.receipts();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].plugin, "sample");
    assert_eq!(audit[0].version, "1.0.0");
    assert_eq!(audit[0].call, "call1");
    assert_eq!(audit[0].result, Ok(()));
    let stop = AtomicBool::new(true);
    let execution = ToolExecution::new(&stop);
    assert!(matches!(
        tools.execute_typed(&call, &execution, &mut |_| panic!()),
        ToolResult::Error(_)
    ));
    assert!(execution.was_aborted());
    owner.takeover(&key, epoch + 1).unwrap();
    assert!(tools.authorize(&call).is_err());
    assert!(tools.workspace_identity().is_err());
    assert!(tools.definitions().is_empty());
    assert!(matches!(
        tools.execute(&call, &AtomicBool::new(false)),
        ToolResult::Error(_)
    ));
}
