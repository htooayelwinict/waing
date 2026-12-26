use serde_json::Value;
use std::{
    future::Future,
    task::{Context, Poll, Waker},
};
use waing_host::*;
fn run<T>(f: impl Future<Output = T>) -> T {
    match std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(x) => x,
        Poll::Pending => panic!("offline owner blocked"),
    }
}
fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/parity/fixtures/sdk.json")).unwrap()
}
fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![Capability::Prompt],
    }
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new(fixture()["session"].as_str().unwrap()).unwrap(),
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
fn setup() -> (Sdk, Owner, Session) {
    let sdk = run(Sdk::open(config())).unwrap();
    let owner = sdk.owner();
    let s = run(sdk.session(SessionSpec::Create(key()))).unwrap();
    (sdk, owner, s)
}
#[test]
fn retry_identity() {
    let (_, o, s) = setup();
    let r = request();
    let a = run(s.submit(r.clone())).unwrap();
    assert_eq!(a.cursor, Cursor(1));
    let mut events = run(s.events(Cursor(0))).unwrap();
    assert_eq!(events.next().unwrap().unwrap().kind, EventKind::Accepted);
    drop(events);
    o.takeover(&key(), 2).unwrap();
    assert_eq!(run(s.submit(r.clone())), Ok(a));
    let mut changed = r.clone();
    changed.turn = Turn::Prompt {
        text: fixture()["exchanges"][1]["request"]["payload"]
            .as_str()
            .unwrap()
            .into(),
        images: vec![],
    };
    assert_eq!(run(s.submit(changed)), Err(Error::OperationConflict));
    o.observe(&key(), 2, &r.operation, Observation::Running)
        .unwrap();
    o.observe(&key(), 2, &r.operation, Observation::Settled("done".into()))
        .unwrap();
    let events: Vec<_> = run(s.events(Cursor(1)))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.cursor, e.kind)
        })
        .collect();
    assert_eq!(
        events,
        vec![
            (Cursor(2), EventKind::Running),
            (Cursor(3), EventKind::Settled)
        ]
    );
    assert_eq!(
        run(s.lookup(r.operation)),
        Ok(OperationState::Terminal {
            result: "done".into(),
            cursor: Cursor(3)
        })
    )
}
#[test]
fn takeover_fences_fresh_bound_and_scoped_submissions() {
    let scope = waing_core::constraints::Scope {
        session: key(),
        principal: "owner".into(),
        policy_revision: 1,
        account: "a".into(),
        bot: "bot".into(),
        profile: "personal".into(),
        branch: "main".into(),
        task: "reminder".into(),
    };
    for scoped in [false, true] {
        let (sdk, owner, session) = setup();
        let old = session.automation_handle().clone();
        let submit = |h: &Handle, r: TurnRequest| {
            if scoped {
                h.submit_scoped(r, &scope)
            } else {
                h.submit_bound(r, Some(serde_json::json!({"account":"a"})))
            }
        };
        let first = submit(&old, request()).unwrap();
        let next = TurnRequest {
            operation: OperationId::new("op-next").unwrap(),
            ..request()
        };
        owner.takeover(&key(), 2).unwrap();
        assert_eq!(submit(&old, request()), Ok(first.clone()));
        assert_eq!(submit(&old, next.clone()), Err(Error::Fenced));
        assert!(matches!(old.attach_runner_epoch(2), Err(Error::Fenced)));
        let current = sdk.local_session(SessionSpec::Resume(key())).unwrap();
        assert_eq!(run(current.events(first.cursor)).unwrap().count(), 0);
        assert!(submit(current.automation_handle(), next).is_ok());
    }
}

#[test]
fn conflict_by_kind() {
    let (_, _, s) = setup();
    let mut r = request();
    run(s.submit(r.clone())).unwrap();
    r.turn = Turn::Steering("hello".into());
    assert_eq!(run(s.submit(r)), Err(Error::OperationConflict))
}
#[test]
fn negotiation() {
    let mut c = config();
    c.version = (2, 0);
    assert!(matches!(run(Sdk::open(c)), Err(Error::IncompatibleVersion)));
    let mut c = config();
    c.required.push(Capability::Execution);
    assert!(matches!(run(Sdk::open(c)), Err(Error::Unsupported)));
    assert!(OperationId::new(&"雪".repeat(43)).is_err())
}
#[test]
fn session_identity() {
    let (sdk, _, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    assert!(matches!(
        run(sdk.session(SessionSpec::Create(key()))),
        Err(Error::AlreadyExists)
    ));
    let mut k = key();
    k.generation += 1;
    assert!(matches!(
        run(sdk.session(SessionSpec::Resume(k))),
        Err(Error::UnknownSession)
    ));
    let attached = run(sdk.session(SessionSpec::Resume(key()))).unwrap();
    assert!(matches!(
        run(attached.lookup(r.operation)),
        Ok(OperationState::Admitted(_))
    ))
}
#[test]
fn uncertain_is_not_reexecuted() {
    let (_, o, s) = setup();
    let r = request();
    let id = r.operation.clone();
    assert_eq!(run(s.lookup(id.clone())), Ok(OperationState::Absent));
    let a = run(s.submit(r.clone())).unwrap();
    o.observe(&key(), 1, &id, Observation::Running).unwrap();
    o.observe(&key(), 1, &id, Observation::Uncertain).unwrap();
    assert_eq!(run(s.lookup(id)), Ok(OperationState::Uncertain));
    assert_eq!(run(s.submit(r)), Ok(a));
}
#[test]
fn frozen_resume() {
    let (_, o, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    let t = s.token(Cursor(0), 10).unwrap();
    o.observe(&key(), 1, &r.operation, Observation::Running)
        .unwrap();
    let snap = run(s.resume(t.clone())).unwrap();
    assert_eq!(snap.next, Cursor(1));
    assert_eq!(snap.prefix.len(), 1);
    assert_eq!(snap.policy_revision, 1);
    assert!(snap.capabilities.contains(&Capability::Prompt));
    o.compact(&key(), Cursor(1), SnapshotId::new("s2").unwrap())
        .unwrap();
    assert_eq!(
        run(s.resume(t)),
        Err(Error::Gap(SnapshotId::new("s2").unwrap()))
    )
}
#[test]
fn token_fences() {
    let (_, o, s) = setup();
    let t = s.token(Cursor(0), 10).unwrap();
    o.advance_to(10).unwrap();
    assert_eq!(run(s.resume(t)), Err(Error::Expired));
    let t = s.token(Cursor(0), 20).unwrap();
    o.takeover(&key(), 2).unwrap();
    assert_eq!(run(s.resume(t)), Err(Error::Fenced));
    let t = s.token(Cursor(0), 20).unwrap();
    o.authority(2, false).unwrap();
    assert_eq!(run(s.resume(t)), Err(Error::Revoked))
}
fn approval(o: &Owner, s: &Session) -> Decision {
    let r = request();
    run(s.submit(r.clone())).unwrap();
    let d = Decision {
        id: DecisionId::new("d1").unwrap(),
        operation: r.operation,
        arguments_digest: [4; 32],
        policy_revision: 1,
        allow: true,
    };
    o.request_decision(
        &key(),
        s.epoch(),
        d.id.clone(),
        d.operation.clone(),
        d.arguments_digest,
        10,
    )
    .unwrap();
    d
}

fn replaced_session() -> (Owner, Session, Session) {
    let (sdk, owner, old) = setup();
    owner.takeover(&key(), 2).unwrap();
    let current = sdk.local_session(SessionSpec::Resume(key())).unwrap();
    (owner, old, current)
}

#[test]
fn former_owner_cannot_decide_a_new_approval() {
    let (owner, old, current) = replaced_session();
    let decision = approval(&owner, &current);
    let pending = old.automation_handle().check_pending(&decision);
    let attempted = run(old.decide(decision.clone()));
    assert_eq!(attempted, Err(Error::Fenced));
    assert_eq!(pending, Err(Error::Fenced));
    assert_eq!(
        run(current.decision(decision.id.clone())),
        Ok(DecisionState::Pending)
    );
    let receipt = run(current.decide(decision.clone())).unwrap();
    assert_eq!(receipt.cursor, Cursor(3));
    assert_eq!(run(current.decide(decision)), Ok(receipt));
}

#[test]
fn former_owner_cannot_cancel_the_replacement_turn() {
    let (_, old, current) = replaced_session();
    let first = run(current.submit(request())).unwrap();
    let op = first.operation.clone();
    assert_eq!(run(old.cancel(op.clone())), Err(Error::Fenced));
    assert_eq!(run(current.events(first.cursor)).unwrap().count(), 0);
    assert_eq!(
        run(current.lookup(op.clone())),
        Ok(OperationState::Admitted(first))
    );
    let receipt = run(current.cancel(op.clone())).unwrap();
    assert_eq!(run(current.cancel(op)), Ok(receipt));
}

#[test]
fn former_owner_cannot_close_the_replacement_session() {
    let (_, old, current) = replaced_session();
    let lease = current.as_core().tool_lease().unwrap();
    assert_eq!(run(old.close()), Err(Error::Fenced));
    assert!(!lease.revoked());
    assert_eq!(run(current.submit(request())).unwrap().cursor, Cursor(1));
}

#[test]
fn former_owner_can_recover_recorded_control_receipts() {
    let (_, owner, old) = setup();
    let decision = approval(&owner, &old);
    let id = decision.operation.clone();
    let approved = run(old.decide(decision.clone())).unwrap();
    let cancelled = run(old.cancel(id.clone())).unwrap();
    owner.takeover(&key(), 2).unwrap();
    assert_eq!(run(old.decide(decision)), Ok(approved));
    assert_eq!(run(old.cancel(id)), Ok(cancelled));
}

#[test]
fn decisions() {
    let (_, o, s) = setup();
    let d = approval(&o, &s);
    let snap = run(s.resume(s.token(Cursor(0), 10).unwrap())).unwrap();
    assert_eq!(snap.pending, vec![d.id.clone()]);
    let a = run(s.decide(d.clone())).unwrap();
    assert_eq!(run(s.decision(d.id.clone())), Ok(DecisionState::Consumed));
    assert_eq!(run(s.decide(d)), Ok(a))
}
#[test]
fn revocation() {
    let (_, o, s) = setup();
    let d = approval(&o, &s);
    o.authority(2, false).unwrap();
    assert_eq!(run(s.decide(d.clone())), Err(Error::Revoked));
    assert_eq!(run(s.decision(d.id)), Ok(DecisionState::Rejected))
}
#[test]
fn stale_arguments() {
    let (_, o, s) = setup();
    let mut d = approval(&o, &s);
    d.arguments_digest[0] += 1;
    assert_eq!(run(s.decide(d)), Err(Error::Revoked))
}
#[test]
fn decision_expiry() {
    let (_, o, s) = setup();
    let d = approval(&o, &s);
    o.advance_to(10).unwrap();
    assert_eq!(run(s.decision(d.id)), Ok(DecisionState::Expired))
}
#[test]
fn cancellation() {
    let (_, o, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    let id = r.operation;
    o.observe(&key(), 1, &id, Observation::Running).unwrap();
    let a = run(s.cancel(id.clone())).unwrap();
    assert_eq!(run(s.cancel(id.clone())), Ok(a));
    assert_eq!(run(s.lookup(id.clone())), Ok(OperationState::Running));
    assert_eq!(run(s.close()), Err(Error::Closing));
    o.observe(&key(), 1, &id, Observation::Settled("cancelled".into()))
        .unwrap();
    run(s.close()).unwrap();
    run(s.close()).unwrap();
    assert_eq!(run(s.submit(request())), Err(Error::Closed))
}
#[test]
fn bounded() {
    let (_, o, s) = setup();
    for i in 0..22 {
        let operation = OperationId::new(&format!("o{i}")).unwrap();
        run(s.submit(TurnRequest {
            operation: operation.clone(),
            turn: request().turn,
        }))
        .unwrap();
        o.observe(&key(), 1, &operation, Observation::Running)
            .unwrap();
        if i < 21 {
            o.observe(&key(), 1, &operation, Observation::Settled("done".into()))
                .unwrap();
        }
    }
    assert_eq!(run(s.events(Cursor(0))).unwrap().count(), 64);
    assert_eq!(run(s.events(Cursor(64))).unwrap().count(), 1);
    let mut r = request();
    r.turn = Turn::Steering("\n".repeat(1 << 19));
    assert_eq!(run(s.submit(r)), Err(Error::FrameTooLarge))
}
#[test]
fn stale_attempt() {
    let (_, o, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    o.takeover(&key(), 2).unwrap();
    assert_eq!(
        o.observe(&key(), 1, &r.operation, Observation::Running),
        Err(Error::Fenced)
    )
}
#[test]
fn close_fence() {
    let (_, _, s) = setup();
    run(s.submit(request())).unwrap();
    assert_eq!(run(s.close()), Err(Error::Closing));
    assert_eq!(run(s.submit(request())), Err(Error::Closing))
}
#[test]
fn gap() {
    let (_, o, s) = setup();
    run(s.submit(request())).unwrap();
    let id = SnapshotId::new("s2").unwrap();
    o.compact(&key(), Cursor(1), id.clone()).unwrap();
    assert!(matches!(run(s.events(Cursor(0))),Err(Error::Gap(x)) if x==id));
    let mut r = request();
    r.operation = OperationId::new("op2").unwrap();
    assert_eq!(run(s.submit(r)).unwrap().cursor, Cursor(2))
}
#[test]
fn cross_owner() {
    let (_, _, s) = setup();
    let (_, _, other) = setup();
    assert_eq!(
        run(other.resume(s.token(Cursor(0), 10).unwrap())),
        Err(Error::Fenced)
    )
}
#[test]
fn denied() {
    let (_, o, s) = setup();
    let mut d = approval(&o, &s);
    d.allow = false;
    run(s.decide(d.clone())).unwrap();
    assert_eq!(run(s.decision(d.id)), Ok(DecisionState::Rejected))
}
#[test]
fn escaped_limit() {
    let (_, _, s) = setup();
    let mut r = request();
    r.turn = Turn::Steering("\n".repeat(1 << 19));
    assert_eq!(run(s.submit(r)), Err(Error::FrameTooLarge))
}
#[test]
fn missing_capability() {
    let mut c = config();
    c.required.push(Capability::Execution);
    assert!(matches!(run(Sdk::open(c)), Err(Error::Unsupported)))
}
#[test]
fn no_unknown_resume() {
    let sdk = run(Sdk::open(config())).unwrap();
    assert!(matches!(
        run(sdk.session(SessionSpec::Resume(key()))),
        Err(Error::UnknownSession)
    ))
}
#[test]
fn revoked_admission() {
    let (_, o, s) = setup();
    o.authority(2, false).unwrap();
    assert_eq!(run(s.submit(request())), Err(Error::Revoked))
}
#[test]
fn queue_capacity() {
    let (_, _, s) = setup();
    let r = request();
    let first = run(s.submit(r.clone())).unwrap();
    for i in 1..32 {
        run(s.submit(TurnRequest {
            operation: OperationId::new(&format!("o{i}")).unwrap(),
            turn: request().turn,
        }))
        .unwrap();
    }
    assert_eq!(run(s.submit(r)), Ok(first));
    assert_eq!(
        run(s.submit(TurnRequest {
            operation: OperationId::new("extra").unwrap(),
            turn: request().turn
        })),
        Err(Error::QueueFull)
    );
}
#[test]
fn policy_identity() {
    let (_, owner, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    owner.authority(2, true).unwrap();
    assert_eq!(run(s.submit(r)), Err(Error::OperationConflict));
}

#[test]
fn policy_change_blocks_old_admission() {
    let (_, owner, s) = setup();
    let r = request();
    run(s.submit(r.clone())).unwrap();
    owner.authority(2, true).unwrap();
    assert_eq!(
        owner.observe(&key(), 1, &r.operation, Observation::Running),
        Err(Error::Revoked)
    );
}
#[test]
fn epoch_change_fences_interrupted_execution() {
    for attach in [false, true] {
        let (_, owner, s) = setup();
        let r = request();
        run(s.submit(r.clone())).unwrap();
        owner
            .observe(&key(), 1, &r.operation, Observation::Running)
            .unwrap();
        if attach {
            owner
                .session(SessionSpec::Resume(key()))
                .unwrap()
                .attach_epoch(2)
                .unwrap();
        } else {
            owner.takeover(&key(), 2).unwrap();
        }
        assert_eq!(
            run(s.lookup(r.operation.clone())),
            Ok(OperationState::Uncertain)
        );
        assert_eq!(
            owner.observe(&key(), 2, &r.operation, Observation::Running),
            Err(Error::Invalid)
        );
    }
}

#[test]
fn paging_preserves_end_at_event_and_byte_limits() {
    for (n, size) in [(22, 4), (2, 600_000)] {
        let (_, o, s) = setup();
        for i in 0..n {
            let id = OperationId::new(&format!("o{i}")).unwrap();
            run(s.submit(TurnRequest {
                operation: id.clone(),
                turn: request().turn,
            }))
            .unwrap();
            o.observe(&key(), 1, &id, Observation::Running).unwrap();
            o.observe(&key(), 1, &id, Observation::Settled("a".repeat(size)))
                .unwrap();
        }
        let token = s.token(Cursor(0), 10).unwrap();
        run(s.submit(request())).unwrap();
        let first = run(s.resume(token)).unwrap();
        assert!(first.next.0 < n * 3);
        let continuation = first.continuation.unwrap();
        let last = run(s.resume(continuation.clone())).unwrap();
        assert_eq!(last.next, Cursor(n * 3));
        assert!(last.continuation.is_none());
        o.advance_to(10).unwrap();
        assert_eq!(run(s.resume(continuation)), Err(Error::Expired));
    }
}
#[test]
fn cancel_while_closing() {
    let (_, _, s) = setup();
    let id = run(s.submit(request())).unwrap().operation;
    assert_eq!(run(s.close()), Err(Error::Closing));
    let receipt = run(s.cancel(id.clone())).unwrap();
    assert_eq!(run(s.cancel(id.clone())), Ok(receipt));
    assert!(matches!(
        run(s.lookup(id)),
        Ok(OperationState::Terminal { .. })
    ));
    run(s.close()).unwrap();
}
