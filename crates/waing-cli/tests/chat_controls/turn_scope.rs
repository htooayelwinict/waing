use super::*;
use std::io::{BufRead, BufReader};

fn names(body: &Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect()
}

// session_turns.py:263-277 restores the original tools in finally.
fn interrupted(cancel: bool) {
    let (_dir, home) = home();
    let first = if cancel {
        vec![]
    } else {
        vec![json!({"type":"response.failed"})]
    };
    let server = serve(vec![first, said("back")]);
    let mut child = command(
        &home,
        &home,
        server.port,
        &["--mode", "rpc", "--no-session"],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut frames = BufReader::new(child.stdout.take().unwrap()).lines();
    let text = if cancel {
        "read this without subagents"
    } else {
        "delegate to a reviewer agent"
    };
    writeln!(
        input,
        "{}",
        json!({"id":1,"method":"prompt","params":{"text":text}})
    )
    .unwrap();
    if cancel {
        server.wait(1);
        writeln!(input, "{}", json!({"id":2,"method":"abort"})).unwrap();
    }
    let mut reply = |id: i32| {
        frames
            .by_ref()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|f| f["id"] == id && (f.get("result").is_some() || f.get("error").is_some()))
            .unwrap()
    };
    let stopped = reply(1);
    assert_eq!(
        stopped["result"]["stopReason"],
        if cancel { "aborted" } else { "error" },
        "{stopped}"
    );
    writeln!(
        input,
        "{}",
        json!({"id":3,"method":"prompt","params":{"text":"read the note"}})
    )
    .unwrap();
    let next = reply(3);
    assert_eq!(next["result"]["text"], "back", "{next}");
    drop(input);
    assert!(child.wait().unwrap().success());
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    let own = [
        "read",
        "bash",
        "process",
        "tmux",
        "edit",
        "write",
        "spawn_subagent",
        "wait_subagent",
    ];
    if cancel {
        assert_eq!(names(&bodies[0]), own[..6]);
    } else {
        assert!(names(&bodies[0]).contains(&"list_subagents"));
    }
    assert_eq!(names(&bodies[1]), own);
    let instructions = bodies[1]["input"][0]["content"].as_str().unwrap();
    assert!(instructions.contains("- spawn_subagent:"));
    assert!(!instructions.contains("- list_subagents:"));
}

#[test]
fn parent_offer_returns_after_provider_failure() {
    interrupted(false);
}

#[test]
fn parent_offer_returns_after_rpc_abort() {
    interrupted(true);
}

#[test]
fn failed_child_cannot_replace_the_selected_or_default_parent_offer() {
    let (_dir, home) = home();
    let server = serve(vec![
        call(
            "spawn_subagent",
            json!({"role":"reviewer","goal":"Read the note"}),
        ),
        vec![json!({"type":"response.failed"})],
        said("Child stopped."),
        said("Next answer."),
    ]);
    let mut t = Terminal::start(&home, server.port, &[]);
    t.press("delegate to a reviewer agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Child stopped.");
    t.press("read the note\r");
    t.shows("Next answer.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 4);
    assert!(names(&bodies[0]).contains(&"list_subagents"));
    assert_eq!(
        names(&bodies[1]),
        ["read", "grep", "find", "ls", "bash", "edit", "write"]
    );
    assert!(
        result(&bodies[2])
            .as_str()
            .unwrap()
            .contains("status: failed")
    );
    assert_eq!(names(&bodies[2]), names(&bodies[0]));
    assert_eq!(
        names(&bodies[3]),
        [
            "read",
            "bash",
            "process",
            "tmux",
            "edit",
            "write",
            "spawn_subagent",
            "wait_subagent"
        ]
    );
}

#[test]
fn retained_language_service_reports_a_rejected_server_only_once() {
    let (_dir, home) = home();
    let file = rpc_history(&home);
    std::fs::write(home.join(".waing/agent/settings.json"),
        json!({"languageServers":[{"name":"x","command":"a b","languages":["t"],"extensions":{".t":"t"}}]}).to_string()).unwrap();
    let server = serve(vec![said("SUMMARY"), said("after")]);
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        "/compact\nread the note\n/exit\n",
    );
    assert!(out.status.success(), "{out:?}");
    assert!(chat(&file).contains("\"type\":\"compaction\""));
    assert_eq!(server.bodies().len(), 2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("Invalid languageServers[0]:").count(),
        1,
        "{stderr}"
    );
}
