use super::{Terminal, call, call_as, home, names, result, said, scripted};
use serde_json::{Value, json};
use std::{sync::mpsc, time::Duration};

/// Submit text while the server is still holding the active parent response.
fn submit_steering(terminal: &mut Terminal, text: &str) {
    let mark = terminal.mark();
    terminal.press(&format!("{text}\r"));
    terminal.wait("steering accepted for the current turn", |terminal| {
        let seen = terminal.seen.lock().unwrap();
        has_steering_receipt(&seen[mark..])
    });
}

fn has_steering_receipt(output: &[u8]) -> bool {
    // Screen::render ends a text row with a style reset and hyperlink reset.
    const ROW: &str = "Steering accepted for the current turn\x1b[0m\x1b]8;;\x07";
    let output = String::from_utf8_lossy(output);
    output.match_indices(ROW).any(|(start, row)| {
        let before = &output[..start];
        let after = &output[start + row.len()..];
        // Require the row boundary inside this capture, including on a redraw.
        let starts_row = before.ends_with("\r\n")
            || before.ends_with("\x1b[?2026h\x1b[2J\x1b[H")
            || before.strip_suffix("\x1b[2K").is_some_and(|before_clear| {
                before_clear.ends_with('\r') || before_clear.ends_with("\r\n")
            });
        starts_row && (after.starts_with("\r\n") || after.starts_with("\x1b[?2026l"))
    })
}

fn assert_steering_input(request: &Value, text: &str) {
    let last = request["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user", "{last}");
    assert_eq!(
        last["content"],
        json!([{"type": "input_text", "text": text}])
    );
}

#[test]
fn ordinary_steering_cannot_enable_tools_the_active_prompt_excluded() {
    let (_dir, home) = home();
    let (held, request_received) = mpsc::sync_channel(1);
    let (release, submitted) = mpsc::sync_channel(1);
    let server = scripted(
        vec![
            said("Initial answer."),
            call("list_subagents", json!({})),
            said("Steering answered."),
        ],
        move |index, _, _| {
            if index == 0 {
                held.send(()).unwrap();
                submitted.recv_timeout(Duration::from_secs(25)).unwrap();
            }
        },
    );
    let mut terminal = Terminal::start(&home, server.port, &["--no-session"]);
    terminal.press("review without subagents\r");
    request_received
        .recv_timeout(Duration::from_secs(20))
        .unwrap();
    let steering = "delegate to a reviewer agent";
    submit_steering(&mut terminal, steering);
    release.send(()).unwrap();
    terminal.shows("Steering answered.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    assert_steering_input(&bodies[1], steering);
    let initial = names(&bodies[0]);
    assert!(!initial.iter().any(|name| name == "list_subagents"));
    assert_eq!(
        names(&bodies[1]),
        initial,
        "steering changed the active offer"
    );
    assert_eq!(
        result(&bodies[2]),
        format!(
            "Tool list_subagents not found. Available tools: {}",
            initial.join(", ")
        )
    );
}

#[test]
fn ordinary_steering_preserves_the_active_offer_and_spent_spawn_budget() {
    let (_dir, home) = home();
    let spawn = |number| {
        call_as(
            number,
            "spawn_subagent",
            json!({"role": "reviewer", "goal": format!("Check area {number}"), "wait": true}),
        )
    };
    let (held, request_received) = mpsc::sync_channel(1);
    let (release, submitted) = mpsc::sync_channel(1);
    let server = scripted(
        vec![
            spawn(1),
            said("First child finished."),
            spawn(2),
            said("Second child finished."),
            spawn(3),
            said("Third child finished."),
            said("Initial answer."),
            spawn(4),
            said("Steering answered."),
        ],
        move |index, _, _| {
            if index == 6 {
                held.send(()).unwrap();
                submitted.recv_timeout(Duration::from_secs(25)).unwrap();
            }
        },
    );
    let mut terminal = Terminal::start(&home, server.port, &["--no-session"]);
    let mut mark = terminal.mark();
    terminal.press("delegate to a reviewer agent\r");
    for _ in 0..3 {
        terminal.panel_since(mark, "Tool approval: spawn_subagent");
        mark = terminal.mark();
        terminal.press("1\r");
    }
    request_received
        .recv_timeout(Duration::from_secs(20))
        .unwrap();
    let steering = "read the note";
    submit_steering(&mut terminal, steering);
    release.send(()).unwrap();
    terminal.panel_since(mark, "Tool approval: spawn_subagent");
    terminal.press("1\r");
    server.wait(9);

    let bodies = server.bodies();
    for (request, id) in [(2, 1), (4, 2), (6, 3)] {
        let output = result(&bodies[request]);
        let text = output.as_str().unwrap();
        assert!(
            text.contains(&format!("Subagent subagent-{id}\n")),
            "{text}"
        );
        assert!(text.contains("status: completed"), "{text}");
    }
    assert_steering_input(&bodies[7], steering);
    let last = bodies[8]["input"].as_array().unwrap().last().unwrap();
    assert_eq!(
        last["type"], "function_call_output",
        "fourth spawn reached a child: {last}"
    );
    assert_eq!(last["call_id"], "call_4");
    assert!(
        last["output"]
            .as_str()
            .unwrap()
            .contains("already spawned 3"),
        "{last}"
    );
    let initial = names(&bodies[0]);
    assert!(initial.iter().any(|name| name == "list_subagents"));
    assert_eq!(
        names(&bodies[7]),
        initial,
        "steering changed the active offer"
    );

    terminal.shows("Steering answered.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
}
