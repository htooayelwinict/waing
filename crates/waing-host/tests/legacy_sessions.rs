#![cfg(unix)]
use waing_host::contracts::Message;
#[path = "../../waing-core/src/contracts/sessions.rs"]
mod sessions;
use serde_json::json;
use sessions::Session;
use std::{fs, path::Path};
fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text,"timestamp":1})).unwrap()
}
fn fixture(p: &Path) {
    fs::write(p,concat!(r#"{"type":"session","id":"history","version":3,"cwd":"/work","timestamp":"2024-01-01T00:00:00Z"}"#,"\n",r#"{"type":"message","id":"old","parentId":null,"message":{"role":"user","content":"old","timestamp":1}}"#)).unwrap();
}
#[test]
fn historical_reopen_and_restart() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut s = Session::open(&p).unwrap();
    assert_eq!(s.history().unwrap(), [user("old")]);
    let id = s.append(&user("new")).unwrap();
    let saved = Session::read(&p).unwrap();
    assert_eq!(saved.leaf.as_ref(), Some(&id));
    assert_eq!(saved.entries[1]["parentId"], "old");
    assert_eq!(saved.history().unwrap(), [user("old"), user("new")]);
}
#[test]
fn quarantine_only_the_incomplete_last_record() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut prefix = fs::read(&p).unwrap();
    prefix.push(b'\n');
    let tail = b"{\"id\":\"bad";
    fs::write(&p, [&prefix[..], tail].concat()).unwrap();
    assert!(Session::read(&p).is_err());
    let s = Session::open(&p).unwrap();
    assert_eq!(fs::read(s.recovered_tail.unwrap()).unwrap(), tail);
    assert_eq!(fs::read(&p).unwrap(), prefix);
    for bytes in [
        [&prefix[..], b"broken\n"].concat(),
        [&prefix[..], b"[]"].concat(),
        [&prefix[..], b"bad\n{}"].concat(),
        br#"{"type":"session","id":"history","version":4,"cwd":"/work"}"#.to_vec(),
    ] {
        fs::write(&p, &bytes).unwrap();
        assert!(Session::open(&p).is_err());
        assert_eq!(fs::read(&p).unwrap(), bytes);
    }
}
#[test]
fn writers_sync_and_explicit_branch_survives() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut left = Session::open(&p).unwrap();
    let mut right = Session::open(&p).unwrap();
    let first = left.append(&user("first")).unwrap();
    right.append(&user("second")).unwrap();
    assert_eq!(right.entries[2]["parentId"], first);
    left.branch("old").unwrap();
    right.append(&user("other")).unwrap();
    left.append(&user("fork")).unwrap();
    assert_eq!(left.history().unwrap(), [user("old"), user("fork")]);
    assert_eq!(Session::read(&p).unwrap().entries.len(), 5);
}

#[test]
fn old_context_compaction_and_tool_pairing() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut data = fs::read(&p).unwrap();
    for row in [
        json!({"type":"message","id":"a","parentId":"old","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","name":"lookup","id":"kept","arguments":{}}]}}),
        json!({"type":"message","id":"b","parentId":"a","message":{"role":"toolResult","toolCallId":"kept","toolName":"lookup","content":[]}}),
        json!({"type":"message","id":"c","parentId":"b","message":{"role":"toolResult","toolCallId":"missing","content":[]}}),
        json!({"type":"compaction","id":"d","parentId":"c","summary":"summary","firstKeptEntryId":"a"}),
    ] {
        data.push(b'\n');
        data.extend(serde_json::to_vec(&row).unwrap());
    }
    fs::write(&p, &data).unwrap();
    let history = Session::read(&p).unwrap().history().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].role, "compactionSummary");
    assert_eq!(history[1].fields["stop_reason"], "toolUse");
    assert_eq!(history[2].fields["tool_call_id"], "kept");
    assert_eq!(fs::read(&p).unwrap(), data);
}
#[test]
fn export_and_clone_preserve_lineage_without_overwriting_source() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("source.jsonl");
    let mut s = Session::create(&p, "/work", "source").unwrap();
    let first = s.append(&user("first")).unwrap();
    s.append(&user("other")).unwrap();
    s.branch(&first).unwrap();
    let leaf = s.append(&user("leaf")).unwrap();
    let export = d.path().join("export.jsonl");
    let fork = d.path().join("fork.jsonl");
    s.export(&export).unwrap();
    s.fork(&fork, "clone").unwrap();
    for path in [&export, &fork] {
        let copy = Session::read(path).unwrap();
        assert_eq!(copy.history().unwrap(), [user("first"), user("leaf")]);
        assert_eq!(copy.leaf.as_ref(), Some(&leaf));
        assert_eq!(copy.entries[1]["parentId"], first);
    }
    assert_eq!(
        Session::read(&fork).unwrap().header["parentSession"],
        json!(p)
    );
    assert_eq!(Session::read(&export).unwrap().header["id"], "source");
    assert!(s.export(&p).is_err());
    assert!(s.fork(&fork, "other").is_err());
    assert_eq!(Session::read(&p).unwrap().entries.len(), 3);
    let rows = sessions::catalog(d.path()).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|r| r.id == "clone" && r.preview == "leaf"));
}

#[test]
fn catalog_handles_empty_profiles_and_isolates_bad_files() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("sessions");
    assert!(sessions::catalog(&root).unwrap().is_empty());
    assert!(!root.exists());
    let path = root.join("workspace/test.jsonl");
    let mut s = Session::create(&path, "/work", "valid").unwrap();
    s.append(&user("new   chat")).unwrap();
    s.append_entry(json!({"type":"session_info","name":" Title "}))
        .unwrap();
    s.append_entry(json!({"type":"model_change","provider":"local","modelId":"test"}))
        .unwrap();
    fs::write(root.join("corrupt.jsonl"), b"invalid\n").unwrap();
    let rows = sessions::catalog(&root).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name.as_deref(), Some("Title"));
    assert_eq!(rows[0].model.as_deref(), Some("local/test"));
    assert_eq!(rows[0].preview, "new chat");
    let errors = sessions::reindex(&root).unwrap();
    assert_eq!(errors.len(), 1);
    let conn = rusqlite::Connection::open(root.join("catalog.sqlite3")).unwrap();
    let row: String = conn
        .query_row(
            "SELECT preview FROM sessions WHERE session_id='valid'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(row, "new chat");
    fs::remove_file(path).unwrap();
    sessions::reindex(&root).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}
#[test]
fn race_writers_and_reject_invalid_message_before_mutation() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for msg in ["left", "right"] {
            let start = &start;
            let p = &p;
            scope.spawn(move || {
                let mut s = Session::open(p).unwrap();
                start.wait();
                s.append(&user(msg)).unwrap();
            });
        }
    });
    let mut s = Session::open(&p).unwrap();
    assert_eq!(s.history().unwrap().len(), 3);
    let before = fs::read(&p).unwrap();
    assert!(
        s.append_entry(json!({"type":"message","message":null}))
            .is_err()
    );
    assert_eq!(fs::read(&p).unwrap(), before);
}
#[test]
fn failed_fork_does_not_leave_or_replace_a_sidecar() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let target = d.path().join("existing.jsonl");
    fixture(&target);
    let s = Session::read(&p).unwrap();
    assert!(s.fork(&target, "clone").is_err());
    assert!(!d.path().join("existing.jsonl.artifacts.jsonl").exists());
}
#[test]
fn replaced_identity_is_fenced_before_tail_repair() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut s = Session::open(&p).unwrap();
    let other = b"{\"type\":\"session\",\"id\":\"unrelated\",\"version\":3,\"cwd\":\"/work\"}\n{";
    fs::write(&p, other).unwrap();
    assert!(s.append(&user("do not redirect")).is_err());
    assert_eq!(fs::read(&p).unwrap(), other);
}
#[test]
fn export_cannot_replace_a_live_session() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.jsonl");
    let b = d.path().join("b.jsonl");
    fixture(&a);
    let s = Session::read(&a).unwrap();
    let mut other = Session::create(&b, "/other", "other").unwrap();
    other.append(&user("kept")).unwrap();
    let before = fs::read(&b).unwrap();
    assert!(s.export(&b).is_err());
    assert_eq!(fs::read(&b).unwrap(), before);
    other.append(&user("later")).unwrap();
    assert_eq!(
        Session::read(&b).unwrap().history().unwrap(),
        [user("kept"), user("later")]
    );
}
#[test]
fn workspace_resolution_prefers_exact_cwd_and_rejects_duplicates() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("sessions");
    let cwd = d.path().canonicalize().unwrap();
    let alt = cwd.join("other");
    fs::create_dir(&alt).unwrap();
    let p = sessions::workspace_path(&root, &cwd, "shared").unwrap();
    let safe = cwd
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .replace('/', "-");
    assert_eq!(p.parent().unwrap(), root.join(format!("--{safe}--")));
    assert!(p.to_str().unwrap().ends_with("_shared.jsonl"));
    assert!(sessions::workspace_path(&root, &cwd, "../outside").is_err());
    Session::create(&p, cwd.to_str().unwrap(), "shared").unwrap();
    Session::create(&root.join("alt.jsonl"), alt.to_str().unwrap(), "shared").unwrap();
    assert_eq!(sessions::resolve(&root, &cwd, Some("shared")).unwrap(), p);
    assert_eq!(sessions::resolve(&root, &cwd, None).unwrap(), p);
    Session::create(&root.join("copy.jsonl"), cwd.to_str().unwrap(), "shared").unwrap();
    assert!(sessions::resolve(&root, &cwd, Some("shared")).is_err());
}
#[test]
fn no_op_append_sync_does_not_reparse_history() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    let mut s = Session::create(&p, "/work", "id").unwrap();
    for i in 0..40 {
        s.append(&user(&i.to_string())).unwrap();
    }
    assert!(s.bytes_read() <= fs::metadata(&p).unwrap().len() * 3);
    assert_eq!(Session::read(&p).unwrap().history().unwrap().len(), 40);
}

#[test]
fn caller_cannot_commit_an_invented_parent() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut session = Session::open(&p).unwrap();
    let before = fs::read(&p).unwrap();
    session.leaf = Some("missing".into());
    assert!(session.append(&user("bad")).is_err());
    assert_eq!(fs::read(&p).unwrap(), before);
}
#[test]
fn suffix_cannot_redirect_an_exact_session_lookup() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("sessions");
    let cwd = d.path().canonicalize().unwrap();
    let p = sessions::workspace_path(&root, &cwd, "team_alpha").unwrap();
    Session::create(&p, cwd.to_str().unwrap(), "team_alpha").unwrap();
    assert!(sessions::resolve(&root, &cwd, Some("alpha")).is_err());
}

#[test]
fn transcript_invalid_final_message_never_publishes_prefix() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut session = Session::open(&p).unwrap();
    let before = fs::read(&p).unwrap();
    let mut bad = user("invalid");
    bad.role = "invalid".into();
    assert!(
        session
            .append_transcript("op", &[user("first"), bad])
            .is_err()
    );
    assert_eq!(fs::read(&p).unwrap(), before);
    assert_eq!(session.history().unwrap(), [user("old")]);
}
#[test]
fn transcript_replay_after_lost_acknowledgment() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let messages = [user("one"), user("two")];
    Session::open(&p)
        .unwrap()
        .append_transcript("op", &messages)
        .unwrap();
    let before = fs::read(&p).unwrap();
    let mut session = Session::open(&p).unwrap();
    session.append_transcript("op", &messages).unwrap();
    assert_eq!(
        session.history().unwrap(),
        [user("old"), user("one"), user("two")]
    );
    assert_eq!(fs::read(&p).unwrap(), before);
    assert!(
        session
            .append_transcript("op", &[user("replacement")])
            .is_err()
    );
    assert_eq!(fs::read(&p).unwrap(), before);
}

#[test]
fn transcript_process_death_and_replay() {
    let messages = [user("one"), user("two")];
    if let Some(p) = std::env::var_os("WAING_TEST_SESSION_CUT_FILE") {
        let cut = if std::env::var_os("WAING_TEST_SESSION_PUBLISHED").is_some() {
            "published"
        } else {
            "staged"
        };
        sessions::TRANSCRIPT_CUT.set(cut).unwrap();
        let mut session = Session::open(Path::new(&p)).unwrap();
        if let Some(folder) = std::env::var_os("WAING_TEST_SESSION_STAGE_IN") {
            session.stage_in(Some(Path::new(&folder)));
        }
        session.append_transcript("op", &messages).unwrap();
        panic!("missed crash point");
    }
    for (committed, private) in [(false, false), (true, false), (false, true), (true, true)] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("test.jsonl");
        fixture(&p);
        let folder = d.path().join("private");
        fs::create_dir(&folder).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .args(["--exact", "transcript_process_death_and_replay"])
            .env("WAING_TEST_SESSION_CUT_FILE", &p);
        if committed {
            child.env("WAING_TEST_SESSION_PUBLISHED", "1");
        }
        if private {
            child.env("WAING_TEST_SESSION_STAGE_IN", &folder);
        }
        assert_eq!(child.status().unwrap().code(), Some(71));
        // An interrupted save leaves its copy where it was told to make it:
        // in the private folder and nowhere else, or beside the file.
        let copies = |dir: &Path| {
            fs::read_dir(dir)
                .unwrap()
                .filter(|e| {
                    let name = e.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("test.jsonl.staged-")
                })
                .count()
        };
        let left = usize::from(!committed);
        let expected = if private { (0, left) } else { (left, 0) };
        assert_eq!((copies(d.path()), copies(&folder)), expected);
        let mut session = Session::open(&p).unwrap();
        assert_eq!(session.entries.len(), if committed { 3 } else { 1 });
        session.append_transcript("op", &messages).unwrap();
        assert_eq!(
            Session::read(&p).unwrap().history().unwrap(),
            [user("old"), user("one"), user("two")]
        );
    }
}

#[test]
fn a_missing_private_folder_does_not_stop_a_save() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    let mut session = Session::open(&p).unwrap();
    session.stage_in(Some(&d.path().join("gone")));
    session.append_transcript("op", &[user("one")]).unwrap();
    assert_eq!(
        Session::read(&p).unwrap().history().unwrap(),
        [user("old"), user("one")]
    );
}

#[test]
fn catalog_never_enters_private_journals() {
    let d = tempfile::tempdir().unwrap();
    fixture(&d.path().join("chat.jsonl"));
    // Another process may remove its journal while this scan is running.
    let private = d.path().join("chat.jsonl.native-0-1");
    fs::create_dir(&private).unwrap();
    fixture(&private.join("stray.jsonl"));
    let found = sessions::catalog(d.path()).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, d.path().join("chat.jsonl"));
}

#[test]
fn transcript_publication_keeps_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("test.jsonl");
    fixture(&p);
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
    Session::open(&p)
        .unwrap()
        .append_transcript("op", &[user("one")])
        .unwrap();
    assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
}
