#![cfg(unix)]
#[path = "coordination_reference/runtime_fixture.rs"]
mod runtime_fixture;
use runtime_fixture::*;
use waing_host::coordination::{
    approvals::*,
    pyjson::{self, Json},
    store::Error::{Conflict, Value},
};
fn args() -> Json {
    Json::map([("path", Json::text("é"))])
}
fn request(call: &Json) -> ApprovalRequest<'_> {
    ApprovalRequest {
        tool_name: "read",
        argument_fingerprint: item(call, "argument_fingerprint"),
        effects: &["read"],
        safe_context: Json::map([("label", Json::text("test"))]),
    }
}
#[test]
fn grant_requires_exact_scope_and_effect_subset() {
    let mut call = serde_json::json!({"attempt_id":"a","task_id":"t","worker_id":"w","generation":"1","tool":"read","server":null,"operation":"read","target":"here","call_id":"call","argument_fingerprint":"hash","effects":["read"]});
    let j = |v: &serde_json::Value| pyjson::loads(&v.to_string()).unwrap();
    let mut grant = call.clone();
    grant["scope"] = "once".into();
    assert!(grant_covers(&j(&grant), &j(&call)));
    for key in [
        "attempt_id",
        "generation",
        "tool",
        "server",
        "operation",
        "target",
        "call_id",
        "argument_fingerprint",
    ] {
        let mut other = call.clone();
        other[key] = "other".into();
        assert!(!grant_covers(&j(&grant), &j(&other)));
    }
    grant["scope"] = "task".into();
    call["attempt_id"] = "new".into();
    call["call_id"] = "new".into();
    assert!(grant_covers(&j(&grant), &j(&call)));
    call["effects"] = serde_json::json!(["write"]);
    assert!(!grant_covers(&j(&grant), &j(&call)));
}
#[test]
fn task_decision_matches_python_and_reuses_grant() {
    let f = Fixture::new();
    let s = &f.store;
    let broker = WorkerApprovalBroker::new(s, || f.worker.clone(), |_| true);
    let call = broker
        .bind_call("read", &args(), "call", &["read"], None)
        .unwrap();
    let response = broker
        .request(Some(&call), &request(&call), || {
            let page = s.pending_approvals(&f.parent, 1, None).unwrap();
            let id = item(&page.items[0], "id");
            assert_eq!(item(page.items[0].get("body").unwrap(), "tool"), "read");
            assert_eq!(f.sql("SELECT state FROM attempts"), "waiting_approval");
            s.decide_from_user(id, "task", "input").unwrap();
            s.decide_from_user(id, "task", "input").unwrap();
            assert_eq!(
                s.decide_from_user(id, "deny", "other"),
                Err(Conflict("approval_already_decided".into()))
            );
            false
        })
        .unwrap();
    assert_eq!(response, ApprovalResponse::Once);
    assert_eq!(f.rows("SELECT json_array(a.state,a.decision,json_extract(a.body,'$.argument_fingerprint'),json_extract(g.body,'$.scope'),g.consumed,t.state,w.state,json_extract(a.body,'$.safe_context.label'),a.created_sequence) FROM approvals a,grants g,tasks t,attempts w"),serde_json::from_str::<serde_json::Value>(include_str!("coordination_reference/approvals_reference.json")).unwrap());
    let next = broker
        .bind_call("read", &args(), "next", &["read"], None)
        .unwrap();
    assert_eq!(
        broker
            .request(Some(&next), &request(&next), || panic!())
            .unwrap(),
        ApprovalResponse::Once
    );
}
#[test]
fn cancellation_denial_and_replay_restore_only_after_last_pending() {
    let f = Fixture::new();
    let s = &f.store;
    let broker = WorkerApprovalBroker::new(s, || f.worker.clone(), |_| true);
    assert_eq!(
        s.pending_approvals(&f.worker, 129, None).unwrap_err(),
        Value("invalid_page_limit".into())
    );
    assert_eq!(
        s.decide_from_user("x", "bad", " "),
        Err(Value("invalid_text".into()))
    );
    assert_eq!(
        s.decide_from_user("x", "bad", "u"),
        Err(Value("invalid_approval_scope".into()))
    );
    let call = broker
        .bind_call("read", &args(), "call", &["read"], None)
        .unwrap();
    assert_eq!(
        broker.request(None, &request(&call), || panic!()).unwrap(),
        ApprovalResponse::Deny
    );
    let mut wrong = request(&call);
    wrong.effects = &["write"];
    assert_eq!(
        broker.request(Some(&call), &wrong, || panic!()).unwrap(),
        ApprovalResponse::Deny
    );
    assert_eq!(
        broker
            .request(Some(&call), &request(&call), || true)
            .unwrap(),
        ApprovalResponse::Deny
    );
    assert_eq!(f.sql("SELECT state FROM approvals"), "cancelled");
    assert_eq!(
        broker
            .request(Some(&call), &request(&call), || false)
            .unwrap(),
        ApprovalResponse::Deny
    );
    assert_eq!(f.sql("SELECT state FROM tasks"), "active");
    let changed = broker
        .bind_call("read", &Json::Null, "call", &["read"], None)
        .unwrap();
    assert_eq!(
        broker.request(Some(&changed), &request(&changed), || panic!()),
        Err(Conflict("request_payload_changed".into()))
    );
    let c = broker
        .bind_call("read", &args(), "second", &["read"], None)
        .unwrap();
    let mut polls = 0;
    let answer = broker
        .request(Some(&c), &request(&c), || {
            polls += 1;
            if polls == 1 {
                return false;
            }
            assert_eq!(polls, 2);
            let other = broker
                .bind_call("read", &args(), "third", &["read"], None)
                .unwrap();
            broker
                .request(Some(&other), &request(&other), || {
                    let page = s.pending_approvals(&f.parent, 1, None).unwrap();
                    let second = s
                        .pending_approvals(&f.parent, 1, page.next_cursor.as_deref())
                        .unwrap();
                    assert_ne!(page.items, second.items);
                    true
                })
                .unwrap();
            assert_eq!(f.sql("SELECT state FROM attempts"), "waiting_approval");
            assert_eq!(f.sql("SELECT state FROM tasks"), "waiting_approval");
            let page = s.pending_approvals(&f.parent, 1, None).unwrap();
            s.decide_from_user(item(&page.items[0], "id"), "deny", "user")
                .unwrap();
            false
        })
        .unwrap();
    assert_eq!(answer, ApprovalResponse::Deny);
    assert_eq!(f.sql("SELECT state FROM tasks"), "active");
}
#[test]
fn once_rechecks_grant_and_never_replays_permission() {
    for admitted in [true, false] {
        let f = Fixture::new();
        let ok = std::cell::Cell::new(true);
        let broker = WorkerApprovalBroker::new(&f.store, || f.worker.clone(), |_| ok.get());
        let call = broker
            .bind_call("read", &args(), "call", &["read"], None)
            .unwrap();
        let answer = broker
            .request(Some(&call), &request(&call), || {
                f.store
                    .decide_from_user(&f.sql("SELECT id FROM approvals"), "once", "input")
                    .unwrap();
                ok.set(admitted);
                false
            })
            .unwrap();
        assert_eq!(
            answer,
            if admitted {
                ApprovalResponse::Once
            } else {
                ApprovalResponse::Deny
            }
        );
        assert_eq!(
            broker
                .request(Some(&call), &request(&call), || false)
                .unwrap(),
            ApprovalResponse::Deny
        );
    }
}

#[test]
fn structured_target_survives_sorted_storage_and_task_grant() {
    let f = Fixture::new();
    let broker = WorkerApprovalBroker::new(&f.store, || f.worker.clone(), |_| true);
    let scope = pyjson::loads(
        r#"{"server":"db","operation":"read","generation":"1","target":{"z":2,"a":1}}"#,
    )
    .unwrap();
    let call = broker
        .bind_call("read", &args(), "read", &["read"], Some(&scope))
        .unwrap();
    let response = broker
        .request(Some(&call), &request(&call), || {
            f.store
                .decide_from_user(&f.sql("SELECT id FROM approvals"), "task", "user")
                .unwrap();
            false
        })
        .unwrap();
    assert_eq!(response, ApprovalResponse::Once);
    let changed = pyjson::loads(
        r#"{"server":"db","operation":"read","generation":"1","target":{"a":1,"z":3}}"#,
    )
    .unwrap();
    let other = broker
        .bind_call("read", &args(), "different", &["read"], Some(&changed))
        .unwrap();
    assert_eq!(
        broker
            .request(Some(&other), &request(&other), || true)
            .unwrap(),
        ApprovalResponse::Deny
    );
}

#[test]
fn frozen_resolver_arrays_do_not_match_decoded_lists() {
    let mut results = Vec::new();
    for decision in ["once", "task"] {
        let f = Fixture::new();
        let broker = WorkerApprovalBroker::new(&f.store, || f.worker.clone(), |_| true);
        let scope = pyjson::loads(
            r#"{"server":"db","operation":"read","generation":"1","target":{"paths":["x"]}}"#,
        )
        .unwrap();
        let call = broker
            .bind_call("read", &args(), "id", &["read"], Some(&scope))
            .unwrap();
        let result = broker
            .request(Some(&call), &request(&call), || {
                f.store
                    .decide_from_user(&f.sql("SELECT id FROM approvals"), decision, "input")
                    .unwrap();
                false
            })
            .unwrap();
        results.push((result, f.sql("SELECT CAST(count(*) AS TEXT) FROM grants")));
    }
    assert_eq!(results, vec![(ApprovalResponse::Deny, "0".to_owned()); 2]);
}

#[test]
fn numeric_target_comparison_preserves_large_integer_precision() {
    let mut grant=pyjson::loads(r#"{"scope":"task","worker_id":"w","task_id":"t","generation":"1","tool":"read","server":"db","operation":"read","target":1}"#).unwrap();
    let mut call = grant.clone();
    if let Json::Map(m) = &mut call {
        pyjson::set(m, "target", Json::Float(1.0))
    }
    assert!(grant_covers(&grant, &call));
    if let Json::Map(m) = &mut grant {
        pyjson::set(m, "target", Json::int(9007199254740993))
    }
    if let Json::Map(m) = &mut call {
        pyjson::set(m, "target", Json::Float(9007199254740992.0))
    }
    assert!(!grant_covers(&grant, &call));
}
