#![cfg(unix)]
use serde_json::json;
use std::fs;
use waing_core::{Message, evidence::*, sessions::Session};

fn fixture() -> (tempfile::TempDir, Session, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("chat.jsonl");
    let mut chat = Session::create(&file, "/workspace", "release").unwrap();
    let root = chat.append(&message("start")).unwrap();
    let sibling = chat.append(&message("other branch op-17")).unwrap();
    chat.branch(&root).unwrap();
    let result: Message = serde_json::from_value(json!({
        "role":"toolResult","content":[{"type":"thinking","text":"hidden"},
        {"type":"text","text":format!("op-17 failed <think>private</think> password=never_disclose {}", "🦀".repeat(100))}],
        "details":{"command":"excluded"}
    })).unwrap();
    chat.append_transcript("op-17", &[result]).unwrap();
    let source = chat.leaf.clone().unwrap();
    let ids = chat.known();
    chat.append_compaction(
        json!({"type":"compaction","firstKeptEntryId":"","summary":"new start",
        "tokensBefore":9000,"details":{"deepStrategy":"generational-v1"}}),
        &ids,
    )
    .unwrap();
    (dir, Session::read(&file).unwrap(), source, sibling)
}
fn message(s: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":s})).unwrap()
}
fn scope(chat: &Session) -> Scope<'_> {
    Scope {
        principal: "user",
        account: "account",
        bot: "personal",
        profile: "basic",
        session: "release",
        head: chat.leaf.as_deref().unwrap(),
    }
}
fn budget() -> Budget {
    Budget {
        count: 2,
        bytes: 1000,
        remaining_tokens: 190,
        scan: 12,
    }
}

#[test]
fn original_receipt_is_explicit_bounded_and_read_only_after_deep_restart() {
    let (_dir, mut chat, source, sibling) = fixture();
    let before = fs::read(chat.path()).unwrap();
    assert_eq!(chat.history().unwrap().len(), 1);
    chat.entries.clear();
    for query in [
        Query::Entry(&source),
        Query::Search("op-17"),
        Query::Operation("op-17"),
    ] {
        let rows = chat
            .evidence(scope(&chat), query, budget(), |_, _| true)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, source);
        assert!(rows[0].truncated);
        assert!(rows[0].text.contains("op-17 failed"));
        let payload = serde_json::to_string(&rows).unwrap();
        assert!(payload.len() <= 190);
        for forbidden in [
            "never_disclose",
            "hidden",
            "private",
            "excluded",
            "other branch",
        ] {
            assert!(!payload.contains(forbidden));
        }
    }
    assert!(
        chat.evidence(scope(&chat), Query::Entry(&sibling), budget(), |_, _| true)
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(chat.path()).unwrap(), before);
}

#[test]
fn access_is_checked_before_search_per_source_and_again_on_release() {
    let (_dir, chat, source, _) = fixture();
    let scope = scope(&chat);
    let mut visited = vec![];
    assert!(
        chat.evidence(scope, Query::Operation("op-17"), budget(), |s, check| {
            assert_eq!(s, &scope);
            match check {
                Check::Begin => visited.push("begin"),
                Check::Text(_) => {}
                Check::Source(_) => visited.push("row"),
                Check::Release(rows) => {
                    assert_eq!(rows[0].source, source);
                    visited.push("release");
                    return false;
                }
            }
            true
        })
        .is_err()
    );
    assert_eq!(visited.first(), Some(&"begin"));
    assert!(visited.contains(&"row"));
    assert_eq!(visited.last(), Some(&"release"));
    assert!(
        chat.evidence(
            Scope {
                bot: "other",
                ..scope
            },
            Query::Search("op-17"),
            budget(),
            |s, c| {
                assert!(matches!(c, Check::Begin));
                s == &scope
            }
        )
        .is_err()
    );
    assert!(
        chat.evidence(
            scope,
            Query::Search("op-17"),
            budget(),
            |_, check| !matches!(check,Check::Source(id) if id==source)
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn changed_head_and_mid_lookup_writes_fail_closed() {
    let (_dir, chat, source, sibling) = fixture();
    assert!(
        chat.evidence(
            Scope {
                head: &sibling,
                ..scope(&chat)
            },
            Query::Entry(&source),
            budget(),
            |_, _| true
        )
        .is_err()
    );
    assert!(
        chat.evidence(scope(&chat), Query::Entry(&source), budget(), |_, check| {
            if matches!(check, Check::Release(_)) {
                Session::open(chat.path())
                    .unwrap()
                    .append(&message("new head"))
                    .unwrap();
            }
            true
        })
        .is_err()
    );
}

#[test]
fn exact_serialized_budget_never_mislabels_an_unabridged_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat =
        Session::create(&dir.path().join("chat.jsonl"), "/workspace", "release").unwrap();
    let text = "🦀\t\"a\\b\nend";
    chat.append(&message(text)).unwrap();
    let id = chat.append(&message(text)).unwrap();
    let read = |bytes| {
        chat.evidence(
            scope(&chat),
            Query::Search("🦀"),
            Budget {
                bytes,
                count: 1,
                ..budget()
            },
            |_, _| true,
        )
        .unwrap()
    };
    let rows = read(190);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, id);
    let needed = serde_json::to_vec(&rows).unwrap().len();
    for bytes in 2..=needed {
        let found = read(bytes);
        assert!(serde_json::to_vec(&found).unwrap().len() <= bytes);
        if let Some(row) = found.first() {
            assert_eq!(row.truncated, row.text != text);
            assert!(row.text.starts_with('🦀'));
        }
    }
    assert_eq!(read(needed)[0].text, text);
}

#[test]
fn hidden_or_excluded_text_cannot_be_found_even_by_a_matching_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat =
        Session::create(&dir.path().join("chat.jsonl"), "/workspace", "release").unwrap();
    chat.append(&message(
        "ok <think><think>hidden</think>hidden too</think>",
    ))
    .unwrap();
    let mut excluded = message("hidden by user");
    excluded
        .fields
        .insert("exclude_from_context".into(), json!(true));
    chat.append(&excluded).unwrap();
    let found = chat
        .evidence(scope(&chat), Query::Search("hidden"), budget(), |_, _| true)
        .unwrap();
    assert!(found.is_empty());
}

#[test]
fn comparison_before_private_tag_does_not_expose_reasoning() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat =
        Session::create(&dir.path().join("chat.jsonl"), "/workspace", "release").unwrap();
    let id = chat
        .append(&message("1 < 2 <think>private</think> public"))
        .unwrap();
    let rows = chat
        .evidence(scope(&chat), Query::Entry(&id), budget(), |_, _| true)
        .unwrap();
    assert_eq!(rows[0].text, "1 < 2  public");
    assert!(
        chat.evidence(scope(&chat), Query::Search("private"), budget(), |_, _| {
            true
        })
        .unwrap()
        .is_empty()
    );
}

#[test]
fn opaque_host_secret_is_denied_before_search_can_return_a_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat =
        Session::create(&dir.path().join("chat.jsonl"), "/workspace", "release").unwrap();
    let opaque = "synthetic-internal-marker";
    chat.append(&message(opaque)).unwrap();
    let found = chat
        .evidence(
            scope(&chat),
            Query::Search("internal-marker"),
            budget(),
            |_, check| match check {
                Check::Text(text) => !text.contains(opaque),
                Check::Release(rows) => rows.iter().all(|row| !row.text.contains(opaque)),
                _ => true,
            },
        )
        .unwrap();
    assert!(found.is_empty());
}

#[test]
fn compaction_permission_is_rechecked_under_the_writer_lock() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let mut chat = Session::create(&path, "/workspace", "release").unwrap();
    let root = chat.append(&message("private")).unwrap();
    let before = fs::read(&path).unwrap();
    let lock = waing_core::sessions::guard(&path).unwrap();
    let granted = Arc::new(AtomicBool::new(true));
    let shared = granted.clone();
    let (ready, wait) = mpsc::channel();
    let probe = fs::File::open(path.with_extension("jsonl.lock")).unwrap();
    let writer = std::thread::spawn(move || {
        ready.send(()).unwrap();
        chat.append_compaction_guarded(
            json!({"type":"compaction","firstKeptEntryId":"","summary":"replacement"}),
            &[root],
            || {
                assert!(matches!(
                    probe.try_lock(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                if shared.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
            },
        )
    });
    wait.recv().unwrap();
    granted.store(false, Ordering::SeqCst);
    drop(lock);
    assert_eq!(
        writer.join().unwrap().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(path).unwrap(), before);
}
