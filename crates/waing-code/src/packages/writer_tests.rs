use super::*;
use std::{fs, path::Path};

fn service(home: &Path) -> Service {
    Service::open(
        Profile {
            agent: home.join("native"),
            cwd: home.to_owned(),
            expected_profile: Some(fixture::PROFILE.into()),
            trusted: false,
            offline: true,
        },
        Arc::new(LocalHost),
    )
    .unwrap()
}

#[test]
fn metadata_decision_survives_replay() {
    let home = tempfile::tempdir().unwrap();
    fixture::enrolled(home.path(), &["demo"], false);
    let svc = service(home.path());
    let proof = home.path().join("native/.package-revision");
    let before = fs::read(&proof).unwrap();
    assert_eq!(
        writer::decide(
            &svc,
            "case-1",
            "request",
            |tx| {
                tx.execute("UPDATE installs SET version='2.0'", [])?;
                Ok(())
            },
            |_| {}
        )
        .unwrap(),
        2
    );
    assert_eq!(
        writer::decide(
            &svc,
            "case-1",
            "request",
            |_| panic!("duplicate decision"),
            |_| {}
        )
        .unwrap(),
        2
    );
    assert!(matches!(
        writer::decide(
            &svc,
            "case-1",
            "changed",
            |_| panic!("changed decision"),
            |_| {}
        ),
        Err(PackageError::Conflict)
    ));
    assert_eq!(
        svc.inventory(Scope::Global).unwrap()[0].version.as_deref(),
        Some("2.0")
    );
    let db =
        rusqlite::Connection::open(home.path().join("native/.package-catalog.sqlite3")).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM decisions WHERE op='case-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_ne!(fs::read(proof).unwrap(), before);
}

use writer::Cut;
fn run_cut(home: &Path, phase: &str, cut: Cut) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "packages::writer_tests::cut_child"])
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("DISPOSABLE_TEST_ROOT", home)
        .env("PHASE", phase)
        .env("CUT", format!("{cut:?}"))
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77), "{phase} {cut:?}");
}
#[test]
fn cut_child() {
    let Some(root) = std::env::var_os("DISPOSABLE_TEST_ROOT") else {
        return;
    };
    let svc = service(Path::new(&root));
    let observe = |stage: Cut| {
        if format!("{stage:?}") == std::env::var("CUT").unwrap() {
            std::process::exit(77)
        }
    };
    if std::env::var("PHASE").unwrap() == "write" {
        writer::decide(
            &svc,
            "once",
            "request",
            |tx| {
                if std::env::var("CUT").as_deref() == Ok("DuringCommit") {
                    tx.commit_hook(Some(|| -> bool { std::process::exit(77) }))?;
                }
                tx.execute("UPDATE installs SET version='2.0'", [])?;
                Ok(())
            },
            observe,
        )
        .unwrap();
    } else {
        writer::recover(&svc, observe).unwrap();
    }
    panic!("missed crash boundary")
}
fn prepared() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    fixture::enrolled(home.path(), &["demo"], false);
    rusqlite::Connection::open(home.path().join("native/.package-catalog.sqlite3"))
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL")
        .unwrap();
    home
}
#[test]
fn twice_interrupted_recovery_and_lost_reply() {
    let home = prepared();
    run_cut(home.path(), "write", Cut::Committed);
    let svc = service(home.path());
    assert!(matches!(
        svc.inventory(Scope::Global),
        Err(PackageError::Pending)
    ));
    run_cut(home.path(), "recover", Cut::RecoveryFlush);
    run_cut(home.path(), "recover", Cut::StableFile);
    run_cut(home.path(), "recover", Cut::StableRename);
    assert_eq!(
        svc.inventory(Scope::Global).unwrap()[0].version.as_deref(),
        Some("2.0")
    );
    for _ in 0..2 {
        assert_eq!(
            writer::decide(&svc, "once", "request", |_| panic!("duplicate"), |_| {}).unwrap(),
            2
        );
    }
}

#[test]
fn abandoned_intent_cannot_authorize_retry() {
    for cut in [Cut::IntentRename, Cut::Armed, Cut::DuringCommit] {
        let home = prepared();
        run_cut(home.path(), "write", cut);
        let svc = service(home.path());
        for _ in 0..2 {
            assert!(matches!(
                writer::decide(
                    &svc,
                    "once",
                    "request",
                    |_| panic!("ambiguous replay"),
                    |_| {}
                ),
                Err(PackageError::Unknown)
            ));
        }
    }
}
#[test]
fn remaining_writer_boundaries() {
    for cut in [
        Cut::IntentFile,
        Cut::StableFile,
        Cut::StableRename,
        Cut::Stable,
        Cut::Ack,
    ] {
        let home = prepared();
        run_cut(home.path(), "write", cut);
        let svc = service(home.path());
        let result = svc.inventory(Scope::Global);
        match cut {
            Cut::IntentFile => assert_eq!(result.unwrap()[0].version.as_deref(), Some("1.0")),
            Cut::StableFile => assert!(matches!(result, Err(PackageError::Pending))),
            _ => assert_eq!(result.unwrap()[0].version.as_deref(), Some("2.0")),
        }
    }
}

#[test]
fn writer_real_commit_and_missing_wal_never_reseal_a_fallback() {
    let home = prepared();
    let svc = service(home.path());
    let dir = home.path().join("native");
    let path = dir.join(".package-revision");
    let main = dir.join(".package-catalog.sqlite3");
    let wal = dir.join(".package-catalog.sqlite3-wal");
    let initial = fs::read(&path).unwrap();
    run_cut(home.path(), "write", Cut::Committed);
    let intent = fs::read(&path).unwrap();
    let committed = fs::read(&wal).unwrap();
    assert!(committed.len() > 32);
    fs::rename(&wal, dir.join("held")).unwrap();
    assert!(matches!(
        writer::recover(&svc, |_| {}),
        Err(PackageError::Unknown)
    ));
    assert_eq!(fs::read(&path).unwrap(), intent);
    fs::rename(dir.join("held"), &wal).unwrap();
    assert_eq!(writer::recover(&svc, |_| {}).unwrap(), 2);
    let stable = fs::read(&path).unwrap();
    assert_eq!(
        svc.inventory(Scope::Global).unwrap()[0].version.as_deref(),
        Some("2.0")
    );
    fs::write(&path, &intent).unwrap();
    assert_eq!(writer::recover(&svc, |_| {}).unwrap(), 2);
    assert_eq!(fs::read(&path).unwrap(), stable);
    fs::write(&path, &initial).unwrap();
    assert!(writer::recover(&svc, |_| {}).is_err());
    assert_eq!(fs::read(&path).unwrap(), initial);
    fs::write(&path, &stable).unwrap();
    let bytes = fs::read(&main).unwrap();
    let size = 24 + u32::from_be_bytes(committed[8..12].try_into().unwrap()) as usize;
    let mut broken = committed.clone();
    let offset = broken.len() - size + 4;
    assert_ne!(broken[offset..offset + 4], [0; 4]);
    broken[offset..offset + 4].fill(0);
    fs::write(&wal, &broken).unwrap();
    assert!(svc.inventory(Scope::Global).is_err());
    assert!(writer::recover(&svc, |_| {}).is_err());
    assert_eq!(fs::read(&path).unwrap(), stable);
    assert_eq!(fs::read(&main).unwrap(), bytes);
    assert_eq!(fs::read(&wal).unwrap(), broken);
}

#[test]
fn real_writer_excludes_reader_and_second_writer() {
    let home = prepared();
    let svc = service(home.path());
    let peer = service(home.path());
    writer::decide(
        &svc,
        "decision",
        "one",
        |_| Ok(()),
        |stage| {
            if matches!(stage, Cut::Armed | Cut::Committed | Cut::Stable) {
                assert!(matches!(
                    peer.inventory(Scope::Global),
                    Err(PackageError::Busy)
                ));
                assert!(matches!(
                    writer::decide(&peer, "decision", "one", |_| panic!("duplicate"), |_| {}),
                    Err(PackageError::Busy)
                ));
            }
        },
    )
    .unwrap();
    assert_eq!(
        writer::decide(&peer, "decision", "one", |_| panic!("duplicate"), |_| {}).unwrap(),
        2
    );
}

#[test]
fn empty_operation_refuses_before_change() {
    let home = prepared();
    let svc = service(home.path());
    let touched = std::cell::Cell::new(false);
    let result = writer::decide(
        &svc,
        "",
        "x",
        |_| {
            touched.set(true);
            Ok(())
        },
        |_| {},
    );
    assert!(!touched.get());
    assert!(result.is_err());
}

#[test]
fn writer_refuses_missing_proof_or_old_intent_over_newer_commit() {
    let home = prepared();
    let svc = service(home.path());
    let path = home.path().join("native/.package-revision");
    run_cut(home.path(), "write", Cut::Committed);
    let old = fs::read(&path).unwrap();
    writer::recover(&svc, |_| {}).unwrap();
    writer::decide(&svc, "later", "different", |_| Ok(()), |_| {}).unwrap();
    fs::write(&path, &old).unwrap();
    assert!(writer::recover(&svc, |_| {}).is_err());
    assert_eq!(fs::read(&path).unwrap(), old);
    fs::rename(&path, path.with_extension("unselected")).unwrap();
    assert!(writer::decide(&svc, "new", "x", |_| panic!("unverified"), |_| {}).is_err());
    assert!(writer::recover(&svc, |_| {}).is_err());
    assert!(!path.exists());
}

thread_local! { pub(super) static FAIL_DIR_SYNC:std::cell::Cell<bool>=const{std::cell::Cell::new(false)}; }
#[test]
fn interrupted_rename_cannot_ack_before_a_successful_directory_sync() {
    let home = prepared();
    let svc = service(home.path());
    run_cut(home.path(), "write", Cut::StableRename);
    FAIL_DIR_SYNC.set(true);
    let recover = writer::recover(&svc, |_| {});
    let replay = writer::decide(&svc, "once", "request", |_| panic!("duplicate"), |_| {});
    FAIL_DIR_SYNC.set(false);
    assert!(
        recover.is_err() && replay.is_err(),
        "recover {recover:?}, replay {replay:?}"
    );
    assert_eq!(writer::recover(&svc, |_| {}).unwrap(), 2);
    assert_eq!(
        writer::decide(&svc, "once", "request", |_| panic!("duplicate"), |_| {}).unwrap(),
        2
    );
}

#[test]
fn failed_publication_barrier_never_returns_success() {
    let home = prepared();
    let svc = service(home.path());
    let result = writer::decide(
        &svc,
        "new",
        "one",
        |_| Ok(()),
        |cut| {
            if cut == Cut::StableRename {
                FAIL_DIR_SYNC.set(true);
            }
        },
    );
    FAIL_DIR_SYNC.set(false);
    assert!(matches!(result, Err(PackageError::Pending)));
    assert_eq!(writer::recover(&svc, |_| {}).unwrap(), 2);
    assert_eq!(
        writer::decide(&svc, "new", "one", |_| panic!("duplicate"), |_| {}).unwrap(),
        2
    );
}

#[test]
fn crash_child_leaves_snapshot_storage_outside_the_catalog() {
    let home = prepared();
    run_cut(home.path(), "write", Cut::Committed);
    let service = service(home.path());
    assert!(matches!(service.inventory(Scope::Global), Err(PackageError::Pending)));
    // Neither the interrupted writer nor snapshot reads may store a copy here.
    for entry in fs::read_dir(home.path().join("native")).unwrap() {
        assert!(!entry.unwrap().path().join("inventory").exists());
    }
}
