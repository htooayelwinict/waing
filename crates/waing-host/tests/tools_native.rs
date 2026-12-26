use serde_json::{Value, json};
use std::{fs, sync::atomic::AtomicBool};
use waing_host::{
    r#loop::ToolResult,
    policy::{Effect::*, LocalTools, Mode, Policy, Scope},
};
fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"id":id,"type":"toolCall","name":name,"arguments":args})
}
fn execute(t: &LocalTools, c: &Value) -> String {
    t.authorize(c).unwrap();
    match t.execute(c, &AtomicBool::new(false)) {
        ToolResult::Success {
            text,
            terminate: false,
        } => text,
        ToolResult::Error(e) => panic!("{e}"),
        _ => panic!(),
    }
}
#[test]
fn local_read_only_and_search() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("a.txt"), "needle").unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Enforce, [Read])).unwrap();
    for (tool, args, want) in [
        ("read", json!({"path":"a.txt"}), "needle"),
        ("ls", json!({}), "a.txt"),
        ("find", json!({"pattern":"*.txt"}), "a.txt"),
        ("grep", json!({"pattern":"needle"}), "a.txt:1: needle"),
    ] {
        assert_eq!(execute(&t, &call(tool, tool, args)), want);
    }
    for name in ["write", "edit", "bash", "unknown"] {
        assert!(
            t.authorize(&call("bad", name, json!({"path":"x","content":"z"})))
                .is_err()
        );
    }
    assert!(!d.path().join("x").exists());
}
#[test]
fn approval_binds_arguments_once_and_cannot_bypass_policy() {
    let d = tempfile::tempdir().unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Enforce, [Read])).unwrap();
    let write = call("1", "write", json!({"path":"a","content":"first"}));
    let signal = AtomicBool::new(false);
    assert!(matches!(t.execute(&write, &signal), ToolResult::Error(_)));
    t.authorize_with(&write, &signal, |_| Some(Scope::Once))
        .unwrap();
    let mut other = write.clone();
    other["arguments"]["content"] = json!("swapped");
    assert!(matches!(t.execute(&other, &signal), ToolResult::Error(_)));
    assert!(!d.path().join("a").exists());
    let mut ok = write.clone();
    ok["id"] = json!("2");
    t.authorize_with(&ok, &signal, |_| Some(Scope::Once))
        .unwrap();
    assert!(matches!(
        t.execute(&ok, &signal),
        ToolResult::Success { .. }
    ));
    assert!(matches!(t.execute(&ok, &signal), ToolResult::Error(_)));
    assert!(
        t.authorize_with(&ok, &signal, |_| Some(Scope::Once))
            .is_err()
    );
    assert_eq!(fs::read_to_string(d.path().join("a")).unwrap(), "first");
}
#[test]
fn edit_uses_policy_then_workspace_and_revocation() {
    let d = tempfile::tempdir().unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Enforce, [Read, Write])).unwrap();
    execute(
        &t,
        &call("write", "write", json!({"path":"a","content":"first"})),
    );
    execute(
        &t,
        &call(
            "edit",
            "edit",
            json!({"path":"a","oldText":"first","newText":"second"}),
        ),
    );
    for cancelled in [true, false] {
        let c = call(
            if cancelled { "cancel" } else { "revoke" },
            "write",
            json!({"path":"a","content":"bad"}),
        );
        t.authorize(&c).unwrap();
        if !cancelled {
            t.revoke();
        }
        assert!(matches!(
            t.execute(&c, &AtomicBool::new(cancelled)),
            ToolResult::Error(_)
        ));
    }
    assert_eq!(fs::read_to_string(d.path().join("a")).unwrap(), "second");
}

fn bash(id: &str, command: &str, timeout: u64) -> Value {
    call(id, "bash", json!({"command":command,"timeout":timeout}))
}
#[test]
fn shell_requires_explicit_host_enablement_and_effects() {
    let d = tempfile::tempdir().unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Disabled, [])).unwrap();
    let c = bash("first", "printf hello", 2);
    assert!(t.authorize(&c).is_err());
    let t = LocalTools::new(d.path(), Policy::new(Mode::Enforce, [Read, Write, Execute]))
        .unwrap()
        .with_shell();
    assert!(t.authorize(&c).is_err());
    let t = LocalTools::new(
        d.path(),
        Policy::new(Mode::Enforce, [Read, Write, Execute, Network]),
    )
    .unwrap()
    .with_shell();
    assert!(t.authorize(&bash("bad", "touch bad", 0)).is_err());
    let output = execute(
        &t,
        &bash(
            "ordered",
            "printf first; printf second >&2; printf third; printf ok > result",
            2,
        ),
    );
    assert_eq!(output, "firstsecondthird");
    assert_eq!(fs::read_to_string(d.path().join("result")).unwrap(), "ok");
}
#[test]
fn shell_settles_exit_timeout_and_output_limit() {
    let d = tempfile::tempdir().unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Disabled, []))
        .unwrap()
        .with_shell();
    for (id, command, expected) in [
        ("exit", "printf reason; exit 7", "7"),
        ("timeout", "sleep 2; touch late", "timed out"),
        ("cap", "printf '%060000d' 1", "limit"),
    ] {
        let c = bash(id, command, 1);
        t.authorize(&c).unwrap();
        let ToolResult::Error(error) = t.execute(&c, &AtomicBool::new(false)) else {
            panic!("unexpected success")
        };
        assert!(error.contains(expected), "{error}");
        assert!(error.len() < 52000);
    }
    assert!(!d.path().join("late").exists());
}
#[test]
fn shell_abort_terminates_before_delayed_write() {
    let d = tempfile::tempdir().unwrap();
    let t = LocalTools::new(d.path(), Policy::new(Mode::Disabled, []))
        .unwrap()
        .with_shell();
    let c = bash("abort", "touch ready; sleep 0.3; touch late", 2);
    t.authorize(&c).unwrap();
    let abort = AtomicBool::new(false);
    std::thread::scope(|s| {
        let task = s.spawn(|| t.execute(&c, &abort));
        for _ in 0..200 {
            if d.path().join("ready").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5))
        }
        abort.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(task.join().unwrap(), ToolResult::Error(_)));
    });
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(d.path().join("ready").exists() && !d.path().join("late").exists());
}

use std::{path::Path, time::Duration};
#[cfg(feature = "local-mcp")]
use waing_host::integrations::{Boundary, Error as McpError, Reply, Request, StdioServer};
#[cfg(feature = "local-mcp")]
fn server(d: &Path, tail: &str) -> StdioServer {
    let script = format!(
        r#"
 echo started >> starts
 IFS= read -r init || exit 1
 case "$init" in *initialize*) ;; *) exit 2;; esac
 echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fixture","version":"1"}}}}}}'
 IFS= read -r ready
 case "$ready" in *notifications/initialized*) ;; *) exit 3;; esac
 IFS= read -r list
 case "$list" in *tools/list*) ;; *) exit 4;; esac
 echo '{{"jsonrpc":"2.0","method":"notifications/message","params":{{}}}}'
 echo '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"echo","inputSchema":{{"type":"object"}}}}]}}}}'
 IFS= read -r call || exit 5
 case "$call" in *tools/call*hello*) ;; *hello*tools/call*) ;; *) exit 6;; esac
 echo call >> calls
 {tail}
 "#
    );
    StdioServer::new(
        d,
        Path::new("/bin/sh"),
        vec!["-c".into(), script],
        Duration::from_secs(2),
    )
    .unwrap()
}
#[cfg(feature = "local-mcp")]
const GOOD: &str =
    r#"echo '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"ok"}]}}'"#;
#[cfg(feature = "local-mcp")]
#[test]
fn native_mcp_is_lazy_discovered_and_scoped() {
    let d = tempfile::tempdir().unwrap();
    let mut b = Boundary::new("fixture", Some(server(d.path(), GOOD)), true).unwrap();
    let mut policy = Policy::new(Mode::Enforce, [Read]);
    let signal = AtomicBool::new(false);
    assert_eq!(
        b.dispatch(Request::List, &mut policy, &signal, |_| None),
        Err(McpError::Denied)
    );
    assert!(!d.path().join("starts").exists());
    b.restrict("fixture", &["tools.list", "tools.call:echo"])
        .unwrap();
    assert_eq!(
        b.dispatch(Request::List, &mut policy, &signal, |_| Some(Scope::Once)),
        Ok(Reply::Names(vec!["echo".into()]))
    );
    let Reply::Result(output) = b
        .dispatch(
            Request::Call("echo", json!({"text":"hello"})),
            &mut policy,
            &signal,
            |_| Some(Scope::Once),
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(output.text, "ok");
    b.disconnect();
    assert_eq!(
        fs::read_to_string(d.path().join("starts")).unwrap(),
        "started\n"
    );
}
#[cfg(feature = "local-mcp")]
#[test]
fn native_mcp_lost_reply_is_never_replayed() {
    let d = tempfile::tempdir().unwrap();
    let mut b = Boundary::new(
        "fixture",
        Some(server(
            d.path(),
            "echo '{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}'",
        )),
        true,
    )
    .unwrap();
    let mut p = Policy::new(Mode::Disabled, []);
    let signal = AtomicBool::new(false);
    for _ in 0..2 {
        assert_eq!(
            b.dispatch(
                Request::Call("echo", json!({"text":"hello"})),
                &mut p,
                &signal,
                |_| None
            ),
            Err(McpError::Disconnected)
        );
    }
    b.reconnect(server(d.path(), GOOD));
    assert!(b.dispatch(Request::List, &mut p, &signal, |_| None).is_ok());
    assert_eq!(
        fs::read_to_string(d.path().join("calls")).unwrap(),
        "call\n"
    );
}
#[cfg(feature = "local-mcp")]
#[test]
fn native_mcp_cancellation_reaps_waiting_server() {
    let d = tempfile::tempdir().unwrap();
    let mut b = Boundary::new(
        "fixture",
        Some(server(d.path(), "sleep 0.5; touch late")),
        true,
    )
    .unwrap();
    let mut p = Policy::new(Mode::Disabled, []);
    let signal = AtomicBool::new(false);
    std::thread::scope(|s| {
        let request = s.spawn(|| {
            b.dispatch(
                Request::Call("echo", json!({"text":"hello"})),
                &mut p,
                &signal,
                |_| None,
            )
        });
        for _ in 0..200 {
            if d.path().join("calls").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5))
        }
        signal.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(request.join().unwrap(), Err(McpError::Cancelled));
    });
    std::thread::sleep(Duration::from_millis(550));
    assert!(d.path().join("calls").exists() && !d.path().join("late").exists());
}

fn durable(root: &Path, generation: i64, origin: &str) -> Result<LocalTools, String> {
    let db = rusqlite::Connection::open(root.join("approvals.sqlite3")).unwrap();
    LocalTools::new(root, Policy::new(Mode::Enforce, [Read]))
        .unwrap()
        .with_approvals(db, "session", origin, generation)
}
#[test]
fn pending_approval_survives_restart_binds_origin_and_is_spent_once() {
    let d = tempfile::tempdir().unwrap();
    let c = call(
        "pending",
        "write",
        json!({"path":"result","content":"private-marker-715"}),
    );
    let signal = AtomicBool::new(false);
    let a = durable(d.path(), 1, "agent").unwrap();
    assert!(a.authorize(&c).is_err());
    drop(a);
    let b = durable(d.path(), 1, "agent").unwrap();
    let mut changed = c.clone();
    changed["arguments"]["path"] = json!("other");
    assert!(
        b.authorize_with(&changed, &signal, |_| Some(Scope::Once))
            .is_err()
    );
    let other = durable(d.path(), 1, "user").unwrap();
    assert!(
        other
            .authorize_with(&c, &signal, |_| Some(Scope::Once))
            .is_err()
    );
    b.authorize_with(&c, &signal, |_| Some(Scope::Once))
        .unwrap();
    assert!(matches!(b.execute(&c, &signal), ToolResult::Success { .. }));
    assert_eq!(
        fs::read(d.path().join("result")).unwrap(),
        b"private-marker-715"
    );
    assert!(!d.path().join("other").exists());
    let again = durable(d.path(), 1, "agent").unwrap();
    assert!(
        again
            .authorize_with(&c, &signal, |_| Some(Scope::Once))
            .is_err()
    );
    let bytes = fs::read(d.path().join("approvals.sqlite3")).unwrap();
    assert!(!bytes.windows(18).any(|v| v == b"private-marker-715"));
}
#[test]
fn stale_generation_cannot_execute_after_handoff() {
    let d = tempfile::tempdir().unwrap();
    let old = durable(d.path(), 3, "agent").unwrap();
    let c = call("call", "write", json!({"path":"result","content":"denied"}));
    let signal = AtomicBool::new(false);
    old.authorize_with(&c, &signal, |_| Some(Scope::Once))
        .unwrap();
    let _new = durable(d.path(), 4, "agent").unwrap();
    assert!(durable(d.path(), 3, "agent").is_err());
    assert!(matches!(old.execute(&c, &signal), ToolResult::Error(_)));
    assert!(!d.path().join("result").exists());
}

use waing_host::language::Client;
const LSP: &str = r#"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 case "$body" in
 *'"method":"initialize"'*) send '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}' ;;
 *didOpen*) echo opened >> events;;
 *didChange*) echo changed >> events;;
 *hover*)
 send '{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":"file:///a","version":2,"diagnostics":[{"message":"new"}]}}'
 send '{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":"file:///a","version":1,"diagnostics":[{"message":"old"}]}}'
 send '{"jsonrpc":"2.0","id":2,"result":{"contents":"ok"}}';;
 *didClose*) echo closed >> events;;
 *shutdown*) send '{"jsonrpc":"2.0","id":3,"result":null}';;
 *exit*) echo exit >> events;exit;;
 esac
done
"#;
#[test]
fn native_language_tracks_versions_and_graceful_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let signal = AtomicBool::new(false);
    let mut client = Client::start(
        root.path(),
        Path::new("/bin/sh"),
        &["-c", LSP],
        Duration::from_secs(3),
        &signal,
    )
    .unwrap();
    client.sync("file:///a", "rust", "a", &signal).unwrap();
    client.sync("file:///a", "rust", "b", &signal).unwrap();
    let response = client
        .request("textDocument/hover", json!({}), &signal)
        .unwrap();
    assert_eq!(response["contents"], "ok");
    assert_eq!(
        client.diagnostics("file:///a"),
        Some(&json!([{"message":"new"}]))
    );
    client.shutdown().unwrap();
    assert_eq!(
        fs::read_to_string(root.path().join("events")).unwrap(),
        "opened\nchanged\nclosed\nexit\n"
    );
}
#[test]
fn language_bad_frame_fails_bounded_and_pre_cancel_never_launches() {
    let root = tempfile::tempdir().unwrap();
    for (abort, script) in [
        (true, "touch bad"),
        (false, "printf 'Content-Length: 9999999999\r\n\r\n'"),
    ] {
        assert!(
            Client::start(
                root.path(),
                Path::new("/bin/sh"),
                &["-c", script],
                Duration::from_secs(1),
                &AtomicBool::new(abort)
            )
            .is_err()
        );
    }
    assert!(!root.path().join("bad").exists());
}

#[test]
fn timed_coordination_rejects_expired_and_rewound_authority_on_reopen() {
    use waing_host::coordination::*;
    let d = tempfile::tempdir().unwrap();
    let db_path = d.path().join("runs.db");
    let mut db = rusqlite::Connection::open(&db_path).unwrap();
    create(&mut db, "r", "owner").unwrap();
    let parent = Owner {
        session: "owner",
        epoch: 1,
    };
    let intent = Intent {
        user: true,
        planning: false,
        delegation: true,
        supervise: true,
        message: "approved",
    };
    apply_at(&mut db, "r", parent, Action::Approve(intent), 10).unwrap();
    let assign = Action::Dispatch {
        request: "one",
        digest: "abc",
        worker: "child",
        path: "trees/a",
    };
    assert_eq!(
        apply_at(&mut db, "r", parent, assign, 60),
        Err(Error::Denied)
    );
    drop(db);
    let mut db = rusqlite::Connection::open(db_path).unwrap();
    assert_eq!(apply(&mut db, "r", parent, assign), Err(Error::Denied));
    assert_eq!(
        apply_at(&mut db, "r", parent, assign, 59),
        Err(Error::Denied)
    );
    apply_at(
        &mut db,
        "r",
        parent,
        Action::Renew {
            now: 61,
            locked: true,
        },
        61,
    )
    .unwrap();
    assert_eq!(
        apply_at(&mut db, "r", parent, assign, 62),
        Ok(Effect::Launch)
    );
    let child = Owner {
        session: "child",
        epoch: 1,
    };
    assert_eq!(
        apply_at(&mut db, "r", child, Action::Report("late"), 121),
        Err(Error::Denied)
    );
    assert_eq!(
        apply_at(
            &mut db,
            "r",
            parent,
            Action::Renew {
                now: 999,
                locked: true
            },
            122
        ),
        Err(Error::Denied)
    );
}
#[test]
fn delegated_batch_executes_only_admitted_tasks_and_settles_panics() {
    use waing_host::delegation::*;
    let mut s = Session::new(true);
    let abort = AtomicBool::new(false);
    let mut denied = Request::new("x", "agent", "denied");
    denied.depth = 2;
    let jobs = [
        Request::new("a", "reader", "first"),
        denied,
        Request::new("b", "reader", "second"),
    ];
    let results = s.run_batch(&jobs, &abort, |id, task, stop| {
        assert!(!stop());
        assert!(task.tools.is_empty());
        if id == "b" {
            panic!("synthetic failure")
        }
        assert_eq!(id, "a");
        Output::new(id, &task.role, "done")
    });
    assert_eq!(
        results,
        vec![Ok(Status::Completed), Err(Error::Depth), Ok(Status::Failed)]
    );
    assert_eq!(s.active(), 0);
    assert_eq!(s.preview("a").unwrap().summary, "done");
    assert!(s.task("x").is_none());
}
#[test]
fn delegated_results_reopen_only_for_parent_and_reject_overwrite() {
    use waing_host::delegation::*;
    let mut s = Session::new(true);
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("results.sqlite3");
    let db = rusqlite::Connection::open(&p).unwrap();
    s.spawn(Request::new("a", "reader", "read")).unwrap();
    s.finish("a", Output::new("a", "reader", "done")).unwrap();
    s.archive(&db, "parent", "a").unwrap();
    drop(db);
    let db = rusqlite::Connection::open(p).unwrap();
    assert!(Session::restore_result(&db, "other", "a").is_err());
    assert_eq!(
        Session::restore_result(&db, "parent", "a").unwrap().summary,
        "done"
    );
    let mut other = Session::new(true);
    other.spawn(Request::new("a", "reader", "read")).unwrap();
    other
        .finish("a", Output::new("a", "reader", "different"))
        .unwrap();
    assert!(other.archive(&db, "parent", "a").is_err());
}

#[test]
fn changed_target_invalidates_an_answered_approval_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let open = || {
        let db = rusqlite::Connection::open(dir.path().join("approvals.sqlite3")).unwrap();
        LocalTools::new(&root, Policy::new(Mode::Enforce, [Read]))
            .unwrap()
            .with_approvals(db, "session", "coding", 1)
            .unwrap()
    };
    let request = call(
        "decision",
        "write",
        json!({"path":"target","content":"bad"}),
    );
    let stop = AtomicBool::new(false);
    let tools = open();
    assert!(
        tools
            .authorize_with(&request, &stop, |_| {
                fs::write(root.join("target"), "changed").unwrap();
                Some(Scope::Once)
            })
            .is_err()
    );
    drop(tools);
    let db = rusqlite::Connection::open(dir.path().join("approvals.sqlite3")).unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM tool_approvals WHERE id='decision'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "denied");
    let resumed = open();
    assert!(
        resumed
            .authorize_with(&request, &stop, |_| Some(Scope::Once))
            .is_err()
    );
    assert!(matches!(
        resumed.execute(&request, &stop),
        ToolResult::Error(_)
    ));
    assert_eq!(fs::read(root.join("target")).unwrap(), b"changed");
}

#[test]
fn unanswered_write_cannot_follow_a_different_target_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    fs::write(&target, "before").unwrap();
    let request = call("waiting", "write", json!({"path":"file","content":"bad"}));
    let stop = AtomicBool::new(false);
    let tools = durable(dir.path(), 2, "coding").unwrap();
    assert!(tools.authorize(&request).is_err());
    drop(tools);
    fs::rename(&target, dir.path().join("original")).unwrap();
    fs::write(&target, "replacement").unwrap();
    let resumed = durable(dir.path(), 2, "coding").unwrap();
    assert!(
        resumed
            .authorize_with(&request, &stop, |_| Some(Scope::Once))
            .is_err()
    );
    assert_eq!(fs::read(target).unwrap(), b"replacement");
}
