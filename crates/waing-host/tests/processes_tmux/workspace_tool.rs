//! Python tools/tmux.py comparisons on a private server. Leave the user's
//! default server alone, even if a test fails.
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn tool(server: &Server) -> WorkspaceTool {
    WorkspaceTool::new(server.path(), None, Some(server.tmux())).unwrap()
}
fn name(server: &Server, short: &str) -> String {
    let path = server.path().canonicalize().unwrap();
    let digest = format!("{:x}", Sha256::digest(path.to_str().unwrap().as_bytes()));
    format!("waing-{}-{short}", &digest[..12])
}
fn captured(tool: &WorkspaceTool, n: &str, expected: &str) -> String {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let s = tool.execute(&json!({"action":"capture","name":n})).unwrap();
        if s.contains(expected) {
            return s;
        }
        assert!(Instant::now() < until, "{s:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn reference_fast_command_survives_the_client_and_uses_exact_names() {
    let Some(server) = Server::new() else { return };
    let short = "x".repeat(48);
    let native = name(&server, &short);
    let start = json!({"action":"start","name":short,"command":"printf 'TMUX-FAST-OK\\n'"});
    assert_eq!(
        tool(&server).execute(&start).unwrap(),
        format!(
            "Started durable tmux session. Logical name: {short}. Resolved native name: {native}. Output remains capturable after command exit; stop the session explicitly."
        )
    );
    let next = tool(&server);
    captured(&next, &native, "TMUX-FAST-OK");
    assert!(next.execute(&start).unwrap_err().contains("already exists"));
    assert_eq!(next.execute(&json!({"action":"list"})).unwrap(), native);
    assert!(
        next.execute(&json!({"action":"stop","name":"x"}))
            .unwrap()
            .starts_with("No tmux session named x or ")
    );
    assert!(server.exists(&native));
    assert_eq!(
        next.execute(&json!({"action":"stop","name":native}))
            .unwrap(),
        format!("Stopped tmux session {native}.")
    );
    assert!(!server.exists(&native));
    assert_eq!(
        next.execute(&json!({"action":"stop","name":short}))
            .unwrap(),
        format!("No tmux session named {short} or {native} exists.")
    );
}

#[test]
fn reference_send_is_literal_and_workspace_cwd_is_used() {
    let Some(server) = Server::new() else { return };
    let jobs = tool(&server);
    fs::create_dir(server.path().join("a b")).unwrap();
    // Publish only after printf closes the file. A redirect creates an
    // empty file before writing, which can race the reader below.
    jobs.execute(&json!({"action":"start","name":"dev","command":"printf 'ready\\n'; read -r line; printf 'got %s' \"$line\" > result.tmp && /bin/mv result.tmp result","cwd":"@a\u{a0}b"})).unwrap();
    captured(&jobs, "dev", "ready");
    let native = name(&server, "dev");
    let send = |input: &str, enter: bool| {
        jobs.execute(&json!({"action":"send","name":native,"input":input,"enter":enter}))
            .unwrap()
    };
    assert_eq!(
        send("-snow;", false),
        format!("Sent input to tmux session {native}.")
    );
    send("$(false)", true);
    let file = server.path().join("a b/result");
    let until = Instant::now() + Duration::from_secs(5);
    while !file.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(fs::read_to_string(file).unwrap(), "got -snow;$(false)");
    jobs.execute(&json!({"action":"stop","name":"dev"}))
        .unwrap();
}

#[test]
fn reference_foreign_sessions_and_handoffs_are_not_targets() {
    let Some(server) = Server::new() else { return };
    let jobs = tool(&server);
    let handoff = "waing-handoff-0123456789abcdef01234567";
    for n in ["notes", handoff] {
        assert!(server.raw(&["new-session", "-d", "-s", n, "sleep 30"]).0);
    }
    let list = jobs.execute(&json!({"action":"list"})).unwrap();
    assert!(
        list.contains("1 handoff session is running")
            && !list.contains("notes")
            && !list.contains(handoff),
        "{list}"
    );
    assert!(
        jobs.execute(&json!({"action":"stop","name":handoff}))
            .unwrap_err()
            .contains("handoff stop")
    );
    assert!(
        jobs.execute(&json!({"action":"stop","name":"notes"}))
            .unwrap()
            .contains("still running")
    );
    assert!(server.exists("notes") && server.exists(handoff));
}

#[test]
fn reference_invalid_actions_fail_before_program_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = WorkspaceTool::new(dir.path(), None, None).unwrap();
    for args in [
        json!({"action":"start","name":"x","command":" "}),
        json!({"action":"start","name":"x".repeat(49),"command":"true"}),
        json!({"action":"capture","name":"waing-123456789abc-user"}),
        json!({"action":"capture","name":"x","lines":2001}),
        json!({"action":"send","name":"x","input":1}),
        json!({"action":"send","name":"x","input":"x\0y"}),
        json!({"action":"list","name":"extra"}),
        json!({"action":"stop","name":"../escape"}),
        Value::Null,
    ] {
        assert!(jobs.check(&args).is_err(), "{args}");
    }
    assert_eq!(
        jobs.execute(&json!({"action":"list"})).unwrap_err(),
        "tmux executable not found; install tmux and retry"
    );
}
