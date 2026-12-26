use serde_json::json;
use std::{fs, path::Path};
use waing_host::{
    contracts::{rollback::*, *},
    runtime::Offline,
};

fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "synthetic".into(),
        policy_revision: 1,
        required: vec![],
    }
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("history").unwrap(),
        generation: 1,
    }
}
fn request(name: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(name).unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    }
}
fn resume(dir: &Path) -> Result<Handle, Error> {
    Owner::open_runner_session(dir, config(), key(), GenerationStart::Resume)
}
fn copy() -> (tempfile::TempDir, Receipt) {
    let source = tempfile::tempdir().unwrap();
    let h = Owner::open_persistent(source.path(), config())
        .unwrap()
        .session(SessionSpec::Create(key()))
        .unwrap();
    let receipt = Offline::default()
        .run(&h, 1, request("old"), Some(json!({"reader":"v1"})))
        .unwrap();
    drop(h);
    let copy = tempfile::tempdir().unwrap();
    fs::copy(
        source.path().join("sdk.sqlite3"),
        copy.path().join("sdk.sqlite3"),
    )
    .unwrap();
    (copy, receipt)
}
#[test]
fn admitted_work_is_not_drained() {
    let (dir, _) = copy();
    let h = resume(dir.path()).unwrap();
    h.submit(request("active")).unwrap();
    assert!(matches!(settled_checkpoint(&h), Err(Error::Fenced)));
}

#[test]
fn interrupted_attempt_stays_pinned_until_reconciliation() {
    let (dir, _) = copy();
    let owner = Owner::open_persistent(dir.path(), config()).unwrap();
    let h = owner.session(SessionSpec::Resume(key())).unwrap();
    let binding = Some(json!({"reader":"v1","engine":"prior"}));
    let id = h
        .submit_bound(request("pending"), binding.clone())
        .unwrap()
        .operation;
    owner
        .request_decision(
            &key(),
            1,
            DecisionId::new("approval").unwrap(),
            id.clone(),
            [1; 32],
            50,
        )
        .unwrap();
    assert!(matches!(settled_checkpoint(&h), Err(Error::Fenced)));
    owner.observe(&key(), 1, &id, Observation::Running).unwrap();
    assert!(matches!(settled_checkpoint(&h), Err(Error::Fenced)));
    drop(h);
    drop(owner);
    let owner = Owner::open_persistent(dir.path(), config()).unwrap();
    let h = owner.session(SessionSpec::Resume(key())).unwrap();
    assert_eq!(h.lookup(id.clone()), Ok(OperationState::Uncertain));
    assert_eq!(h.admission_context(&id), Ok(binding.clone()));
    let driver = Offline::default();
    assert_eq!(
        driver.run(&h, 1, request("pending"), binding),
        Err(Error::Unavailable)
    );
    assert_eq!(driver.calls(), 0);
    assert!(matches!(settled_checkpoint(&h), Err(Error::Fenced)));
    owner
        .observe(&key(), 1, &id, Observation::Settled("reconciled".into()))
        .unwrap();
    assert!(settled_checkpoint(&h).is_ok());
}

// A separate v1 projection avoids comparing two views from the same Handle.
fn read_v1(dir: &Path) -> serde_json::Value {
    use rusqlite::{Connection, OpenFlags};
    use sha2::{Digest, Sha256};
    let db = Connection::open_with_flags(dir.join("sdk.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let (payload, digest): (Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT payload,digest FROM checkpoint WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(Sha256::digest(&payload)[..], digest);
    let data: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(data["principal"], "synthetic");
    assert_eq!(data["sessions"][0][0], json!(key()));
    assert_eq!(data["sessions"][0][1]["epoch"], 1);
    data
}

#[test]
fn resume_and_reopen_preserve_history_and_receipts() {
    let (dir, old) = copy();
    let before = read_v1(dir.path());
    let original = &before["sessions"][0][1];
    let digest: String = rusqlite::Connection::open_with_flags(
        dir.path().join("sdk.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row(
        "SELECT lower(hex(digest)) FROM checkpoint WHERE id=1",
        [],
        |row| row.get(0),
    )
    .unwrap();
    let h = resume(dir.path()).unwrap();
    let first = settled_checkpoint(&h).unwrap();
    assert_eq!(first, digest);
    let driver = Offline::default();
    assert_eq!(
        driver.run(&h, 1, request("old"), Some(json!({"reader":"v1"}))),
        Ok(old.clone())
    );
    assert_eq!(driver.calls(), 0);
    let next = driver
        .run(
            &h,
            1,
            request("new"),
            Some(json!({"reader":"v1","engine":"native"})),
        )
        .unwrap();
    assert_eq!(driver.calls(), 1);
    let second = settled_checkpoint(&h).unwrap();
    assert_ne!(first, second);
    let events = h
        .events(Cursor(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let outcome = h.lookup(next.operation.clone()).unwrap();
    drop(h);
    let after = read_v1(dir.path());
    let timeline = &after["sessions"][0][1];
    for path in ["/conversation/history", "/events"] {
        let prior = original.pointer(path).unwrap().as_array().unwrap();
        let current = timeline.pointer(path).unwrap().as_array().unwrap();
        assert!(!prior.is_empty());
        assert!(
            current.len() > prior.len() && current.starts_with(prior),
            "{path}"
        );
    }
    assert_eq!(
        timeline["operations"]["old"],
        before["sessions"][0][1]["operations"]["old"]
    );
    assert_eq!(timeline["operations"]["old"]["receipt"], json!(old));
    assert_eq!(timeline["operations"]["new"]["receipt"], json!(next));
    assert_eq!(timeline["operations"]["new"]["state"], json!(outcome));
    assert_eq!(timeline["events"], json!(events));
    let reopened = resume(dir.path()).unwrap();
    assert_eq!(settled_checkpoint(&reopened).unwrap(), second);
    assert_eq!(reopened.lookup(next.operation).unwrap(), outcome);
}

#[test]
fn incompatible_version_leaves_all_copy_bytes_unchanged() {
    use sha2::{Digest, Sha256};
    let (dir, _) = copy();
    let mut data = read_v1(dir.path());
    data["version"] = json!(2);
    let payload = serde_json::to_vec(&data).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("sdk.sqlite3")).unwrap();
    db.execute(
        "UPDATE checkpoint SET payload=?1,digest=?2",
        (&payload, &Sha256::digest(&payload)[..]),
    )
    .unwrap();
    drop(db);
    let files = || {
        fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| {
                let p = entry.unwrap().path();
                (p.clone(), fs::read(p).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = files();
    assert!(matches!(
        resume(dir.path()),
        Err(Error::IncompatibleVersion)
    ));
    assert_eq!(files(), before);
}

#[test]
fn competing_resume_and_admission_have_one_owner() {
    let (dir, _) = copy();
    let start = std::sync::Barrier::new(2);
    let compete = |admit: bool| {
        start.wait();
        let h = resume(dir.path())?;
        if admit {
            h.submit(request("active"))?;
        } else {
            settled_checkpoint(&h)?;
        }
        Ok::<_, Error>(h)
    };
    // Retain both results until both attempts finish so the winner cannot release early.
    let (a, b) = std::thread::scope(|scope| {
        let other = scope.spawn(|| compete(true));
        (compete(false), other.join().unwrap())
    });
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(Error::Fenced)) | (Err(Error::Fenced), Ok(_))
    ));
    let admitted = b.is_ok();
    drop((a, b));
    let h = resume(dir.path()).unwrap();
    assert_eq!(
        matches!(
            h.lookup(request("active").operation),
            Ok(OperationState::Admitted(_))
        ),
        admitted
    );
}

#[test]
fn combined_claim_requires_all_matching_evidence() {
    use Boundary::*;
    let claim = Claim {
        artifact: [1; 32],
        target: "macos-arm64",
        edition: "main",
        action: "resume",
        agent: "synthetic-v1",
        connector: "fixture-v1",
    };
    let rows = [
        Native,
        Platform,
        Fixture,
        Rollback,
        AuthorizedAgent,
        AuthorizedConnector,
    ]
    .map(|boundary| Evidence {
        claim,
        boundary,
        passed: true,
    });
    assert!(covers(&claim, &rows));
    for i in 0..rows.len() {
        let mut partial = rows.to_vec();
        partial.remove(i);
        assert!(!covers(&claim, &partial), "missing {:?}", rows[i].boundary);
        let mut conflicting = rows.to_vec();
        conflicting.push(Evidence {
            passed: false,
            ..rows[i]
        });
        assert!(!covers(&claim, &conflicting));
        for other in [
            Claim {
                artifact: [2; 32],
                ..claim
            },
            Claim {
                target: "linux-arm64",
                ..claim
            },
            Claim {
                edition: "unknown",
                ..claim
            },
            Claim {
                action: "reply",
                ..claim
            },
            Claim {
                agent: "other",
                ..claim
            },
            Claim {
                connector: "other",
                ..claim
            },
        ] {
            let mut mixed = rows;
            mixed[i].claim = other;
            assert!(!covers(&claim, &mixed));
        }
    }
    let blank = Claim {
        target: " ",
        ..claim
    };
    assert!(!covers(
        &blank,
        &rows.map(|r| Evidence { claim: blank, ..r })
    ));
}
