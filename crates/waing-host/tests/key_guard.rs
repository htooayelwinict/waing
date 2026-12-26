//! A workspace file that holds the run's provider key never reaches the model
//! through an automatic tool. `read` and `grep` of such a file need an answer
//! from the person; without one they are refused. Ordinary files are not
//! affected. The whole-key redaction in the program stays as a second layer.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{cell::Cell, path::Path, sync::atomic::AtomicBool};
use waing_host::{
    r#loop::ToolResult,
    policy::{Effect, LocalTools, Mode, Policy, Scope},
};

/// Not a credential.
const KEY: &str = "sk-test-0123456789abcdefGHIJKLMNOP";

fn live(root: &Path) -> LocalTools {
    LocalTools::new(root, Policy::new(Mode::Enforce, [Effect::Read]))
        .unwrap()
        .with_shell()
        .with_secret(KEY)
}
fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"id":id,"name":name,"arguments":arguments})
}
fn ran(r: ToolResult) -> Result<String, String> {
    match r {
        ToolResult::Success { text, .. } | ToolResult::Detailed { text, .. } => Ok(text),
        ToolResult::Content { content, .. } => Ok(serde_json::Value::Array(content).to_string()),
        ToolResult::Error(e) => Err(e),
    }
}
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join(".env"), format!("OPENAI_API_KEY={KEY}\n")).unwrap();
    std::fs::write(root.join("note.txt"), "tulip\n").unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn main() {}\n").unwrap();
    // The key split over two lines is still the key to whoever reads both.
    std::fs::write(
        root.join("split.txt"),
        format!("{}\r\n{}\n", &KEY[..10], &KEY[10..]),
    )
    .unwrap();
    dir
}

/// Every way an automatic tool could return a piece of the key file. None of
/// them runs without an answer, and an ordinary file is read on its own.
#[test]
fn a_file_holding_the_key_needs_an_answer_for_every_content_tool() {
    let dir = workspace();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let guarded = [
        call("r1", "read", json!({"path":".env"})),
        call(
            "r2",
            "read",
            json!({"path":".env","byte_offset":15,"byte_limit":4}),
        ),
        call("r3", "read", json!({"path":".env","offset":1,"limit":1})),
        call("r4", "read", json!({"path":"./src/../.env"})),
        call("r5", "read", json!({"path":"split.txt"})),
        call(
            "g1",
            "grep",
            json!({"path":".env","pattern":"sk-t","literal":true}),
        ),
        call("g2", "grep", json!({"pattern":"OPENAI","literal":true})),
        call(
            "g3",
            "grep",
            json!({"path":".","pattern":"zzz-no-match","literal":true}),
        ),
    ];
    for c in guarded {
        // Nobody to ask: refused, and the reason names the missing approval.
        let asked = Cell::new(false);
        let decision = tools.authorize_with(&c, &abort, |_| {
            asked.set(true);
            None
        });
        assert!(asked.get(), "{c} was not asked about");
        let name = c["name"].as_str().unwrap();
        assert_eq!(
            decision,
            Err(format!("Tool policy denied {name} (approval_unavailable)")),
            "{c}"
        );
        // Without a broker at all, as in print, JSON and piped modes.
        let mut again = c.clone();
        again["id"] = json!(format!("{}-plain", c["id"].as_str().unwrap()));
        assert_eq!(
            tools.authorize(&again),
            Err(format!("Tool policy denied {name} (approval_unavailable)")),
            "{again}"
        );
    }
    // A refusal and a denial both keep the file away from the model.
    let deny = call("d", "read", json!({"path":".env"}));
    assert_eq!(
        tools.authorize_with(&deny, &abort, |_| Some(Scope::Deny)),
        Err("Tool policy denied read (approval_denied)".into())
    );
    assert!(ran(tools.execute(&deny, &abort)).is_err());
}

#[test]
fn an_approved_read_of_the_key_file_runs_once() {
    let dir = workspace();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let c = call("a", "read", json!({"path":".env"}));
    assert_eq!(
        tools.authorize_with(&c, &abort, |_| Some(Scope::Once)),
        Ok(())
    );
    let text = ran(tools.execute(&c, &abort)).unwrap();
    assert!(text.contains("OPENAI_API_KEY="), "{text}");
    // Approved once means once.
    assert!(ran(tools.execute(&c, &abort)).is_err());
}

#[test]
fn ordinary_files_and_listings_are_not_affected() {
    let dir = workspace();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    for c in [
        call("r", "read", json!({"path":"note.txt"})),
        call(
            "g",
            "grep",
            json!({"path":"src","pattern":"main","literal":true}),
        ),
        // Names only, never content.
        call("l", "ls", json!({})),
        call("f", "find", json!({"pattern":"*"})),
    ] {
        let decision = tools.authorize_with(&c, &abort, |_| panic!("{c} asked"));
        assert_eq!(decision, Ok(()), "{c}");
        assert!(ran(tools.execute(&c, &abort)).is_ok(), "{c}");
    }
    // Without a key for this run there is nothing to guard.
    let plain = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    let c = call("p", "read", json!({"path":".env"}));
    assert_eq!(
        plain.authorize_with(&c, &abort, |_| panic!("asked")),
        Ok(())
    );
}

/// A file that gains the key between the decision and the read is refused
/// when it runs.
#[test]
fn a_file_that_gains_the_key_after_the_decision_is_refused_when_it_runs() {
    let dir = workspace();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let c = call("late", "read", json!({"path":"note.txt"}));
    assert_eq!(
        tools.authorize_with(&c, &abort, |_| panic!("asked")),
        Ok(())
    );
    std::fs::write(dir.path().join("note.txt"), format!("now {KEY}\n")).unwrap();
    let result = ran(tools.execute(&c, &abort));
    assert_eq!(
        result,
        Err("Tool policy denied read (approval_required)".into())
    );
}

/// A key shorter than a real one would only make ordinary files ask.
#[test]
fn the_guard_needs_a_real_key() {
    let dir = workspace();
    let tools = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read]))
        .unwrap()
        .with_secret("sk");
    std::fs::write(dir.path().join("task.txt"), "a task\n").unwrap();
    let abort = AtomicBool::new(false);
    let c = call("s", "read", json!({"path":"task.txt"}));
    assert_eq!(
        tools.authorize_with(&c, &abort, |_| panic!("asked")),
        Ok(())
    );
}

/// Grep can return a match past the old 1 MiB limit, so approval must cover it.
#[test]
fn grep_requires_approval_for_a_marker_past_one_mib() {
    let dir = tempfile::tempdir().unwrap();
    let mut big = "x".repeat(1024 * 1024 + 16);
    big.push_str(KEY);
    std::fs::write(dir.path().join("big.log"), big).unwrap();
    let tools = live(dir.path());
    let c = call(
        "g",
        "grep",
        json!({"path":".","pattern":"tulip","literal":true}),
    );
    assert_eq!(
        tools.authorize(&c),
        Err("Tool policy denied grep (approval_unavailable)".into())
    );
}

/// Grep must check every byte it can return, even beyond the edit snapshot cap.
#[test]
fn grep_checks_large_sources_directly_and_in_directory_walks() {
    let dir = tempfile::tempdir().unwrap();
    let mut big = "x".repeat(4 * 1024 * 1024 + 16);
    big.push_str(KEY);
    std::fs::write(dir.path().join("big.log"), big).unwrap();
    let tools = live(dir.path());
    for path in [".", "big.log"] {
        let c = call(
            "g",
            "grep",
            json!({"path":path,"pattern":"tulip","literal":true}),
        );
        assert_eq!(
            tools.authorize(&c),
            Err("Tool policy denied grep (approval_unavailable)".into())
        );
    }
    let r = call(
        "r",
        "read",
        json!({"path":"big.log","byte_offset":4 * 1024 * 1024,"byte_limit":64}),
    );
    assert_eq!(
        tools.authorize(&r),
        Err("Tool policy denied read (approval_unavailable)".into())
    );
}

/// "For this session" on a key-file panel answers that call only. It never
/// turns the guard off for later reads of the key.
#[test]
fn a_session_answer_on_the_key_file_covers_only_that_call() {
    let dir = workspace();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let first = call("s1", "read", json!({"path":".env"}));
    assert_eq!(
        tools.authorize_with(&first, &abort, |_| Some(Scope::Session)),
        Ok(())
    );
    assert!(ran(tools.execute(&first, &abort)).is_ok());
    let asked = Cell::new(0);
    let again = call(
        "s2",
        "read",
        json!({"path":".env","byte_offset":15,"byte_limit":4}),
    );
    let decision = tools.authorize_with(&again, &abort, |_| {
        asked.set(asked.get() + 1);
        None
    });
    assert_eq!(asked.get(), 1, "the next key read is asked about again");
    assert_eq!(
        decision,
        Err("Tool policy denied read (approval_unavailable)".into())
    );
}

/// Coverage for how files reach the guard.
#[test]
fn the_guard_follows_the_files_a_call_can_return() {
    let dir = workspace();
    let root = dir.path();
    let abort = AtomicBool::new(false);
    // A link to the key file is the key file.
    std::os::unix::fs::symlink(".env", root.join("link")).unwrap();
    // A key across the 8 KiB read boundary is still found.
    let mut edge = "y".repeat(8192 - 10);
    edge.push_str(KEY);
    std::fs::write(root.join("edge.txt"), edge).unwrap();
    let tools = live(root);
    for c in [
        call("l", "read", json!({"path":"link"})),
        call("e", "read", json!({"path":"edge.txt"})),
        // A glob that leaves the key file out still searches the same tree.
        call(
            "g",
            "grep",
            json!({"path":".","pattern":"tulip","literal":true,"glob":"*.rs"}),
        ),
    ] {
        assert_eq!(
            tools.authorize_with(&c, &abort, |_| None),
            Err(format!(
                "Tool policy denied {} (approval_unavailable)",
                c["name"].as_str().unwrap()
            )),
            "{c}"
        );
    }
    // Audit and a disabled policy do not turn the guard off.
    for mode in [Mode::Audit, Mode::Disabled] {
        let loose = LocalTools::new(root, Policy::new(mode, [Effect::Read]))
            .unwrap()
            .with_secret(KEY);
        let c = call("m", "read", json!({"path":".env"}));
        assert_eq!(
            loose.authorize_with(&c, &abort, |_| None),
            Err("Tool policy denied read (approval_unavailable)".into()),
            "{mode:?}"
        );
    }
}

/// A key file that git ignores is outside a search of the tree, as grep
/// itself skips it, so searching the tree does not ask.
#[test]
fn an_ignored_key_file_does_not_make_every_search_ask() {
    let dir = workspace();
    let root = dir.path();
    std::fs::write(root.join(".gitignore"), ".env\nsplit.txt\n").unwrap();
    let tools = live(root);
    let abort = AtomicBool::new(false);
    let c = call(
        "g",
        "grep",
        json!({"path":".","pattern":"tulip","literal":true}),
    );
    assert_eq!(
        tools.authorize_with(&c, &abort, |_| panic!("asked")),
        Ok(())
    );
    assert!(ran(tools.execute(&c, &abort)).unwrap().contains("tulip"));
}
