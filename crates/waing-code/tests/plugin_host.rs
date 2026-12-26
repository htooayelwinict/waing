#![cfg(all(unix, feature = "extensions"))]
#[path = "../../../tests/fixtures/word_count/mod.rs"]
mod word_count;
use std::sync::Arc;
use waing_code::{
    core::{Config, Owner, SessionId, SessionKey, SessionSpec},
    extensions::plugins::workspace,
    extensions::{Host, Package},
};
use waing_extensions::{Capability::*, Registry, Scope, core::CoreTools, json};

#[test]
fn replace_only_on_success_and_fence_old_package_leases() {
    let mut host = Host::load(json!({}), &[], None);
    let retained = host.lease();
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "p".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (session, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("s").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let mut scope = Scope::new("p", "s", 1);
    scope.workspace = Some(workspace(dir.path()).unwrap());
    let make = || {
        Arc::new(
            CoreTools::new(
                &session,
                epoch,
                registry
                    .bind(scope.clone(), &["sample_words"], &[Compute, Progress])
                    .unwrap(),
            )
            .unwrap(),
        )
    };
    let tools = make();
    assert!(
        host.link_plugins(&tools, workspace(other.path()).unwrap())
            .is_err()
    );
    host.link_plugins(&tools, workspace(dir.path()).unwrap())
        .unwrap();
    host.reload(&[Package::native("bad", |_| Err("invalid".into()))], None);
    assert_eq!(tools.definitions().len(), 1);
    host.reload(&[], None);
    assert!(tools.definitions().is_empty());
    assert!(
        retained
            .link_plugins(&make(), workspace(dir.path()).unwrap())
            .is_err()
    );
}
