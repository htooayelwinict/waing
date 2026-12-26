//! Managed bash and process calls through the real terminal and fake provider.
use super::*;

#[test]
fn managed_bash_is_approved_once_and_runs_once() {
    let (_dir, home) = home();
    let server = serve(vec![
        call(
            "bash",
            json!({
                "command":"printf ran >> count.txt && printf ok-$((40+2))",
                "yield_time_ms": 10000, "tty": true, "rows": 24, "cols": 80
            }),
        ),
        said("Done."),
    ]);
    let mut terminal = Terminal::start(
        &home,
        server.port,
        &["--tools", "bash,process", "--no-session"],
    );
    terminal.press("count it\r");
    terminal.panel();
    assert_eq!(runs(&home), 0);
    assert!(terminal.text().contains("printf ran >> count.txt"));
    terminal.press(ALLOW_ONCE);
    terminal.wait("managed answer", |t| t.text().contains("Done."));
    assert_eq!(runs(&home), 1);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(result(&bodies[1]).as_str().map(str::trim), Some("ok-42"));
    let offered = bodies[0]["tools"].as_array().unwrap();
    let schema =
        |name: &str| offered.iter().find(|t| t["name"] == name).unwrap()["parameters"].clone();
    assert_eq!(
        schema("bash")["properties"]["yield_time_ms"]["maximum"],
        30000
    );
    assert_eq!(
        schema("process")["properties"]["action"]["enum"],
        json!([
            "poll",
            "wait",
            "write",
            "write_raw",
            "resize",
            "interrupt",
            "terminate",
            "kill",
            "list"
        ])
    );
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
    assert_eq!(runs(&home), 1);
}

#[test]
fn a_managed_bash_handoff_names_the_live_job_and_the_write_action() {
    let (_dir, home) = home();
    let server = serve(vec![
        call(
            "bash",
            json!({"command":"read line; printf 'got %s' \"$line\"", "stdin":"open", "yield_time_ms":0}),
        ),
        said("Detached."),
    ]);
    let mut terminal = Terminal::start(&home, server.port, &["--no-session"]);
    terminal.press("start it\r");
    terminal.panel();
    terminal.press(ALLOW_ONCE);
    terminal.wait("handoff", |t| t.text().contains("Detached."));
    let got = result(&server.bodies()[1]);
    let text = got.as_str().unwrap();
    let id = text.split_whitespace().nth(1).unwrap();
    assert!(id.starts_with("proc_") && id.len() == 37, "{text}");
    assert!(text.contains("Pipe stdin is open."), "{text}");
    assert!(
        text.contains(&format!(
            r#"{{"action":"write","session_id":"{id}","input":"<line>"}}"#
        )),
        "{text}"
    );
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
}

#[test]
fn process_controls_need_an_answer_outside_the_terminal() {
    let (_dir, home) = home();
    let server = serve(vec![
        call("process", json!({"action":"list"})),
        said("Refused."),
    ]);
    let out = run(
        &home,
        server.port,
        &["--tools", "process", "--no-session", "list jobs"],
        "",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("process needs approval"));
    assert_eq!(
        result(&server.bodies()[1]),
        "Tool policy denied process (approval_unavailable)"
    );
}

#[test]
fn tmux_is_advertised_but_needs_approval_before_accessing_a_server() {
    let (_dir, home) = home();
    let server = serve(vec![
        call("tmux", json!({"action":"list"})),
        said("Refused."),
    ]);
    let out = run(
        &home,
        server.port,
        &["--tools", "tmux", "--no-session", "list"],
        "",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("tmux needs approval"),
        "{out:?}"
    );
    let bodies = server.bodies();
    assert_eq!(
        result(&bodies[1]),
        "Tool policy denied tmux (approval_unavailable)"
    );
    let tools = bodies[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "tmux");
    assert_eq!(
        tools[0]["parameters"]["properties"]["action"]["enum"],
        json!(["start", "send", "capture", "list", "stop"])
    );
    assert_eq!(
        tools[0]["parameters"]["properties"]["lines"]["maximum"],
        2000
    );
}
