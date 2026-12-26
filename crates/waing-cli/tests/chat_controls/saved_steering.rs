use super::{Terminal, home, said, serve_with_reply_gate};
use serde_json::Value;
use std::{path::Path, sync::mpsc, time::Duration};
use waing_host::contracts::Message;

fn message_rows(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["type"] == "message")
        .collect()
}

fn texts(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            serde_json::from_value::<Message>(row["message"].clone())
                .unwrap()
                .text()
        })
        .collect()
}

#[test]
fn delivered_steering_is_saved_before_the_next_call_under_the_original_operation() {
    const QUESTION: &str = "Read the first page";
    const STEERING: &str = "Focus on the margin";
    const ANSWER: &str = "I read the page.";
    const FINAL: &str = "I read the margin.";
    const WAIT: Duration = Duration::from_secs(25);

    let (_dir, home) = home();
    let path = home.join("steering.jsonl");
    let (entered, request) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let server = serve_with_reply_gate(vec![said(ANSWER), said(FINAL)], move |index| {
        entered.send(index).unwrap();
        gate.recv_timeout(WAIT).unwrap();
    });
    let mut terminal = Terminal::start(&home, server.port, &["--session", "steering.jsonl"]);
    terminal.press(&format!("{QUESTION}\r"));
    assert_eq!(request.recv_timeout(WAIT).unwrap(), 0);
    let before_steering = message_rows(&path);

    // Synchronize on the committed input echo. The actual assertion is about
    // the saved operation, so the old prompt queue can reach that assertion.
    let mark = terminal.mark();
    let echo = format!("> {STEERING}\x1b[0m\x1b]8;;\x07");
    terminal.press(&format!("{STEERING}\r"));
    terminal.wait("committed steering echo", |terminal| {
        let seen = terminal.seen.lock().unwrap();
        String::from_utf8_lossy(&seen[mark..])
            .split(['\r', '\n'])
            .any(|row| row.strip_prefix("\x1b[2K").unwrap_or(row) == echo)
    });
    assert_eq!(message_rows(&path), before_steering);
    release.send(()).unwrap();
    assert_eq!(request.recv_timeout(WAIT).unwrap(), 1);
    let in_flight = message_rows(&path);
    release.send(()).unwrap();
    terminal.shows(FINAL);
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    assert_eq!(texts(&before_steering), [QUESTION]);
    assert_eq!(texts(&in_flight), [QUESTION, ANSWER, STEERING]);
    assert!(in_flight.starts_with(&before_steering));
    let operation = in_flight[0]["nativeOperation"].as_str().unwrap();
    assert_eq!(
        in_flight[2]["nativeOperation"], operation,
        "delivered steering was saved under a second operation"
    );
    assert_eq!(in_flight[1]["nativeOperation"], operation);

    let finished = message_rows(&path);
    assert_eq!(texts(&finished), [QUESTION, ANSWER, STEERING, FINAL]);
    assert!(finished.starts_with(&in_flight));
    assert_eq!(finished[3]["nativeOperation"], operation);
}
