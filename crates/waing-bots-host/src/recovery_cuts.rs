//! Real host exits against a detached offline runner. Only the subprocess
//! arms a cut, so parallel tests cannot terminate one another.
use crate::supervisor::{Outcome, Supervisor};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command},
};

#[path = "../tests/support/observation.rs"]
mod observation;
use observation::fixture_observation;

thread_local! {
 pub(crate) static HOLD_INTENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
 static CUT: std::cell::Cell<&'static str>=const{std::cell::Cell::new("")};
}
pub(crate) fn at(point: &str) {
    if CUT.get() == point {
        std::process::exit(73)
    }
}
struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn actor() -> waing_bots_wire::Actor {
    waing_bots_wire::Actor {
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
fn request(n: usize) -> Value {
    json!({"generation":1,"method":"submit","operation_id":format!("op{n}"),"turn_id":format!("turn{n}"),"expected_revision":n-1,"major":1,"target":actor().bot,"payload":"hello"})
}

#[test]
#[ignore = "requires an explicit native runner"]
fn host_death() {
    if let Ok(cut) = std::env::var("WAING_HOST_CUT") {
        let root = PathBuf::from(std::env::var_os("WAING_CUT_ROOT").unwrap());
        let s = Supervisor::offline_fixture(&crate::open(&root).unwrap()).unwrap();
        let a = s
            .attach(&std::env::var("WAING_CUT_SESSION").unwrap())
            .unwrap();
        CUT.set(cut.leak());
        if std::env::var_os("WAING_CUT_FIRST").is_some() {
            s.admit(&a, &actor(), &request(1)).unwrap();
        }
        s.reconcile(&a).unwrap();
        panic!("missed cut {cut}", cut = CUT.get());
    }
    for point in [
        "intent",
        "claim",
        "reply",
        "receipt",
        "before_commit",
        "after_commit",
        "ack",
    ] {
        run_cut(point, None);
    }
    for point in ["before_commit", "after_commit"] {
        for flags in [(true, false), (false, true), (true, true)] {
            run_cut(point, Some(flags));
        }
    }
}

fn run_cut(point: &str, conversion: Option<(bool, bool)>) {
    eprintln!("host cut {point} {conversion:?}");
    let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let s = Supervisor::offline_fixture(&crate::open(root).unwrap()).unwrap();
    let (a, child) = s.launch(&runner).unwrap();
    let live = Runner(child);
    let db = rusqlite::Connection::open(root.join("bots/bots.sqlite3")).unwrap();
    let (legacy, lost) = conversion.unwrap_or_default();
    let mut command = Command::new(std::env::current_exe().unwrap());
    if conversion.is_some() {
        s.admit(&a, &actor(), &request(1)).unwrap();
        s.reconcile(&a).unwrap();
        s.admit(&a, &actor(), &request(2)).unwrap();
        if legacy {
            restore_legacy(&db, &a.session, 3)
        }
        if lost {
            assert_eq!(
                db.execute(
                    "UPDATE engine_intents SET receipt=NULL,proof=NULL WHERE op='op2'",
                    []
                )
                .unwrap(),
                1
            )
        }
    } else {
        command.env("WAING_CUT_FIRST", "1");
    }
    drop(s);
    let status = command
        .args(["--ignored", "--exact", "recovery_cuts::host_death"])
        .env("WAING_HOST_CUT", point)
        .env("WAING_CUT_ROOT", root)
        .env("WAING_CUT_SESSION", &a.session)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73), "missing {point}");
    let observed = fixture_observation(root, &a.session);
    let calls = if conversion.is_some() {
        2
    } else if matches!(point, "intent" | "claim") {
        0
    } else {
        1
    };
    assert_eq!(observed["fixture_calls"], calls);
    drop(live);
    let checkpoint = || {
        let bytes: Vec<u8> = rusqlite::Connection::open(
            root.join("bots/engines")
                .join(&a.session)
                .join("sdk.sqlite3"),
        )
        .unwrap()
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["sessions"][0][1]["ack"]
            .as_i64()
            .unwrap()
    };
    let published = matches!(point, "after_commit" | "ack");
    let base = if conversion.is_some() { 3 } else { 0 };
    let end = base + 3;
    let host_state = || {
        db.query_row("SELECT cursor,(SELECT count(*) FROM engine_conversions),(SELECT count(*) FROM engine_intents WHERE receipt IS NOT NULL),(SELECT count(*) FROM engine_events WHERE cursor=3 AND result IS NULL) FROM engine_attempts",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))).unwrap()
    };
    assert_eq!(checkpoint(), if point == "ack" { end } else { base });
    let receipts = if conversion.is_some() {
        2 - i64::from(lost && !published)
    } else {
        i64::from(!matches!(point, "intent" | "claim" | "reply"))
    };
    assert_eq!(
        host_state(),
        (
            if published { end } else { base },
            i64::from(legacy && published),
            receipts,
            i64::from(legacy && !published)
        )
    );
    let mut saved = None;
    for pass in 0..2 {
        let s = Supervisor::offline_fixture(&crate::open(root).unwrap()).unwrap();
        let next = s.attach(&a.session).unwrap();
        let live = Runner(s.recover_detached(&next, &runner).unwrap());
        let outcome = s.reconcile(&next);
        if point == "claim" {
            assert_eq!(outcome.unwrap_err().code, "recovery_required");
            assert_eq!(host_state(), (0, 0, 0, 0));
        } else {
            assert_eq!(outcome.unwrap(), Outcome::Attached { cursor: end });
            assert_eq!(host_state(), (end, i64::from(legacy), end / 3, 0));
            let results: Vec<_> = (1..=end / 3)
                .map(|i| s.settlement(&next, &format!("op{i}")).unwrap().unwrap())
                .collect();
            if let Some(old) = saved.replace(results.clone()) {
                assert_eq!(old, results);
            }
        }
        let obs = fixture_observation(root, &a.session);
        assert_eq!(
            obs["fixture_calls"],
            usize::from(point == "intent" && pass == 0)
        );
        if calls > 0 {
            assert_eq!(obs["events"], observed["events"]);
        }
        drop(live);
        assert_eq!(checkpoint(), if point == "claim" { 0 } else { end });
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
#[ignore = "requires an explicit native runner"]
fn malformed_native_chunks() {
    let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let s = Supervisor::offline_fixture(&crate::open(root).unwrap()).unwrap();
    let (a, child) = s.launch(&runner).unwrap();
    let _live = Runner(child);
    let mut req = request(1);
    req["payload"] = json!("雪".repeat(100_000));
    s.admit(&a, &actor(), &req).unwrap();
    for fault in ["missing", "repeat", "gap", "total", "snapshot", "digest"] {
        CUT.set(fault);
        crate::supervisor::ACK_WRITES.set(0);
        assert_eq!(
            s.reconcile(&a).unwrap_err().code,
            "recovery_required",
            "{fault}"
        );
        assert_eq!(CUT.get(), "", "fault injection was not reached");
        assert_eq!(s.credentials(&a).unwrap().1, 0);
        assert_eq!(s.settlement(&a, "op1").unwrap(), None);
        assert_eq!(crate::supervisor::ACK_WRITES.get(), 0);
    }
    assert_eq!(s.reconcile(&a).unwrap(), Outcome::Attached { cursor: 3 });
    assert_eq!(fixture_observation(root, &a.session)["fixture_calls"], 1);
}

// Mutate a real second chunk at the authenticated decoder boundary.
pub(crate) fn chunk(mut body: Value, offset: usize) -> Value {
    if offset > 0 {
        match CUT.get() {
            "missing" => {
                body.as_object_mut().unwrap().remove("offset");
            }
            "repeat" => body["offset"] = json!(0),
            "gap" => body["offset"] = json!(offset + 1),
            "total" => body["total"] = json!(body["total"].as_u64().unwrap() + 1),
            "snapshot" => body["snapshot"] = json!("other"),
            "digest" => body["sha256"] = json!("0".repeat(64)),
            _ => return body,
        }
        CUT.set("");
    }
    body
}

#[test]
#[ignore = "requires an explicit native runner"]
fn interrupted_chat_directory_is_recoverable() {
    if let Ok(root) = std::env::var("WPC2_LAUNCH_ROOT") {
        let host = crate::open(PathBuf::from(root).as_path()).unwrap();
        let supervisor = Supervisor::offline_fixture(&host).unwrap();
        let mut who = actor();
        who.bot = std::env::var("WPC2_LAUNCH_BOT").unwrap();
        CUT.set("chat_directory");
        let (_, child) = supervisor
            .launch_chat(
                &PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap()),
                &who,
                &std::env::var("WPC2_LAUNCH_ID").unwrap(),
            )
            .unwrap();
        drop(Runner(child));
        panic!("missed directory cut");
    }
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = crate::open(root.path()).unwrap();
    let data=br#"{"action":"bots.create","target":"local","expected_revision":0,"major":1,"operation_id":"bot","name":"Atlas"}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let mut who = actor();
    who.bot = "local".into();
    host.apply(waing_bots_wire::Command {
        actor: who,
        request: waing_bots_wire::decode(&frame).unwrap(),
    })
    .unwrap();
    let bot = std::fs::read_dir(root.path().join("bots/homes"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    let chat = host
        .chats(&bot, crate::turns::Audience::Owner)
        .home("pi")
        .unwrap();
    drop(host);
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "recovery_cuts::interrupted_chat_directory_is_recoverable",
        ])
        .env("WPC2_LAUNCH_ROOT", root.path())
        .env("WPC2_LAUNCH_BOT", &bot)
        .env("WPC2_LAUNCH_ID", &chat.id)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    let h = crate::open(root.path()).unwrap();
    let s = Supervisor::offline_fixture(&h).unwrap();
    let a = s.attach(&chat.id).unwrap();
    let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
    let _live = Runner(s.recover_detached(&a, &runner).unwrap());
    assert_eq!(
        fixture_observation(root.path(), &a.session)["fixture_calls"],
        0
    );
    let sibling = h
        .chats(&bot, crate::turns::Audience::Owner)
        .side("pi", "codex", &[], false)
        .unwrap();
    let elsewhere = root.path().join("bots/engines").join(&sibling.id);
    std::fs::create_dir(&elsewhere).unwrap();
    let mut who = actor();
    who.bot = bot;
    assert!(s.launch_chat(&runner, &who, &sibling.id).is_err());
    assert!(s.attach(&sibling.id).is_err());
}
