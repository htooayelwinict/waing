//! Every policy decision at the tool boundary of a live provider chat: reads
//! run on their own, effects wait for an answer, and nothing else runs.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    cell::Cell,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::{
    r#loop::ToolResult,
    policy::{self, Effect, LocalTools, Mode, Policy, Scope},
};

/// The boundary as a provider chat builds it: reads are automatic, every
/// other effect needs an answer, and the shell is on.
fn live(root: &Path) -> LocalTools {
    LocalTools::new(root, Policy::new(Mode::Enforce, [Effect::Read]))
        .unwrap()
        .with_shell()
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

#[test]
fn decisions_at_the_live_boundary() {
    // (call, answer, expected decision, asked)
    let write = || json!({"path":"made.txt","content":"x"});
    let shell = || json!({"command":"printf ran >> count.txt"});
    let rows: Vec<(Value, Option<Scope>, Result<(), &str>, bool)> = vec![
        (call("r", "read", json!({"path":"note.txt"})), None, Ok(()), false),
        (call("l", "ls", json!({})), None, Ok(()), false),
        (call("w1", "write", write()), Some(Scope::Once), Ok(()), true),
        (call("w2", "write", write()), Some(Scope::Deny), Err("Tool policy denied write (approval_denied)"), true),
        (call("w3", "write", write()), None, Err("Tool policy denied write (approval_unavailable)"), true),
        (call("e", "edit", json!({"path":"note.txt","edits":[]})), Some(Scope::Deny), Err("Tool policy denied edit (approval_denied)"), true),
        (call("b1", "bash", shell()), Some(Scope::Deny), Err("Tool policy denied bash (approval_denied)"), true),
        (call("b2", "bash", shell()), None, Err("Tool policy denied bash (approval_unavailable)"), true),
        (call("b3", "bash", json!({"command":"true","tty":true})), Some(Scope::Once), Err("Unsupported foreground options"), false),
        (call("b4", "bash", json!({"command":" "})), Some(Scope::Once), Err("Invalid command"), false),
        (call("t", "tmux", json!({})), Some(Scope::Once), Err("Unknown or disabled tool"), false),
        (call("p", "write", json!({"path":7})), Some(Scope::Once), Err("Invalid tool arguments"), false),
        (call("", "read", json!({"path":"note.txt"})), None, Err("Invalid call ID"), false),
        (call("r", "read", json!({"path":"note.txt"})), None, Err("Duplicate tool call"), false),
    ];
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "tulip").unwrap();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    for (c, answer, expected, asked) in rows {
        let seen = Cell::new(false);
        let decision = tools.authorize_with(&c, &abort, |fingerprint| {
            assert_eq!(fingerprint, policy::fingerprint(&c["arguments"]));
            seen.set(true);
            answer
        });
        assert_eq!(decision.as_ref().map_err(String::as_str), expected.as_ref().map_err(|e| *e), "{c}");
        assert_eq!(seen.get(), asked, "asked for {c}");
    }
    // Nothing that was refused ran.
    assert!(!dir.path().join("count.txt").exists());
    assert_eq!(ran(tools.execute(&call("w2", "write", write()), &abort)), Err("Missing or changed tool authorization".into()));
    assert!(!dir.path().join("made.txt").exists());
}

#[test]
fn an_approved_call_runs_once_and_only_as_approved() {
    let dir = tempfile::tempdir().unwrap();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let c = call("b", "bash", json!({"command":"printf ran >> count.txt"}));
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    // Changed arguments are not the approved call.
    let changed = call("b", "bash", json!({"command":"printf other >> count.txt"}));
    assert_eq!(ran(tools.execute(&changed, &abort)), Err("Missing or changed tool authorization".into()));
    // The approval was spent by that attempt, so the original cannot run either.
    assert_eq!(ran(tools.execute(&c, &abort)), Err("Missing or changed tool authorization".into()));
    assert!(!dir.path().join("count.txt").exists());

    let c = call("b2", "bash", json!({"command":"printf ran >> count.txt"}));
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    assert!(ran(tools.execute(&c, &abort)).is_ok());
    assert_eq!(ran(tools.execute(&c, &abort)), Err("Missing or changed tool authorization".into()));
    // A replay of the same call ID is refused before anyone is asked.
    let again = tools.authorize_with(&c, &abort, |_| panic!("asked twice"));
    assert_eq!(again.unwrap_err(), "Duplicate tool call");
    assert_eq!(std::fs::read_to_string(dir.path().join("count.txt")).unwrap(), "ran");
}

#[test]
fn once_asks_again_and_session_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let asked = Cell::new(0);
    let ask = |id: &str, scope| {
        let c = call(id, "write", json!({"path":"a.txt","content":id}));
        tools
            .authorize_with(&c, &abort, |_| {
                asked.set(asked.get() + 1);
                Some(scope)
            })
            .unwrap();
        ran(tools.execute(&c, &abort)).unwrap();
    };
    ask("1", Scope::Once);
    ask("2", Scope::Once);
    assert_eq!(asked.get(), 2);
    ask("3", Scope::Session);
    ask("4", Scope::Deny);
    assert_eq!(asked.get(), 3, "the session grant answers later writes");
    // A grant covers one tool with one effect set, never the shell.
    let shell = call("5", "bash", json!({"command":"true"}));
    assert!(tools.authorize_with(&shell, &abort, |_| None).is_err());
}

#[test]
fn cancellation_and_revocation_refuse_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let tools = live(dir.path());
    let abort = AtomicBool::new(false);
    let shell = |id: &str| call(id, "bash", json!({"command":"printf ran >> count.txt"}));
    // Escape or a closed terminal while the panel is open.
    let c = shell("1");
    let r = tools.authorize_with(&c, &abort, |_| {
        abort.store(true, Ordering::SeqCst);
        Some(Scope::Once)
    });
    assert_eq!(r.unwrap_err(), "Operation aborted");
    assert_eq!(ran(tools.execute(&c, &abort)), Err("Missing or changed tool authorization".into()));
    // Already cancelled: nobody is asked.
    let r = tools.authorize_with(&shell("2"), &abort, |_| panic!("asked"));
    assert_eq!(r.unwrap_err(), "Operation aborted");
    // Approved, then cancelled before it ran.
    abort.store(false, Ordering::SeqCst);
    let c = shell("3");
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    abort.store(true, Ordering::SeqCst);
    assert_eq!(ran(tools.execute(&c, &abort)), Err("Operation aborted".into()));
    // Retired session.
    abort.store(false, Ordering::SeqCst);
    let c = shell("4");
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    tools.revoke();
    assert_eq!(ran(tools.execute(&c, &abort)), Err("Operation aborted".into()));
    assert!(tools.authorize_with(&shell("5"), &abort, |_| Some(Scope::Once)).is_err());
    assert!(!dir.path().join("count.txt").exists());
}

#[test]
fn the_shell_is_off_unless_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let tools = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    let c = call("1", "bash", json!({"command":"true"}));
    let r = tools.authorize_with(&c, &AtomicBool::new(false), |_| panic!("asked"));
    assert_eq!(r.unwrap_err(), "Unknown or disabled tool");
}

#[test]
fn the_shell_definition_offers_only_what_runs() {
    let d = policy::shell_definition();
    assert_eq!(d["name"], "bash");
    assert_eq!(d["parameters"]["required"], json!(["command"]));
    let mut offered: Vec<_> = d["parameters"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    offered.sort();
    assert_eq!(offered, ["command", "timeout"]);
}

#[test]
fn managed_bash_advertises_the_reference_launch_options() {
    let d = policy::managed_shell_definition();
    let mut offered = d["parameters"]["properties"].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    offered.sort();
    // coding_agent/tools/bash.py BASH_SCHEMA
    assert_eq!(offered, ["cols", "command", "rows", "stdin", "timeout", "tty", "yield_time_ms"]);
    let properties = &d["parameters"]["properties"];
    assert_eq!(properties["stdin"]["enum"], json!(["closed", "open"]));
    assert_eq!(properties["tty"]["type"], "boolean");
    for (name, lo, hi) in [("cols", 20, 500), ("rows", 2, 200), ("yield_time_ms", 0, 30000)] {
        assert_eq!(properties[name]["minimum"], lo);
        assert_eq!(properties[name]["maximum"], hi);
    }
}

#[test]
fn approval_context_matches_the_python_panel() {
    let root = Path::new("/work/space");
    let ctx = |name: &str, args: Value| policy::approval_context(name, &args, root);
    let print = format!(
        "action=execute, executable=printf, commandFingerprint={}",
        &sha("printf 'a b' >> count.txt")[..16]
    );
    assert_eq!(ctx("bash", json!({"command":"printf 'a b' >> count.txt"})), print);
    let open = format!("action=execute, executable=<unknown>, commandFingerprint={}", &sha("echo 'x")[..16]);
    assert_eq!(ctx("bash", json!({"command":"echo 'x"})), open);
    assert!(ctx("bash", json!({"command":"/usr/bin/touch a"})).contains("executable=touch"));
    // Words as shlex.split finds them: only ASCII blanks separate words, and
    // inside double quotes a backslash escapes only a quote or a backslash.
    for (command, executable) in [
        ("rm\u{a0}-rf x", "rm\u{a0}-rf"),
        ("rm\u{2003}x", "rm\u{2003}x"),
        (r#""/bin/\$x" a"#, r"\$x"),
        (r#""/bin/a\"b" c"#, r#"a"b"#),
        (r#""/bin/a\\b" c"#, r"a\b"),
        (r"/bin/\$y a", "$y"),
        ("ls\tx", "ls"),
    ] {
        let shown = ctx("bash", json!({ "command": command }));
        assert!(shown.contains(&format!("executable={executable},")), "{command:?}: {shown}");
    }
    assert_eq!(ctx("write", json!({"path":"sub/a.txt"})), "action=write, target=sub/a.txt");
    assert_eq!(ctx("edit", json!({"path":"/work/space/b"})), "action=edit, target=b");
    assert_eq!(ctx("write", json!({"path":"../x"})), "action=write, target=<outside-workspace>");
    assert_eq!(ctx("write", json!({"path":"/etc/passwd"})), "action=write, target=<outside-workspace>");
    assert_eq!(ctx("write", json!({"path":"."})), "action=write, target=.");
    assert_eq!(ctx("write", json!({})), "action=write, target=.");
    assert_eq!(ctx("write", json!({"path":""})), "action=write");
    let long = "d/".repeat(200);
    let shown = ctx("write", json!({"path":long}));
    assert!(shown.len() <= "action=write, target=".len() + 160 && shown.ends_with("..."), "{shown}");
}
fn sha(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[test]
fn managed_bash_spends_only_the_exact_approval_once() {
    let dir = tempfile::tempdir().unwrap();
    let tools = live(dir.path()).with_managed_shell();
    let abort = AtomicBool::new(false);
    let args = json!({"command":"printf abc","tty":true,"rows":25,"yield_time_ms":0});
    let mut c = call("1", "bash", args.clone());
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    let run = || Some(ToolResult::Success { text: "ran".into(), terminate: false });
    let never = || panic!("unauthorized execution");
    assert_eq!(ran(tools.execute_managed(&c, &abort, run)).as_deref(), Ok("ran"));
    assert!(ran(tools.execute_managed(&c, &abort, never)).is_err());
    c["id"] = json!("2");
    tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
    c["arguments"]["rows"] = json!(26);
    assert!(ran(tools.execute_managed(&c, &abort, never)).is_err());
    for bad in [
        json!({"command":"true","rows":22}),
        json!({"command":"true","yield_time_ms":30001}),
        json!({"command":"true","stdin":"other"}),
        json!({"command":"true","timeout":0}),
        json!({"command":"true","tty":true,"cols":19}),
    ] {
        let bad = call("bad", "bash", bad);
        assert!(tools.authorize_with(&bad, &abort, |_| panic!("asked")).is_err());
    }
}

#[test]
fn typed_authorization_retains_the_original_refusal_text() {
    use waing_host::r#loop::AuthorizationError::{Aborted, Blocked, InvalidArguments};
    let root = tempfile::tempdir().unwrap();
    let tools = live(root.path());
    let abort = AtomicBool::new(false);
    let check = |c: &Value| tools.authorize_guarded_typed(c, &abort, |_, _| None);
    let read = call("same", "ls", json!({}));
    check(&read).unwrap();
    for (c, expected) in [
        (read, InvalidArguments("Duplicate tool call".into())),
        (call("p", "read", json!({"path":1})), InvalidArguments("Invalid tool arguments".into())),
        (call("b", "bash", json!({"command":" "})), InvalidArguments("Invalid command".into())),
        (call("w", "write", json!({"path":"x","content":"y"})),
            Blocked("Tool policy denied write (approval_unavailable)".into())),
    ] {
        assert_eq!(check(&c).unwrap_err(), expected);
        assert_eq!(tools.authorize(&c), Err(expected.into_text()));
    }
    abort.store(true, Ordering::SeqCst);
    assert_eq!(check(&call("cancel", "ls", json!({}))), Err(Aborted));
}

#[test]
fn local_execution_marks_only_the_command_stopped_by_cancellation() {
    use waing_host::r#loop::ToolExecution;
    let dir = tempfile::tempdir().unwrap();
    let tools = live(dir.path());
    for (id, stop) in [("exit", false), ("stop", true)] {
        let abort = AtomicBool::new(false);
        let execution = ToolExecution::new(&abort);
        let c = call(id, "bash", json!({"command":"exit 1"}));
        tools.authorize_with(&c, &abort, |_| Some(Scope::Once)).unwrap();
        let result = tools.execute_typed(&c, &execution, &mut |_| {
            // The initial update precedes the supervisor's first cancellation check.
            abort.store(stop, Ordering::SeqCst);
        });
        assert!(matches!(result, ToolResult::Error(_)));
        abort.store(true, Ordering::SeqCst);
        assert_eq!(execution.was_aborted(), stop);
    }
}
