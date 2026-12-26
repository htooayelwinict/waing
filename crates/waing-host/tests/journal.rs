#![cfg(unix)]
use std::path::Path;
use waing_host::contracts::*;

fn open(dir: &Path) -> Owner {
    try_open(dir).unwrap()
}
fn try_open(dir: &Path) -> Result<Owner, Error> {
    Owner::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new(&"a".repeat(32)).unwrap(),
        generation: 1,
    }
}
fn request() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    }
}

#[test]
fn admission_survives_owner_exit() {
    let dir = tempfile::tempdir().unwrap();
    let first = open(dir.path());
    let handle = first.session(SessionSpec::Create(key())).unwrap();
    let receipt = handle.submit(request()).unwrap();
    drop(handle);
    drop(first);
    let second = open(dir.path());
    let resumed = second.session(SessionSpec::Resume(key()));
    assert!(resumed.is_ok(), "durable admission lost when owner exited");
    let new = resumed.unwrap();
    assert_eq!(new.submit(request()), Ok(receipt));
    let mut changed = request();
    changed.turn = Turn::Prompt {
        text: "different".into(),
        images: vec![],
    };
    assert_eq!(new.submit(changed), Err(Error::OperationConflict));
}

#[test]
fn running_is_uncertain_and_settled_is_authoritative() {
    for finished in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let first = open(dir.path());
        let handle = first.session(SessionSpec::Create(key())).unwrap();
        let id = handle.submit(request()).unwrap().operation;
        first.observe(&key(), 1, &id, Observation::Running).unwrap();
        if finished {
            first
                .observe(&key(), 1, &id, Observation::Settled("done".into()))
                .unwrap();
        }
        drop(handle);
        drop(first);
        let second = open(dir.path());
        let view = second
            .session(SessionSpec::Resume(key()))
            .and_then(|h| h.lookup(id));
        let expected = if finished {
            OperationState::Terminal {
                result: "done".into(),
                cursor: Cursor(3),
            }
        } else {
            OperationState::Uncertain
        };
        assert_eq!(view, Ok(expected));
    }
}

#[test]
fn exclusive_owner_until_last_handle_drops() {
    let dir = tempfile::tempdir().unwrap();
    let handle = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    assert!(matches!(try_open(dir.path()), Err(Error::Fenced)));
    drop(handle);
    assert!(try_open(dir.path()).is_ok());
}

#[test]
fn approvals_compaction_and_cancellation_resume_once() {
    let dir = tempfile::tempdir().unwrap();
    let id = DecisionId::new("approval").unwrap();
    let op = request().operation;
    let snap = SnapshotId::new("checkpoint").unwrap();
    {
        let first = open(dir.path());
        let h = first.session(SessionSpec::Create(key())).unwrap();
        h.submit(request()).unwrap();
        first
            .request_decision(&key(), 1, id.clone(), op.clone(), [5; 32], 100)
            .unwrap();
        first.compact(&key(), Cursor(1), snap.clone()).unwrap();
    }
    let cancel = {
        let h = open(dir.path()).session(SessionSpec::Resume(key()));
        assert!(h.is_ok(), "pending approval missing");
        let h = h.unwrap();
        assert_eq!(h.decision(id.clone()), Ok(DecisionState::Pending));
        assert_eq!(h.events(Cursor(0)).unwrap_err(), Error::Gap(snap));
        h.cancel(op.clone()).unwrap()
    };
    let h = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    assert_eq!(h.cancel(op.clone()), Ok(cancel.clone()));
    assert_eq!(h.decision(id), Ok(DecisionState::Rejected));
    let events = h
        .events(Cursor(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        events.iter().map(|e| e.kind.clone()).collect::<Vec<_>>(),
        [
            EventKind::DecisionRequested,
            EventKind::CancelRequested,
            EventKind::Settled
        ]
    );
    assert_eq!(events[1].cursor, cancel.cursor);
    assert_eq!(
        h.lookup(op),
        Ok(OperationState::Terminal {
            cursor: events[2].cursor,
            result: events[2].payload.clone()
        })
    );
}

#[test]
fn revocation_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    open(dir.path()).authority(1, false).unwrap();
    assert!(matches!(
        open(dir.path()).session(SessionSpec::Create(key())),
        Err(Error::Revoked)
    ));
}

#[test]
fn bound_request_rejects_changed_actor() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let submit = |actor: &str| h.submit_bound(request(), Some(actor.into()));
    submit("original").unwrap();
    assert_eq!(submit("other"), Err(Error::OperationConflict));
}

// WP9-1: the bound context is hashed in sorted key order, so a retry whose
// keys arrive in another order is the same operation.
#[test]
fn bound_retry_is_the_same_operation_whatever_order_its_keys_came_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let submit = |text: &str| h.submit_bound(request(), Some(serde_json::from_str(text).unwrap()));
    let first = submit(r#"{"session":"s","actor":{"role":"owner","bot":"b"},"request":{"z":1,"a":2}}"#).unwrap();
    assert_eq!(
        submit(r#"{"request":{"a":2,"z":1},"actor":{"bot":"b","role":"owner"},"session":"s"}"#),
        Ok(first)
    );
    assert_eq!(
        submit(r#"{"request":{"a":2,"z":2},"actor":{"bot":"b","role":"owner"},"session":"s"}"#),
        Err(Error::OperationConflict)
    );
}

#[test]
fn direct_retry_has_one_execution() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let fixture = waing_host::runtime::Offline::default();
    for _ in 0..2 {
        waing_host::runtime::execute(&h, 1, request(), None, &fixture).unwrap();
    }
    assert_eq!(fixture.calls(), 1);
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 3);
    assert!(matches!(
        h.lookup(request().operation),
        Ok(OperationState::Terminal { .. })
    ));
}

#[test]
fn terminal_larger_than_encoded_frame() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let mut r = request();
    let text = "曲\"\n".repeat(140_000);
    r.turn = Turn::Prompt {
        text: text.clone(),
        images: vec![],
    };
    let fixture = waing_host::runtime::Offline::default();
    let result = waing_host::runtime::execute(&h, 1, r.clone(), None, &fixture);
    assert_eq!(fixture.calls(), 1);
    assert!(result.is_ok(), "result fail after callback: {result:?}");
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 3);
    drop(h);
    let h = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    let OperationState::Terminal { result, .. } = h.lookup(r.operation.clone()).unwrap() else {
        panic!("outcome missing")
    };
    let trace: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(trace["transcript"][0]["content"], text);
    waing_host::runtime::execute(&h, 1, r, None, &fixture).unwrap();
    assert_eq!(fixture.calls(), 1);
}

#[test]
fn closing_retry_after_restart_keeps_generation_fenced_until_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let op = request().operation;
    {
        let owner = open(dir.path());
        let h = owner.session(SessionSpec::Create(key())).unwrap();
        h.submit(request()).unwrap();
        owner.observe(&key(), 1, &op, Observation::Running).unwrap();
        assert_eq!(h.close(), Err(Error::Closing));
    }
    let owner = open(dir.path());
    let next = SessionKey {
        generation: 2,
        ..key()
    };
    assert!(matches!(
        owner.session(SessionSpec::Create(next.clone())),
        Err(Error::Fenced)
    ));
    let h = owner
        .session(SessionSpec::Resume(key()))
        .expect("must recover the closing handle to drain and retry");
    assert_eq!(h.lookup(op.clone()), Ok(OperationState::Uncertain));
    assert_eq!(h.submit(request()), Err(Error::Closing));
    assert_eq!(h.close(), Err(Error::Closing));
    owner
        .observe(&key(), 1, &op, Observation::Settled("cancelled".into()))
        .unwrap();
    h.close().unwrap();
    assert!(matches!(
        owner.session(SessionSpec::Resume(key())),
        Err(Error::Closed)
    ));
    owner.session(SessionSpec::Create(next)).unwrap();
}

#[test]
fn lost_decision_ack_replays_one_receipt_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let d = Decision {
        id: DecisionId::new("approval").unwrap(),
        operation: request().operation,
        arguments_digest: [5; 32],
        policy_revision: 1,
        allow: true,
    };
    let receipt = {
        let owner = open(dir.path());
        let h = owner.session(SessionSpec::Create(key())).unwrap();
        h.submit(request()).unwrap();
        owner
            .request_decision(&key(), 1, d.id.clone(), d.operation.clone(), [5; 32], 100)
            .unwrap();
        h.decide(d.clone()).unwrap()
    };
    let h = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    assert_eq!(h.decision(d.id.clone()), Ok(DecisionState::Consumed));
    assert_eq!(h.decide(d.clone()), Ok(receipt));
    assert_eq!(
        h.decide(Decision { allow: false, ..d }),
        Err(Error::OperationConflict)
    );
    assert_eq!(
        h.events(Cursor(0))
            .unwrap()
            .map(Result::unwrap)
            .filter(|e| e.kind == EventKind::DecisionConsumed)
            .count(),
        1
    );
}

#[test]
fn restart_rejects_only_interrupted_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let op = request().operation;
    let id = DecisionId::new("interrupted").unwrap();
    let other = DecisionId::new("waiting").unwrap();
    {
        let owner = open(dir.path());
        let h = owner.session(SessionSpec::Create(key())).unwrap();
        h.submit(request()).unwrap();
        owner.observe(&key(), 1, &op, Observation::Running).unwrap();
        owner
            .request_decision(&key(), 1, id.clone(), op.clone(), [1; 32], 100)
            .unwrap();
        let pending = OperationId::new("pending").unwrap();
        h.submit(TurnRequest {
            operation: pending.clone(),
            ..request()
        })
        .unwrap();
        owner
            .request_decision(&key(), 1, other.clone(), pending, [2; 32], 100)
            .unwrap();
    }
    for _ in 0..2 {
        let h = open(dir.path())
            .session(SessionSpec::Resume(key()))
            .unwrap();
        assert_eq!(h.lookup(op.clone()), Ok(OperationState::Uncertain));
        assert_eq!(
            h.decide(Decision {
                id: id.clone(),
                operation: op.clone(),
                arguments_digest: [1; 32],
                policy_revision: 1,
                allow: true
            }),
            Err(Error::Revoked)
        );
        assert_eq!(h.decision(id.clone()), Ok(DecisionState::Rejected));
        assert_eq!(h.decision(other.clone()), Ok(DecisionState::Pending));
        assert_eq!(
            h.events(Cursor(0))
                .unwrap()
                .map(Result::unwrap)
                .filter(|e| e.kind == EventKind::Uncertain)
                .count(),
            1
        );
    }
}

#[test]
fn queued_steering_survives_resume_and_is_consumed_once() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = waing_host::runtime::Offline::default();
    let steer = TurnRequest {
        operation: OperationId::new("steer").unwrap(),
        turn: Turn::Steering("next".into()),
    };
    let continuation = TurnRequest {
        operation: OperationId::new("continue").unwrap(),
        turn: Turn::Continuation,
    };
    {
        let h = open(dir.path())
            .session(SessionSpec::Create(key()))
            .unwrap();
        waing_host::runtime::execute(&h, 1, request(), None, &fixture).unwrap();
        waing_host::runtime::execute(&h, 1, steer.clone(), None, &fixture).unwrap();
    }
    for _ in 0..2 {
        let h = open(dir.path())
            .session(SessionSpec::Resume(key()))
            .unwrap();
        waing_host::runtime::execute(&h, 1, steer.clone(), None, &fixture).unwrap();
        let receipt = waing_host::runtime::execute(&h, 1, continuation.clone(), None, &fixture);
        assert!(
            receipt.is_ok(),
            "lost pending steering at restart: {receipt:?}"
        );
        let OperationState::Terminal { result, .. } =
            h.lookup(continuation.operation.clone()).unwrap()
        else {
            panic!()
        };
        let trace: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(trace["transcript"][0]["content"], "next");
        assert_eq!(fixture.calls(), 2);
    }
}
#[test]
fn empty_continuation_cannot_reserve_an_operation() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let fixture = waing_host::runtime::Offline::default();
    let r = TurnRequest {
        turn: Turn::Continuation,
        ..request()
    };
    assert_eq!(
        waing_host::runtime::execute(&h, 1, r, None, &fixture),
        Err(Error::Invalid)
    );
    assert_eq!(h.lookup(request().operation), Ok(OperationState::Absent));
}

#[test]
fn durable_checkpoint_survives_deep_binding() {
    let dir = tempfile::tempdir().unwrap();
    let owner = open(dir.path());
    let h = owner.session(SessionSpec::Create(key())).unwrap();
    let mut nested = serde_json::Value::Null;
    for _ in 0..128 {
        nested = serde_json::Value::Array(vec![nested]);
    }
    let admission = h.submit_bound(request(), Some(nested));
    drop(h);
    drop(owner);
    assert!(
        try_open(dir.path()).is_ok(),
        "admission={admission:?} corrupted reopen"
    );
    assert!(admission.is_err());
}
#[test]
fn no_approval_for_superseded_admission() {
    let dir = tempfile::tempdir().unwrap();
    let owner = open(dir.path());
    let h = owner.session(SessionSpec::Create(key())).unwrap();
    h.submit(request()).unwrap();
    owner.authority(2, true).unwrap();
    let id = DecisionId::new("d").unwrap();
    let op = request().operation;
    assert_eq!(
        owner.request_decision(&key(), 1, id.clone(), op.clone(), [1; 32], 100),
        Err(Error::Revoked)
    );
    assert!(
        h.decide(Decision {
            id,
            operation: op,
            arguments_digest: [1; 32],
            policy_revision: 2,
            allow: true
        })
        .is_err()
    );
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 1);
}
#[test]
fn public_continuation_cannot_reserve_empty_turn() {
    let dir = tempfile::tempdir().unwrap();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let r = TurnRequest {
        turn: Turn::Continuation,
        ..request()
    };
    let admitted = h.submit(r.clone());
    let fixture = waing_host::runtime::Offline::default();
    let res = waing_host::runtime::execute(&h, 1, r, None, &fixture);
    drop(h);
    let h = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    assert_eq!(h.lookup(request().operation), Ok(OperationState::Absent));
    assert_eq!(admitted, Err(Error::Invalid));
    assert_eq!(res, Err(Error::Invalid));
}

#[test]
fn bound_continuation_leaves_no_admission_or_callback() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = waing_host::runtime::Offline::default();
    let h = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let r = TurnRequest {
        turn: Turn::Continuation,
        ..request()
    };
    let context = Some(serde_json::json!({"transport":"test"}));
    assert_eq!(
        h.submit_bound(r.clone(), context.clone()),
        Err(Error::Invalid)
    );
    assert_eq!(
        waing_host::runtime::execute(&h, 1, r, context, &fixture),
        Err(Error::Invalid)
    );
    drop(h);
    let h = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 0);
    assert_eq!(fixture.calls(), 0);
}

#[test]
fn reopened_policy_cannot_reauthorize_old_admission() {
    let dir = tempfile::tempdir().unwrap();
    let op = request().operation;
    let id = DecisionId::new("before").unwrap();
    {
        let owner = open(dir.path());
        let h = owner.session(SessionSpec::Create(key())).unwrap();
        h.submit(request()).unwrap();
        owner
            .request_decision(&key(), 1, id.clone(), op.clone(), [1; 32], 100)
            .unwrap();
        owner.authority(2, true).unwrap();
    }
    let owner = Owner::open_persistent(
        dir.path(),
        Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 2,
            required: vec![],
        },
    )
    .unwrap();
    let h = owner.session(SessionSpec::Resume(key())).unwrap();
    let before = h.events(Cursor(0)).unwrap().count();
    assert_eq!(
        h.decide(Decision {
            id,
            operation: op.clone(),
            arguments_digest: [1; 32],
            policy_revision: 2,
            allow: true
        }),
        Err(Error::Revoked)
    );
    assert_eq!(
        owner.request_decision(
            &key(),
            1,
            DecisionId::new("after").unwrap(),
            op.clone(),
            [2; 32],
            100
        ),
        Err(Error::Revoked)
    );
    assert_eq!(
        owner.observe(&key(), 1, &op, Observation::Running),
        Err(Error::Revoked)
    );
    assert_eq!(h.events(Cursor(0)).unwrap().count(), before);
    let fresh = OperationId::new("fresh").unwrap();
    h.submit(TurnRequest {
        operation: fresh.clone(),
        ..request()
    })
    .unwrap();
    owner
        .request_decision(
            &key(),
            1,
            DecisionId::new("after").unwrap(),
            fresh,
            [2; 32],
            100,
        )
        .unwrap();
}
