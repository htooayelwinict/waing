#![cfg(unix)]
use waing_code::{
    core::runtime::Tools,
    policy::{Effect, LocalTools, Mode, Policy},
};

#[test]
fn workspace_tools_require_a_coding_profile_even_when_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let tools = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    assert!(tools.workspace_identity().unwrap().is_some());
    tools.revoke();
    assert_eq!(
        tools.workspace_identity(),
        Err(waing_code::core::Error::Revoked)
    );
}

#[test]
fn aborted_calls_leave_no_approved_row_even_when_dispatch_has_just_started() {
    use std::sync::atomic::AtomicBool;
    use waing_code::core::r#loop::ToolResult;
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let db = dir.path().join("approvals.sqlite");
    let tools = LocalTools::new(&workspace, Policy::new(Mode::Enforce, [Effect::Write]))
        .unwrap()
        .with_approvals(rusqlite::Connection::open(&db).unwrap(), "chat", "coding", 1)
        .unwrap();
    for id in ["queued", "starting"] {
        let call = serde_json::json!({
            "id":id,"name":"write","arguments":{"path":"note.txt","content":"approved"}
        });
        tools.authorize(&call).unwrap();
        if id == "queued" {
            tools.discard_authorization(&call);
        } else {
            assert!(matches!(tools.execute(&call, &AtomicBool::new(true)), ToolResult::Error(_)));
        }
        let state: String = rusqlite::Connection::open(&db).unwrap()
            .query_row("SELECT state FROM tool_approvals WHERE id=?1", [id], |row| row.get(0))
            .unwrap();
        assert_eq!(state, "denied");
        assert_eq!(tools.unspent_call_count().unwrap(), 0);
        assert!(!workspace.join("note.txt").exists());
    }
}

#[test]
fn discarded_approval_cannot_be_reused_or_spend_a_different_call() {
    use std::sync::atomic::AtomicBool;
    use waing_code::core::r#loop::ToolResult;
    let dir = tempfile::tempdir().unwrap();
    let tools = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Write, Effect::Read])).unwrap();
    let call = serde_json::json!({
        "id":"held","name":"write","arguments":{"path":"note.txt","content":"approved"}
    });
    tools.authorize(&call).unwrap();
    let mut other = call.clone();
    other["arguments"]["content"] = "other".into();
    tools.discard_authorization(&other);
    assert_eq!(tools.unspent_call_count().unwrap(), 1);
    tools.discard_authorization(&call);
    tools.discard_authorization(&call);
    assert_eq!(tools.unspent_call_count().unwrap(), 0);
    assert!(tools.authorize(&call).is_err());
    assert!(matches!(tools.execute(&call, &AtomicBool::new(false)), ToolResult::Error(_)));
    assert!(!dir.path().join("note.txt").exists());
}

#[test]
fn authorized_text_read_reports_one_real_chunk_and_cancellation_spends_the_call() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use waing_code::core::r#loop::{ToolExecution, ToolResult};
    use waing_code::policy::ReadProgress::{Authorized, FirstTextChunk};

    let dir = tempfile::tempdir().unwrap();
    let tools = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    let call = |id: &str| serde_json::json!({
        "id": id, "name": "read", "arguments": {"path":"note.txt"}
    });
    for (i, size) in [6, 24576].into_iter().enumerate() {
        let text = "a".repeat(size);
        std::fs::write(dir.path().join("note.txt"), &text).unwrap();
        let first = call(&format!("cut-{i}"));
        let signal = AtomicBool::new(false);
        let execution = ToolExecution::new(&signal);
        let mut seen = Vec::new();
        assert_eq!(tools.unspent_call_count().unwrap(), 0);
        tools.authorize(&first).unwrap();
        assert_eq!(tools.unspent_call_count().unwrap(), 1);
        let result = tools.execute_read_observed(&first, &execution, |id, bytes| {
            seen.push((id.to_owned(), bytes));
            if matches!(bytes, FirstTextChunk(_)) {
                signal.store(true, Ordering::SeqCst);
            }
        });
        assert!(matches!(result, ToolResult::Error(_)) && execution.was_aborted());
        assert_eq!(tools.unspent_call_count().unwrap(), 0);
        assert_eq!(seen, [
            (format!("cut-{i}"), Authorized),
            (format!("cut-{i}"), FirstTextChunk(size.min(8192))),
        ]);
        let fresh = AtomicBool::new(false);
        let retry = ToolExecution::new(&fresh);
        let replay = tools.execute_read_observed(&first, &retry, |_, _| panic!("spent call"));
        assert!(matches!(replay, ToolResult::Error(_)));
        assert!(!retry.was_aborted());

        let next = call(&format!("new-{i}"));
        tools.authorize(&next).unwrap();
        let result = tools.execute_read_observed(&next, &retry, |id, bytes| {
            seen.push((id.to_owned(), bytes));
        });
        assert!(matches!(result, ToolResult::Success { text: actual, .. } if actual == text));
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[2], (format!("new-{i}"), Authorized));
        assert_eq!(seen[3], (format!("new-{i}"), FirstTextChunk(size.min(8192))));
    }
    std::fs::write(dir.path().join("note.txt"), "").unwrap();
    let empty = call("empty");
    tools.authorize(&empty).unwrap();
    let signal = AtomicBool::new(false);
    let result = tools.execute_read_observed(&empty, &ToolExecution::new(&signal), |_, event| assert_eq!(event, Authorized));
    assert!(matches!(result, ToolResult::Success { .. }));
}

#[test]
fn read_rejects_write_arguments_before_dispatch() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let tools = LocalTools::new(root.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    let mut read = json!({"id":"r","name":"read","arguments":{"path":"validation.rs","content":"new source"}});
    assert!(tools.validate(&mut read).is_err());
    assert_eq!(read["name"], "read");
    for args in [
        json!({"path":"validation.rs"}),
        json!({"path":"validation.rs","offset":1,"limit":20}),
        json!({"path":"validation.rs","byte_offset":0,"byte_limit":32}),
    ] {
        read["arguments"] = args;
        tools.validate(&mut read).unwrap();
    }
}
