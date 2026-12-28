#![cfg(any(target_os = "linux", target_os = "macos"))]
use waing_bots_host::supervisor::{Outcome, Supervisor};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use waing_host::*;

#[path = "support/matched_runner.rs"]
mod matched_runner;
use matched_runner::runner;
#[path = "support/parity_proof.rs"]
mod parity_proof;

#[test]
fn same_turn_both_routes() {
    paired("allow")
}
#[test]
fn denied_both_routes() {
    paired("deny")
}
#[test]
fn cancelled_both_routes() {
    paired("cancel")
}

#[test]
fn mid_turn_cancel_both_routes() {
    paired("mid_cancel")
}
fn paired(mode: &str) {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = runner();
    let host = waing_bots_host::open(root.path()).unwrap();
    let supervisor = Supervisor::offline_scenario(&host, mode).unwrap();
    let (a, mut child) = supervisor.launch(&runner).unwrap();
    let first_pid = child.id();
    let engine = root.path().join("bots/engines").join(&a.session).join("sdk.sqlite3");
    let key = SessionKey {
        id: SessionId::new(&a.session).unwrap(),
        generation: 1,
    };
    let dir = tempfile::tempdir().unwrap();
    let owner = Owner::open_persistent(
        dir.path(),
        Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let session = owner.session(SessionSpec::Create(key)).unwrap();
    let actor = waing_bots_wire::Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    };
    let req = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn","expected_revision":0,"major":1,"target":actor.bot,"payload":"hello"});
    let request = TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    };
    let fixture = runtime::Offline::scenario(mode).unwrap();
    let direct = fixture.run(&session, 1, request.clone(), None).unwrap();
    let calls = fixture.calls();
    let replay = fixture.run(&session, 1, request, None).unwrap();
    assert_eq!(direct, replay);
    assert_eq!(fixture.calls(), calls);
    let first = supervisor.admit(&a, &actor, &req);
    let before = fixture_observation(root.path(), &a.session);
    child.kill().unwrap();
    child.wait().unwrap();
    let journal = parity_proof::identity(&engine);
    let mut child = supervisor.recover_detached(&a, &runner).unwrap();
    let resumed_pid = child.id();
    let retry = supervisor.admit(&a, &actor, &req);
    let result = supervisor.reconcile(&a);
    let after = fixture_observation(root.path(), &a.session);
    child.kill().unwrap();
    child.wait().unwrap();
    let receipt = first.unwrap();
    let retry = retry.unwrap();
    assert_eq!(retry, receipt);
    assert_eq!(receipt["cursor"], direct.cursor.0);
    assert_eq!(receipt["operation_id"], direct.operation.as_str());
    if mode == "mid_cancel" {
        assert_eq!(
            before["fixture_calls"], 1,
            "cancellation must arrive inside a running tool"
        );
    }
    assert_eq!(
        result.unwrap(),
        Outcome::Attached {
            cursor: if mode == "mid_cancel" { 4 } else { 3 }
        }
    );
    let stored = supervisor.settlement(&a, "op1").unwrap().unwrap();
    let OperationState::Terminal { result, cursor } = session.lookup(direct.operation.clone()).unwrap() else {
        panic!("SDK did not complete")
    };
    assert_eq!(stored, result);
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        fixture.calls(),
        usize::from(matches!(mode, "allow" | "mid_cancel"))
    );
    assert_eq!(
        before["fixture_calls"],
        fixture.calls(),
        "native tool call count before restart"
    );
    assert_eq!(after["fixture_calls"], 0, "retry ran the tool again");
    let events: Vec<_> = session
        .events(Cursor(0))
        .unwrap()
        .map(|event| {
            let e = event.unwrap();
            let kind = match e.kind {
                EventKind::Accepted => "accepted",
                EventKind::Running => "running",
                EventKind::Settled => "settled",
                EventKind::CancelRequested => "cancel_requested",
                _ => panic!("unexpected SDK event"),
            };
            json!([e.cursor.0, e.operation, kind])
        })
        .collect();
    assert_eq!(before["events"], json!(events));
    assert_eq!(after["events"], before["events"]);
    check_trace(mode, &trace, &before);
    assert_eq!(cursor.0 as usize, events.len());
    let (published, committed) = parity_proof::publication(root.path(), &a.session);
    assert_eq!(committed, events);
    assert_eq!(published, cursor.0);
    assert_ne!(first_pid, resumed_pid);
    let resumed_journal = parity_proof::identity(&engine);
    assert_eq!(journal, resumed_journal);

    // Both routes must retain the same acknowledged cursor after closing.
    session.acknowledge(1, cursor).unwrap();
    drop(session);
    drop(owner);
    let sdk = dir.path().join("sdk.sqlite3");
    let direct_journal = parity_proof::identity(&sdk);
    assert_ne!(direct_journal, journal);
    let direct_ack = parity_proof::ack(&sdk, &a.session);
    let bots_ack = parity_proof::ack(&engine, &a.session);
    assert_eq!((direct_ack, bots_ack), (cursor.0, cursor.0));
    parity_proof::record(mode, &runner, json!({
        "direct": {
            "session": a.session, "pid": std::process::id(), "journal": direct_journal,
            "calls": calls, "replay_calls": fixture.calls() - calls,
            "events": events, "cursor": cursor, "ack": direct_ack,
            "receipt": {"operation_id": direct.operation, "cursor": direct.cursor},
            "replay_receipt": {"operation_id": replay.operation, "cursor": replay.cursor},
            "outcome": trace
        },
        "bots": {
            "session": a.session, "pid": first_pid, "resumed_pid": resumed_pid,
            "journal": journal, "resumed_journal": resumed_journal,
            "calls": before["fixture_calls"], "replay_calls": after["fixture_calls"],
            "before": before["events"], "after": after["events"], "events": committed,
            "cursor": published, "ack": bots_ack,
            "receipt": {"operation_id": receipt["operation_id"], "cursor": receipt["cursor"]},
            "replay_receipt": {"operation_id": retry["operation_id"], "cursor": retry["cursor"]},
            "outcome": serde_json::from_str::<Value>(&stored).unwrap()
        }
    }));
}

fn check_trace(mode: &str, trace: &Value, before: &Value) {
    assert_eq!(trace["cancelled"], matches!(mode, "cancel" | "mid_cancel"));
    if mode == "mid_cancel" {
        assert_eq!(before["events"][2][2], "cancel_requested");
        assert_eq!(trace["transcript"][2]["is_error"], true);
        return;
    }
    if mode == "cancel" {
        assert_eq!(trace["transcript"][1]["stop_reason"], "aborted");
        return;
    }
    assert_eq!(trace["transcript"][2]["is_error"], mode == "deny");
    assert_eq!(
        trace["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "toolResult")
            .count(),
        1
    );
    assert_eq!(trace["result"], "done");
    assert_eq!(trace["events"][0], "agent_start");
    assert_eq!(trace["transcript"][0]["role"], "user");
}

#[path = "support/observation.rs"]
mod observation;
use observation::fixture_observation;

// J1: client death at each durable boundary of a turn. A child copy of this test
// executable is the SDK client. It persists the turn up to one boundary and then
// exits without any shutdown: after the turn is accepted, after it is marked
// running (dispatched), or after it is settled. A fresh client then reopens the
// same profile and retries the same operation. Exactly one tool call may happen
// in total for an accepted turn, none more for a dispatched or settled one, and
// the settled result must equal the result the Bots route stores for the same
// fixture turn.
const J1_CHILD: &str = "WAING_TEST_J1_CHILD";
fn j1_config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    }
}
fn j1_request() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    }
}
fn j1_key() -> SessionKey {
    SessionKey {
        id: SessionId::new("j1session").unwrap(),
        generation: 1,
    }
}
/// Runs in the child: persist up to `boundary`, record the tool calls, then die.
fn j1_child(dir: &std::path::Path, boundary: &str) -> ! {
    let owner = Owner::open_persistent(dir, j1_config()).unwrap();
    let (session, epoch) = owner.session_with_epoch(SessionSpec::Create(j1_key())).unwrap();
    let fixture = runtime::Offline::scenario("allow").unwrap();
    match boundary {
        "accepted" => {
            session.submit_bound(j1_request(), None).unwrap();
        }
        "running" => {
            session.submit_bound(j1_request(), None).unwrap();
            owner
                .observe(&j1_key(), epoch, &j1_request().operation, Observation::Running)
                .unwrap();
        }
        "settled" => {
            fixture.run(&session, epoch, j1_request(), None).unwrap();
        }
        _ => unreachable!(),
    }
    std::fs::write(dir.join("calls"), fixture.calls().to_string()).unwrap();
    std::process::exit(73)
}
fn j1_bots_result() -> String {
    // The Bots route for the same fixture turn, with the engine child killed
    // after admission and recovered (as in same_turn_both_routes).
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = runner();
    let host = waing_bots_host::open(root.path()).unwrap();
    let supervisor = Supervisor::offline_scenario(&host, "allow").unwrap();
    let (a, mut child) = supervisor.launch(&runner).unwrap();
    let bot = "b".repeat(32);
    let actor = waing_bots_wire::Actor {
        bot: bot.clone(),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    };
    let req = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn","expected_revision":0,"major":1,"target":bot,"payload":"hello"});
    supervisor.admit(&a, &actor, &req).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let mut child = supervisor.recover_detached(&a, &runner).unwrap();
    supervisor.reconcile(&a).unwrap();
    let stored = supervisor.settlement(&a, "op1").unwrap().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    stored
}
fn client_death(boundary: &str) {
    let name = format!("client_death_after_{boundary}");
    if let Some(dir) = std::env::var_os(J1_CHILD) {
        j1_child(std::path::Path::new(&dir), boundary)
    }
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--test-threads=1"])
        .env(J1_CHILD, dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73), "the client did not die at {boundary}");
    let before: usize = std::fs::read_to_string(dir.path().join("calls"))
        .unwrap()
        .parse()
        .unwrap();
    let settled_before = (boundary == "settled").then(|| {
        let owner = Owner::open_persistent(dir.path(), j1_config()).unwrap();
        let session = owner.session(SessionSpec::Resume(j1_key())).unwrap();
        match session.lookup(j1_request().operation).unwrap() {
            OperationState::Terminal { result, .. } => result,
            other => panic!("settled turn reopened as {other:?}"),
        }
    });
    // A fresh client on the same profile retries the same operation.
    let owner = Owner::open_persistent(dir.path(), j1_config()).unwrap();
    let (session, epoch) = owner.session_with_epoch(SessionSpec::Resume(j1_key())).unwrap();
    let state = session.lookup(j1_request().operation).unwrap();
    let retry_fixture = runtime::Offline::scenario("allow").unwrap();
    let retry = retry_fixture.run(&session, epoch, j1_request(), None);
    let after = session.lookup(j1_request().operation).unwrap();
    let total = before + retry_fixture.calls();
    match boundary {
        "accepted" => {
            assert_eq!(before, 0, "no tool call before dispatch");
            assert!(matches!(state, OperationState::Admitted(_)), "reopened as {state:?}");
            assert!(retry.is_ok(), "an undispatched turn must run on retry: {retry:?}");
            assert_eq!(total, 1, "exactly one tool call for an accepted turn");
        }
        "running" => {
            assert_eq!(before, 0);
            assert!(
                matches!(state, OperationState::Uncertain | OperationState::Running),
                "reopened as {state:?}"
            );
            assert_eq!(retry_fixture.calls(), 0, "a dispatched turn is never re-executed");
            assert!(
                !matches!(after, OperationState::Terminal { .. }),
                "an uncertain turn must not settle without reconciliation: {after:?}"
            );
        }
        "settled" => {
            assert_eq!(before, 1);
            assert_eq!(retry_fixture.calls(), 0, "a settled turn is never re-executed");
            assert!(retry.is_ok(), "{retry:?}");
        }
        _ => unreachable!(),
    }
    if boundary != "running" {
        let OperationState::Terminal { result, .. } = after else {
            panic!("turn did not settle after recovery: {after:?}")
        };
        if let Some(prior) = settled_before {
            assert_eq!(result, prior, "the settled result changed after recovery");
        }
        assert_eq!(result, j1_bots_result(), "direct and Bots routes differ");
    }
}
#[test]
fn client_death_after_accepted() {
    client_death("accepted")
}
#[test]
fn client_death_after_running() {
    client_death("running")
}
#[test]
fn client_death_after_settled() {
    client_death("settled")
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
