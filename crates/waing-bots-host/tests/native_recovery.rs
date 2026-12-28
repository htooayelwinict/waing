#![cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;

fn identify(path: Option<PathBuf>) -> Result<PathBuf, &'static str> {
    let path = path
        .filter(|p| p.is_absolute() && p.is_file())
        .ok_or("missing runner")?;
    let expected = std::env::current_exe().map_err(|_| "test path")?;
    let root = expected
        .ancestors()
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n == "debug" || n == "release")
        })
        .ok_or("test profile")?;
    let bundled = root.join("waing-runner");
    let bytes = std::fs::read(&path).map_err(|_| "runner unreadable")?;
    if bytes != std::fs::read(bundled).map_err(|_| "build waing-runner first")? {
        return Err("unexpected executable");
    }
    let proof = std::process::Command::new(&path)
        .arg("--identity")
        .env_clear()
        .output()
        .map_err(|_| "runner startup")?;
    if !proof.status.success() || proof.stdout != b"waing-runner engine-v1 rust-v1 1048576\n" {
        return Err("unexpected protocol");
    }
    Ok(path)
}

#[test]
fn no_implicit_child() {
    assert_eq!(identify(None), Err("missing runner"));
    assert_eq!(
        identify(Some(PathBuf::from("/missing-waing-test-runner"))),
        Err("missing runner")
    );
}

#[test]
fn unrelated_binary_rejected() {
    assert!(identify(Some(PathBuf::from("/usr/bin/true"))).is_err());
}

#[test]
fn native_identity() {
    let path = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from))
        .expect("explicit native WAING_TEST_RUNNER required");
    use sha2::{Digest, Sha256};
    eprintln!(
        "runner={} sha256={:x}",
        path.display(),
        Sha256::digest(std::fs::read(&path).unwrap())
    );
}

#[test]
fn native_restart() {
    use waing_bots_host::supervisor::Supervisor;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
    let profile = tempfile::tempdir().unwrap();
    std::fs::set_permissions(profile.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = waing_bots_host::open(profile.path()).unwrap();
    let supervisor = Supervisor::native(&host).unwrap();
    let launched = supervisor.launch(&runner);
    assert!(
        launched.is_ok(),
        "native session failed to reach ready state: {:?}",
        launched.err()
    );
    let (attempt, mut child) = launched.unwrap();
    let first = child.id();
    child.kill().unwrap();
    child.wait().unwrap();
    let journal = profile
        .path()
        .join("bots/engines")
        .join(&attempt.session)
        .join("sdk.sqlite3");
    let inode = journal.metadata().unwrap().ino();
    let mut resumed = supervisor.recover_detached(&attempt, &runner).unwrap();
    let second = resumed.id();
    resumed.kill().unwrap();
    resumed.wait().unwrap();
    assert_ne!(first, second);
    assert_eq!(journal.metadata().unwrap().ino(), inode);
    eprintln!(
        "session={} journal={inode} pid={first} resumed={second}",
        attempt.session
    );
}

fn queued_request() -> (waing_bots_wire::Actor, Value) {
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
    (actor, req)
}

#[test]
fn native_admission_replay() {
    use waing_bots_host::supervisor::{Outcome, Supervisor};
    use std::os::unix::fs::PermissionsExt;
    let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
    let profile = tempfile::tempdir().unwrap();
    std::fs::set_permissions(profile.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = waing_bots_host::open(profile.path()).unwrap();
    let supervisor = Supervisor::native(&host).unwrap();
    let (a, mut child) = supervisor.launch(&runner).unwrap();
    let (actor, req) = queued_request();
    let saved = supervisor.admit(&a, &actor, &req);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(saved.is_ok(), "missing native receipt: {saved:?}");
    let mut child = supervisor.recover_detached(&a, &runner).unwrap();
    let replay = supervisor.admit(&a, &actor, &req);
    let result = supervisor.reconcile(&a);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(saved.unwrap(), replay.unwrap());
    assert_eq!(result.unwrap(), Outcome::Attached { cursor: 1 });
    let db = rusqlite::Connection::open(
        profile
            .path()
            .join("bots/engines")
            .join(&a.session)
            .join("sdk.sqlite3"),
    )
    .unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let checkpoint: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(checkpoint["sessions"][0][1]["ack"], 1, "lost durable ACK");
}

#[test]
fn native_takeover() {
    use waing_bots_host::supervisor::{Outcome, Supervisor};
    use std::os::unix::fs::PermissionsExt;
    let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
    let profile = tempfile::tempdir().unwrap();
    std::fs::set_permissions(profile.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let (a, mut child) = {
        let host = waing_bots_host::open(profile.path()).unwrap();
        Supervisor::native(&host).unwrap().launch(&runner).unwrap()
    };
    let host = waing_bots_host::open(profile.path()).unwrap();
    let supervisor = Supervisor::native(&host).unwrap();
    let next = supervisor.attach(&a.session).unwrap();
    let attached = supervisor.reconcile(&next);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(next.epoch > a.epoch);
    assert_eq!(attached.unwrap(), Outcome::Attached { cursor: 0 });
    let db = rusqlite::Connection::open(profile.path().join("bots/bots.sqlite3")).unwrap();
    db.execute("UPDATE engine_attempts SET epoch=?", [a.epoch])
        .unwrap();
    let stale = supervisor.recover_detached(&a, &runner);
    if let Ok(mut child) = stale {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("stale epoch reopened after restart")
    }
}

use waing_bots_host::supervisor::{Attempt, Outcome, Supervisor};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, process::Child};

#[path = "support/observation.rs"]
mod observation;

struct Case {
    root: tempfile::TempDir,
    host: waing_bots_host::Host,
    a: Attempt,
    runner: PathBuf,
    child: Option<Child>,
}
impl Drop for Case {
    fn drop(&mut self) {
        self.stop()
    }
}
impl Case {
    fn start() -> Self {
        Self::new(false)
    }
    fn new(queued: bool) -> Self {
        let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = waing_bots_host::open(root.path()).unwrap();
        let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
        let (a, child) = (if queued {
            Supervisor::native(&host)
        } else {
            Supervisor::offline_fixture(&host)
        })
        .unwrap()
        .launch(&runner)
        .unwrap();
        Self {
            root,
            host,
            a,
            runner,
            child: Some(child),
        }
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.path().join("bots/bots.sqlite3")).unwrap()
    }
    fn dir(&self) -> PathBuf {
        self.root.path().join("bots/engines").join(&self.a.session)
    }
    fn assert_calls(&self, expected: usize) {
        let observed = observation::fixture_observation(self.root.path(), &self.a.session);
        assert_eq!(
            observed["fixture_calls"], expected,
            "tool callbacks in current runner"
        );
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }
    fn restart(&mut self) {
        self.stop();
        self.child = Some(
            self.supervisor()
                .recover_detached(&self.a, &self.runner)
                .unwrap(),
        );
    }
    fn supervisor(&self) -> Supervisor {
        Supervisor::offline_fixture(&self.host).unwrap()
    }
    fn admit(&self, n: usize, text: &str) -> Value {
        self.try_admit(n, text).unwrap()
    }
    fn try_admit(&self, n: usize, text: &str) -> Result<Value, waing_bots_wire::Fault> {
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
        let req = json!({"generation":1,"method":"submit","operation_id":format!("op{n}"),"turn_id":format!("turn{n}"),"expected_revision":n-1,"major":1,"target":actor.bot,"payload":text});
        self.supervisor().admit(&self.a, &actor, &req)
    }
    fn check(&mut self, cursor: i64) {
        self.stop();
        let db = rusqlite::Connection::open(self.dir().join("sdk.sqlite3")).unwrap();
        let payload: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
        let timeline = &checkpoint["sessions"][0][1];
        let published: i64 = self
            .db()
            .query_row("SELECT cursor FROM engine_attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(published, cursor);
        assert_eq!(timeline["ack"], cursor);
        assert_eq!(
            timeline["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["kind"] == "Running")
                .count(),
            (cursor / 3) as usize
        );
    }
}

#[test]
fn queued_runner_accepts_fresh_work_after_authenticated_takeover() {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
    let (a, mut child) = {
        let host = waing_bots_host::open(root.path()).unwrap();
        Supervisor::native(&host).unwrap().launch(&runner).unwrap()
    };
    let host = waing_bots_host::open(root.path()).unwrap_or_else(|error| {
        let _ = child.kill();
        child.wait().unwrap();
        panic!("failed to reopen host: {error:?}");
    });
    let mut case = Case {
        root,
        host,
        a,
        runner,
        child: Some(child),
    };
    let supervisor = Supervisor::native(&case.host).unwrap();
    let next = supervisor.attach(&case.a.session).unwrap();
    assert!(next.epoch > case.a.epoch);
    assert_eq!(
        supervisor.reconcile(&next).unwrap(),
        Outcome::Attached { cursor: 0 }
    );
    case.a = next;
    let (actor, request) = queued_request();
    let first = supervisor.admit(&case.a, &actor, &request).unwrap();
    assert_eq!(supervisor.admit(&case.a, &actor, &request).unwrap(), first);
    assert_eq!(
        supervisor.reconcile(&case.a).unwrap(),
        Outcome::Attached { cursor: 1 }
    );
    case.check(1);
}

#[test]
fn result_envelope_boundary() {
    let sample = Case::start();
    sample.admit(1, "x");
    let s = sample.supervisor();
    s.reconcile(&sample.a).unwrap();
    let result = s.settlement(&sample.a, "op1").unwrap().unwrap();
    let envelope = |text: &str| {
        json!({"body":{"result":text},"signature":"0".repeat(64)})
            .to_string()
            .len()
    };
    let padding = 1_048_576 - envelope(&result);
    drop(sample);
    for size in [padding, padding + 1, padding * 2] {
        let mut case = Case::start();
        let text = if size == padding * 2 {
            "曲\"\n".repeat(140_000)
        } else {
            "x".repeat(size + 1)
        };
        eprintln!("padding={size} bytes={}", text.len());
        let receipt = case.admit(1, &text);
        case.assert_calls(1);
        case.stop();
        let bytes: Vec<u8> = rusqlite::Connection::open(case.dir().join("sdk.sqlite3"))
            .unwrap()
            .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
            .unwrap();
        let saved: Value = serde_json::from_slice(&bytes).unwrap();
        let original = saved["sessions"][0][1]["operations"]["op1"]["state"]["Terminal"]["result"]
            .as_str()
            .unwrap();
        case.restart();
        assert_eq!(case.admit(1, &text), receipt);
        let s = case.supervisor();
        assert_eq!(
            s.reconcile(&case.a).unwrap(),
            Outcome::Attached { cursor: 3 }
        );
        let actual = s.settlement(&case.a, "op1").unwrap().unwrap();
        assert!(
            actual.as_bytes() == original.as_bytes(),
            "complete settlement changed"
        );
        case.assert_calls(0);
        if size != padding * 2 {
            assert_eq!(envelope(&actual), 1_048_576 + size - padding);
        }
        let trace: Value = serde_json::from_str(&actual).unwrap();
        assert_eq!(trace["transcript"][0]["content"].as_str().unwrap(), text);
        case.check(3);
    }
}
fn restore_legacy(db: &rusqlite::Connection, session: &str, number: i64) {
    let (key,op,kind,raw):([u8;32],String,String,String)=db.query_row(
        "SELECT secret,e.op,e.kind,i.receipt FROM engine_attempts a JOIN engine_events e USING(session,generation)
        JOIN engine_intents i USING(session,generation,op) WHERE e.cursor=?",[number],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let proof = waing_bots_wire::engine::sign(
        &key,
        "projection",
        &json!([session, 1, number, op, kind, receipt]),
    );
    assert_eq!(
        db.execute(
            "UPDATE engine_events SET proof=?,result=NULL WHERE cursor=?",
            rusqlite::params![proof, number]
        )
        .unwrap(),
        1
    );
}

#[test]
fn mixed_legacy_lost_receipt() {
    for (legacy, lost) in [(true, false), (false, true), (true, true)] {
        let mut c = Case::start();
        c.admit(1, "one");
        c.supervisor().reconcile(&c.a).unwrap();
        c.admit(2, "two");
        let db = c.db();
        if legacy {
            restore_legacy(&db, &c.a.session, 3)
        }
        if lost {
            assert_eq!(db.execute("UPDATE engine_intents SET receipt=NULL,proof=NULL WHERE op='op2' AND dispatched=1",[]).unwrap(),1)
        }
        if legacy && lost {
            db.execute_batch("CREATE TRIGGER cut BEFORE INSERT ON engine_conversions BEGIN SELECT RAISE(ABORT,'cut'); END;").unwrap();
            assert!(c.supervisor().reconcile(&c.a).is_err());
            let preserved:bool=db.query_row("SELECT (SELECT cursor=3 FROM engine_attempts) AND (SELECT result IS NULL FROM engine_events WHERE cursor=3) AND (SELECT receipt IS NULL AND dispatched=1 FROM engine_intents WHERE op='op2')",[],|row|row.get(0)).unwrap();
            assert!(preserved);
            db.execute_batch("DROP TRIGGER cut").unwrap();
            db.execute_batch("CREATE TRIGGER tail_cut BEFORE INSERT ON engine_events WHEN NEW.cursor=6 BEGIN SELECT RAISE(ABORT,'cut'); END;").unwrap();
            assert_eq!(
                c.supervisor().reconcile(&c.a).unwrap_err().code,
                "storage_error"
            );
            let after_cut:(i64,bool,bool,i64)=db.query_row("SELECT cursor,(SELECT result IS NULL FROM engine_events WHERE cursor=3),(SELECT receipt IS NULL FROM engine_intents WHERE op='op2'),(SELECT count(*) FROM engine_conversions) FROM engine_attempts",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
            assert_eq!(
                after_cut,
                (3, true, true, 0),
                "legacy conversion and recovered admission must remain private until tail publication"
            );
            db.execute_batch("DROP TRIGGER tail_cut").unwrap();
        }
        c.assert_calls(2);
        for _ in 0..2 {
            c.restart();
            let s = c.supervisor();
            assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 6 });
            c.assert_calls(0);
            for (op, text) in [("op1", "one"), ("op2", "two")] {
                let value: Value =
                    serde_json::from_str(&s.settlement(&c.a, op).unwrap().unwrap()).unwrap();
                assert_eq!(value["transcript"][0]["content"], text);
            }
        }
        c.check(6);
    }
}

// Exercise a contradictory terminal read with valid transport authentication.
// Only change the synthetic lookup, preserving the committed event payload.
fn replace_lookup(c: &mut Case, value: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    c.stop();
    let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint", [], |row| row.get(0))
        .unwrap();
    let mut saved: Value = serde_json::from_slice(&payload).unwrap();
    let timeline = &mut saved["sessions"][0][1];
    let original = timeline["events"][2]["payload"]
        .as_str()
        .unwrap()
        .to_owned();
    timeline["operations"]["op1"]["state"]["Terminal"]["result"] =
        json!(value.unwrap_or(&original));
    let bytes = serde_json::to_vec(&saved).unwrap();
    let digest = Sha256::digest(&bytes);
    db.execute(
        "UPDATE checkpoint SET payload=?,digest=?",
        (&bytes, &digest[..]),
    )
    .unwrap();
    original
}

#[test]
fn live_contradiction() {
    let mut c = Case::start();
    c.admit(1, "hello");
    c.assert_calls(1);
    let original = replace_lookup(&mut c, Some("alternate"));
    c.restart();
    let s = c.supervisor();
    assert_eq!(s.reconcile(&c.a).unwrap_err().code, "recovery_required");
    assert_eq!(s.settlement(&c.a, "op1").unwrap(), None);
    c.stop();
    let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
    let ack: i64 = db
        .query_row(
            "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ack, 0);
    assert_eq!(
        c.db()
            .query_row("SELECT cursor FROM engine_attempts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    replace_lookup(&mut c, None);
    c.restart();
    assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 3 });
    assert_eq!(s.settlement(&c.a, "op1").unwrap(), Some(original));
    c.assert_calls(0);
    c.check(3);
}

#[test]
fn offline_divergence() {
    let mut c = Case::start();
    c.admit(1, "hello");
    c.assert_calls(1);
    let s = c.supervisor();
    s.reconcile(&c.a).unwrap();
    let database = c.db();
    let key = || {
        database
            .query_row("SELECT generation,secret FROM engine_attempts", [], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .unwrap()
    };
    let before = key();
    c.stop();
    let checkpoint = c.dir().join("sdk.sqlite3");
    let original: Vec<u8> = rusqlite::Connection::open(&checkpoint)
        .unwrap()
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    replace_lookup(&mut c, Some("alternate"));
    let rollover = |case: &mut Case| {
        let result = s.next_attempt(&case.a, &case.runner);
        if let Ok((_, mut child)) = result {
            child.kill().unwrap();
            child.wait().unwrap();
            true
        } else {
            false
        }
    };
    assert!(!rollover(&mut c));
    assert!(key() == before);
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&original);
    rusqlite::Connection::open(&checkpoint)
        .unwrap()
        .execute(
            "UPDATE checkpoint SET payload=?,digest=?",
            (&original, &digest[..]),
        )
        .unwrap();
    assert!(rollover(&mut c), "valid completed session cannot rotate");
}

#[test]
fn wrong_implementation_cannot_claim_epoch() {
    let mut c = Case::start();
    c.admit(1, "one");
    c.stop();
    let db = c.db();
    db.execute("UPDATE engine_attempts SET owner='detached'", [])
        .unwrap();
    let live = Supervisor::native(&c.host).unwrap();
    let changed = Supervisor::offline_scenario(&c.host, "deny").unwrap();
    for incompatible in [live, changed] {
        let result = incompatible.attach(&c.a.session);
        assert!(result.is_err(), "foreign runtime took over {result:?}");
        let epoch: i64 = db
            .query_row("SELECT epoch FROM engine_attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(epoch, c.a.epoch);
    }
    c.a = c.supervisor().attach(&c.a.session).unwrap();
    c.restart();
    assert_eq!(
        c.supervisor().reconcile(&c.a).unwrap(),
        Outcome::Attached { cursor: 3 }
    );
}

#[test]
fn admitted_page_boundaries_survive_restart() {
    for n in [64_i64, 65] {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = waing_bots_host::open(root.path()).unwrap();
        let runner = identify(std::env::var_os("WAING_TEST_RUNNER").map(PathBuf::from)).unwrap();
        let (a, child) = Supervisor::native(&host).unwrap().launch(&runner).unwrap();
        let mut c = Case {
            root,
            host,
            a,
            runner,
            child: Some(child),
        };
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
        let req = |i| json!({"generation":1,"method":"submit","operation_id":format!("op{i}"),"turn_id":format!("turn{i}"),"expected_revision":i-1,"major":1,"target":actor.bot,"payload":"offline"});
        let s = Supervisor::native(&c.host).unwrap();
        let first = s.admit(&c.a, &actor, &req(1_i64)).unwrap();
        let admissions = if n == 64 { 32 } else { 31 };
        for i in 2..=admissions {
            s.admit(&c.a, &actor, &req(i)).unwrap();
        }
        if admissions == 32 {
            let refusal = s.admit(&c.a, &actor, &req(33)).unwrap_err();
            assert_eq!(
                refusal.code, "queue_full",
                "SDK capacity must be a typed refusal"
            );
        }
        c.stop();
        // Use the offline owner after the child exits. Two observations per completed
        // operation produce exactly 64 or 65 events without exceeding 32 pending.
        {
            use waing_host::{Config, Observation, OperationId, Owner, SessionId, SessionKey};
            let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
            let payload: Vec<u8> = db
                .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            drop(db);
            let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
            let owner = Owner::open_persistent(
                &c.dir(),
                Config {
                    version: (1, 0),
                    principal: checkpoint["principal"].as_str().unwrap().into(),
                    policy_revision: 1,
                    required: vec![],
                },
            )
            .unwrap();
            let key = SessionKey {
                id: SessionId::new(&c.a.session).unwrap(),
                generation: 1,
            };
            for i in 1..=(n - admissions) / 2 {
                let op = OperationId::new(&format!("op{i}")).unwrap();
                owner.observe(&key, 1, &op, Observation::Running).unwrap();
                owner
                    .observe(&key, 1, &op, Observation::Settled("done".into()))
                    .unwrap();
            }
        }
        let s = Supervisor::native(&c.host).unwrap();
        c.child = Some(s.recover_detached(&c.a, &c.runner).unwrap());
        // Simulate storage exhaustion on the final row of the frozen read.
        let db = c.db();
        db.execute_batch(&format!("CREATE TRIGGER exhausted BEFORE INSERT ON engine_events WHEN NEW.cursor = {n} BEGIN SELECT RAISE(ABORT, 'full'); END;")).unwrap();
        assert_eq!(s.reconcile(&c.a).unwrap_err().code, "storage_error");
        let published: (i64, i64) = db
            .query_row(
                "SELECT cursor, (SELECT count(*) FROM engine_events) FROM engine_attempts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        c.stop();
        let journal = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
        let payload: Vec<u8> = journal
            .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(checkpoint["sessions"][0][1]["ack"], 0);
        assert_eq!(
            published,
            (0, 0),
            "published partial snapshot at {n} events"
        );
        db.execute_batch("DROP TRIGGER exhausted").unwrap();
        drop(journal);
        let s = Supervisor::native(&c.host).unwrap();
        c.child = Some(s.recover_detached(&c.a, &c.runner).unwrap());
        assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: n });
        assert_eq!(s.admit(&c.a, &actor, &req(1)).unwrap(), first);
        c.stop();
        let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
        let payload: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(checkpoint["sessions"][0][1]["ack"], n);
        assert_eq!(
            c.db()
                .query_row("SELECT count(*) FROM engine_events", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            n
        );
    }
}

#[test]
fn third_page_failure_keeps_missing_receipt_private() {
    let mut c = Case::start();
    for i in 1..=43 {
        c.admit(i, "same");
    }
    let db = c.db();
    db.execute_batch("UPDATE engine_intents SET receipt=NULL,proof=NULL WHERE op='op43';
        CREATE TRIGGER exhausted BEFORE INSERT ON engine_events WHEN NEW.cursor=129 BEGIN SELECT RAISE(ABORT,'full'); END;").unwrap();
    let replay = c.admit(1, "same");
    assert_eq!(replay["cursor"], 1);
    let private: bool = db
        .query_row(
            "SELECT receipt IS NULL FROM engine_intents WHERE op='op43'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(private, "op1 lookup published unrelated missing receipt");
    assert_eq!(
        c.supervisor().reconcile(&c.a).unwrap_err().code,
        "storage_error"
    );
    let state:(i64,i64,bool)=db.query_row("SELECT cursor,(SELECT count(*) FROM engine_events),(SELECT receipt IS NULL FROM engine_intents WHERE op='op43') FROM engine_attempts",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(state, (0, 0, true));
    db.execute_batch("DROP TRIGGER exhausted").unwrap();
    c.restart();
    let s = c.supervisor();
    assert_eq!(
        s.reconcile(&c.a).unwrap(),
        Outcome::Attached { cursor: 129 }
    );
    let receipt = c.admit(43, "same");
    assert_eq!(receipt["cursor"], 127);
    c.check(129);
}

#[test]
fn changed_owner_during_publication_rolls_back_before_ack() {
    for trigger in [
        "AFTER INSERT ON engine_events WHEN NEW.cursor=2 BEGIN UPDATE engine_attempts SET owner='different'; END;",
        "AFTER UPDATE OF cursor ON engine_attempts BEGIN UPDATE engine_intents SET proof='bad'; END;",
        "AFTER UPDATE OF cursor ON engine_attempts BEGIN UPDATE engine_attempts SET owner='different'; END;",
    ] {
        let mut c = Case::start();
        let original = c.admit(1, "once");
        let db = c.db();
        db.execute_batch(&format!("CREATE TRIGGER change_owner {trigger}"))
            .unwrap();
        assert!(c.supervisor().reconcile(&c.a).is_err());
        let state: (i64, i64) = db
            .query_row(
                "SELECT cursor,(SELECT count(*) FROM engine_events) FROM engine_attempts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (0, 0));
        c.stop();
        let ack: i64 = rusqlite::Connection::open(c.dir().join("sdk.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ack, 0);
        db.execute_batch("DROP TRIGGER change_owner").unwrap();
        c.restart();
        assert_eq!(c.admit(1, "once"), original);
        assert_eq!(
            c.supervisor().reconcile(&c.a).unwrap(),
            Outcome::Attached { cursor: 3 }
        );
        c.check(3);
    }
}

#[test]
fn legacy_publication_with_empty_or_multi_page_tail() {
    for extra in [43, 0] {
        let mut c = Case::start();
        let original = c.admit(1, "legacy");
        c.supervisor().reconcile(&c.a).unwrap();
        let db = c.db();
        for i in 2..=extra + 1 {
            c.admit(i, "tail");
        }
        restore_legacy(&db, &c.a.session, 3);
        let end = 3 * (extra + 1) as i64;
        // Even a conversion without a tail must pass the final cursor fence.
        db.execute_batch("CREATE TRIGGER stop_publish BEFORE UPDATE OF cursor ON engine_attempts BEGIN SELECT RAISE(ABORT,'cut'); END;").unwrap();
        let failed = c.supervisor().reconcile(&c.a);
        c.stop();
        let ack: i64 = rusqlite::Connection::open(c.dir().join("sdk.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ack, 3);
        let state:(i64,i64,bool,i64)=db.query_row("SELECT cursor,(SELECT count(*) FROM engine_events),(SELECT result IS NULL FROM engine_events WHERE cursor=3),(SELECT count(*) FROM engine_conversions) FROM engine_attempts",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(state, (3, 3, true, 0), "tail length {extra}");
        assert!(failed.is_err());
        db.execute_batch("DROP TRIGGER stop_publish").unwrap();
        for _ in 0..2 {
            c.restart();
            let s = c.supervisor();
            assert_eq!(
                s.reconcile(&c.a).unwrap(),
                Outcome::Attached { cursor: end }
            );
            assert_eq!(c.admit(1, "legacy"), original);
            let value: Value =
                serde_json::from_str(&s.settlement(&c.a, "op1").unwrap().unwrap()).unwrap();
            assert_eq!(value["transcript"][0]["content"], "legacy");
            assert_eq!(
                db.query_row("SELECT count(*) FROM engine_conversions", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
        c.check(end);
    }
}

#[test]
fn recovered_receipt_keeps_the_original_owner_request() {
    let mut c = Case::start();
    let receipt = c.admit(1, "owner request");
    let db = c.db();
    let intent = || {
        db.query_row(
            "SELECT digest,body FROM engine_intents WHERE op='op1'",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .unwrap()
    };
    let original = intent();
    let body: Value = serde_json::from_str(&original.1).unwrap();
    assert_eq!(body["actor"]["person"], "owner");
    assert_eq!(body["request"]["payload"], "owner request");
    // Simulate losing only the host's receipt after the runner accepted op1.
    assert_eq!(
        db.execute(
            "UPDATE engine_intents SET receipt=NULL,proof=NULL
             WHERE op='op1' AND dispatched=1 AND receipt IS NOT NULL",
            [],
        )
        .unwrap(),
        1
    );
    assert_eq!(
        c.supervisor().reconcile(&c.a).unwrap(),
        Outcome::Attached { cursor: 3 }
    );
    assert_eq!(intent(), original);
    c.assert_calls(1);
    c.restart();
    assert_eq!(c.admit(1, "owner request"), receipt);
    assert_eq!(intent(), original);
    c.assert_calls(0);
    c.check(3);
}

#[test]
fn recovered_receipt_refuses_to_replace_a_different_requeued_owner_request() {
    use waing_bots_host::RecoveryState;
    use sha2::{Digest, Sha256};

    let mut c = Case::start();
    c.admit(1, "first");
    c.admit(2, "already run");
    let db = c.db();
    // The runner remembers both operations. The host lost both receipts
    // and has a valid, still-unsent request under the second operation ID.
    let (actor, mut request) = queued_request();
    request["operation_id"] = json!("op2");
    request["turn_id"] = json!("turn2");
    request["expected_revision"] = json!(1);
    request["payload"] = json!("local replacement");
    let request = waing_bots_wire::engine::normalize(&request, &actor).unwrap();
    let body = waing_bots_wire::canonical(&json!({"method":"admit","actor":actor,"request":request}));
    let scoped = json!({"actor":actor,"request":request,"session":c.a.session});
    let digest = format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&scoped)));
    assert_eq!(
        db.execute("UPDATE engine_intents SET receipt=NULL,proof=NULL", [])
            .unwrap(),
        2
    );
    assert_eq!(
        db.execute(
            "UPDATE engine_intents SET digest=?,body=?,dispatched=0,dispatch_nonce=NULL
             WHERE op='op2' AND digest<>?",
            rusqlite::params![digest, body, digest],
        )
        .unwrap(),
        1
    );
    let s = c.supervisor();
    let pending = || s.recovery_state(&c.a, &actor, &request).unwrap();
    assert_eq!(pending(), RecoveryState::Unsent);
    assert_eq!(s.reconcile(&c.a).unwrap_err().code, "operation_conflict");
    // No partial publication of the first admission, no lost local work,
    // no acknowledgement, and no dispatch of the replacement.
    assert_eq!(pending(), RecoveryState::Unsent);
    let intact: bool = db
        .query_row(
            "SELECT (SELECT cursor=0 FROM engine_attempts)
             AND NOT EXISTS(SELECT 1 FROM engine_events)
             AND (SELECT count(*)=2 FROM engine_intents WHERE receipt IS NULL AND proof IS NULL)
             AND EXISTS(SELECT 1 FROM engine_intents WHERE op='op2' AND digest=? AND body=?
                        AND dispatched=0 AND dispatch_nonce IS NULL AND refusal IS NULL)",
            rusqlite::params![digest, body],
            |r| r.get(0),
        )
        .unwrap();
    assert!(intact);
    c.assert_calls(2);
    // The runner owns the journal exclusively until the child exits.
    c.stop();
    assert_eq!(runner_ack(&c), 0);
}

#[test]
fn lost_admission_retry_never_repairs_outside_publication() {
    let mut c = Case::start();
    let original = c.admit(1, "same");
    let db = c.db();
    db.execute_batch("UPDATE engine_intents SET receipt=NULL, proof=NULL WHERE op='op1';
    CREATE TRIGGER exhausted BEFORE INSERT ON engine_events WHEN NEW.cursor=3 BEGIN SELECT RAISE(ABORT,'cut'); END;").unwrap();
    let _ = c.try_admit(1, "same");
    assert!(
        db.query_row(
            "SELECT receipt IS NULL AND proof IS NULL FROM engine_intents WHERE op='op1'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    db.execute_batch("DROP TRIGGER exhausted").unwrap();
    c.restart();
    assert_eq!(c.admit(1, "same"), original);
    c.supervisor().reconcile(&c.a).unwrap();
    c.check(3);
}

#[test]
fn interrupted_child_allows_read_only_recovery() {
    interrupt_case(true);
}
#[test]
fn unstarted_admission_blocks_ack() {
    interrupt_case(false);
}
fn interrupt_case(started: bool) {
    use waing_host::{
        Config, Observation, OperationId, Owner, SessionId, SessionKey, SessionSpec, Turn,
        TurnRequest,
    };
    if let Some(dir) = std::env::var_os("WAING_TEST_SDK_INTERRUPT_DIR") {
        let dir = PathBuf::from(dir);
        let db = rusqlite::Connection::open(dir.join("sdk.sqlite3")).unwrap();
        let bytes: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
            .unwrap();
        drop(db);
        let saved: Value = serde_json::from_slice(&bytes).unwrap();
        let owner = Owner::open_persistent(
            &dir,
            Config {
                version: (1, 0),
                principal: saved["principal"].as_str().unwrap().into(),
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap();
        let key = SessionKey {
            id: SessionId::new(dir.file_name().unwrap().to_str().unwrap()).unwrap(),
            generation: 1,
        };
        let h = owner.session(SessionSpec::Resume(key.clone())).unwrap();
        let operation = OperationId::new("op2").unwrap();
        h.submit_bound(
            TurnRequest {
                operation: operation.clone(),
                turn: Turn::Prompt {
                    text: "unfinished".into(),
                    images: vec![],
                },
            },
            Some(json!({"session":key.id,"request":{"operation_id":"op2"}})),
        )
        .unwrap();
        if started {
            owner
                .observe(&key, 1, &operation, Observation::Running)
                .unwrap();
        }
        std::process::exit(73);
    }
    let mut c = Case::start();
    let saved = c.admit(1, "done");
    c.supervisor().reconcile(&c.a).unwrap();
    c.stop();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            if started {
                "interrupted_child_allows_read_only_recovery"
            } else {
                "unstarted_admission_blocks_ack"
            },
        ])
        .env("WAING_TEST_SDK_INTERRUPT_DIR", c.dir())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    for _ in 0..2 {
        c.restart();
        let s = c.supervisor();
        assert_eq!(s.reconcile(&c.a).unwrap_err().code, "recovery_required");
        assert_eq!(c.try_admit(1, "done").unwrap(), saved);
        assert!(s.settlement(&c.a, "op1").unwrap().is_some());
        assert_eq!(c.try_admit(3, "new").unwrap_err().code, "recovery_required");
        c.stop();
        let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
        let payload: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
            .unwrap();
        let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
        let timeline = &checkpoint["sessions"][0][1];
        assert_eq!(timeline["ack"], 3);
        if started {
            assert_eq!(timeline["events"].as_array().unwrap().len(), 6);
            assert_eq!(timeline["operations"]["op2"]["state"], "Uncertain");
        } else {
            assert_eq!(timeline["events"].as_array().unwrap().len(), 4);
            assert!(timeline["operations"]["op2"]["state"]["Admitted"].is_object());
        }
        assert_eq!(timeline["operations"].as_object().unwrap().len(), 2);
    }
}

#[test]
fn recovery_byte_ceiling_prevents_publication() {
    check_recovery_limit(1, std::time::Duration::from_secs(60), "recovery_capacity");
}

#[test]
fn expired_recovery_prevents_publication() {
    check_recovery_limit(
        64 * 1024 * 1024,
        std::time::Duration::ZERO,
        "recovery_timeout",
    );
}

fn check_recovery_limit(bytes: usize, timeout: std::time::Duration, code: &str) {
    let mut c = Case::start();
    let saved = c.admit(1, "only once");
    let s = c.supervisor();
    c.host.set_recovery_limits(bytes, timeout).unwrap();
    let result = s.reconcile(&c.a);
    assert_eq!(
        result.unwrap_err().code,
        code,
        "bytes={bytes} timeout={timeout:?}"
    );
    assert!(s.settlement(&c.a, "op1").unwrap().is_none());
    c.stop();
    let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    let checkpoint: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(checkpoint["sessions"][0][1]["ack"], 0);
    drop(db);
    c.host
        .set_recovery_limits(64 * 1024 * 1024, std::time::Duration::from_secs(60))
        .unwrap();
    c.restart();
    assert_eq!(c.admit(1, "only once"), saved);
    c.supervisor().reconcile(&c.a).unwrap();
    c.check(3);
}

#[test]
fn delayed_probe_must_not_dispatch_queued_turn() {
    use std::time::Duration;
    let mut c = Case::start();
    let socket = c.dir().join("engine.sock");
    let away = c.dir().join("away");
    std::fs::rename(&socket, &away).unwrap();
    assert_eq!(
        c.try_admit(1, "offline").unwrap_err().code,
        "engine_unavailable"
    );
    std::fs::rename(&away, &socket).unwrap();
    let pid = i32::try_from(c.child.as_ref().unwrap().id()).unwrap();
    // SAFETY: positive PID of our synthetic child, held unreaped until join.
    assert_eq!(unsafe { nix::libc::kill(pid, nix::libc::SIGSTOP) }, 0);
    c.host
        .set_recovery_limits(64 * 1024 * 1024, Duration::from_millis(100))
        .unwrap();
    let resume = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: the parent still owns this child and has not reaped it.
        assert_eq!(unsafe { nix::libc::kill(pid, nix::libc::SIGCONT) }, 0);
    });
    let result = c.supervisor().reconcile(&c.a);
    resume.join().unwrap();
    assert_eq!(result.unwrap_err().code, "recovery_timeout");
    assert_eq!(
        c.db()
            .query_row(
                "SELECT dispatched FROM engine_intents WHERE op='op1'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    c.stop();
    let db = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
    let data: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    let state: Value = serde_json::from_slice(&data).unwrap();
    assert!(
        state["sessions"][0][1]["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn projected_missing_receipt_and_legacy_prefix() {
    projected_case(2, false);
}
#[test]
fn projected_mixed_reconnect() {
    projected_case(2, true);
}
#[test]
fn projected_mixed_across_page() {
    projected_case(22, true);
}
fn projected_case(count: usize, legacy: bool) {
    {
        let mut c = Case::start();
        for n in 1..=count {
            c.admit(n, "fixture");
        }
        let cursor = (count * 3) as i64;
        c.supervisor().reconcile(&c.a).unwrap();
        let db = c.db();
        if legacy {
            restore_legacy(&db, &c.a.session, 3);
        }
        let op = format!("op{count}");
        assert_eq!(
            db.execute("DELETE FROM engine_intents WHERE op=?", [&op])
                .unwrap(),
            1
        );
        for _ in 0..2 {
            c.restart();
            let s = c.supervisor();
            assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor });
            assert!(s.settlement(&c.a, &op).unwrap().is_some());
        }
        c.check(cursor);
    }
}

#[test]
fn takeover_after_ready_never_dispatches() {
    let mut c = Case::start();
    let db = c.db();
    // Simulate a live runner whose host died before recording readiness.
    db.execute_batch("UPDATE engine_attempts SET starting=1;
        CREATE TRIGGER switch_owner AFTER UPDATE OF starting ON engine_attempts
        WHEN OLD.starting=1 AND NEW.starting=0 BEGIN
        UPDATE engine_attempts SET owner='replacement',epoch=epoch+1 WHERE session=NEW.session; END;").unwrap();
    assert_eq!(c.try_admit(1, "synthetic").unwrap_err().code, "fenced");
    assert_eq!(
        db.query_row("SELECT starting FROM engine_attempts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1,
        "failed authenticated readiness must roll back"
    );
    c.stop();
    let sdk = rusqlite::Connection::open(c.dir().join("sdk.sqlite3")).unwrap();
    let raw: Vec<u8> = sdk
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    let saved: Value = serde_json::from_slice(&raw).unwrap();
    assert!(
        saved["sessions"][0][1]["events"]
            .as_array()
            .unwrap()
            .is_empty(),
        "stale work ran"
    );
    assert_eq!(
        db.query_row("SELECT dispatched FROM engine_intents", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn live_owner_excludes_competitors_and_reattaches_without_epoch_change() {
    let c = Case::start();
    assert!(matches!(waing_bots_host::open(c.root.path()),Err(e) if e.code=="host_running"));
    let attached = c.supervisor().attach(&c.a.session).unwrap();
    assert_eq!(attached.epoch, c.a.epoch);
    assert_eq!(attached.generation, c.a.generation);
}

#[test]
fn changed_owner_at_claim_fences_intent() {
    drift_at("dispatched");
}
#[test]
fn changed_owner_at_publication_fences_intent() {
    drift_at("receipt");
}
fn drift_at(column: &str) {
    let mut c = Case::start();
    let db = c.db();
    db.execute_batch(&format!("CREATE TRIGGER drift AFTER UPDATE OF {column} ON engine_intents BEGIN UPDATE engine_attempts SET epoch=epoch+1; END;")).unwrap();
    let reply = c.try_admit(1, "original");
    assert_eq!(reply.unwrap_err().code, "fenced");
    let row: (bool, bool) = db
        .query_row(
            "SELECT dispatched,receipt IS NULL FROM engine_intents",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (column == "receipt", true), "{column}");
    db.execute_batch("DROP TRIGGER drift").unwrap();
    let recovered = c.admit(1, "original");
    c.supervisor().reconcile(&c.a).unwrap();
    c.restart();
    assert_eq!(c.admit(1, "original"), recovered);
    c.check(3);
}

#[test]
fn interrupted_initial_checkpoint_reopens_exactly_once() {
    if let Some(dir) = std::env::var_os("WAING_TEST_INITIAL_CHECKPOINT") {
        let dir = PathBuf::from(dir);
        let principal = std::fs::read_to_string(dir.join("fixture-owner")).unwrap();
        let _owner = waing_host::Owner::open_persistent(
            &dir,
            waing_host::Config {
                version: (1, 0),
                principal,
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap();
        std::process::exit(73);
    }
    let mut c = Case::start();
    c.stop();
    let dir = c.dir();
    let file = dir.join("sdk.sqlite3");
    let db = rusqlite::Connection::open(&file).unwrap();
    let bytes: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    drop(db);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    std::fs::write(
        dir.join("fixture-owner"),
        saved["principal"].as_str().unwrap(),
    )
    .unwrap();
    std::fs::rename(file, dir.join("original")).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "interrupted_initial_checkpoint_reopens_exactly_once",
        ])
        .env("WAING_TEST_INITIAL_CHECKPOINT", &dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    assert!(
        c.supervisor().recover_detached(&c.a, &c.runner).is_err(),
        "ready cannot recreate a missing session"
    );
    c.db()
        .execute("UPDATE engine_attempts SET starting=1", [])
        .unwrap();
    c.restart();
    let receipt = c.admit(1, "original");
    c.supervisor().reconcile(&c.a).unwrap();
    c.restart();
    assert_eq!(c.admit(1, "original"), receipt);
    c.check(3);
}

#[test]
fn ack_rechecks_owner_after_final_publication_write() {
    let mut c = Case::start();
    c.admit(1, "only once");
    let db = c.db();
    db.execute_batch("CREATE TRIGGER revoke_ack AFTER UPDATE OF cursor ON engine_attempts
        WHEN NEW.cursor=3 BEGIN UPDATE engine_attempts SET owner='replacement' WHERE session=NEW.session; END;").unwrap();
    let result = c.supervisor().reconcile(&c.a);
    c.stop();
    let ack: i64 = rusqlite::Connection::open(c.dir().join("sdk.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ack, 0, "fenced ACK reached the journal");
    assert!(matches!(result, Err(e) if e.code=="fenced"));
}

#[test]
fn interrupted_before_first_commit_can_restart_twice() {
    use std::os::unix::fs::PermissionsExt;
    let mut c = Case::start();
    c.stop();
    let dir = c.dir();
    std::fs::rename(dir.join("sdk.sqlite3"), dir.join("prior")).unwrap();
    std::fs::remove_file(dir.join("engine.sock")).unwrap();
    c.db()
        .execute("UPDATE engine_attempts SET starting=1", [])
        .unwrap();
    // Limit only the synthetic runner. SQLite can open the file but cannot write its first page.
    let wrapper = dir.join("limit");
    std::os::unix::fs::symlink(&c.runner, dir.join("runner")).unwrap();
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nulimit -f 0 || exit 99\nexec ./runner \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(c.supervisor().recover_detached(&c.a, &wrapper).is_err());
    let file = dir.join("sdk.sqlite3");
    assert!(!file.exists(), "failed startup published an empty journal");
    let recovery = c.supervisor().recover_detached(&c.a, &c.runner);
    assert!(
        recovery.is_ok(),
        "precommit interruption stranded the generation"
    );
    c.child = Some(recovery.unwrap());
    let receipt = c.admit(1, "once");
    c.supervisor().reconcile(&c.a).unwrap();
    c.restart();
    assert_eq!(receipt, c.admit(1, "once"));
    c.check(3);
}

#[test]
fn missing_initial_file_with_admission_cannot_restart_as_new() {
    let mut c = Case::start();
    c.admit(1, "once");
    c.stop();
    let path = c.dir().join("sdk.sqlite3");
    std::fs::rename(&path, c.dir().join("lost")).unwrap();
    c.db()
        .execute("UPDATE engine_attempts SET starting=1", [])
        .unwrap();
    c.child = c.supervisor().recover_detached(&c.a, &c.runner).ok();
    assert!(!path.exists(), "lost authoritative history was replaced");
    assert!(c.child.is_none());
}

#[test]
fn ambiguous_existing_storage_never_becomes_new() {
    for starting in [0, 1] {
        for contents in [b"".as_slice(), b"broken"] {
            let mut c = Case::start();
            c.stop();
            let path = c.dir().join("sdk.sqlite3");
            std::fs::write(&path, contents).unwrap();
            c.db()
                .execute("UPDATE engine_attempts SET starting=?", [starting])
                .unwrap();
            c.child = c.supervisor().recover_detached(&c.a, &c.runner).ok();
            assert!(c.child.is_none());
            assert_eq!(std::fs::read(path).unwrap(), contents);
        }
    }
}

#[test]
fn readiness_is_a_single_authenticated_transition() {
    let mut c = Case::start();
    let db = c.db();
    db.execute_batch(
        "UPDATE engine_attempts SET starting=1;
        CREATE TABLE ready_changes(old_value INTEGER);
        CREATE TRIGGER ready_change AFTER UPDATE OF starting ON engine_attempts BEGIN
        INSERT INTO ready_changes VALUES(OLD.starting); END;",
    )
    .unwrap();
    c.supervisor().reconcile(&c.a).unwrap();
    assert_eq!(
        db.query_row("SELECT starting FROM engine_attempts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    c.admit(1, "first");
    for _ in 0..2 {
        c.supervisor().reconcile(&c.a).unwrap();
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM ready_changes", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    c.check(3);
}

#[test]
fn signed_runner_must_match_recorded_pid() {
    for starting in [0, 1] {
        let c = Case::start();
        let db = c.db();
        db.execute(
            "UPDATE engine_attempts SET pid=pid+1,starting=?",
            [starting],
        )
        .unwrap();
        let result = c.supervisor().reconcile(&c.a);
        assert!(result.is_err(), "wrong PID accepted: {result:?}");
        assert_eq!(
            db.query_row("SELECT starting FROM engine_attempts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            starting
        );
    }
}

#[test]
fn publication_cannot_change_peer_or_restore_starting() {
    for mutation in ["pid=pid+1", "starting=1"] {
        let c = Case::start();
        c.admit(1, "first");
        let db = c.db();
        db.execute_batch(&format!(
            "CREATE TRIGGER drift AFTER UPDATE OF cursor ON engine_attempts
            BEGIN UPDATE engine_attempts SET {mutation}; END;"
        ))
        .unwrap();
        let result = c.supervisor().reconcile(&c.a);
        assert_eq!(
            db.query_row("SELECT count(*) FROM engine_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "invalid publication committed after {mutation}"
        );
        assert!(result.is_err());
    }
}

#[test]
fn ack_never_writes_readiness_after_projection_validation() {
    let mut c = Case::start();
    c.admit(1, "synthetic");
    let db = c.db();
    db.execute_batch("CREATE TRIGGER lost_projection AFTER UPDATE OF starting ON engine_attempts
        WHEN NEW.cursor=3 BEGIN DELETE FROM engine_events WHERE session=NEW.session AND cursor=2; END;").unwrap();
    assert_eq!(
        c.supervisor().reconcile(&c.a).unwrap(),
        Outcome::Attached { cursor: 3 }
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM engine_events", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
    c.check(3);
}

#[test]
fn committed_start_with_stale_private_link_reopens_without_replacement() {
    use std::os::unix::fs::MetadataExt;
    let mut c = Case::start();
    c.stop();
    let journal = c.dir().join("sdk.sqlite3");
    let inode = journal.metadata().unwrap().ino();
    let staging = tempfile::tempdir_in(c.dir()).unwrap();
    std::fs::hard_link(&journal, staging.path().join("sdk.sqlite3")).unwrap();
    c.db()
        .execute("UPDATE engine_attempts SET starting=1", [])
        .unwrap();
    c.restart();
    let receipt = c.admit(1, "once");
    c.supervisor().reconcile(&c.a).unwrap();
    c.restart();
    assert_eq!(journal.metadata().unwrap().ino(), inode);
    assert_eq!(c.admit(1, "once"), receipt);
    c.check(3);
}

fn runner_ack(c: &Case) -> i64 {
    rusqlite::Connection::open(c.dir().join("sdk.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn complete_publication_rejects_last_write_corruption() {
    let mut violations = Vec::new();
    for prior in [0, 3] {
        let mut mutations: Vec<_> = ["NULL","0","-1","1.5","'bad'","x'ff'","7"].map(|cursor|
            format!("INSERT INTO engine_events VALUES(NEW.session,{cursor},'extra','accepted',NEW.generation,'bad',NULL)")).into();
        mutations.extend([
            "DELETE FROM engine_events WHERE cursor=2",
            "DELETE FROM engine_intents WHERE op='op1'",
            "UPDATE engine_intents SET refusal='conflict' WHERE op='op1'",
            "INSERT INTO engine_intents(session,generation,op,digest,body,proof) VALUES(NEW.session,NEW.generation,'extra','bad','{}','bad')",
        ].map(String::from));
        for mutation in mutations {
            let mut c = Case::start();
            let s = c.supervisor();
            let db = c.db();
            if prior == 3 {
                c.admit(1, "first");
                s.reconcile(&c.a).unwrap();
                c.restart();
            }
            c.admit((prior / 3 + 1) as usize, "tail");
            if prior == 3 {
                restore_legacy(&db, &c.a.session, 3);
                db.execute(
                    "UPDATE engine_intents SET receipt=NULL,proof=NULL WHERE op='op2'",
                    [],
                )
                .unwrap();
            }
            db.execute_batch(&format!("CREATE TRIGGER corrupt AFTER UPDATE OF cursor ON engine_attempts BEGIN {mutation}; END;")).unwrap();
            let result = s.reconcile(&c.a);
            let state: (i64, i64) = db
                .query_row(
                    "SELECT cursor,(SELECT count(*) FROM engine_events) FROM engine_attempts",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            c.stop();
            let ack = runner_ack(&c);
            if result.is_ok() || state != (prior, prior) || ack != prior {
                violations.push(format!(
                    "{mutation} prior={prior} state={state:?} ack={ack} ok={}",
                    result.is_ok()
                ));
            }
        }
    }
    assert!(violations.is_empty(), "{violations:?}");
}

#[path = "support/history_budget.rs"]
mod history_budget;

#[test]
fn complete_publication_charges_unchanged_history() {
    let mut c = Case::start();
    c.admit(1, "cached");
    let s = c.supervisor();
    s.reconcile(&c.a).unwrap();
    c.host
        .set_recovery_limits(1, std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(s.reconcile(&c.a).unwrap_err().code, "recovery_capacity");
    c.stop();
    assert_eq!(runner_ack(&c), 3);
}

#[test]
fn restart_must_not_reseal_a_contradiction() {
    let mut c = Case::start();
    c.admit(1, "hello");
    let s = c.supervisor();
    s.reconcile(&c.a).unwrap();
    c.stop();
    let path = c.dir().join("seal-1");
    let seal = std::fs::read(&path).unwrap();
    let db = c.db();
    let identity = || {
        db.query_row("SELECT generation,secret FROM engine_attempts", [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
        .unwrap()
    };
    let saved = identity();
    let original = replace_lookup(&mut c, Some("alternate"));
    for _ in 0..2 {
        c.restart();
        assert_eq!(s.reconcile(&c.a).unwrap_err().code, "recovery_required");
        assert_eq!(s.settlement(&c.a, "op1").unwrap(), Some(original.clone()));
        c.stop();
        assert!(std::fs::read(&path).unwrap() == seal);
        assert!(s.next_attempt(&c.a, &c.runner).is_err());
        assert!(identity() == saved);
    }
    replace_lookup(&mut c, None);
    c.restart();
    s.reconcile(&c.a).unwrap();
    c.stop();
    let (next, mut child) = s.next_attempt(&c.a, &c.runner).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(next.generation, 2);
}

#[test]
fn queued_cancel_survives_lost_reply() {
    queued_cancel(false)
}
#[test]
fn cancel_checks_actor_and_turn() {
    queued_cancel(true)
}
fn queued_cancel(negative: bool) {
    let mut c = Case::new(true);
    let s = Supervisor::native(&c.host).unwrap();
    let mut actor = waing_bots_wire::Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    };
    let mut submit = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn","expected_revision":0,"major":1,"target":actor.bot,"payload":"hello"});
    let first = s.admit(&c.a, &actor, &submit).unwrap();
    let mut cancel = json!({"generation":1,"method":"cancel","operation_id":"stop","turn_id":"turn","expected_revision":1,"major":1,"target":actor.bot,"payload":""});
    if negative {
        actor.person = "other".into();
        assert_eq!(
            s.admit(&c.a, &actor, &cancel).unwrap_err().code,
            "access_denied"
        );
        cancel["operation_id"] = json!("missing");
        cancel["turn_id"] = json!("absent");
        assert_eq!(
            s.admit(&c.a, &actor, &cancel).unwrap_err().code,
            "turn_missing"
        );
        assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 1 });
        return;
    }
    let receipt = s.admit(&c.a, &actor, &cancel).unwrap();
    assert_eq!(receipt["cursor"], 2);
    assert_eq!(receipt["revision"], 2);
    assert_eq!(
        c.db()
            .execute(
                "UPDATE engine_intents SET receipt=NULL,proof=NULL,dispatched=1 WHERE op='stop'",
                []
            )
            .unwrap(),
        1
    );
    c.stop();
    c.child = Some(s.recover_detached(&c.a, &c.runner).unwrap());
    assert_eq!(s.admit(&c.a, &actor, &cancel).unwrap(), receipt);
    assert_eq!(s.admit(&c.a, &actor, &submit).unwrap(), first);
    cancel["payload"] = json!("other");
    assert_eq!(
        s.admit(&c.a, &actor, &cancel).unwrap_err().code,
        "operation_conflict"
    );
    assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 4 });
    for op in ["op1", "stop"] {
        assert_eq!(
            s.settlement(&c.a, op).unwrap().as_deref(),
            Some("cancelled")
        );
    }
    submit["expected_revision"] = json!(2);
    submit["operation_id"] = json!("later");
    assert_eq!(
        s.admit(&c.a, &actor, &submit).unwrap_err().code,
        "turn_cancelled"
    );
    c.stop();
    assert_eq!(runner_ack(&c), 4);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
