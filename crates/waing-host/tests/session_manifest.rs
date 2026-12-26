use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use waing_host::contracts::*;
fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    }
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("copy").unwrap(),
        generation: 1,
    }
}
fn request() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("first").unwrap(),
        turn: Turn::Prompt {
            text: "hi".into(),
            images: vec![],
        },
    }
}
fn interrupted() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let owner = Owner::open_persistent(dir.path(), config()).unwrap();
    let h = owner.session(SessionSpec::Create(key())).unwrap();
    let id = h.submit(request()).unwrap().operation;
    owner.observe(&key(), 1, &id, Observation::Running).unwrap();
    dir
}
fn checkpoint(path: &Path) -> Value {
    let db = rusqlite::Connection::open(path).unwrap();
    let bytes: Vec<u8> = db
        .query_row("select payload from checkpoint", [], |row| row.get(0))
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
#[test]
fn dispatch_pins_native_reader_through_recovery() {
    let dir = interrupted();
    let p = dir.path().join("sdk.sqlite3");
    let pin = json!({"engine":"waing-engine","checkpoint":2,"conversation":1});
    assert_eq!(checkpoint(&p)["sessions"][0][1]["manifests"]["first"], pin);
    let h =
        Owner::open_runner_session(dir.path(), config(), key(), GenerationStart::Resume).unwrap();
    assert_eq!(h.lookup(request().operation), Ok(OperationState::Uncertain));
    let driver = waing_host::runtime::Offline::default();
    assert_eq!(driver.run(&h, 1, request(), None), Err(Error::Unavailable));
    assert_eq!(driver.calls(), 0);
    drop(h);
    assert_eq!(checkpoint(&p)["sessions"][0][1]["manifests"]["first"], pin);
}
#[test]
fn incompatible_reader_cannot_recover_or_rewrite() {
    let dir = interrupted();
    let p = dir.path().join("sdk.sqlite3");
    let mut value = checkpoint(&p);
    value["sessions"][0][1]["manifests"]["first"] =
        json!({"engine":"future","checkpoint":2,"conversation":1});
    let payload = serde_json::to_vec(&value).unwrap();
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute(
            "UPDATE checkpoint SET payload=?1,digest=?2",
            (&payload, &Sha256::digest(&payload)[..]),
        )
        .unwrap();
    let before = fs::read(&p).unwrap();
    assert!(matches!(
        Owner::open_persistent(dir.path(), config()),
        Err(Error::IncompatibleVersion)
    ));
    assert_eq!(fs::read(&p).unwrap(), before);
}

#[test]
fn previous_reader_only_after_drain() {
    let dir = interrupted();
    let p = dir.path().join("sdk.sqlite3");
    assert_eq!(
        checkpoint(&p)["version"],
        2,
        "v1 must refuse during active work"
    );
    let owner = Owner::open_persistent(dir.path(), config()).unwrap();
    owner
        .observe(
            &key(),
            1,
            &request().operation,
            Observation::Settled("reconciled".into()),
        )
        .unwrap();
    drop(owner);
    assert_eq!(checkpoint(&p)["version"], 1);
}
#[test]
fn missing_active_pin_cannot_be_assigned_to_another_engine() {
    let dir = interrupted();
    let p = dir.path().join("sdk.sqlite3");
    let mut value = checkpoint(&p);
    value["sessions"][0][1]
        .as_object_mut()
        .unwrap()
        .remove("manifests");
    for version in [1, 2] {
        value["version"] = json!(version);
        let payload = serde_json::to_vec(&value).unwrap();
        rusqlite::Connection::open(&p)
            .unwrap()
            .execute(
                "UPDATE checkpoint SET payload=?1,digest=?2",
                (&payload, &Sha256::digest(&payload)[..]),
            )
            .unwrap();
        let before = fs::read(&p).unwrap();
        assert!(matches!(
            Owner::open_persistent(dir.path(), config()),
            Err(Error::IncompatibleVersion)
        ));
        assert_eq!(fs::read(&p).unwrap(), before);
    }
}
