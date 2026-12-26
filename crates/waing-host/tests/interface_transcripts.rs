use serde_json::Value;
use waing_host::{
    automation::{self, NativeSession, Session, SessionState},
    cli::{self, Request},
    contracts::*,
    runtime,
};

fn transcript(argv: &[&str], stdin: &str) -> (String, usize) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("demo").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let runtime = runtime::Offline::default();
    let state = SessionState {
        session_id: "demo".into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "echo".into(),
        thinking: "off".into(),
        count: 0,
    };
    let app = NativeSession::new(state, &handle, |request| {
        runtime.run(&handle, epoch, request, None)
    })
    .with_bots(|| Ok(vec!["Atlas".into()]))
    .with_history(vec![Message {
        role: "user".into(),
        fields: Default::default(),
    }]);
    let mut output = vec![];
    let exit = cli::main(argv, "3.3.2", |request| {
        let Request::Launch(mode, text, options) = request else {
            panic!()
        };
        let code = automation::run_mode(&app, mode, &text, &options, stdin.as_bytes(), &mut output)
            .unwrap();
        cli::Exit {
            code,
            stdout: String::new(),
            stderr: String::new(),
        }
    });
    assert_eq!(exit.code, 0, "{}", exit.stderr);
    assert_eq!(app.history().len(), 1 + runtime.calls() * 4);
    (String::from_utf8(output).unwrap(), runtime.calls())
}
fn frames(s: &str) -> Vec<Value> {
    s.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
#[test]
fn print_turn() {
    assert_eq!(
        transcript(&["--offline", "--tools", "echo", "--", "bots"], ""),
        ("done\n".into(), 1)
    );
}
#[test]
fn json_turn() {
    let (out, n) = transcript(&["--mode", "json", "hello"], "");
    assert_eq!(n, 1);
    let rows = frames(&out);
    assert_eq!(
        rows.iter()
            .map(|m| m["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "session",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "result"
        ]
    );
    assert_eq!(rows[0]["sessionId"], "demo");
    assert_eq!(rows[5]["text"], "done");
    assert_eq!(rows[5]["stopReason"], "stop");
}
#[test]
fn rpc_turn() {
    let (out, n) = transcript(
        &["--mode", "rpc"],
        r#"{"id":1,"method":"get_state"}
{"id":"x","method":"prompt","params":{"text":"hello"}}"#,
    );
    assert_eq!(n, 1);
    let rows = frames(&out);
    assert_eq!(rows[0]["result"]["messageCount"], 1);
    assert!(rows[1..].iter().all(|m| m["id"] == "x"));
    assert_eq!(rows.last().unwrap()["result"]["text"], "done");
    assert!(rows.iter().any(|m| m["event"]["type"] == "message_end"));
}
#[test]
fn plain_turns() {
    assert_eq!(
        transcript(&["--plain"], "one\ntwo\n/exit\nthree\n"),
        ("waing> done\nwaing> done\nwaing> ".into(), 2)
    );
}
#[test]
fn interactive_turns() {
    let (out, n) = transcript(
        &["--mode", "interactive"],
        "one\n/bots\n1\n1\n/session\ntwo\n/exit\n",
    );
    assert_eq!(n, 2);
    assert!(
        out.contains("Atlas") && out.contains("ID: demo") && out.matches("done").count() == 2,
        "{out}"
    );
}

#[test]
fn pasted_commands_stay_one_turn() {
    let (_, n) = transcript(
        &["--mode", "interactive"],
        "\x1b[200~first\n/exit\nlast\x1b[201~\nsecond\n/exit\n",
    );
    assert_eq!(n, 2);
}
#[test]
fn incomplete_paste_does_not_execute() {
    let (_, n) = transcript(&["--mode", "interactive"], "\x1b[200~first\nsecond");
    assert_eq!(n, 0);
}
#[test]
fn keyboard_editing_precedes_command_dispatch() {
    let (out, n) = transcript(
        &["--mode", "interactive"],
        "/sessiox\x7fn\n/exi\t\nignored\n",
    );
    assert_eq!(n, 0);
    assert!(out.contains("ID: demo"), "{out}");
}
#[test]
fn legacy_rpc_cannot_open_bots() {
    let (out, n) = transcript(
        &["--mode", "rpc"],
        r#"{"id":1,"method":"bots.list"}
{"id":2,"method":"close"}
{"id":3,"method":"prompt","params":{"text":"ignore"}}"#,
    );
    assert_eq!(n, 0);
    let rows = frames(&out);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["error"]["code"], "unknown_method");
    assert_eq!(rows[1]["result"]["closed"], true);
}
