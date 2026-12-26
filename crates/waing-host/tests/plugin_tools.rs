#![cfg(all(unix, feature = "extensions", feature = "coding"))]
#[path = "../../../tests/fixtures/word_count/mod.rs"]
mod word_count;
use waing_extensions::{Capability::*, Registry, Scope, json};
use waing_host::{
    Config, Sdk, SessionId, SessionKey, SessionSpec,
    extensions::{Host, plugins::workspace},
};

#[test]
fn coding_plugin_preserves_builtins_and_refuses_a_different_workspace() {
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "p".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("s").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let mut host = Host::load(json!({}), &[], None);
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let mut scope = Scope::new("p", "s", 1);
    scope.workspace = Some(workspace(dir.path()).unwrap());
    let make = || {
        registry
            .bind(scope.clone(), &["sample_words"], &[Compute, Progress])
            .unwrap()
    };
    assert!(
        session
            .with_plugins(other.path(), &host, make(), vec![])
            .is_err()
    );
    let tools = session
        .with_plugins(dir.path(), &host, make(), vec![])
        .unwrap();
    let names = || {
        tools
            .definitions()
            .into_iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(), ["read", "bash", "edit", "write", "sample_words"]);
    host.reload(&[], None);
    assert_eq!(names(), ["read", "bash", "edit", "write"]);
}
