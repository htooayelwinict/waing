use waing_host::{
    contracts::*,
    r#loop::SessionState,
    runtime::{Offline, execute_with_state},
};
fn create_session() -> Handle {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("same").unwrap(),
            generation: 1,
        }))
        .unwrap()
}
fn turn(id: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: id.into(),
            images: vec![],
        },
    }
}
#[test]
fn no_cross_owner_conversation() {
    let (a, b) = (create_session(), create_session());
    let cb = Offline::default();
    let mut state = SessionState::new(&cb);
    execute_with_state(&a, 1, turn("synthetic_marker"), None, &mut state).unwrap();
    let before = cb.calls();
    let result = execute_with_state(&b, 1, turn("fresh"), None, &mut state);
    assert_eq!(result, Err(Error::Fenced));
    assert_eq!(before, cb.calls());
    assert!(matches!(
        b.lookup(OperationId::new("fresh").unwrap()),
        Ok(OperationState::Absent)
    ));
    let mut resumed = SessionState::new(&cb);
    execute_with_state(&b, 1, turn("check"), None, &mut resumed).unwrap();
    assert!(
        !resumed
            .history
            .iter()
            .any(|m| m.text().contains("synthetic_marker")),
        "foreign marker persisted in B, reused state result={result:?}, calls after A={}",
        cb.calls() - before
    );
}
