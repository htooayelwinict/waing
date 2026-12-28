//! Native recovery boundaries that cannot be selected by an external client.
use super::{Attempt, CandidateSnapshot, Outcome, Supervisor};
use crate::supervisor::ACK_WRITES;
use serde_json::{Value, json};
use std::{cell::Cell, os::unix::fs::PermissionsExt, process::Child};

#[path = "matched_runner.rs"]
mod matched_runner;
#[path = "observation.rs"]
mod observation;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Idle,
    Armed,
    Altered,
}

thread_local! {
    static STAGE: Cell<Stage> = const { Cell::new(Stage::Idle) };
    static APPEND_PROBES: Cell<Option<usize>> = const { Cell::new(None) };
    static APPEND_AGAIN: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn after_probe(s: &Supervisor, a: &Attempt) {
    if let Some(count) = APPEND_PROBES.get() {
        APPEND_PROBES.set(Some(count + 1));
        if count == 0 {
            admit(s, a, 2);
        } else if count == 1 && APPEND_AGAIN.take() {
            admit(s, a, 3);
        }
    }
}

pub(super) fn before_verify(candidate: &mut CandidateSnapshot) {
    if STAGE.get() != Stage::Armed {
        return;
    }
    assert_eq!(candidate.start, 0);
    let last = candidate.rows.last_mut().unwrap();
    assert_eq!((last.number, last.kind.as_str()), (3, "settled"));
    let raw = last.result.as_mut().unwrap();
    let mut trace: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(trace["result"], "done");
    trace["result"] = json!("different");
    *raw = trace.to_string();
    STAGE.set(Stage::Altered);
}

pub(super) fn after_verify() {
    // A refusal later in publish would mask a missing end-hash comparison.
    assert_ne!(STAGE.get(), Stage::Altered, "host verifier accepted changed result");
}

struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn admit(s: &Supervisor, a: &Attempt, n: usize) -> Value {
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
    let request = json!({"generation":1,"method":"submit","operation_id":format!("op{n}"),
        "turn_id":format!("turn{n}"),"expected_revision":n-1,"major":1,
        "target":actor.bot,"payload":"hello"});
    s.admit(a, &actor, &request).unwrap()
}

fn launch() -> (tempfile::TempDir, Supervisor, Attempt, Runner) {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = crate::open(root.path()).unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    let (a, child) = s.launch(&matched_runner::runner()).unwrap();
    (root, s, a, Runner(child))
}

#[test]
#[ignore = "requires an explicit native runner"]
fn host_end_hash_rejects_changed_staged_result() {
    let (root, s, a, live) = launch();
    let receipt = admit(&s, &a, 1);
    let publication = || -> (i64, i64) {
        s.host.connection().unwrap().query_row(
            "SELECT cursor,(SELECT count(*) FROM engine_events) FROM engine_attempts WHERE session=?",
            [&a.session], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap()
    };
    let observe = || observation::fixture_observation(root.path(), &a.session);
    let before = observe();
    assert_eq!(before["fixture_calls"], 1);
    ACK_WRITES.set(0);
    STAGE.set(Stage::Armed);
    assert_eq!(s.reconcile(&a).unwrap_err().code, "recovery_required");
    assert_eq!(STAGE.replace(Stage::Idle), Stage::Altered);
    assert_eq!(publication(), (0, 0));
    assert_eq!(ACK_WRITES.get(), 0);
    assert_eq!(s.settlement(&a, "op1").unwrap(), None);
    assert_eq!(observe(), before);

    assert_eq!(admit(&s, &a, 1), receipt);
    assert_eq!(s.reconcile(&a).unwrap(), Outcome::Attached { cursor: 3 });
    assert_eq!(publication(), (3, 3));
    assert_eq!(ACK_WRITES.get(), 1);
    let result = s.settlement(&a, "op1").unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&result).unwrap()["result"], "done");
    assert_eq!(observe()["fixture_calls"], 1);
    drop(live);
    let journal = root.path().join("bots/engines").join(&a.session).join("sdk.sqlite3");
    let ack: i64 = rusqlite::Connection::open(journal).unwrap().query_row(
        "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(ack, 3);
}

#[test]
#[ignore = "requires an explicit native runner"]
fn a_second_append_stops_before_publication_or_ack() {
    let (_root, s, a, _live) = launch();
    admit(&s, &a, 1);
    ACK_WRITES.set(0);
    APPEND_PROBES.set(Some(0));
    APPEND_AGAIN.set(true);
    let result = s.reconcile_owned(&a);
    let probes = APPEND_PROBES.take();
    APPEND_AGAIN.set(false);
    assert_eq!(result.unwrap_err().code, "recovery_required");
    assert_eq!(probes, Some(2));
    assert_eq!(ACK_WRITES.get(), 0);
    let state: (i64, i64) = s.host.connection().unwrap().query_row(
        "SELECT cursor,(SELECT count(*) FROM engine_events) FROM engine_attempts WHERE session=?",
        [&a.session], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(state, (0, 0));
}

#[test]
#[ignore = "requires an explicit native runner"]
fn fresh_snapshot_after_one_append_between_probes() {
    let (root, s, a, _live) = launch();
    admit(&s, &a, 1);
    ACK_WRITES.set(0);
    APPEND_PROBES.set(Some(0));
    // Isolate the snapshot reader. The public entry point also locks local
    // admissions, as covered by admission_cannot_cross_recovery_snapshot.
    // Here a real second admission advances the runner after the first probe.
    let result = s.reconcile_owned(&a);
    let probes = APPEND_PROBES.take();
    assert_eq!(result.unwrap(), Outcome::Attached { cursor: 6 });
    assert_eq!(probes, Some(2), "one initial snapshot and one fresh attempt");
    assert_eq!(ACK_WRITES.get(), 1);
    assert!(s.settlement(&a, "op1").unwrap().is_some());
    assert!(s.settlement(&a, "op2").unwrap().is_some());
    let observed = observation::fixture_observation(root.path(), &a.session);
    assert_eq!(observed["fixture_calls"], 2);
    assert_eq!(observed["events"].as_array().unwrap().len(), 6);
}
