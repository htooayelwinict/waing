#![cfg(unix)]

mod package_support;

use package_support::list;
use std::fs;

#[test]
fn offline_empty_inventory() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join("native");
    fs::create_dir(&agent).unwrap();
    let out = list(home.path(), None);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout.as_slice(), b"[]\n");
    assert!(out.stderr.is_empty());
    assert_eq!(fs::read_dir(&agent).unwrap().count(), 0);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

use package_support::{PROFILE, enrolled, seal};
fn populated(names: &[&str]) {
    let home = tempfile::tempdir().unwrap();
    let expected = enrolled(home.path(), names, false);
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}
#[test]
fn offline_populated_inventory() {
    populated(&["demo"]);
}
#[test]
fn ordinal_inventory() {
    populated(&["second", "demo"]);
}
#[test]
fn absent_enrolled_store() {
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], true);
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("storage unavailable"),
        "{:?}",
        out.stderr
    );
}

#[test]
fn refuses_unverifiable_inventory() {
    let mut failures = Vec::new();
    for case in [
        "unknown",
        "lost_anchor",
        "owner",
        "payload",
        "settings",
        "link",
        "revision",
        "profile",
        "catalog",
    ] {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("native");
        let root = agent.join("packages");
        let mut profile = Some(PROFILE);
        if matches!(case, "unknown" | "lost_anchor") {
            fs::create_dir(&agent).unwrap();
            if case == "unknown" {
                profile = None;
                fs::write(agent.join("legacy"), "data").unwrap();
            }
        } else {
            enrolled(home.path(), &["demo"], false);
            match case {
                "owner" => fs::write(root.join(".package-owner"), "{}").unwrap(),
                "payload" => {
                    fs::rename(root.join("demo/demo.txt"), root.join("demo/moved")).unwrap()
                }
                "settings" => fs::write(agent.join("settings.json"), "{}").unwrap(),
                "link" => fs::rename(root.join("demo"), root.join("other")).unwrap(),
                "revision" | "catalog" => {
                    let c =
                        rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
                    c.execute(
                        if case == "revision" {
                            "UPDATE bindings SET revision=3"
                        } else {
                            "UPDATE meta SET catalog_uuid='different'"
                        },
                        [],
                    )
                    .unwrap();
                }
                "profile" => profile = Some("33333333-3333-4333-8333-333333333333"),
                _ => unreachable!(),
            }
        }
        let out = list(home.path(), profile);
        if out.status.code() != Some(1)
            || !out.stdout.is_empty()
            || !String::from_utf8_lossy(&out.stderr).contains("storage unavailable")
        {
            failures.push(case);
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn enrolled_identity_survives_open_to_inventory() {
    use waing_host::package_api::{LocalHost, Profile, Scope, Service};
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let service = Service::open(
        Profile {
            agent: agent.clone(),
            cwd: home.path().to_owned(),
            expected_profile: Some(PROFILE.into()),
            trusted: false,
            offline: true,
        },
        std::sync::Arc::new(LocalHost::new()),
    )
    .unwrap();
    fs::rename(&agent, home.path().join("displaced")).unwrap();
    fs::create_dir(&agent).unwrap();
    assert!(
        service.inventory(Scope::Global).is_err(),
        "replaced enrolled directory admitted as empty"
    );
}

#[test]
fn clean_wal_inventory_leaves_no_sidecars() {
    let home = tempfile::tempdir().unwrap();
    let expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(db);
    assert!(!agent.join(".package-catalog.sqlite3-wal").exists());
    assert!(!agent.join(".package-catalog.sqlite3-shm").exists());
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}

fn open_inventory(home: &std::path::Path) -> waing_host::package_api::Service {
    use waing_host::package_api::{LocalHost, Profile, Service};
    Service::open(
        Profile {
            agent: home.join("native"),
            cwd: home.to_owned(),
            expected_profile: Some(PROFILE.into()),
            trusted: false,
            offline: true,
        },
        std::sync::Arc::new(LocalHost::new()),
    )
    .unwrap()
}

#[test]
fn different_valid_enrollment_is_not_the_admitted_one() {
    use waing_host::package_api::Scope;
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let service = open_inventory(home.path());
    let agent = home.path().join("native");
    fs::rename(&agent, home.path().join("old")).unwrap();
    enrolled(home.path(), &["other"], false);
    assert_eq!(
        open_inventory(home.path())
            .inventory(Scope::Global)
            .unwrap()[0]
            .source,
        "./other"
    );
    assert!(service.inventory(Scope::Global).is_err());
}

#[test]
fn same_directory_cannot_lose_enrollment() {
    use waing_host::package_api::Scope;
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let service = open_inventory(home.path());
    let agent = home.path().join("native");
    for file in fs::read_dir(&agent).unwrap() {
        let entry = file.unwrap();
        fs::rename(entry.path(), home.path().join(entry.file_name())).unwrap();
    }
    assert!(service.inventory(Scope::Global).is_err());
}

#[test]
fn concurrent_admission_conflict_refuses_then_recovers() {
    use waing_host::package_api::Scope;
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let service = open_inventory(home.path());
    let guard = fs::File::open(home.path().join("native")).unwrap();
    observe_exclusive(&guard, "after open");
    assert!(service.inventory(Scope::Global).is_err());
    guard.unlock().unwrap();
    assert_eq!(service.inventory(Scope::Global).unwrap().len(), 1);
}

fn current_wal(detached: bool) {
    let home = tempfile::tempdir().unwrap();
    let mut expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let main = agent.join(".package-catalog.sqlite3");
    let wal = agent.join(".package-catalog.sqlite3-wal");
    let origin = if detached {
        home.path().join("origin")
    } else {
        main.clone()
    };
    if detached {
        fs::rename(&main, &origin).unwrap();
    }
    let db = rusqlite::Connection::open(&origin).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let before = fs::read(&origin).unwrap();
    db.execute_batch("UPDATE installs SET version='2.0';")
        .unwrap();
    seal(&agent, &db);
    db.execute_batch("BEGIN IMMEDIATE; UPDATE installs SET version='3.0';")
        .unwrap();
    assert_eq!(fs::read(&origin).unwrap(), before);
    if detached {
        fs::copy(&origin, &main).unwrap();
        fs::copy(home.path().join("origin-wal"), &wal).unwrap();
        assert!(!agent.join(".package-catalog.sqlite3-shm").exists());
    }
    assert!(wal.metadata().unwrap().len() > 32);
    expected[0]["version"] = "2.0".into();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}
#[test]
fn live_wal_committed_only() {
    current_wal(false)
}
#[test]
fn current_wal_without_index() {
    current_wal(true)
}

#[test]
fn ambiguous_journal_never_falls_back_to_main() {
    let mut accepted = vec![];
    for suffix in ["-journal", "-wal"] {
        let home = tempfile::tempdir().unwrap();
        enrolled(home.path(), &["demo"], false);
        fs::write(
            home.path()
                .join(format!("native/.package-catalog.sqlite3{suffix}")),
            b"incomplete",
        )
        .unwrap();
        let output = list(home.path(), Some(PROFILE));
        if output.status.code() != Some(1) || !output.stdout.is_empty() {
            accepted.push(suffix);
        }
    }
    assert!(accepted.is_empty(), "{accepted:?}");
}

#[test]
fn writer_holds_store_across_wal_commit_and_reader_retries() {
    let home = tempfile::tempdir().unwrap();
    let mut expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let guard = fs::File::open(agent.join("packages")).unwrap();
    guard.try_lock().unwrap();
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; BEGIN IMMEDIATE; UPDATE installs SET version='2.0';").unwrap();
    for step in ["before", "after"] {
        if step == "after" {
            db.execute_batch("COMMIT").unwrap();
            seal(&agent, &db);
        }
        let blocked = list(home.path(), Some(PROFILE));
        assert_eq!(blocked.status.code(), Some(1), "{step}");
        assert!(blocked.stdout.is_empty());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("busy"));
    }
    guard.unlock().unwrap();
    expected[0]["version"] = "2.0".into();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}

// Only contention is observable for a bounded interval. Other errors fail
// immediately. Keep the Service alive to detect a retained admission lock.
fn observe_exclusive(file: &fs::File, phase: &str) {
    let start = std::time::Instant::now();
    let mut blocked = 0;
    loop {
        match file.try_lock() {
            Ok(()) => {
                eprintln!(
                    "{phase}: {blocked} WouldBlock, acquired in {:?}",
                    start.elapsed()
                );
                return;
            }
            Err(fs::TryLockError::WouldBlock)
                if start.elapsed() < std::time::Duration::from_millis(250) =>
            {
                blocked += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(e) => panic!(
                "{phase}: {e:?} after {blocked} WouldBlock, {:?}",
                start.elapsed()
            ),
        }
    }
}

#[test]
fn normal_release_is_bounded_even_while_service_is_live() {
    use waing_host::package_api::{PackageError, Scope};
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let service = open_inventory(home.path());
    for dir in [&agent, &agent.join("packages")] {
        assert_eq!(service.inventory(Scope::Global).unwrap().len(), 1);
        {
            let writer = fs::File::open(dir).unwrap();
            observe_exclusive(&writer, "after inventory");
            assert!(matches!(
                service.inventory(Scope::Global),
                Err(PackageError::Busy)
            ));
        }
        let start = std::time::Instant::now();
        let mut busy = 0;
        loop {
            match service.inventory(Scope::Global) {
                Ok(rows) => {
                    assert_eq!(rows.len(), 1);
                    eprintln!(
                        "after writer drop: {busy} Busy, acquired in {:?}",
                        start.elapsed()
                    );
                    break;
                }
                Err(PackageError::Busy)
                    if start.elapsed() < std::time::Duration::from_millis(250) =>
                {
                    busy += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => panic!(
                    "after writer drop: {e:?} after {busy} Busy, {:?}",
                    start.elapsed()
                ),
            }
        }
    }
}

#[test]
fn first_wal_spill_rollback_keeps_committed_inventory() {
    let home = tempfile::tempdir().unwrap();
    let expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let guard = fs::File::open(agent.join("packages")).unwrap();
    guard.try_lock().unwrap();
    let main = agent.join(".package-catalog.sqlite3");
    let db = rusqlite::Connection::open(&main).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=3; PRAGMA cache_spill=ON;").unwrap();
    let before = fs::read(&main).unwrap();
    db.execute_batch("BEGIN IMMEDIATE; UPDATE installs SET version='discard'; CREATE TABLE spill(bytes BLOB); INSERT INTO spill VALUES(zeroblob(262144)); ROLLBACK;").unwrap();
    let wal = agent.join(".package-catalog.sqlite3-wal");
    assert!(wal.metadata().unwrap().len() > 32);
    assert_eq!(fs::read(&main).unwrap(), before);
    assert_eq!(
        db.query_row("PRAGMA wal_checkpoint(NOOP)", [], |r| r.get::<_, i64>(1))
            .unwrap(),
        0
    );
    guard.unlock().unwrap();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
    let bad = tempfile::tempdir().unwrap();
    enrolled(bad.path(), &["demo"], false);
    let bad_main = bad.path().join("native/.package-catalog.sqlite3");
    rusqlite::Connection::open(bad_main)
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL;")
        .unwrap();
    let mut bytes = fs::read(wal).unwrap();
    bytes[56] ^= 1;
    fs::write(
        bad.path().join("native/.package-catalog.sqlite3-wal"),
        bytes,
    )
    .unwrap();
    // Damaged uncommitted garbage changes no protected logical state.
    let unchanged = list(bad.path(), Some(PROFILE));
    assert_eq!(unchanged.status.code(), Some(0));
    let inventory: serde_json::Value = serde_json::from_slice(&unchanged.stdout).unwrap();
    assert_eq!(inventory[0]["version"], "1.0");
}

#[test]
fn restarted_wal_with_retired_suffix_keeps_checkpointed_inventory() {
    let home = tempfile::tempdir().unwrap();
    let mut expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let guard = fs::File::open(agent.join("packages")).unwrap();
    guard.try_lock().unwrap();
    let main = agent.join(".package-catalog.sqlite3");
    let db = rusqlite::Connection::open(&main).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=3; PRAGMA cache_spill=ON; BEGIN; UPDATE installs SET version='2.0'; UPDATE decisions SET request=hex(zeroblob(524288)); COMMIT;").unwrap();
    let wal = agent.join(".package-catalog.sqlite3-wal");
    seal(&agent, &db);
    let prior = fs::read(&wal).unwrap();
    // RESTART belongs exclusively to the synthetic fixture writer.
    assert_eq!(
        db.query_row("PRAGMA wal_checkpoint(RESTART)", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("BEGIN; UPDATE installs SET version='discard'; UPDATE installs SET location=hex(zeroblob(65536)); ROLLBACK;").unwrap();
    let current = fs::read(&wal).unwrap();
    assert_eq!(prior.len(), current.len());
    assert_ne!(prior[16..24], current[16..24]);
    assert_eq!(current[40..48], current[16..24]);
    assert_eq!(
        prior[prior.len() - 4096 - 24..],
        current[current.len() - 4096 - 24..]
    );
    assert_eq!(
        db.query_row("PRAGMA wal_checkpoint(NOOP)", [], |r| r.get::<_, i64>(1))
            .unwrap(),
        0
    );
    guard.unlock().unwrap();
    expected[0]["version"] = "2.0".into();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}

#[test]
fn damaged_commit_must_not_look_like_retired_pages() {
    for (prior_commit, change_second) in [(true, false), (false, false), (false, true)] {
        let home = tempfile::tempdir().unwrap();
        enrolled(home.path(), &["demo"], false);
        let agent = home.path().join("native");
        let origin = home.path().join("origin");
        let main = agent.join(".package-catalog.sqlite3");
        fs::rename(&main, &origin).unwrap();
        let db = rusqlite::Connection::open(&origin).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        if prior_commit {
            db.execute_batch("UPDATE installs SET version='1.5';")
                .unwrap();
        }
        db.execute_batch(
            "BEGIN; UPDATE installs SET version='2.0'; UPDATE meta SET high_water=2; COMMIT;",
        )
        .unwrap();
        seal(&agent, &db);
        fs::copy(&origin, &main).unwrap();
        let mut log = fs::read(home.path().join("origin-wal")).unwrap();
        let size = 24 + u32::from_be_bytes(log[8..12].try_into().unwrap()) as usize;
        assert_eq!(log.len(), 32 + (2 + usize::from(prior_commit)) * size);
        let last = log.len() - size;
        let end = &mut log[last..];
        assert_ne!(&end[4..8], &[0; 4]);
        let prior = u32::from_be_bytes(end[8..12].try_into().unwrap()).wrapping_sub(1);
        end[8..12].copy_from_slice(&prior.to_be_bytes());
        if change_second {
            end[12] ^= 1;
        }
        fs::write(agent.join(".package-catalog.sqlite3-wal"), log).unwrap();
        let out = list(home.path(), Some(PROFILE));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn shorter_commit_after_spill_does_not_revive_abandoned_frames() {
    for prior in [false, true] {
        shorter_commit(prior);
    }
}
fn shorter_commit(prior: bool) {
    let home = tempfile::tempdir().unwrap();
    let mut expected = enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let guard = fs::File::open(agent.join("packages")).unwrap();
    guard.try_lock().unwrap();
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=3; PRAGMA cache_spill=ON;").unwrap();
    if prior {
        db.execute_batch("UPDATE installs SET version='1.5';")
            .unwrap();
    }
    db.execute_batch("
    BEGIN; UPDATE installs SET version='discard'; CREATE TABLE scratch(bytes BLOB); INSERT INTO scratch VALUES(zeroblob(262144)); ROLLBACK;").unwrap();
    let wal = agent.join(".package-catalog.sqlite3-wal");
    let before = fs::read(&wal).unwrap();
    db.execute_batch("UPDATE installs SET version='2.0'")
        .unwrap();
    seal(&agent, &db);
    let after = fs::read(&wal).unwrap();
    assert_eq!(
        db.query_row("PRAGMA wal_checkpoint(NOOP)", [], |r| r.get::<_, i64>(1))
            .unwrap(),
        if prior { 2 } else { 1 }
    );
    let size = 24 + u32::from_be_bytes(after[8..12].try_into().unwrap()) as usize;
    assert!(after.len() > 32 + (1 + usize::from(prior)) * size);
    assert_eq!(
        &before[32 + (1 + usize::from(prior)) * size..],
        &after[32 + (1 + usize::from(prior)) * size..]
    );
    if prior {
        assert_eq!(after[16..24], after[40 + 2 * size..48 + 2 * size]);
    }
    guard.unlock().unwrap();
    expected[0]["version"] = "2.0".into();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::Value::Array(expected)
    );
}

#[test]
fn lost_final_commit_size_cannot_publish_previous_inventory() {
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let origin = home.path().join("writer");
    let main = agent.join(".package-catalog.sqlite3");
    fs::rename(&main, &origin).unwrap();
    let db = rusqlite::Connection::open(&origin).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         UPDATE installs SET version='1.5';
         UPDATE installs SET version='2.0';",
    )
    .unwrap();
    seal(&agent, &db);
    fs::copy(&origin, &main).unwrap();
    let mut log = fs::read(home.path().join("writer-wal")).unwrap();
    let size = 24 + u32::from_be_bytes(log[8..12].try_into().unwrap()) as usize;
    assert_eq!(log.len(), 32 + 2 * size);
    let fixture = agent.join(".package-catalog.sqlite3-wal");
    fs::write(&fixture, &log).unwrap();
    let intact = list(home.path(), Some(PROFILE));
    assert_eq!(intact.status.code(), Some(0));
    let rows: serde_json::Value = serde_json::from_slice(&intact.stdout).unwrap();
    assert_eq!(rows[0]["version"], "2.0");
    let commit = &mut log[32 + size + 4..32 + size + 8];
    assert_ne!(commit, &[0; 4]);
    commit.fill(0);
    fs::write(&fixture, &log).unwrap();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn legacy_enrollment_cannot_issue_its_own_proof() {
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let agent = home.path().join("native");
    let anchor = agent.join(".package-activation");
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&anchor).unwrap()).unwrap();
    doc["format"] = 1.into();
    fs::write(anchor, doc.to_string()).unwrap();
    let out = list(home.path(), Some(PROFILE));
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

#[test]
fn proof_is_mandatory_and_bound_to_the_entire_state() {
    let mut failed = vec![];
    for case in [
        "missing",
        "swapped",
        "checksum",
        "high_water",
        "same_revision",
        "schema",
        "receipt",
        "replayed",
    ] {
        let home = tempfile::tempdir().unwrap();
        enrolled(home.path(), &["demo"], false);
        let agent = home.path().join("native");
        let proof = agent.join(".package-revision");
        let intact = list(home.path(), Some(PROFILE));
        assert_eq!(intact.status.code(), Some(0), "{case}");
        let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
        match case {
            "missing" => {
                fs::rename(&proof, agent.join("scratch")).unwrap();
            }
            "swapped" => {
                let other = tempfile::tempdir().unwrap();
                enrolled(other.path(), &["demo"], false);
                let alt = other.path().join("native/.package-revision");
                fs::copy(alt, &proof).unwrap();
            }
            "checksum" => fs::write(&proof, b"broken").unwrap(),
            "high_water" => db.execute_batch("UPDATE meta SET high_water=2").unwrap(),
            "same_revision" => db
                .execute_batch("UPDATE installs SET location='different'")
                .unwrap(),
            "schema" => db.execute_batch("CREATE TABLE extra(a)").unwrap(),
            "receipt" => db
                .execute_batch("UPDATE decisions SET outcome='changed'")
                .unwrap(),
            "replayed" => db
                .execute_batch("UPDATE installs SET version='old'")
                .unwrap(),
            _ => unreachable!(),
        }
        drop(db);
        let out = list(home.path(), Some(PROFILE));
        if out.status.code() != Some(1) || !out.stdout.is_empty() {
            failed.push(case);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn intent_is_unknown_with_predecessor_and_pending_with_target() {
    use sha2::{Digest, Sha256};
    for committed in [false, true] {
        let home = tempfile::tempdir().unwrap();
        enrolled(home.path(), &["demo"], false);
        let agent = home.path().join("native");
        let file = agent.join(".package-revision");
        let read = || {
            serde_json::from_slice::<serde_json::Value>(&fs::read(&file).unwrap()).unwrap()[0][2]
                .clone()
        };
        let a = read();
        let mut db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch("INSERT INTO decisions VALUES(2,'44444444-4444-4444-8444-444444444444','op','request','ok')").unwrap();
        seal(&agent, &tx);
        let b = read();
        if committed {
            tx.commit().unwrap();
        } else {
            tx.rollback().unwrap();
        }
        drop(db);
        let body = serde_json::json!([2, "intent", a, b, "op"]);
        let checksum = format!("{:x}", Sha256::digest(body.to_string()));
        fs::write(&file, serde_json::json!([body, checksum]).to_string()).unwrap();
        let out = list(home.path(), Some(PROFILE));
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains(if committed {
                "committed-pending"
            } else {
                "unknown"
            }),
            "{err}"
        );
    }
}

#[test]
fn activation_key_order_is_not_identity() {
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let anchor = home.path().join("native/.package-activation");
    let doc: serde_json::Value = serde_json::from_slice(&fs::read(&anchor).unwrap()).unwrap();
    let reordered = format!(
        "{{\"state\":\"active\",\"profile\":{},\"epoch\":1,\"format\":2,\"membership\":1,\"proof\":\".package-revision\",\"bindings\":{}}}",
        doc["profile"], doc["bindings"]
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reordered).unwrap(),
        doc
    );
    fs::write(anchor, reordered).unwrap();
    assert_eq!(list(home.path(), Some(PROFILE)).status.code(), Some(0));
}

#[test]
fn reject_bad_checksum_and_unsupported_proof_format() {
    for unsupported in [true, false] {
        let home = tempfile::tempdir().unwrap();
        enrolled(home.path(), &["demo"], false);
        let path = home.path().join("native/.package-revision");
        let mut envelope: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if unsupported {
            use sha2::{Digest, Sha256};
            envelope[0][0] = 3.into();
            envelope[1] = format!("{:x}", Sha256::digest(envelope[0].to_string())).into();
        } else {
            envelope[1] = "0".repeat(64).into();
        }
        fs::write(path, envelope.to_string()).unwrap();
        let out = list(home.path(), Some(PROFILE));
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn enrolled_pin_required_for_cli_and_sdk() {
    use waing_host::package_api::{LocalHost, Profile, Service};
    let home = tempfile::tempdir().unwrap();
    enrolled(home.path(), &["demo"], false);
    let mut denied = vec![];
    for pin in [
        Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
        None,
        Some(PROFILE),
    ] {
        let out = list(home.path(), pin);
        let sdk = Service::open(
            Profile {
                agent: home.path().join("native"),
                cwd: home.path().to_owned(),
                expected_profile: pin.map(String::from),
                trusted: false,
                offline: true,
            },
            std::sync::Arc::new(LocalHost),
        );
        denied.push((out.status.code(), out.stdout.is_empty(), sdk.is_err()));
    }
    assert_eq!(
        denied,
        [
            (Some(1), true, true),
            (Some(1), true, true),
            (Some(0), false, false)
        ]
    );
}

mod provision;

struct Plain {
    _home: tempfile::TempDir,
    root: std::path::PathBuf,
    agent: std::path::PathBuf,
    id: String,
    /// Extra environment, such as a PATH that names the git program.
    env: Vec<(String, String)>,
}
impl Plain {
    fn new() -> Self {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let agent = root.join("agent");
        fs::create_dir(&agent).unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(root.join("demo/skills/a")).unwrap();
        fs::write(
            root.join("demo/skills/a/SKILL.md"),
            "---\nname: a\ndescription: x\n---\nhi\n",
        )
        .unwrap();
        let mut plain = Self {
            _home: home,
            root,
            agent,
            id: String::new(),
            env: vec![],
        };
        plain.manifest(r#"{"name":"demo","version":"1.0"}"#);
        let mut child = plain.command(&["package-init"]).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{}", plain.agent.display()).unwrap();
        let out = child.wait_with_output().unwrap();
        plain.id = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        plain
    }
    fn manifest(&self, text: &str) {
        fs::write(self.root.join("demo/package.json"), text).unwrap();
    }
    fn command(&self, args: &[&str]) -> std::process::Command {
        use std::process::Stdio;
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_waing"));
        c.env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", &self.root)
            .env("WAING_CODING_AGENT_DIR", &self.agent)
            .current_dir(&self.root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !self.id.is_empty() {
            c.env("WAING_PACKAGE_PROFILE_ID", &self.id);
        }
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
        c
    }
    fn say(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn refuse(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        assert!(out.stdout.is_empty());
        String::from_utf8(out.stderr).unwrap()
    }
}

#[test]
fn plain_package_commands_print_python_results() {
    let plain = Plain::new();
    let (root, agent, id) = (&plain.root, &plain.agent, &plain.id);
    let say = |args: &[&str]| plain.say(args);
    let installed = say(&["install", "./demo", "--offline"]);
    let path = installed
        .strip_prefix("Installed ./demo: ")
        .unwrap_or_else(|| panic!("{installed}"))
        .trim_end();
    assert!(
        std::path::Path::new(path)
            .join("skills/a/SKILL.md")
            .is_file()
    );
    assert_eq!(say(&["update", "--offline"]), "Updated 1 package\n");
    assert_eq!(
        say(&["config", "--add", "./other"]),
        "Configured 2 global package source(s)\n"
    );
    assert_eq!(
        say(&["config", "--remove", "./other"]),
        "Configured 1 global package source(s)\n"
    );
    // The same choice of resources is reachable through the public API.
    let selected = waing_host::package_api::Service::open(
        waing_host::package_api::Profile {
            agent: agent.clone(),
            cwd: root.clone(),
            expected_profile: Some(id.clone()),
            trusted: false,
            offline: true,
        },
        std::sync::Arc::new(waing_host::package_api::LocalHost::new()),
    )
    .unwrap()
    .select(&[])
    .unwrap();
    let kinds = |s: &waing_host::package_api::Selection| {
        s.resources.iter().map(|r| r.kind).collect::<Vec<_>>()
    };
    assert_eq!(kinds(&selected), ["skills"]);
    drop(selected);
    assert_eq!(say(&["remove", "./demo", "--offline"]), "Removed ./demo\n");
    assert_eq!(say(&["update", "--offline"]), "Updated 0 packages\n");
    // A caller that names its operation still gets the receipt.
    let op = say(&["package-id", "--offline"]);
    let receipt = say(&["update", "--offline", "--operation-id", op.trim()]);
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["id"], op.trim());
}

#[test]
fn failed_plain_command_does_not_block_the_next_one() {
    let plain = Plain::new();
    plain.say(&["install", "./demo", "--offline"]);
    plain.manifest("{broken");
    plain.refuse(&["update", "--offline"]);
    // Nothing is left open, whether or not the source is repaired.
    assert_eq!(
        plain.say(&["config", "--add", "./other"]),
        "Configured 2 global package source(s)\n"
    );
    assert!(plain.say(&["list", "--offline"]).contains("(1.0)"));
    assert_eq!(
        plain.say(&["remove", "./demo", "--offline"]),
        "Removed ./demo\n"
    );
}

#[test]
fn an_open_named_operation_is_kept_and_explained() {
    let plain = Plain::new();
    plain.say(&["install", "./demo", "--offline"]);
    let op = plain.say(&["package-id", "--offline"]).trim().to_owned();
    let update = ["update", "--offline", "--operation-id", &op];
    plain.manifest("{broken");
    plain.refuse(&update);
    let shown = plain.refuse(&["remove", "./demo", "--offline"]);
    assert!(
        shown.contains(&format!("waing package-abandon {op}")),
        "{shown}"
    );
    // The caller that chose the ID can still finish it.
    plain.manifest(r#"{"name":"demo","version":"2.0"}"#);
    let receipt: serde_json::Value = serde_json::from_str(&plain.say(&update)).unwrap();
    assert_eq!(receipt["state"], "completed");
    plain.say(&["remove", "./demo", "--offline"]);
}

// WP6: Git and pyproject sources through the installed command.
mod sources {
    use super::*;
    use std::path::{Path, PathBuf};

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    /// A bare `demo.git` with version `v` committed on main.
    fn repo(root: &Path, v: &str) -> (PathBuf, String) {
        let work = root.join("demo-work");
        let bare = root.join("demo.git");
        if !bare.exists() {
            fs::create_dir(&work).unwrap();
            git(root, &["init", "-q", "--bare", "demo.git"]);
            git(&work, &["init", "-q"]);
        }
        fs::create_dir_all(work.join("prompts")).unwrap();
        fs::write(work.join("prompts/p.md"), v).unwrap();
        fs::write(work.join(".gitattributes"), "* filter=evil\n").unwrap();
        fs::write(
            work.join("package.json"),
            format!(r#"{{"name":"gitdemo","version":"{v}"}}"#),
        )
        .unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", v]);
        git(
            &work,
            &[
                "push",
                "-q",
                "-f",
                bare.to_str().unwrap(),
                "HEAD:refs/heads/main",
            ],
        );
        (bare, git(&work, &["rev-parse", "HEAD"]))
    }
    fn tag(root: &Path, name: &str, at: &str) {
        git(&root.join("demo.git"), &["tag", "-f", name, at]);
    }
    fn pyproject(root: &Path, text: &str) {
        fs::create_dir_all(root.join("py/prompts")).unwrap();
        fs::write(root.join("py/prompts/q.md"), "q").unwrap();
        fs::write(root.join("py/pyproject.toml"), text).unwrap();
    }
    fn valid(v: &str) -> String {
        format!(
            "[project]\nname = \"pydemo\"\nversion = \"{v}\"\n[tool.waing]\nprompts = \"prompts\"\n"
        )
    }
    /// Settings bytes and every store entry with its mode and content.
    /// A store entry: path, mode and content (none for a directory).
    type Entry = (PathBuf, u32, Option<Vec<u8>>);
    fn state(plain: &Plain) -> (Vec<u8>, Vec<Entry>) {
        let store = plain.agent.join("packages");
        let mut entries: Vec<_> = package_support::snapshot(&store)
            .into_iter()
            .map(|(path, (mode, _, contents))| {
                let bytes = match contents {
                    package_support::Contents::File(b) => Some(b),
                    package_support::Contents::Link(l) => {
                        Some(l.into_os_string().into_encoded_bytes())
                    }
                    package_support::Contents::Directory => None,
                };
                (path, mode, bytes)
            })
            .collect();
        entries.sort();
        (
            fs::read(plain.agent.join("settings.json")).unwrap(),
            entries,
        )
    }
    fn online() -> Plain {
        let mut plain = Plain::new();
        plain
            .env
            .push(("PATH".into(), std::env::var("PATH").unwrap()));
        plain
    }

    #[test]
    fn git_and_pyproject_sources_install_list_update_and_remove() {
        let plain = online();
        let root = plain.root.clone();
        pyproject(&root, &valid("1"));
        let (bare, first) = repo(&root, "g1");
        tag(&root, "v1", &first);
        let git_source = format!("git+file://{}@v1", bare.display());
        let installed = plain.say(&["install", "./py"]);
        assert!(installed.starts_with("Installed ./py: "), "{installed}");
        let installed = plain.say(&["install", &git_source]);
        assert!(
            installed.starts_with(&format!("Installed {git_source}: ")),
            "{installed}"
        );
        let listed = plain.say(&["list"]);
        assert!(listed.contains("./py (1) [global]"), "{listed}");
        assert!(
            listed.contains(&format!("{git_source} (g1) [global]")),
            "{listed}"
        );
        pyproject(&root, &valid("2"));
        repo(&root, "g2");
        assert_eq!(plain.say(&["update"]), "Updated 2 packages\n");
        let listed = plain.say(&["list"]);
        assert!(listed.contains("./py (2)"), "{listed}");
        assert!(
            listed.contains("(g1)"),
            "a tag pin stays on its commit: {listed}"
        );
        assert_eq!(plain.say(&["remove", "./py"]), "Removed ./py\n");
        assert_eq!(
            plain.say(&["remove", &git_source]),
            format!("Removed {git_source}\n")
        );
        assert_eq!(plain.say(&["list"]), "No installed packages\n");
    }

    #[test]
    fn refused_sources_change_nothing() {
        let plain = online();
        let root = plain.root.clone();
        pyproject(&root, &valid("1"));
        let (bare, first) = repo(&root, "g1");
        tag(&root, "v1", &first);
        let git_source = format!("git+file://{}@v1", bare.display());
        plain.say(&["install", "./py"]);
        plain.say(&["install", &git_source]);
        let before = state(&plain);
        pyproject(&root, "[project\nname = 1");
        plain.refuse(&["update", "./py"]);
        assert_eq!(state(&plain), before, "malformed TOML");
        let (_, second) = repo(&root, "g2");
        tag(&root, "v1", &second);
        plain.refuse(&["update", &git_source]);
        assert_eq!(state(&plain), before, "moved tag");
        plain.refuse(&[
            "install",
            &format!("git+file://{}@{}", bare.display(), "f".repeat(40)),
        ]);
        assert_eq!(state(&plain), before, "unknown commit");
        plain.refuse(&["install", &git_source, "--offline"]);
        assert_eq!(state(&plain), before, "offline");
        // Nothing was left open by the refusals.
        assert!(plain.say(&["list"]).contains("(g1)"));
        assert_eq!(plain.say(&["remove", "./py"]), "Removed ./py\n");
    }

    #[test]
    fn git_runs_without_user_configuration_and_needs_the_program() {
        use std::os::unix::fs::PermissionsExt;
        let mut plain = online();
        let root = plain.root.clone();
        let (bare, _) = repo(&root, "g1");
        // The user's own Git configuration names programs and hooks.
        let marker = root.join("ran");
        let program = root.join("program.sh");
        fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let hooks = root.join("hooks");
        fs::create_dir(&hooks).unwrap();
        for hook in [
            "post-checkout",
            "post-index-change",
            "reference-transaction",
        ] {
            fs::copy(&program, hooks.join(hook)).unwrap();
        }
        let config = format!(
            "[filter \"evil\"]\n\tsmudge = {p}\n\tprocess = {p}\n[core]\n\thooksPath = {h}\n\tfsmonitor = {p}\n",
            p = program.display(),
            h = hooks.display()
        );
        fs::write(root.join(".gitconfig"), &config).unwrap();
        let source = format!("git+file://{}@main", bare.display());
        let listed = plain.say(&["install", &source]);
        assert!(listed.starts_with("Installed"), "{listed}");
        assert!(!marker.exists(), "user Git configuration ran a program");
        // Control: the same configuration runs the program for an ordinary clone.
        let control = std::process::Command::new("git")
            .env("HOME", &root)
            .args([
                "clone",
                "-q",
                bare.to_str().unwrap(),
                root.join("control").to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(control.status.success(), "{control:?}");
        assert!(
            marker.exists(),
            "control did not run the configured program"
        );
        // Without the git program the request is refused before staging.
        plain.say(&["remove", &source]);
        let before = state(&plain);
        plain.env = vec![("PATH".into(), String::new())];
        plain.refuse(&["install", &source]);
        assert_eq!(state(&plain), before);
    }

    #[test]
    fn a_git_program_without_the_local_clone_fixes_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let mut plain = online();
        let root = plain.root.clone();
        let (bare, _) = repo(&root, "g1");
        let which = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8(which.stdout).unwrap();
        let bin = root.join("oldgit");
        fs::create_dir(&bin).unwrap();
        // Reports a release from before the May 2024 fixes for local clones.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'git version 2.39.3'; exit 0; fi\nexec {} \"$@\"\n",
            real.trim()
        );
        fs::write(bin.join("git"), script).unwrap();
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let before = state(&plain);
        plain.env = vec![("PATH".into(), bin.display().to_string())];
        plain.refuse(&["install", &format!("git+file://{}@main", bare.display())]);
        assert_eq!(state(&plain), before);
    }

    #[test]
    fn the_checked_git_is_the_git_that_runs() {
        use std::os::unix::fs::PermissionsExt;
        let mut plain = online();
        let root = plain.root.clone();
        let (bare, _) = repo(&root, "g1");
        let which = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8(which.stdout).unwrap();
        let bin = root.join("shim");
        fs::create_dir(&bin).unwrap();
        // Like the macOS shim: DEVELOPER_DIR selects another, older git.
        let marker = root.join("old-git-ran");
        let script = format!(
            "#!/bin/sh\nif [ -n \"$DEVELOPER_DIR\" ]; then\n  [ \"$1\" = --version ] && echo 'git version 2.39.3' && exit 0\n  /usr/bin/touch '{}'\nfi\n[ \"$1\" = --version ] && echo 'git version 2.54.0' && exit 0\nexec {} \"$@\"\n",
            marker.display(),
            real.trim()
        );
        fs::write(bin.join("git"), script).unwrap();
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let before = state(&plain);
        plain.env = vec![
            ("PATH".into(), bin.display().to_string()),
            ("DEVELOPER_DIR".into(), "/old".into()),
        ];
        plain.refuse(&["install", &format!("git+file://{}@main", bare.display())]);
        assert!(!marker.exists(), "the old git ran");
        assert_eq!(state(&plain), before);
    }
}
