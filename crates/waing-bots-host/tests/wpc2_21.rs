#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::supervisor::{Attempt, Supervisor};
use waing_bots_wire::Actor;
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, process::Child};
#[path = "support/observation.rs"]
mod observation;

struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn runner() -> PathBuf {
    std::env::var_os("WAING_TEST_RUNNER").unwrap().into()
}
fn actor() -> Actor {
    Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    }
}
fn request(n: i64) -> Value {
    json!({"generation":1,"method":"submit","operation_id":format!("op{n}"),"turn_id":format!("turn{n}"),"expected_revision":n-1,"major":1,"target":actor().bot,"payload":"hello"})
}
fn start(fixture: bool) -> (tempfile::TempDir, Supervisor, Attempt, Runner) {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = waing_bots_host::open(root.path()).unwrap();
    let s = if fixture {
        Supervisor::offline_fixture(&host)
    } else {
        Supervisor::native(&host)
    }
    .unwrap();
    let (a, child) = s.launch(&runner()).unwrap();
    (root, s, a, Runner(child))
}

#[test]
fn lost_host_intent_then_changed_then_original_retry_never_repeats_a_tool() {
    let (root, s, a, child) = start(true);
    let original = s.admit(&a, &actor(), &request(1)).unwrap();
    assert_eq!(
        observation::fixture_observation(root.path(), &a.session)["fixture_calls"],
        1
    );
    drop((child, s));
    let db = rusqlite::Connection::open(root.path().join("bots/bots.sqlite3")).unwrap();
    assert_eq!(
        db.execute("DELETE FROM engine_intents WHERE op='op1'", [])
            .unwrap(),
        1
    );
    let mut changed = request(1);
    changed["payload"] = json!("changed");
    for attempt in 0..2 {
        let s = Supervisor::offline_fixture(&waing_bots_host::open(root.path()).unwrap()).unwrap();
        let a = s.attach(&a.session).unwrap();
        let _child = Runner(s.recover_detached(&a, &runner()).unwrap());
        assert_eq!(
            s.admit(&a, &actor(), &changed).unwrap_err().code,
            "operation_conflict"
        );
        if attempt == 0 {
            // WP9-12: a replacement queued after host data loss belongs to
            // its owner. Even an authenticated receipt cannot discard it.
            let pending = || {
                db.query_row(
                    "SELECT digest,body FROM engine_intents
                     WHERE session=? AND generation=? AND op='op1' AND dispatched=0
                     AND dispatch_nonce IS NULL AND receipt IS NULL AND proof IS NULL
                     AND refusal IS NULL",
                    rusqlite::params![a.session, a.generation],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                ).unwrap()
            };
            let queued = pending();
            let body: Value = serde_json::from_str(&queued.1).unwrap();
            assert_eq!(body["request"]["payload"], "changed");
            assert_eq!(
                s.admit(&a, &actor(), &request(1)).unwrap_err().code,
                "operation_conflict"
            );
            assert_eq!(pending(), queued);
            // Simulate the owner's explicit withdrawal in this fixture only.
            assert_eq!(db.execute(
                "DELETE FROM engine_intents WHERE session=? AND generation=? AND op='op1'
                 AND digest=? AND body=? AND dispatched=0 AND dispatch_nonce IS NULL
                 AND receipt IS NULL AND proof IS NULL AND refusal IS NULL",
                rusqlite::params![a.session, a.generation, queued.0, queued.1],
            ).unwrap(), 1);
        }
        assert_eq!(s.admit(&a, &actor(), &request(1)).unwrap(), original);
        s.reconcile(&a).unwrap();
        assert_eq!(
            observation::fixture_observation(root.path(), &a.session)["fixture_calls"],
            0
        );
        assert_eq!(db.query_row("SELECT count(*) FROM engine_events WHERE op='op1' AND kind IN ('settled','cancelled')",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
}

use waing_bots_host::{RecoveryState, ToolOutput};

#[test]
fn queue_after_a_lost_receipt_follows_its_output_exactly_once() {
    let (root, s, a, child) = start(true);
    s.admit(&a, &actor(), &request(1)).unwrap();
    drop(child);
    let db = rusqlite::Connection::open(root.path().join("bots/bots.sqlite3")).unwrap();
    db.execute(
        "UPDATE engine_intents SET receipt=NULL, proof=NULL WHERE op='op1'",
        [],
    )
    .unwrap();
    assert_eq!(
        s.admit(&a, &actor(), &request(2)).unwrap_err().code,
        "engine_unavailable"
    );
    assert_eq!(
        s.recovery_state(&a, &actor(), &request(1)).unwrap(),
        RecoveryState::Uncertain
    );
    assert_eq!(
        s.recovery_state(&a, &actor(), &request(2)).unwrap(),
        RecoveryState::Unsent
    );
    let mut other = actor();
    other.person = "someone else".into();
    assert_eq!(
        s.recovery_state(&a, &other, &request(2)).unwrap_err().code,
        "access_denied"
    );
    drop(s);
    for remaining in [1, 0] {
        let s = Supervisor::offline_fixture(&waing_bots_host::open(root.path()).unwrap()).unwrap();
        let a = s.attach(&a.session).unwrap();
        let _child = Runner(s.recover_detached(&a, &runner()).unwrap());
        s.reconcile(&a).unwrap();
        s.reconcile(&a).unwrap();
        assert_eq!(
            observation::fixture_observation(root.path(), &a.session)["fixture_calls"],
            remaining
        );
        let ordered: String = db.query_row("SELECT group_concat(op || ':' || kind, ',') FROM (SELECT op,kind FROM engine_events ORDER BY cursor)",[],|r|r.get(0)).unwrap();
        assert_eq!(
            ordered,
            "op1:accepted,op1:running,op1:settled,op2:accepted,op2:running,op2:settled"
        );
        assert_eq!(
            s.recovery_state(&a, &other, &request(1)).unwrap_err().code,
            "access_denied"
        );
        for i in 1..=2 {
            assert_eq!(
                s.recovery_state(&a, &actor(), &request(i)).unwrap(),
                RecoveryState::Settled {
                    tools: vec![ToolOutput::finished("ok")]
                }
            );
        }
    }
    let s = Supervisor::offline_fixture(&waing_bots_host::open(root.path()).unwrap()).unwrap();
    let a = s.attach(&a.session).unwrap();
    db.execute(
        "UPDATE engine_events SET result='forged' WHERE cursor=6",
        [],
    )
    .unwrap();
    assert_eq!(
        s.recovery_state(&a, &actor(), &request(2))
            .unwrap_err()
            .code,
        "recovery_required"
    );
}

#[test]
fn refusal_is_read_only_and_stop_remains_distinct_after_restart() {
    let (root, s, a, child) = start(false);
    s.admit(&a, &actor(), &request(1)).unwrap();
    assert_eq!(
        s.recovery_state(&a, &actor(), &request(1)).unwrap(),
        RecoveryState::Accepted
    );
    let mut refused = request(3);
    refused["expected_revision"] = json!(9);
    assert_eq!(
        s.admit(&a, &actor(), &refused).unwrap_err().code,
        "stale_revision"
    );
    let mut cancel = request(2);
    cancel["method"] = json!("cancel");
    cancel["turn_id"] = json!("turn1");
    cancel["payload"] = json!("");
    s.admit(&a, &actor(), &cancel).unwrap();
    s.reconcile(&a).unwrap();
    drop((child, s));
    let s = Supervisor::native(&waing_bots_host::open(root.path()).unwrap()).unwrap();
    let a = s.attach(&a.session).unwrap();
    for _ in 0..2 {
        assert_eq!(
            s.recovery_state(&a, &actor(), &refused).unwrap(),
            RecoveryState::Refused("stale_revision")
        );
        assert_eq!(
            s.recovery_state(&a, &actor(), &request(1)).unwrap(),
            RecoveryState::Cancelled
        );
        assert_eq!(
            s.recovery_state(&a, &actor(), &cancel).unwrap(),
            RecoveryState::Cancelled
        );
    }
    let db = rusqlite::Connection::open(root.path().join("bots/bots.sqlite3")).unwrap();
    db.execute(
        "UPDATE engine_intents SET refusal='untrusted text' WHERE op='op3'",
        [],
    )
    .unwrap();
    assert_eq!(
        s.recovery_state(&a, &actor(), &refused).unwrap_err().code,
        "recovery_required"
    );
}

#[test]
fn tool_output_keeps_utf8_edges_and_original_identity_across_rebuild() {
    use sha2::{Digest, Sha256};
    let text = format!("START{}END", "😀".repeat(40_000));
    let saved = ToolOutput::finished(&text);
    assert!(saved.truncated);
    assert_eq!(saved.byte_length, text.len());
    assert_eq!(saved.digest, format!("{:x}", Sha256::digest(&text)));
    assert!(saved.head.len() <= 64 * 1024);
    assert!(saved.head.starts_with("START😀"));
    assert!(saved.head.ends_with("😀END"));
    assert!(
        saved
            .head
            .contains("\n… output truncated when saved, 160008 bytes in total …\n")
    );
    assert!(!saved.head.contains('�'));
    assert_eq!(ToolOutput::finished(&text), saved);
    let limit = "x".repeat(64 * 1024);
    let whole = ToolOutput::finished(&limit);
    assert!(!whole.truncated);
    assert_eq!(whole.head, limit);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
