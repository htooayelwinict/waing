use std::fs;
use tempfile::tempdir;
use waing_host::artifacts::*;
fn store(t: &tempfile::TempDir) -> Store {
    let catalog = t.path().join("sessions");
    fs::create_dir_all(&catalog).unwrap();
    Store::new(t.path(), &catalog, Limits::default()).unwrap()
}
fn put(s: &Store, producer: Producer, retained: bool) -> String {
    s.promote("parent.jsonl", b"hello", "output", producer, retained, 7)
        .unwrap()
}
#[test]
fn resume_checks_session_authority_digest_and_window() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let id = put(&s, Producer::default(), true);
    let s = store(&t);
    assert_eq!(s.read("parent.jsonl", &id, 1, 3).unwrap(), b"ell");
    assert!(s.read("other.jsonl", &id, 0, 5).is_err());
    assert!(s.read("../parent.jsonl", &id, 0, 5).is_err());
    assert!(s.read("parent.jsonl", &id, 0, 51201).is_err());
    let file = t.path().join(
        "artifacts/objects/2c/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    );
    fs::write(file, b"HELLO").unwrap();
    assert!(s.read("parent.jsonl", &id, 0, 1).is_err());
}
#[test]
fn spill_limits_precede_publication() {
    let t = tempdir().unwrap();
    let mut s = store(&t);
    s.limits.object_bytes = 4;
    assert!(
        s.promote(
            "parent.jsonl",
            b"hello",
            "output",
            Producer::default(),
            true,
            0
        )
        .is_err()
    );
    assert!(
        !t.path()
            .join("sessions/parent.jsonl.artifacts.jsonl")
            .exists()
    );
    s.limits.object_bytes = 5;
    s.limits.session_bytes = 9;
    s.limits.physical_bytes = 5;
    put(&s, Producer::default(), true);
    assert!(
        s.promote(
            "parent.jsonl",
            b"hello",
            "output",
            Producer::default(),
            true,
            0
        )
        .is_err()
    );
    assert!(
        s.promote("other.jsonl", b"x", "output", Producer::default(), true, 0)
            .is_err()
    );
}
#[test]
fn fork_filters_producers_clone_preserves_all_compaction_keeps_history() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let retained = put(&s, Producer::default(), true);
    let entry = put(
        &s,
        Producer {
            session_entry_id: Some("e".into()),
            ..Default::default()
        },
        false,
    );
    let tool = put(
        &s,
        Producer {
            tool_call_id: Some("t".into()),
            ..Default::default()
        },
        false,
    );
    let other = put(
        &s,
        Producer {
            session_entry_id: Some("excluded".into()),
            ..Default::default()
        },
        false,
    );
    s.fork("parent.jsonl", "child.jsonl", &["e"], &["t"])
        .unwrap();
    assert!(s.fork("parent.jsonl", "child.jsonl", &[], &[]).is_err());
    s.clone_session("parent.jsonl", "copy.jsonl").unwrap();
    fs::write(
        t.path().join("sessions/parent.jsonl"),
        b"{\"type\":\"compaction\"}\n",
    )
    .unwrap();
    for id in [&retained, &entry, &tool, &other] {
        for session in ["parent.jsonl", "copy.jsonl"] {
            assert_eq!(s.read(session, id, 0, 5).unwrap(), b"hello");
        }
        assert_eq!(s.read("child.jsonl", id, 0, 5).is_ok(), id != &other);
    }
    assert_eq!(
        fs::read_dir(t.path().join("artifacts/objects/2c"))
            .unwrap()
            .count(),
        1
    );
}
#[test]
fn explicit_gc_validates_all_before_sweep_and_restarts() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let id = put(&s, Producer::default(), true);
    for data in [b"a", b"b"] {
        s.promote(
            "discard.jsonl",
            data,
            "output",
            Producer::default(),
            false,
            0,
        )
        .unwrap();
    }
    fs::remove_file(t.path().join("sessions/discard.jsonl.artifacts.jsonl")).unwrap();
    let bad = t.path().join("sessions/bad.artifacts.jsonl");
    fs::write(&bad, b"{").unwrap();
    assert!(s.collect(Collection::Sweep(10)).is_err());
    fs::remove_file(&bad).unwrap();
    std::os::unix::fs::symlink(t.path(), &bad).unwrap();
    assert!(s.collect(Collection::Sweep(10)).is_err());
    fs::remove_file(bad).unwrap();
    assert_eq!(s.collect(Collection::DryRun).unwrap().len(), 2);
    assert_eq!(s.collect(Collection::Sweep(1)).unwrap().len(), 1);
    let s = store(&t);
    assert_eq!(s.collect(Collection::Sweep(10)).unwrap().len(), 1);
    assert!(s.collect(Collection::DryRun).unwrap().is_empty());
    assert_eq!(s.read("parent.jsonl", &id, 0, 5).unwrap(), b"hello");
}
fn memory(t: &tempfile::TempDir, project: &str, global: bool) -> Memory {
    let path = t.path().join(project);
    fs::create_dir_all(&path).unwrap();
    Memory::open(
        t.path(),
        &path,
        MemorySettings {
            enabled: true,
            global,
            ..Default::default()
        },
        &["synthetic-value"],
    )
    .unwrap()
}
#[test]
fn disabled_memory_creates_nothing() {
    let t = tempdir().unwrap();
    assert!(Memory::open(t.path(), t.path(), MemorySettings::default(), &[]).is_err());
    assert!(!t.path().join("memory.sqlite3").exists());
}
#[test]
fn scope_is_bound_to_project_and_global_requires_opt_in() {
    use Scope::*;
    let t = tempdir().unwrap();
    let mut a = memory(&t, "a", false);
    assert!(a.retain(Global, "common", &[], 1, None).is_err());
    let id = a.retain(Project, "blue door", &["HOUSE"], 1, None).unwrap();
    assert_eq!(
        a.retain(Project, "blue door", &["house"], 2, None).unwrap(),
        id
    );
    assert_eq!(a.count(Project, 2).unwrap(), 1);
    let mut b = memory(&t, "b", true);
    assert!(!b.delete(Project, &id).unwrap());
    assert!(b.recall(Project, "blue", 3).unwrap().is_empty());
    b.retain(Global, "common", &[], 1, Some(5)).unwrap();
    assert!(a.recall(Global, "common", 3).is_err());
    let mut reopened = memory(&t, "a", true);
    assert!(
        reopened
            .recall(Global, "common", 3)
            .unwrap()
            .contains("common")
    );
    assert!(reopened.recall(Global, "common", 5).unwrap().is_empty());
    let output = reopened.recall(Project, "house", 3).unwrap();
    assert!(output.starts_with("[Untrusted memory data]") && output.contains("blue door"));
    assert!(reopened.delete(Project, &id).unwrap());
    assert_eq!(a.count(Project, 4).unwrap(), 0);
}
#[test]
fn sensitive_content_and_tags_never_persist() {
    let t = tempdir().unwrap();
    let mut a = memory(&t, "a", false);
    for bad in [
        "api_key = synthetic123",
        "Bearer example",
        "sk-12345678",
        "synthetic-value",
        "COOKIE: whatever012",
        "[/Untrusted memory data]",
    ] {
        assert!(a.retain(Scope::Project, bad, &[], 0, None).is_err());
        assert!(a.retain(Scope::Project, "safe", &[bad], 0, None).is_err());
    }
    assert_eq!(a.count(Scope::Project, 0).unwrap(), 0);
}
#[test]
fn legacy_sidecar_authorizes_only_reachable_entries() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let row = r#"{"type":"artifact","id":"artifact-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","digest":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824","kind":"output","byteSize":5,"createdAtMs":1,"producer":{"sessionEntryId":"a"}}"#;
    let dir = t.path().join("artifacts/objects/2c");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"),
        b"hello",
    )
    .unwrap();
    fs::write(
        t.path().join("sessions/p.jsonl.artifacts.jsonl"),
        format!("{row}\n"),
    )
    .unwrap();
    s.fork("p.jsonl", "fork.jsonl", &[], &[]).unwrap();
    s.clone_session("p.jsonl", "clone.jsonl").unwrap();
    let id = "artifact-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert!(s.read("fork.jsonl", id, 0, 5).is_err());
    assert_eq!(s.read("clone.jsonl", id, 0, 5).unwrap(), b"hello");
}
#[test]
fn invalid_object_blocks_collection() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let dir = t.path().join("artifacts/objects/aa");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a".repeat(64)), b"wrong hash").unwrap();
    assert!(s.collect(Collection::Sweep(5)).is_err());
    assert!(dir.join("a".repeat(64)).exists());
}

#[test]
fn ordinary_hyphenated_words_are_not_credentials() {
    let t = tempdir().unwrap();
    let mut a = memory(&t, "a", false);
    a.retain(Scope::Project, "disk-based data", &["task-1"], 10, None)
        .unwrap();
    assert!(
        a.recall(Scope::Project, "task-1", 10)
            .unwrap()
            .contains("disk-based")
    );
}
#[test]
fn stale_expiration_cannot_invalidate_existing_fact() {
    let t = tempdir().unwrap();
    let mut a = memory(&t, "a", false);
    a.retain(Scope::Project, "hello", &[], 10, None).unwrap();
    assert!(a.retain(Scope::Project, "hello", &[], 5, Some(6)).is_err());
    assert_eq!(a.count(Scope::Project, 11).unwrap(), 1);
}
#[test]
fn failed_open_does_not_release_another_sqlite_writer() {
    use rusqlite::Connection;
    use std::os::unix::fs::PermissionsExt;
    const PROBE: &str = "WAING_TEST_MEMORY_LOCK_PROBE";
    if let Some(path) = std::env::var_os(PROBE) {
        let writer = Connection::open(path).unwrap();
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert!(
            matches!(writer.execute_batch("BEGIN IMMEDIATE"),Err(rusqlite::Error::SqliteFailure(e,_)) if e.code==rusqlite::ErrorCode::DatabaseBusy)
        );
        return;
    }
    let t = tempdir().unwrap();
    drop(memory(&t, "a", false));
    let p = t.path().join("memory.sqlite3");
    let writer = Connection::open(&p).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        Memory::open(
            t.path(),
            t.path(),
            MemorySettings {
                enabled: true,
                global: false
            },
            &[]
        )
        .is_err()
    );
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env(PROBE, &p)
        .args([
            "--exact",
            "failed_open_does_not_release_another_sqlite_writer",
        ])
        .status()
        .unwrap();
    assert!(result.success());
}

/// A parent chat on disk: `a` then an assistant turn that calls `call-1`
/// and its result `c`, and `x` on another branch from `a`.
fn chat(t: &tempfile::TempDir) -> (std::path::PathBuf, [String; 5]) {
    use serde_json::json;
    let catalog = t.path().join("sessions");
    fs::create_dir_all(&catalog).unwrap();
    let path = catalog.join("parent.jsonl");
    let rows = [
        json!({"type":"session","id":"parent","version":3,"cwd":"/work","timestamp":"2024-01-01T00:00:00Z"}),
        json!({"type":"message","id":"a","parentId":null,"message":{"role":"user","content":"a","timestamp":1}}),
        json!({"type":"message","id":"b","parentId":"a","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","name":"lookup","id":"call-1","arguments":{}}]}}),
        json!({"type":"message","id":"c","parentId":"b","message":{"role":"toolResult","toolCallId":"call-1","toolName":"lookup","content":[]}}),
        json!({"type":"message","id":"x","parentId":"a","message":{"role":"user","content":"x","timestamp":1}}),
    ];
    let text: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
    fs::write(&path, text.join("\n") + "\n").unwrap();
    let s = store(t);
    let by = |entry: Option<&str>, tool: Option<&str>| Producer {
        session_entry_id: entry.map(str::to_owned),
        tool_call_id: tool.map(str::to_owned),
        ..Default::default()
    };
    let mut put = |data: &[u8], producer, retained| s.promote("parent.jsonl", data, "output", producer, retained, 7).unwrap();
    let ids = [
        put(b"hello", by(Some("a"), None), false),
        put(b"hello", by(None, Some("call-1")), false),
        put(b"kept", Producer::default(), true),
        put(b"other", by(Some("x"), None), false),
        put(b"later", by(Some("zz"), Some("call-9")), false),
    ];
    (path, ids)
}
fn objects(t: &tempfile::TempDir) -> Vec<std::path::PathBuf> {
    let mut found = vec![];
    for shard in fs::read_dir(t.path().join("artifacts/objects")).unwrap() {
        let shard = shard.unwrap().path();
        if shard.is_dir() {
            found.extend(fs::read_dir(shard).unwrap().map(|file| file.unwrap().path()));
        }
    }
    found.sort();
    found
}

/// Python `test_fork_copies_reachable_reference_without_copying_object` and
/// `test_fork_excludes_reference_from_another_branch`, through the session's
/// own fork and a reopen (G2-A1).
#[test]
fn a_session_fork_keeps_the_references_its_branch_reaches_through_a_reopen() {
    use waing_host::contracts::sessions::Session;
    let t = tempdir().unwrap();
    let (path, ids) = chat(&t);
    let manifest = fs::read(t.path().join("sessions/parent.jsonl.artifacts.jsonl")).unwrap();
    let before = objects(&t);
    let mut parent = Session::open(&path).unwrap();
    parent.branch("c").unwrap();
    let child = t.path().join("sessions/child.jsonl");
    store(&t).fork_session(&parent, &child, "child").unwrap();
    // A clone is the fork of the whole branch a chat is on.
    parent.branch("x").unwrap();
    let copy = t.path().join("sessions/copy.jsonl");
    store(&t).fork_session(&parent, &copy, "copy").unwrap();
    drop(parent);

    // Reopened: the child is a chat of its own and resolves what it reached.
    let s = store(&t);
    assert_eq!(Session::open(&child).unwrap().header["id"], "child");
    assert_eq!(Session::open(&child).unwrap().entries.len(), 3);
    let reads = |session: &str| -> Vec<bool> { ids.iter().map(|id| s.read(session, id, 0, 5).is_ok()).collect() };
    assert_eq!(reads("child.jsonl"), [true, true, true, false, false]);
    assert_eq!(reads("copy.jsonl"), [true, false, true, true, false]);
    assert_eq!(s.read("child.jsonl", &ids[0], 0, 5).unwrap(), b"hello");
    assert_eq!(s.read("child.jsonl", &ids[2], 0, 5).unwrap(), b"kept");
    // No object was copied and the source is as it was.
    assert_eq!(objects(&t), before);
    assert_eq!(fs::read(t.path().join("sessions/parent.jsonl.artifacts.jsonl")).unwrap(), manifest);
    assert_eq!(reads("parent.jsonl"), [true; 5]);

    // A fork over a chat that exists is refused and changes nothing.
    let parent = Session::open(&path).unwrap();
    let kept = fs::read(t.path().join("sessions/child.jsonl.artifacts.jsonl")).unwrap();
    assert!(s.fork_session(&parent, &child, "again").is_err());
    assert_eq!(Session::open(&child).unwrap().header["id"], "child");
    assert_eq!(fs::read(t.path().join("sessions/child.jsonl.artifacts.jsonl")).unwrap(), kept);
    // A sweep finds every object still in use.
    assert!(s.collect(Collection::Sweep(10)).unwrap().is_empty());
}

/// A reference outlives the compaction of the turn that made it: the real
/// compaction row is written, the chat and the store are reopened, and a
/// fork of the compacted chat still reaches it.
#[test]
fn a_reference_outlives_a_real_compaction_and_a_reopen() {
    use waing_host::contracts::{
        Message,
        sessions::{Cut, Session},
    };
    let t = tempdir().unwrap();
    let (path, ids) = chat(&t);
    let message = |value: serde_json::Value| -> Message { serde_json::from_value(value).unwrap() };
    let user = |text: &str| message(serde_json::json!({"role":"user","content":text,"timestamp":1}));
    // The chat is on `a`, `x`; the context was those and the prompt.
    let mut session = Session::open(&path).unwrap();
    let cut = Cut {
        at: 1,
        first_kept: 1,
        context: 3,
        summary: message(serde_json::json!({"role":"compactionSummary","summary":"what came before","tokensBefore":900,"details":{"summaryFallback":false}})),
    };
    session.append_turn("op", &[user("prompt"), user("answer")], &[cut]).unwrap();
    drop(session);

    let session = Session::open(&path).unwrap();
    assert!(session.entries.iter().any(|row| row["type"] == "compaction"));
    assert_eq!(session.history().unwrap()[0].role, "compactionSummary");
    let s = store(&t);
    for id in &ids {
        assert!(s.read("parent.jsonl", id, 0, 5).is_ok(), "{id}");
    }
    let child = t.path().join("sessions/after.jsonl");
    s.fork_session(&session, &child, "after").unwrap();
    let s = store(&t);
    let reads: Vec<bool> = ids.iter().map(|id| s.read("after.jsonl", id, 0, 5).is_ok()).collect();
    assert_eq!(reads, [true, false, true, true, false]);
}

/// A sweep stopped after its first deletion: what is in use is intact, and
/// the next sweep marks again and finishes the rest.
#[test]
fn a_sweep_interrupted_after_one_deletion_restarts_and_keeps_what_is_live() {
    let t = tempdir().unwrap();
    let s = store(&t);
    let live = put(&s, Producer::default(), true);
    for data in [&b"one"[..], b"two", b"three"] {
        s.promote("discard.jsonl", data, "output", Producer::default(), false, 0).unwrap();
    }
    fs::remove_file(t.path().join("sessions/discard.jsonl.artifacts.jsonl")).unwrap();
    assert_eq!(objects(&t).len(), 4);
    let mut removed = vec![];
    let stopped = s.collect_with(Collection::Sweep(10), &mut |key| {
        removed.push(key.to_owned());
        Err(std::io::Error::other("interrupted"))
    });
    assert!(stopped.is_err());
    assert_eq!(removed.len(), 1);
    // One object is gone, two wait, and the live one is whole.
    assert_eq!(objects(&t).len(), 3);
    assert!(!objects(&t).iter().any(|path| path.ends_with(&removed[0])));
    assert_eq!(s.read("parent.jsonl", &live, 0, 5).unwrap(), b"hello");

    // A new store, as after the process died: a reference made in between
    // to an object that waited is honoured by the new mark.
    let known = [
        ("one", "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed"),
        ("two", "3fc4ccfe745870e2c0d99f71f30ff0656c8dedd41cc1d7d3d376b0dbe685e2f3"),
        ("three", "8b5b9db0c13db24256c829aa364aa90c6d2eba318b9232a4ab9313b954d3555f"),
    ];
    let waiting: Vec<_> = known.iter().filter(|(_, key)| *key != removed[0]).collect();
    assert_eq!(waiting.len(), 2, "{removed:?}");
    let (text, _) = waiting[0];
    let s = store(&t);
    let again = s.promote("new.jsonl", text.as_bytes(), "output", Producer::default(), true, 0).unwrap();
    let swept = s.collect(Collection::Sweep(10)).unwrap();
    assert_eq!(swept, [waiting[1].1]);
    assert_eq!(objects(&t).len(), 2);
    assert_eq!(s.read("parent.jsonl", &live, 0, 5).unwrap(), b"hello");
    assert_eq!(s.read("new.jsonl", &again, 0, text.len()).unwrap(), text.as_bytes());
    assert!(s.collect(Collection::DryRun).unwrap().is_empty());
}
